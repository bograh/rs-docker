//! The COPY, ADD and WORKDIR steps: files written by tugd, in-root, into the step's overlay
//! (see `fsops`), whose upper becomes the step's layer.
//!
//! A COPY or ADD:
//! 1. expands its arguments (all but `--from`) in the stage scope, and checks them;
//! 2. finds its source root: the build context, an earlier stage's layers or an image's
//!    (pulled if missing, and leased), the last two mounted through `SourceFs`;
//! 3. matches every source there, before anything is mounted for the destination. A source
//!    without wildcards must exist; a wildcard may match nothing, and if nothing matched at
//!    all the step writes nothing and makes no layer;
//! 4. mounts the step's overlay, resolves `--chown` against its `/etc/passwd` and
//!    `/etc/group`, plans the targets with `copypath`, and copies or extracts on a blocking
//!    thread, which a closed event channel cancels;
//! 5. commits the upper, and releases the source mount whatever happened.
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::mpsc;
use tug_api::build::BuildEvent;
use tug_dockerfile::copypath::{self, Match, Target};
use tug_dockerfile::{CopyArgs, expand, glob};

use super::BuildDir;
use super::driver::{finish, resolve_image};
use super::fsops::{self, Archive, CopyOpts, Owner};
use super::run::RunError;
use super::state::StageState;
use super::stepfs::{self, SourceFs, StepFs};
use crate::daemon::AppState;

/// The most of `/etc/passwd` or `/etc/group` read for `--chown` or a WORKDIR's owner.
const MAX_USER_FILE: u64 = 1 << 20;

/// COPY or ADD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    Copy,
    Add,
}

impl CopyKind {
    pub fn keyword(self) -> &'static str {
        match self {
            CopyKind::Copy => "COPY",
            CopyKind::Add => "ADD",
        }
    }
}

/// Where a COPY reads its sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Source<'a> {
    Context,
    /// An earlier stage, by its index in the built stages.
    Stage(usize),
    /// Anything else `--from` names: an image reference.
    Image(&'a str),
}

/// `--from`'s source: the name (case-insensitive) or index of an earlier stage, else an image.
/// `stages` are the stages built so far, so a later stage's name is an image reference.
pub(crate) fn source_of<'a>(from: Option<&'a str>, stages: &[StageState]) -> Source<'a> {
    let Some(from) = from else { return Source::Context };
    if let Some(i) = stages.iter().position(|s| s.name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(from))) {
        return Source::Stage(i);
    }
    match from.parse::<usize>() {
        Ok(i) if i < stages.len() && from.bytes().all(|b| b.is_ascii_digit()) => Source::Stage(i),
        _ => Source::Image(from),
    }
}

/// A COPY or ADD's arguments, expanded and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expanded {
    /// As expanded, for the history.
    pub sources: Vec<String>,
    /// Cleaned, relative to the source root.
    pub cleaned: Vec<String>,
    pub dest: String,
    pub chown: Option<String>,
    pub chmod: Option<u32>,
}

impl Expanded {
    /// The `<KEYWORD> <sources> in <dest>` of the step's history.
    pub fn history(&self, kind: CopyKind) -> String {
        format!("{} {} in {}", kind.keyword(), self.sources.join(" "), self.dest)
    }
}

fn is_url(src: &str) -> bool {
    src.starts_with("http://") || src.starts_with("https://")
}

