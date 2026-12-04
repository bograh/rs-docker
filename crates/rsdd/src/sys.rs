//! Host checks and small OS helpers: kernel version, private directories, socket
//! permissions and random IDs.
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Oldest kernel rsdd supports (idmapped mounts, `clone3` with `CLONE_INTO_CGROUP`).
pub const MIN_KERNEL: (u32, u32) = (5, 12);

/// `"6.18.33.2-microsoft-standard-WSL2"` → `(6, 18)`.
pub fn parse_kernel_version(release: &str) -> Option<(u32, u32)> {
    let mut parts = release.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor_raw = parts.next()?;
    let digits: String = minor_raw.chars().take_while(char::is_ascii_digit).collect();
    let minor = digits.parse().ok()?;
    Some((major, minor))
}

/// The running kernel's release string (`uname -r`).
pub fn kernel_release() -> io::Result<String> {
    // SAFETY: utsname is plain old data; all-zero bytes is a valid value.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: `uts` is a valid, writable utsname for the duration of the call.
    if unsafe { libc::uname(&mut uts) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: uname NUL-terminates `release` within the array.
    let release = unsafe { CStr::from_ptr(uts.release.as_ptr()) };
    Ok(release.to_string_lossy().into_owned())
}

/// Fails unless the kernel is at least `MIN_KERNEL`.
pub fn check_kernel() -> Result<(), String> {
    let release = kernel_release().map_err(|e| format!("uname: {e}"))?;
    let version = parse_kernel_version(&release).ok_or_else(|| format!("cannot parse kernel version {release:?}"))?;
    if version < MIN_KERNEL {
        return Err(format!(
            "kernel {release} is too old: rsdd needs Linux {}.{} or newer",
            MIN_KERNEL.0, MIN_KERNEL.1
        ));
    }
    Ok(())
}

/// Create `path` (and parents) and force it to mode 0700.
pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// Mode 0660 and, when a group named `rsd` exists, owner root:rsd.
pub fn secure_socket(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    if let Some(gid) = group_id("rsd") {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "socket path contains NUL"))?;
        // SAFETY: `c_path` is a valid NUL-terminated string that outlives the call.
        if unsafe { libc::chown(c_path.as_ptr(), 0, gid) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Look up a group by name. Only called during single-threaded startup (getgrnam is not
/// reentrant).
fn group_id(name: &str) -> Option<libc::gid_t> {
    let c_name = CString::new(name).ok()?;
    // SAFETY: `c_name` is NUL-terminated; the returned pointer is either null or points
    // to static storage that we read immediately, before any other getgr* call.
    let grp = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if grp.is_null() {
        return None;
    }
    // SAFETY: `grp` is non-null and points to a valid `group` record (see above).
    Some(unsafe { (*grp).gr_gid })
}

/// 64 lowercase hex characters (32 random bytes from `getrandom`).
pub fn random_hex_id() -> io::Result<String> {
    let mut buf = [0u8; 32];
    let mut filled = 0;
    while filled < buf.len() {
        let rest = &mut buf[filled..];
        // SAFETY: `rest` is a valid writable buffer of `rest.len()` bytes.
        let n = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        filled += n.unsigned_abs();
    }
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_versions() {
        assert_eq!(parse_kernel_version("6.18.33.2-microsoft-standard-WSL2"), Some((6, 18)));
        assert_eq!(parse_kernel_version("5.4.0-150-generic"), Some((5, 4)));
        assert_eq!(parse_kernel_version("6.1"), Some((6, 1)));
        assert_eq!(parse_kernel_version("6.10rc1"), Some((6, 10)));
        assert_eq!(parse_kernel_version("garbage"), None);
        assert_eq!(parse_kernel_version(""), None);
    }

    #[test]
    fn random_ids_are_64_hex_and_distinct() {
        let a = random_hex_id().unwrap();
        let b = random_hex_id().unwrap();
        assert_eq!(a.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_ne!(a, b);
    }

    #[test]
    fn private_dir_is_0700() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a/b");
        private_dir(&p).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
