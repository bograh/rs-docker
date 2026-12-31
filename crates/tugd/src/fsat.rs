//! fd-relative file operations for walking untrusted trees as root: volume copy-up and the
//! COPY, ADD and WORKDIR steps of a build.
//!
//! Nothing here builds a path from untrusted content and opens it from `/`:
//! - a path inside an image (or a build context) is opened with `openat2(RESOLVE_IN_ROOT |
//!   RESOLVE_NO_MAGICLINKS | RESOLVE_NO_XDEV)` on a directory fd of its root, so `..` and
//!   symlinks (absolute or relative) resolve inside that root;
//! - trees are walked with `*at()` calls on directory fds and single entry names from
//!   `readdir`. `open_at` always adds `O_NOFOLLOW`, and `lstat_at` never follows.
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

/// Deepest directory nesting copied; deeper trees fail the copy (and bound the fds held).
pub const MAX_DEPTH: usize = 128;
/// Buffer for copying file data.
const CHUNK: usize = 128 << 10;

/// `e` with `what: ` in front of its message, keeping its kind.
pub(crate) fn context(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// A directory tugd itself made (never one from the image), opened without following a
/// final symlink.
pub(crate) fn open_trusted_dir(path: &Path) -> io::Result<OwnedFd> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| context(&format!("opening {}", path.display()), e))?;
    Ok(f.into())
}

/// `path` relative to a directory fd: `"."` for an empty one.
fn rel_cstring(path: &str) -> io::Result<CString> {
    CString::new(if path.is_empty() { "." } else { path })
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

/// `openat2(dir, path, flags | O_CLOEXEC, resolve)`, retried on EAGAIN and EINTR.
fn openat2(dir: BorrowedFd<'_>, path: &CStr, flags: libc::c_int, resolve: u64) -> io::Result<OwnedFd> {
    // SAFETY: open_how is plain integers (and non_exhaustive, so it can't be built with a
    // literal); all-zero is valid and means no flags.
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = resolve;
    // EAGAIN: a concurrent rename somewhere on the host; the kernel asks for a retry.
    for _ in 0..16 {
        // SAFETY: `dir` is an open fd, `path` a NUL-terminated string and `how` a valid
        // open_how whose size is passed; all outlive the call.
        let r = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                dir.as_raw_fd(),
                path.as_ptr(),
                &how as *const libc::open_how,
                mem::size_of::<libc::open_how>(),
            )
        };
        if r >= 0 {
            // SAFETY: openat2 returned a new fd that nothing else owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOSYS) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the kernel has no openat2: Linux 5.6 or newer is needed for volume copy-up and builds",
            ));
        }
        if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
            return Err(e);
        }
    }
    Err(io::Error::other("openat2 kept failing with EAGAIN"))
}

/// Open directory `path` (absolute, in container terms) under `root`, resolving every
/// component, symlinks and `..` included, as if `root` were `/`.
pub(crate) fn open_in_root(root: BorrowedFd<'_>, path: &str) -> io::Result<OwnedFd> {
    open_in_root_with(root, path, libc::O_RDONLY | libc::O_DIRECTORY)
}

/// `open_in_root` with the open flags given (`O_CLOEXEC` is always added). A final symlink
/// is followed, inside `root`, unless `flags` has `O_NOFOLLOW`.
pub(crate) fn open_in_root_with(root: BorrowedFd<'_>, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let rel = rel_cstring(path.trim_start_matches('/'))?;
    openat2(root, &rel, flags, libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_NO_XDEV)
}

/// Open the relative `path` under `dir` without crossing a symlink, `..` above `dir` or a
/// mount point anywhere on the way. For paths inside a tree tugd made itself.
pub(crate) fn open_beneath(dir: BorrowedFd<'_>, path: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let rel = rel_cstring(path)?;
    openat2(
        dir,
        &rel,
        flags,
        libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_NO_XDEV,
    )
}

pub(crate) fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: stat is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `fd` is open and `st` writable for the duration of the call.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// `lstat` of the entry `name` of `dir`.
pub(crate) fn lstat_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: stat is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `dir` is open, `name` NUL-terminated and `st` writable for the call.
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