/// Expand `args` (all but `--from`) with `lookup`, then check them: URL sources, `--chmod`,
/// several sources onto a destination that isn't a directory, and sources outside the root.
pub(crate) fn expand_args(
    args: &CopyArgs,
    kind: CopyKind,
    escape: char,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Expanded, String> {
    let word = |raw: &str| expand::word(raw, escape, lookup);
    let sources = args.sources.iter().map(|s| word(s)).collect::<Result<Vec<_>, _>>()?;
    let dest = word(&args.dest)?;
    let chown = args.chown.as_deref().map(word).transpose()?.filter(|c| !c.is_empty());
    let chmod = args.chmod.as_deref().map(word).transpose()?.filter(|c| !c.is_empty());
    for src in &sources {
        match kind {
            CopyKind::Add if is_url(src) || src.starts_with("git@") => {
                return Err("ADD from a URL is not supported yet".into());
            }
            CopyKind::Copy if is_url(src) => return Err("source can't be a URL for COPY".into()),
            _ => {}
        }
    }
    let chmod = chmod.as_deref().map(fsops::parse_chmod).transpose()?;
    // By the number of sources, as BuildKit: `COPY a b* /x` needs `/x/` even if `b*` matches
    // nothing.
    if sources.len() > 1 && !copypath::dest(&dest, "").is_dir {
        return Err(format!(
            "When using {} with more than one source file, the destination must be a directory and end with a /",
            kind.keyword()
        ));
    }
    let cleaned = sources.iter().map(|s| copypath::clean_source(s)).collect::<Result<Vec<_>, _>>()?;
    Ok(Expanded { sources, cleaned, dest, chown, chmod })
}

/// A COPY or ADD step, from its arguments to the new state (its history entry included).
/// `stages` are the stages built before this one.
#[allow(clippy::too_many_arguments)]
pub async fn copy_step(
    d: &AppState,
    dir: &BuildDir,
    state: &mut StageState,
    args: &CopyArgs,
    kind: CopyKind,
    stages: &[StageState],
    escape: char,
    out: &mpsc::Sender<BuildEvent>,
) -> Result<(), RunError> {
    let x = {
        let scope = &state.scope;
        expand_args(args, kind, escape, &|n| scope.lookup(n)).map_err(RunError::new)?
    };
    let created_by = format!("{} #(nop) {} ", state.shell().join(" "), x.history(kind));

    let source = source_of(args.from.as_deref(), stages);
    let mounted = match source {
        Source::Context => None,
        Source::Stage(i) => Some(mount_source(d, dir, &stages[i].chain_ids).await?),
        Source::Image(name) => {
            let image = resolve_image(d, &dir.id, out, name).await?;
            Some(mount_source(d, dir, &image.chain_ids).await?)
        }
    };
    let src_root = mounted.as_ref().map_or_else(|| dir.context(), |m| m.merged().to_path_buf());
    let step = Step { from: args.from.is_some(), kind, x: &x, src_root };
    let copied = step.run(d, dir, state, out).await;
    if let Some(m) = mounted {
        let released = match tokio::task::spawn_blocking(move || m.release()).await {
            Ok(r) => r.map_err(RunError::from),
            Err(e) => Err(RunError::new(format!("releasing the copy source: {e}"))),
        };
        match released {
            Err(e) if copied.is_ok() => return Err(e),
            Err(e) => tracing::warn!("build {}: {e}", dir.id),
            Ok(()) => {}
        }
    }
    let diff_id = copied?;
    let empty = diff_id.is_none();
    if let Some(diff_id) = diff_id {
        state.push_layer(diff_id);
    }
    finish(state, created_by, empty)
}

/// The step's work once its source root is known: the layer's diffID, `None` for no layer.
struct Step<'a> {
    from: bool,
    kind: CopyKind,
    x: &'a Expanded,
    src_root: PathBuf,
}

impl Step<'_> {
    async fn run(
        &self,
        d: &AppState,
        dir: &BuildDir,
        state: &StageState,
        out: &mpsc::Sender<BuildEvent>,
    ) -> Result<Option<tug_image::Digest>, RunError> {
        let (root, cleaned, from, kind) = (self.src_root.clone(), self.x.cleaned.clone(), self.from, self.kind);
        let matches = cancellable(out, move |_| match_sources(&root, &cleaned, from, kind)).await??;
        if matches.is_empty() {
            // Only wildcards, none of which matched: nothing is written, not even the destination.
            return Ok(None);
        }

        let fs = mount_step(d, dir, state).await?;
        let workdir = state.config.config.working_dir.clone().unwrap_or_default();
        let job = CopyJob {
            src_root: self.src_root.clone(),
            dst_root: fs.merged().to_path_buf(),
            matches,
            dest: copypath::dest(&self.x.dest, &workdir),
            chown: self.x.chown.clone(),
            chmod: self.x.chmod,
            xattrs: self.from,
            kind: self.kind,
        };
        let warnings = match cancellable(out, move |cancel| job.run(cancel)).await.and_then(|r| r) {
            Ok(w) => w,
            Err(e) => {
                // Unmounted lazily; the dirs go with the next step or the build's cleanup.
                let _ = tokio::task::spawn_blocking(move || drop(fs)).await;
                return Err(e);
            }
        };
        for message in warnings {
            let _ = out.send(BuildEvent::Warning { message }).await;
        }
        Ok(fs.commit(d, &dir.id, state).await?)
    }
}

