//! Volumes: directories under `<root>/volumes/<name>/` that outlive containers.
//!
//! Each holds `_data/` (what gets mounted) and `meta.json`. Whether a volume is in use is
//! not stored: see `Daemon::containers_using_volume`.
//!
//! Lock order for changes that involve containers: `Daemon::volume_gate`, then the store's
//! own mutex.
pub mod copyup;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tug_api::ApiError;
use tug_api::container::EventType;
use tug_api::volume::Volume;

use crate::api::blocking;
use crate::container::write_json_atomic;
use crate::daemon::{AppState, Daemon};
use crate::sys;

const DATA_DIR: &str = "_data";
const META_FILE: &str = "meta.json";
/// Longest volume name (also the longest file name).
const NAME_MAX: usize = 255;

/// What `meta.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMeta {
    pub name: String,
    /// ns since the epoch.
    pub created: u64,
    pub anonymous: bool,
    /// Whether the one-time copy-up of image content has been dealt with.
    #[serde(default)]
    pub populated: bool,
}

/// Whether `name` is `^[a-zA-Z0-9][a-zA-Z0-9_.-]+$` and at most 255 bytes (Docker's rule).
pub fn is_valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (2..=NAME_MAX).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn not_found(name: &str) -> ApiError {
    ApiError::not_found(format!("no such volume: {name}"))
}

fn internal(what: &str, path: &Path, e: &io::Error) -> ApiError {
    ApiError::internal(format!("{what} {}: {e}", path.display()))
}

fn sync_dir(path: &Path) -> io::Result<()> {
    fs::File::open(path)?.sync_all()
}

/// A temporary directory name. The leading `.` keeps it apart from every volume name
/// (`x.tmp` is a valid one).
fn temp_name() -> io::Result<String> {
    Ok(format!(".{}.tmp", sys::random_hex_id()?))
}

/// The volumes on disk. Safe to share; every method does blocking file work, so async
/// callers go through `api::blocking`.
#[derive(Debug)]
pub struct VolumeStore {
    /// `<root>/volumes`.
    dir: PathBuf,
    /// Held across every change.
    lock: Mutex<()>,
}