/// `openat` of the entry `name` of `dir`; `O_NOFOLLOW` and `O_CLOEXEC` are always added.
pub(crate) fn open_at(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `name` NUL-terminated for the duration of the call.
    let fd = cvt(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })?;
    // SAFETY: openat returned a new fd that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The entry names of `dir`, without `.` and `..`. Single path components: `readdir`
/// never returns `/` or NUL in a name.
pub(crate) fn entries(dir: BorrowedFd<'_>) -> io::Result<Vec<CString>> {
    // fdopendir takes ownership of the fd it is given, so give it a duplicate.
    // SAFETY: `dir` is open; F_DUPFD_CLOEXEC returns a new fd or -1.
    let dup = cvt(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    // SAFETY: `dup` is an open directory fd that nothing else uses; on success the DIR owns it.
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so `dup` is still ours to close.
        unsafe { libc::close(dup) };
        return Err(e);
    }
    struct Dir(*mut libc::DIR);
    impl Drop for Dir {
        fn drop(&mut self) {
            // SAFETY: the pointer came from a successful fdopendir and is closed only here.
            unsafe { libc::closedir(self.0) };
        }
    }
    let dirp = Dir(dirp);
    // The duplicate shares the original's offset.
    // SAFETY: `dirp.0` is a valid, open DIR.
    unsafe { libc::rewinddir(dirp.0) };
    let mut names = Vec::new();
    loop {
        // readdir signals errors only through errno.
        // SAFETY: __errno_location returns this thread's errno, always valid to write.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `dirp.0` is a valid, open DIR used by this thread only.
        let ent = unsafe { libc::readdir(dirp.0) };
        if ent.is_null() {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(0) { Ok(names) } else { Err(e) };
        }
        // SAFETY: `ent` points to a dirent valid until the next readdir; d_name is
        // NUL-terminated. It is copied out at once.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
}

/// The target of the symlink `name` in `dir`, as bytes (never resolved).
pub(crate) fn read_link_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<CString> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: `dir` is open, `name` NUL-terminated and `buf` writable for `buf.len()` bytes.
    let n = unsafe { libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    if n >= buf.len() {
        return Err(io::Error::other("symlink target too long"));
    }
    buf.truncate(n);
    CString::new(buf).map_err(|_| io::Error::other("symlink target contains NUL"))
}

pub(crate) fn times(st: &libc::stat) -> [libc::timespec; 2] {
    [
        libc::timespec { tv_sec: st.st_atime, tv_nsec: st.st_atime_nsec as _ },
        libc::timespec { tv_sec: st.st_mtime, tv_nsec: st.st_mtime_nsec as _ },
    ]
}

pub(crate) fn file_type(st: &libc::stat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}

/// Copy the first `size` bytes of `from` into the empty `to`: only the data regions, so
/// holes stay holes, then extend `to` to `size`. `charge` is told of each chunk before it
/// is written, and stops the copy by failing.
pub(crate) fn copy_data(
    from: &File,
    to: &File,
    size: u64,
    charge: &mut dyn FnMut(u64) -> io::Result<()>,
) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut pos = 0u64;
    while pos < size {
        // SAFETY: `from` is an open fd for the duration of the call.
        let start = unsafe { libc::lseek(from.as_raw_fd(), pos as libc::off_t, libc::SEEK_DATA) };
        let (start, end) = if start < 0 {
            match io::Error::last_os_error().raw_os_error() {
                // No data past `pos`.
                Some(libc::ENXIO) => break,
                // No SEEK_DATA on this filesystem: copy the rest.
                Some(libc::EINVAL) => (pos, size),
                _ => return Err(io::Error::last_os_error()),
            }
        } else {
            // SAFETY: as above.
            let end = unsafe { libc::lseek(from.as_raw_fd(), start, libc::SEEK_HOLE) };
            if end < 0 {
                return Err(io::Error::last_os_error());
            }
            (start as u64, (end as u64).min(size))
        };
        if start >= size {
            break;
        }
        let mut off = start;
        while off < end {
            let want = ((end - off) as usize).min(buf.len());
            let n = from.read_at(&mut buf[..want], off)?;
            if n == 0 {
                // Shrunk since the fstat.
                break;
            }
            charge(n as u64)?;
            to.write_all_at(&buf[..n], off)?;
            off += n as u64;
        }
        if off < end {
            break;
        }
        pos = end.max(pos + 1);
    }
    to.set_len(size)
}