/// A WORKDIR's filesystem step, after its config change: `mkdir -p` of the working directory,
/// 0755, the created directories owned by the stage's USER as BuildKit does (0:0 without one;
/// see `user_owner`). Pushes the layer, and
/// returns whether there is none (the directory was already there, or it is `/`).
pub async fn workdir_step(d: &AppState, dir: &BuildDir, state: &mut StageState) -> Result<bool, RunError> {
    let path = state.config.config.working_dir.clone().unwrap_or_default();
    if path.split('/').all(|p| p.is_empty() || p == ".") {
        return Ok(true);
    }
    let user = state.config.config.user.clone().filter(|u| !u.is_empty());
    let fs = mount_step(d, dir, state).await?;
    let merged = fs.merged().to_path_buf();
    let made = tokio::task::spawn_blocking(move || -> Result<(), RunError> {
        let root = fsops::open_root(&merged).map_err(io_error)?;
        let owner = match &user {
            Some(user) => user_owner(root.as_fd(), user)?,
            None => Owner::ROOT,
        };
        fsops::mkdir_all(root.as_fd(), &path, 0o755, owner).map_err(io_error)?;
        Ok(())
    })
    .await
    .map_err(|e| RunError::new(format!("creating the working directory: {e}")))
    .and_then(|r| r);
    if let Err(e) = made {
        let _ = tokio::task::spawn_blocking(move || drop(fs)).await;
        return Err(e);
    }
    let diff_id = fs.commit(d, &dir.id, state).await?;
    let empty = diff_id.is_none();
    if let Some(diff_id) = diff_id {
        state.push_layer(diff_id);
    }
    Ok(empty)
}

fn io_error(e: std::io::Error) -> RunError {
    if e.kind() == std::io::ErrorKind::Interrupted { RunError::cancelled() } else { RunError::new(e.to_string()) }
}

/// The layer dirs of `chains`, topmost first.
fn lowers(d: &AppState, chains: &[tug_image::Digest]) -> Vec<PathBuf> {
    chains.iter().rev().map(|c| d.store.layer_dir(c)).collect()
}

async fn mount_step(d: &AppState, dir: &BuildDir, state: &StageState) -> Result<StepFs, RunError> {
    let (lowers, dir) = (lowers(d, &state.chain_ids), dir.clone());
    Ok(tokio::task::spawn_blocking(move || StepFs::mount(&dir, &lowers))
        .await
        .map_err(|e| RunError::new(format!("mounting the step filesystem: {e}")))??)
}

async fn mount_source(d: &AppState, dir: &BuildDir, chains: &[tug_image::Digest]) -> Result<SourceFs, RunError> {
    let (lowers, dir) = (lowers(d, chains), dir.clone());
    Ok(tokio::task::spawn_blocking(move || stepfs::mount_source(&dir, &lowers))
        .await
        .map_err(|e| RunError::new(format!("mounting the copy source: {e}")))??)
}

/// Run `f` on a blocking thread, with a flag that is set if `out` closes meanwhile. Always
/// waits for `f` to end.
async fn cancellable<T: Send + 'static>(
    out: &mpsc::Sender<BuildEvent>,
    f: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, RunError> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut task = tokio::task::spawn_blocking(move || f(&flag));
    let joined = tokio::select! {
        r = &mut task => r,
        () = out.closed() => {
            cancel.store(true, Ordering::Relaxed);
            task.await
        }
    };
    joined.map_err(|e| RunError::new(format!("copying files: {e}")))
}

/// Every source's matches in `root`, in order. A source without wildcards must exist. For ADD,
/// a bzip2 or xz file is refused.
fn match_sources(root: &Path, sources: &[String], from: bool, kind: CopyKind) -> Result<Vec<Match>, RunError> {
    let root = fsops::open_root(root).map_err(io_error)?;
    let mut all = Vec::new();
    for src in sources {
        let found = fsops::glob(root.as_fd(), src).map_err(io_error)?;
        if found.is_empty() && !glob::has_wildcard(src) {
            return Err(RunError::new(copypath::not_found(src, from)));
        }
        if kind == CopyKind::Add {
            for m in found.iter().filter(|m| !m.is_dir && !m.archive) {
                if let Some(f) = fsops::open_regular_in_root(root.as_fd(), &m.path).map_err(io_error)?
                    && let Archive::Unsupported(why) = fsops::sniff_archive(&f).map_err(io_error)?
                {
                    return Err(RunError::new(why));
                }
            }
        }
        all.extend(found);
    }
    Ok(all)
}