impl VolumeStore {
    /// Open `<root>/volumes`, creating it and removing what an interrupted create or remove
    /// left behind.
    pub fn open(root: &Path) -> io::Result<Self> {
        let dir = root.join("volumes");
        sys::private_dir(&dir)?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.')
                && name.ends_with(".tmp")
                && let Err(e) = fs::remove_dir_all(entry.path())
            {
                tracing::warn!("removing {}: {e}", entry.path().display());
            }
        }
        Ok(Self { dir, lock: Mutex::new(()) })
    }

    fn lock(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The directory to mount. `name` must be that of an existing volume (or at least a
    /// valid name); it is not checked here.
    pub fn data_path(&self, name: &str) -> PathBuf {
        self.dir.join(name).join(DATA_DIR)
    }

    /// The wire form of `meta`.
    pub fn volume(&self, meta: VolumeMeta, in_use_by: Vec<String>) -> Volume {
        let mountpoint = self.data_path(&meta.name).display().to_string();
        Volume { name: meta.name, created: meta.created, anonymous: meta.anonymous, mountpoint, in_use_by }
    }

    pub fn get(&self, name: &str) -> Result<VolumeMeta, ApiError> {
        // Also keeps a name from a URL from leaving the directory.
        if !is_valid_name(name) {
            return Err(not_found(name));
        }
        let path = self.dir.join(name).join(META_FILE);
        let data = match fs::read(&path) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(not_found(name)),
            Err(e) => return Err(internal("reading", &path, &e)),
        };
        let meta: VolumeMeta = serde_json::from_slice(&data).map_err(|e| internal("reading", &path, &e.into()))?;
        if meta.name != name {
            return Err(ApiError::internal(format!("{} is for volume {:?}", path.display(), meta.name)));
        }
        Ok(meta)
    }

    /// Every readable volume, sorted by name.
    pub fn list(&self) -> Result<Vec<VolumeMeta>, ApiError> {
        let read = |e: io::Error| internal("listing", &self.dir, &e);
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(read)? {
            let file_name = entry.map_err(read)?.file_name();
            let Some(name) = file_name.to_str().filter(|n| is_valid_name(n)) else { continue };
            match self.get(name) {
                Ok(meta) => out.push(meta),
                // Removed meanwhile.
                Err(e) if e.code == tug_api::ErrorCode::NotFound => {}
                Err(e) => tracing::warn!("skipping volume {name}: {e}"),
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Create a volume; `None` picks 64 random hex characters as the name. A name that
    /// exists returns that volume unchanged. The flag says whether it was created now.
    pub fn create(&self, name: Option<&str>, anonymous: bool) -> Result<(VolumeMeta, bool), ApiError> {
        let random = |e: io::Error| ApiError::internal(format!("generating a volume name: {e}"));
        let name = match name {
            Some(n) if is_valid_name(n) => n.to_string(),
            Some(n) => {
                return Err(ApiError::invalid(format!(
                    "invalid volume name {n:?}: only [a-zA-Z0-9][a-zA-Z0-9_.-]+ of at most {NAME_MAX} characters \
                     is allowed"
                )));
            }
            None => sys::random_hex_id().map_err(random)?,
        };
        let _lock = self.lock();
        match self.get(&name) {
            Ok(meta) => return Ok((meta, false)),
            Err(e) if e.code == tug_api::ErrorCode::NotFound => {}
            Err(e) => return Err(e),
        }
        let created = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
        let meta = VolumeMeta { name, created, anonymous, populated: false };
        // Built aside and renamed into place, so a volume is there completely or not at all.
        let tmp = self.dir.join(temp_name().map_err(random)?);
        let target = self.dir.join(&meta.name);
        let build = || -> io::Result<()> {
            sys::private_dir(&tmp)?;
            let data = tmp.join(DATA_DIR);
            fs::create_dir(&data)?;
            // What the container sees, whatever the umask: non-root users must get in.
            fs::set_permissions(&data, fs::Permissions::from_mode(0o755))?;
            write_json_atomic(&tmp.join(META_FILE), &meta)?;
            sync_dir(&tmp)?;
            fs::rename(&tmp, &target)?;
            sync_dir(&self.dir)
        };
        if let Err(e) = build() {
            if let Err(e) = fs::remove_dir_all(&tmp)
                && e.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!("removing {}: {e}", tmp.display());
            }
            return Err(internal("creating volume", &target, &e));
        }
        Ok((meta, true))
    }

    /// Delete a volume and its data. Does not check for users: see `remove_volume`.
    pub fn remove(&self, name: &str) -> Result<(), ApiError> {
        let target = self.dir.join(name);
        let doomed = {
            let _lock = self.lock();
            self.get(name)?;
            let doomed = self.dir.join(temp_name().map_err(|e| internal("removing", &target, &e))?);
            // Gone at once; a crash while deleting leaves only what `open` sweeps.
            fs::rename(&target, &doomed)
                .and_then(|()| sync_dir(&self.dir))
                .map_err(|e| internal("removing", &target, &e))?;
            doomed
        };
        fs::remove_dir_all(&doomed).map_err(|e| internal("removing", &doomed, &e))
    }

    /// Record that copy-up has been dealt with.
    pub fn mark_populated(&self, name: &str) -> Result<(), ApiError> {
        let _lock = self.lock();
        let mut meta = self.get(name)?;
        meta.populated = true;
        let dir = self.dir.join(name);
        write_json_atomic(&dir.join(META_FILE), &meta)
            .and_then(|()| sync_dir(&dir))
            .map_err(|e| internal("updating volume", &dir, &e))
    }
}

/// Emit a `volume` event (`create`, `destroy`, `mount`).
pub fn emit(d: &Daemon, action: &str, name: &str) {
    let attrs = BTreeMap::from([("driver".to_string(), "local".to_string())]);
    d.events.emit(EventType::Volume, action, name, attrs);
}

/// Remove a volume no container uses (409 otherwise) and emit `volume destroy`.
///
/// Takes `volume_gate` exclusively, so the caller must not hold it.
pub async fn remove_volume(d: &AppState, name: &str) -> Result<(), ApiError> {
    let gate = d.volume_gate.clone().write_owned().await;
    let (d, name) = (d.clone(), name.to_string());
    blocking(move || {
        // Held by the work itself: a client hanging up does not release it early.
        let _gate = gate;
        d.volumes.get(&name)?;
        if let Some(id) = d.containers_using_volume(&name).first() {
            let short = id.get(..12).unwrap_or(id);
            return Err(ApiError::conflict(format!("volume {name} is in use by container {short}")));
        }
        d.volumes.remove(&name)?;
        emit(&d, "destroy", &name);
        Ok(())
    })
    .await
    .map_err(|e| e.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_api::ErrorCode;

    fn store() -> (tempfile::TempDir, VolumeStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = VolumeStore::open(dir.path()).unwrap();
        (dir, s)
    }

    #[test]
    fn create_is_idempotent() {
        let (_dir, s) = store();
        let (first, new) = s.create(Some("data"), false).unwrap();
        assert!(new);
        fs::write(s.data_path("data").join("f"), b"x").unwrap();
        let (again, new) = s.create(Some("data"), true).unwrap();
        assert!(!new);
        assert_eq!(again, first);
        assert!(!again.anonymous && !again.populated && again.created > 0);
        assert!(s.data_path("data").join("f").is_file());
        let mode = fs::metadata(s.data_path("data")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn bad_names_are_rejected() {
        let (_dir, s) = store();
        let long = "a".repeat(256);
        for bad in ["", "a", "_ab", ".ab", "-ab", "a/b", "../x", "a b", "a:b", "né", &long] {
            let e = s.create(Some(bad), false).unwrap_err();
            assert_eq!(e.code, ErrorCode::Invalid, "{bad:?}");
            assert_eq!(s.get(bad).unwrap_err().code, ErrorCode::NotFound, "{bad:?}");
            assert_eq!(s.remove(bad).unwrap_err().code, ErrorCode::NotFound, "{bad:?}");
        }
        for good in ["ab", "0a", "a_.-", &"a".repeat(255)] {
            assert!(s.create(Some(good), false).unwrap().1, "{good:?}");
        }
    }

    #[test]
    fn anonymous_names_are_64_hex() {
        let (_dir, s) = store();
        let (a, _) = s.create(None, true).unwrap();
        let (b, _) = s.create(None, true).unwrap();
        assert!(a.anonymous);
        assert_eq!(a.name.len(), 64);
        assert!(a.name.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(a.name, b.name);
    }

    #[test]
    fn open_sweeps_leftovers_and_keeps_volumes() {
        let (dir, s) = store();
        s.create(Some("keep.tmp"), false).unwrap();
        s.mark_populated("keep.tmp").unwrap();
        let leftover = dir.path().join("volumes/.abc.tmp");
        fs::create_dir_all(leftover.join("_data")).unwrap();
        assert_eq!(s.list().unwrap().len(), 1);

        let s = VolumeStore::open(dir.path()).unwrap();
        assert!(!leftover.exists());
        assert!(s.get("keep.tmp").unwrap().populated);
    }

    #[test]
    fn list_is_sorted_and_remove_deletes() {
        let (dir, s) = store();
        for name in ["zz", "aa", "mm"] {
            s.create(Some(name), false).unwrap();
        }
        let names = |s: &VolumeStore| s.list().unwrap().into_iter().map(|v| v.name).collect::<Vec<_>>();
        assert_eq!(names(&s), ["aa", "mm", "zz"]);
        fs::write(s.data_path("mm").join("f"), b"x").unwrap();
        s.remove("mm").unwrap();
        assert_eq!(names(&s), ["aa", "zz"]);
        assert_eq!(fs::read_dir(dir.path().join("volumes")).unwrap().count(), 2);
        assert_eq!(s.remove("mm").unwrap_err().message, "no such volume: mm");
        assert_eq!(s.mark_populated("mm").unwrap_err().code, ErrorCode::NotFound);
    }
}
