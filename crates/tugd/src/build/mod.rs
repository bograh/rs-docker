//! `tug build`: running a Dockerfile into an image.
//!
//! Each build works in its own `<root>/builds/<id>/` (see [`BuildDir`]), which every exit
//! path removes with [`cleanup`], and which [`recover`] removes at startup after a crash.
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tug_api::ApiError;
use tug_runtime::cgroup::Cgroup;
use tug_runtime::{overlay, spec};

use crate::container::lifecycle::kill_and_wait_blocking;
use crate::daemon::{AppState, Daemon};
use crate::sys;

pub mod context;
pub mod copy;
pub mod driver;
pub mod fsops;
pub mod leases;
pub mod run;
pub mod state;
pub mod stepfs;

pub use leases::Leases;

/// `<root>/builds`, created at startup.
pub const BUILDS_DIR: &str = "builds";
/// The build's context, extracted from the request.
pub const CONTEXT: &str = "context";
/// The lower of a step's overlay when the stage has no layers.
pub const EMPTY: &str = "empty";
/// The overlay dirs of the current step.
pub const STEP: &str = "step";
/// The overlay dirs of a `COPY --from` source.
pub const SRC: &str = "src";
/// The state dir of the current RUN.
pub const RUN_DIR: &str = "run";
/// Written before a RUN creates anything: `{ "id": <run id> }`. Task 9b must write it with
/// `write_atomic`, so recovery never finds it truncated.
pub const RUN_JSON: &str = "run.json";

/// `<builds>` of the daemon root `root`.
pub fn builds_dir(root: &Path) -> PathBuf {
    root.join(BUILDS_DIR)
}

/// One build's working directory, `<root>/builds/<id>/`, mode 0700.
#[derive(Debug, Clone)]
pub struct BuildDir {
    /// 64 random hex: also the lease's key.
    pub id: String,
    pub path: PathBuf,
}

impl BuildDir {
    /// Make `<root>/builds/<new id>/` with `context/` and `empty/`, all 0700. `<root>/builds`
    /// must exist. Blocking.
    pub fn create(root: &Path) -> Result<Self, ApiError> {
        let id = sys::random_hex_id().map_err(|e| ApiError::internal(format!("build ID: {e}")))?;
        let path = builds_dir(root).join(&id);
        let dir = Self { id, path };
        let make = |p: &Path| private_subdir(p).map_err(|e| ApiError::internal(format!("{}: {e}", p.display())));
        make(&dir.path)?;
        if let Err(e) = make(&dir.path.join(CONTEXT)).and_then(|()| make(&dir.path.join(EMPTY))) {
            // Ours alone: nothing else knows the ID yet.
            let _ = fs::remove_dir_all(&dir.path);
            return Err(e);
        }
        Ok(dir)
    }

    pub fn context(&self) -> PathBuf {
        self.path.join(CONTEXT)
    }

    pub fn empty(&self) -> PathBuf {
        self.path.join(EMPTY)
    }

    pub fn run_dir(&self) -> PathBuf {
        self.path.join(RUN_DIR)
    }

    pub fn run_json(&self) -> PathBuf {
        self.path.join(RUN_JSON)
    }
}