/// `--chown`'s owner (or USER's): numbers need no files; names are looked up in the
/// destination's `/etc/passwd` and `/etc/group`.
fn resolve_owner(root: BorrowedFd<'_>, spec: &str) -> Result<Owner, RunError> {
    let numeric = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let (user, group) = spec.split_once(':').unwrap_or((spec, ""));
    let read = |path: &str, needed: bool| -> Result<Option<String>, RunError> {
        if !needed {
            return Ok(None);
        }
        let bytes = fsops::read_in_root(root, path, MAX_USER_FILE).map_err(io_error)?;
        Ok(bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
    };
    let passwd = read("/etc/passwd", !numeric(user))?;
    // A user name without a group takes the group of the same name.
    let group_file = read("/etc/group", !numeric(group) || (group.is_empty() && !numeric(user)))?;
    fsops::parse_chown(spec, passwd.as_deref(), group_file.as_deref()).map_err(RunError::new)
}

/// USER's owner, for a WORKDIR: as `--chown`, except that a user name without a group takes
/// its primary group from `/etc/passwd` (BuildKit's `readUser`), as the RUN's process would.
fn user_owner(root: BorrowedFd<'_>, spec: &str) -> Result<Owner, RunError> {
    if spec.contains(':') || spec.bytes().all(|b| b.is_ascii_digit()) {
        return resolve_owner(root, spec);
    }
    let passwd = fsops::read_in_root(root, "/etc/passwd", MAX_USER_FILE).map_err(io_error)?;
    let passwd = passwd.map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
    tug_runtime::user::parse_passwd(&passwd)
        .iter()
        .find(|e| e.name == spec)
        .map(|e| Owner { uid: e.uid, gid: e.gid })
        .ok_or_else(|| RunError::new(format!("unable to find user {spec}: no matching entries in passwd file")))
}

/// The blocking part of a COPY or ADD into the mounted step.
struct CopyJob {
    src_root: PathBuf,
    dst_root: PathBuf,
    matches: Vec<Match>,
    dest: copypath::Dest,
    chown: Option<String>,
    chmod: Option<u32>,
    xattrs: bool,
    kind: CopyKind,
}

impl CopyJob {
    /// Copy every match; the warnings (skipped device nodes and sockets).
    fn run(self, cancel: &AtomicBool) -> Result<Vec<String>, RunError> {
        let src = fsops::open_root(&self.src_root).map_err(io_error)?;
        let dst = fsops::open_root(&self.dst_root).map_err(io_error)?;
        let chown = self.chown.as_deref().map(|spec| resolve_owner(dst.as_fd(), spec)).transpose()?;
        let is_dir = |p: &str| matches!(fsops::stat_in_root(dst.as_fd(), p, true), Ok(Some(st)) if st.st_mode & libc::S_IFMT == libc::S_IFDIR);
        let targets = copypath::plan(&self.matches, &self.dest, &is_dir, self.kind.keyword()).map_err(RunError::new)?;
        let opts = CopyOpts { owner: chown.unwrap_or(Owner::ROOT), chmod: self.chmod, xattrs: self.xattrs };
        let mut warnings = Vec::new();
        for (m, target) in self.matches.iter().zip(&targets) {
            match target {
                Target::Extract(dest) => {
                    let file = fsops::open_regular_in_root(src.as_fd(), &m.path)
                        .map_err(io_error)?
                        .ok_or_else(|| RunError::new(copypath::not_found(&m.path, false)))?;
                    let reader = tug_image::unpack::decompressed(file).map_err(io_error)?;
                    fsops::extract(reader, dst.as_fd(), dest, chown, cancel).map_err(io_error)?;
                }
                _ => {
                    let mut warn = |w: String| warnings.push(w);
                    fsops::copy_into(src.as_fd(), &m.path, dst.as_fd(), target, &opts, cancel, &mut warn)
                        .map_err(io_error)?;
                }
            }
        }
        Ok(warnings)
    }
}

#[cfg(test)]
mod tests;
