//! Named network namespaces, kept alive by bind mounts.
//!
//! `unshare` and `setns` only affect the calling thread, so both run on a
//! throwaway thread that exits afterwards.

use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::thread;

use crate::NetError;

const NSFS_MAGIC: i64 = 0x6e73_6673;
/// Bound on stacked mounts, so a misbehaving unmount cannot loop forever.
const MAX_UNMOUNTS: usize = 64;

fn path_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

fn on_new_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, NetError> {
    thread::Builder::new()
        .name("tug-netns".to_string())
        .spawn(f)
        .map_err(|e| NetError::io("spawn netns thread", e))?
        .join()
        .map_err(|_| NetError::io("netns thread", io::Error::other("thread panicked")))
}

/// Creates a new network namespace and binds it to `path`. A leftover at
/// `path` is destroyed first.
pub fn create(path: &Path) -> Result<(), NetError> {
    let context = |what: &str| format!("{what} {}", path.display());
    if let Some(parent) = path.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| NetError::io(format!("create {}", parent.display()), e))?;
    }
    let new_file = || OpenOptions::new().write(true).create_new(true).mode(0o444).open(path);
    match new_file() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            destroy(path);
            new_file()
        }
        other => other,
    }
    .map_err(|e| NetError::io(context("create netns file"), e))?;

    let target = path.to_path_buf();
    let result = on_new_thread(move || bind_new_netns(&target))
        .and_then(|r| r.map_err(|e| NetError::io(context("create netns"), e)));
    if result.is_err() {
        destroy(path);
    }
    result
}

/// Moves the calling thread into a new network namespace and mounts it on
/// `target`. Only call this on a thread that is about to exit.
fn bind_new_netns(target: &Path) -> io::Result<()> {
    let target = path_cstring(target)?;
    // SAFETY: unshare takes no pointers; it only changes this throwaway thread.
    if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: source and target are NUL-terminated strings that outlive the
    // call; MS_BIND ignores the filesystem type and data, which may be null.
    let rc = unsafe {
        libc::mount(
            c"/proc/thread-self/ns/net".as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Unmounts and removes `path`. Idempotent; failures are only logged.
pub fn destroy(path: &Path) {
    let cpath = match path_cstring(path) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot destroy netns");
            return;
        }
    };
    for _ in 0..MAX_UNMOUNTS {
        // SAFETY: `cpath` is a NUL-terminated string that outlives the call.
        if unsafe { libc::umount2(cpath.as_ptr(), libc::MNT_DETACH) } == 0 {
            continue;
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) {
            tracing::warn!(path = %path.display(), error = %err, "cannot unmount netns");
        }
        break;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "cannot remove netns file"),
    }
}

/// Whether a namespace is mounted at `path`.
pub fn is_mounted(path: &Path) -> bool {
    let Ok(cpath) = path_cstring(path) else {
        return false;
    };
    // SAFETY: statfs is plain data, for which all zeroes is valid.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `cpath` is NUL-terminated and `st` is a live, writable statfs.
    let rc = unsafe { libc::statfs(cpath.as_ptr(), &raw mut st) };
    // The type of `f_type` differs between libc targets.
    #[allow(clippy::unnecessary_cast)]
    let magic = st.f_type as i64;
    rc == 0 && magic == NSFS_MAGIC
}

/// Runs `f` on a dedicated thread inside the namespace bound at `path`.
pub fn run_in<T: Send + 'static>(path: &Path, f: impl FnOnce() -> T + Send + 'static) -> Result<T, NetError> {
    let file = File::open(path).map_err(|e| NetError::io(format!("open netns {}", path.display()), e))?;
    let entered = on_new_thread(move || {
        // SAFETY: `file` is an open descriptor for the duration of the call;
        // setns only changes this throwaway thread.
        if unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(f())
    })?;
    entered.map_err(|e| NetError::io(format!("enter netns {}", path.display()), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destroy_missing_path_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("netns/absent");
        destroy(&path);
        destroy(&path);
        assert!(!path.exists());
        assert!(!is_mounted(&path));
    }
}
