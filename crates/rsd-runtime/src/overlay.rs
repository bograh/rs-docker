//! overlayfs rootfs mounts.
//!
//! Lower layers are passed to the kernel as `/proc/self/fd/<n>` paths of O_PATH descriptors
//! held open for the duration of the `mount(2)` call. Each entry costs ~18 bytes instead of
//! a full `layers/<64-hex>/diff` path, so even 127-layer images stay far below the 4 KiB
//! mount-option limit, without changing the (possibly multi-threaded) caller's cwd.
use std::fs::{self, File, OpenOptions};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::error::{IoContext, Result, RuntimeError};
use crate::sys;

/// The kernel copies mount options into a single page.
const MAX_OPTIONS: usize = 4095;

/// Mount an overlay at `target` (created if missing) from `lowers_top_first` (image layer
/// dirs, topmost first) with `upper`/`work` (created if missing).
pub fn mount_overlay(lowers_top_first: &[PathBuf], upper: &Path, work: &Path, target: &Path) -> Result<()> {
    if lowers_top_first.is_empty() {
        return Err(RuntimeError::InvalidSpec("overlay needs at least one lower layer".into()));
    }
    for p in [upper, work] {
        check_option_path(p)?;
    }
    for p in [upper, work, target] {
        fs::create_dir_all(p).ctx(format!("create {}", p.display()))?;
    }
    let lowers = lowers_top_first
        .iter()
        .map(|p| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
                .open(p)
                .ctx(format!("open layer {}", p.display()))
        })
        .collect::<Result<Vec<File>>>()?;
    let fds: Vec<RawFd> = lowers.iter().map(|f| f.as_raw_fd()).collect();
    let options = build_options(&fds, upper, work)?;
    // nodev: there is no device cgroup filter, so device nodes in an image (or created by
    // anyone) must not be usable from the rootfs.
    sys::mount(Some(Path::new("overlay")), target, Some("overlay"), libc::MS_NODEV, Some(&options))
        .ctx(format!("mount overlay on {}", target.display()))
}

/// Lazily unmount `target`. Not mounted (or missing) is not an error.
pub fn unmount(target: &Path) -> Result<()> {
    match sys::umount2(target, libc::MNT_DETACH) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOENT)) => Ok(()),
        Err(e) => Err(e).ctx(format!("unmount {}", target.display())),
    }
}

/// Whether `target` is a mount point in this process's mount namespace.
pub fn is_mounted(target: &Path) -> Result<bool> {
    let info = fs::read_to_string("/proc/self/mountinfo").ctx("read /proc/self/mountinfo")?;
    Ok(mountinfo_has(&info, target))
}

fn build_options(lower_fds: &[RawFd], upper: &Path, work: &Path) -> Result<String> {
    let lower: Vec<String> = lower_fds.iter().map(|fd| format!("/proc/self/fd/{fd}")).collect();
    let options = format!("lowerdir={},upperdir={},workdir={}", lower.join(":"), upper.display(), work.display());
    if options.len() > MAX_OPTIONS {
        return Err(RuntimeError::InvalidSpec(format!(
            "{} layers exceed the overlay mount option limit",
            lower_fds.len()
        )));
    }
    Ok(options)
}

/// upper/work paths go into the option string verbatim, so they must not contain its
/// separators.
fn check_option_path(p: &Path) -> Result<()> {
    let bytes = p.as_os_str().as_bytes();
    if !p.is_absolute() || bytes.iter().any(|b| matches!(b, b',' | b':' | b'\\' | 0)) {
        return Err(RuntimeError::InvalidSpec(format!("unusable overlay path {}", p.display())));
    }
    Ok(())
}

fn mountinfo_has(info: &str, target: &Path) -> bool {
    let want = target.as_os_str().as_bytes();
    info.lines().any(|l| l.split(' ').nth(4).is_some_and(|mp| unescape_mountinfo(mp) == want))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_use_fd_paths() {
        let o = build_options(&[5, 6], Path::new("/c/upper"), Path::new("/c/work")).unwrap();
        assert_eq!(o, "lowerdir=/proc/self/fd/5:/proc/self/fd/6,upperdir=/c/upper,workdir=/c/work");
    }

    #[test]
    fn too_many_layers_is_an_error() {
        let fds = vec![1000; 300];
        assert!(matches!(build_options(&fds, Path::new("/u"), Path::new("/w")), Err(RuntimeError::InvalidSpec(_))));
    }

    #[test]
    fn rejects_separators_in_upper_and_work() {
        for bad in ["/a,b", "/a:b", "rel", "/a\\b"] {
            assert!(check_option_path(Path::new(bad)).is_err(), "{bad}");
        }
        check_option_path(Path::new("/var/lib/rsd/containers/x/upper")).unwrap();
    }

    #[test]
    fn needs_a_lower_layer() {
        let d = tempfile::tempdir().unwrap();
        let r = mount_overlay(&[], &d.path().join("u"), &d.path().join("w"), &d.path().join("m"));
        assert!(matches!(r, Err(RuntimeError::InvalidSpec(_))));
    }

    #[test]
    fn finds_mount_points_in_mountinfo() {
        let info = "22 1 0:21 / /proc rw,nosuid - proc proc rw\n\
                    90 30 0:50 / /tmp/a\\040b/merged rw - overlay overlay rw,lowerdir=x\n";
        assert!(mountinfo_has(info, Path::new("/proc")));
        assert!(mountinfo_has(info, Path::new("/tmp/a b/merged")));
        assert!(!mountinfo_has(info, Path::new("/tmp/a")));
        assert!(!is_mounted(Path::new("/definitely/not/mounted")).unwrap());
    }
}