/// `mkdir` (the parent must exist) with mode `mode`, whatever the umask.
pub(crate) fn make_dir(path: &Path, mode: u32) -> io::Result<()> {
    DirBuilder::new().mode(mode).create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn private_subdir(path: &Path) -> io::Result<()> {
    make_dir(path, 0o700)
}

/// What `run.json` holds.
#[derive(Debug, Deserialize)]
struct RunFile {
    id: String,
}

/// The run ID in `<build>/run.json`, if there is one and it is a run ID (64 hex), so it
/// can't name a path outside the cgroup parent.
fn read_run_id(build: &Path) -> Option<String> {
    let path = build.join(RUN_JSON);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("reading {}: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_slice::<RunFile>(&bytes) {
        Ok(f) if f.id.len() == 64 && f.id.bytes().all(|b| b.is_ascii_hexdigit()) => Some(f.id),
        Ok(f) => {
            tracing::warn!("{}: bad run ID {:?}", path.display(), f.id);
            None
        }
        Err(e) => {
            tracing::warn!("parsing {}: {e}", path.display());
            None
        }
    }
}

/// Stop the RUN of the build at `build`, if any: kill its shim when its socket exists, then,
/// with the run ID from `run.json`, remove its cgroup and tear its network down. Blocking,
/// best effort.
///
/// The cgroup and network are named by the random run ID alone, so without a readable
/// `run.json` they can't be found: that is logged, and they leak until the host reboots.
fn stop_run(d: &Daemon, build: &Path) {
    // The socket's path doesn't depend on the run ID, so the shim goes even when run.json
    // is unreadable. `kill_and_wait_blocking` logs its own failures.
    let sock = spec::socket_path(&build.join(RUN_DIR));
    if fs::symlink_metadata(&sock).is_ok() {
        kill_and_wait_blocking(&sock);
    }
    let Some(run_id) = read_run_id(build) else {
        if fs::symlink_metadata(build.join(RUN_JSON)).is_ok() {
            tracing::warn!(
                "build {}: run.json has no valid run ID; its RUN's cgroup and network may be left behind",
                build.display()
            );
        }
        return;
    };
    let cg = d.config.cgroup_parent.join(&run_id);
    if let Err(e) = Cgroup::open(&cg).remove() {
        tracing::warn!("build {}: removing cgroup {}: {e}", build.display(), cg.display());
    }
    d.network.teardown(&run_id);
}

/// Mount points at or under `dir` in mountinfo text `info`, deepest first.
pub(crate) fn mounts_under(info: &str, dir: &Path) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut found: Vec<PathBuf> = info
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(|mp| PathBuf::from(std::ffi::OsString::from_vec(unescape_mountinfo(mp))))
        .filter(|mp| mp.starts_with(dir))
        .collect();
    found.sort();
    // Children sort after their parents; reversed, every mount comes before the one it is on.
    found.reverse();
    found
}

/// mountinfo escapes space, tab, newline and backslash as `\ooo` octal.
fn unescape_mountinfo(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            out.push((b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// This mount namespace's mountinfo.
fn self_mountinfo() -> io::Result<String> {
    fs::read_to_string("/proc/self/mountinfo")
}

/// Unmount everything under `dir` (deepest first) with `unmount`, then remove `dir`, unless
/// something is still mounted there.
pub(crate) fn unmount_and_remove(dir: &Path, unmount: fn(&Path) -> tug_runtime::Result<()>) -> io::Result<()> {
    unmount_and_remove_with(dir, unmount, self_mountinfo)
}

/// `unmount_and_remove`, reading mountinfo from `mountinfo`.
fn unmount_and_remove_with(
    dir: &Path,
    unmount: fn(&Path) -> tug_runtime::Result<()>,
    mountinfo: impl Fn() -> io::Result<String>,
) -> io::Result<()> {
    for mp in mounts_under(&mountinfo()?, dir) {
        if let Err(e) = unmount(&mp) {
            tracing::warn!("unmounting {}: {e}", mp.display());
        }
    }
    let left = mounts_under(&mountinfo()?, dir);
    if let Some(mp) = left.first() {
        return Err(io::Error::other(format!("{} is still mounted", mp.display())));
    }
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Remove the build dir at `path`: stop its RUN, lazily unmount everything under it, remove
/// it. Blocking.
fn remove_build(d: &Daemon, path: &Path) {
    stop_run(d, path);
    if let Err(e) = unmount_and_remove(path, overlay::unmount) {
        tracing::warn!("removing build dir {}: {e}", path.display());
    }
}

/// The end of every build, whatever the outcome: stop its RUN, unmount and remove its dir,
/// release its lease. Blocking.
pub fn cleanup(d: &Daemon, dir: &BuildDir) {
    remove_build(d, &dir.path);
    d.build_leases.release(&dir.id);
}

/// At startup, before containers are recovered: remove what builds that were running when
/// tugd stopped left behind. Their layers are unreferenced and go at the next gc.
pub async fn recover(d: &AppState) {
    let d = d.clone();
    let res = tokio::task::spawn_blocking(move || {
        let builds = builds_dir(&d.config.root);
        let entries = match fs::read_dir(&builds) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return,
            Err(e) => {
                tracing::warn!("reading {}: {e}", builds.display());
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("reading {}: {e}", builds.display());
                    continue;
                }
            };
            let path = entry.path();
            tracing::info!("removing build dir {} left by a previous run", path.display());
            remove_build(&d, &path);
        }
    })
    .await;
    if let Err(e) = res {
        tracing::warn!("build recovery failed: {e}");
    }
}

#[cfg(test)]
mod tests;
