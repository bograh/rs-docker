//! Thin, checked wrappers over raw libc calls, shared with tug-shim.
use std::ffi::CString;
use std::fs;
use std::io;
use std::mem;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

pub fn cvt(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret == -1 { Err(io::Error::last_os_error()) } else { Ok(ret) }
}

pub fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

pub fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string contains NUL"))
}

/// mount(2).
pub fn mount(
    source: Option<&Path>,
    target: &Path,
    fstype: Option<&str>,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> io::Result<()> {
    let source = source.map(cpath).transpose()?;
    let target = cpath(target)?;
    let fstype = fstype.map(cstr).transpose()?;
    let data = data.map(cstr).transpose()?;
    // SAFETY: every pointer is either null or a NUL-terminated string alive for the call.
    cvt(unsafe {
        libc::mount(
            source.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            target.as_ptr(),
            fstype.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            flags,
            data.as_ref().map_or(ptr::null(), |s| s.as_ptr().cast()),
        )
    })?;
    Ok(())
}

/// umount2(2).
pub fn umount2(target: &Path, flags: libc::c_int) -> io::Result<()> {
    let target = cpath(target)?;
    // SAFETY: target is a NUL-terminated string alive for the call.
    cvt(unsafe { libc::umount2(target.as_ptr(), flags) })?;
    Ok(())
}

/// A close-on-exec pipe: (read end, write end).
pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: pipe2 writes two descriptors into the array.
    cvt(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    // SAFETY: both descriptors were just created and are owned by nobody else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// A new pseudo-terminal from the host's devpts: (master, slave), both close-on-exec.
pub fn openpty() -> io::Result<(OwnedFd, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty writes two descriptors; null name/termios/winsize are allowed.
    cvt(unsafe { libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), ptr::null()) })?;
    // SAFETY: both descriptors were just created and are owned by nobody else.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    set_cloexec(master.as_raw_fd(), true)?;
    set_cloexec(slave.as_raw_fd(), true)?;
    Ok((master, slave))
}

pub fn set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    // SAFETY: fcntl on a caller-provided descriptor; no memory is passed.
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
    let flags = if on { flags | libc::FD_CLOEXEC } else { flags & !libc::FD_CLOEXEC };
    // SAFETY: as above.
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags) })?;
    Ok(())
}

pub fn set_nonblocking(fd: BorrowedFd<'_>, on: bool) -> io::Result<()> {
    // SAFETY: fcntl on a live descriptor; no memory is passed.
    let flags = cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) })?;
    let flags = if on { flags | libc::O_NONBLOCK } else { flags & !libc::O_NONBLOCK };
    // SAFETY: as above.
    cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags) })?;
    Ok(())
}

/// A close-on-exec duplicate of `fd` numbered 3 or higher.
pub fn dup_high(fd: RawFd) -> io::Result<RawFd> {
    // SAFETY: fcntl on a caller-provided descriptor; no memory is passed.
    cvt(unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) })
}

/// Make `target` refer to `fd`'s file, without close-on-exec.
pub fn dup_onto(fd: RawFd, target: RawFd) -> io::Result<()> {
    if fd == target {
        return set_cloexec(fd, false);
    }
    // SAFETY: dup2 on caller-provided descriptor numbers; no memory is passed.
    cvt(unsafe { libc::dup2(fd, target) })?;
    Ok(())
}

/// read(2), retrying on EINTR.
pub fn read(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: buf is a valid writable buffer of the given length.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// write(2), retrying on EINTR.
pub fn write(fd: BorrowedFd<'_>, buf: &[u8]) -> io::Result<usize> {
    loop {
        // SAFETY: buf is a valid readable buffer of the given length.
        let n = unsafe { libc::write(fd.as_raw_fd(), buf.as_ptr().cast(), buf.len()) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub fn write_all(fd: BorrowedFd<'_>, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = write(fd, buf)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
    }
    Ok(())
}

/// poll(2), retrying on EINTR. Returns the number of ready descriptors.
pub fn poll(fds: &mut [libc::pollfd], timeout_ms: libc::c_int) -> io::Result<usize> {
    loop {
        // SAFETY: fds is a valid array of pollfd of the given length.
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Set a terminal's window size.
pub fn set_winsize(fd: BorrowedFd<'_>, rows: u16, cols: u16) -> io::Result<()> {
    let ws = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCSWINSZ reads one winsize struct that lives for the call.
    cvt(unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ, &ws) })?;
    Ok(())
}

/// setns(2) into the namespaces `nstype` of `fd` (a namespace file or a pidfd).
pub fn setns(fd: BorrowedFd<'_>, nstype: libc::c_int) -> io::Result<()> {
    // SAFETY: setns on a live descriptor; no memory is passed.
    cvt(unsafe { libc::setns(fd.as_raw_fd(), nstype) })?;
    Ok(())
}

/// Send `sig` to the process behind `pidfd`.
pub fn pidfd_send_signal(pidfd: BorrowedFd<'_>, sig: libc::c_int) -> io::Result<()> {
    // SAFETY: pidfd_send_signal with a null siginfo and no flags.
    let r = unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, pidfd.as_raw_fd(), sig, ptr::null::<libc::siginfo_t>(), 0)
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// waitid(P_PIDFD) with `options` (WEXITED plus maybe WNOHANG): `Some((si_code, si_status))`
/// once the process has exited (and is reaped), `None` if WNOHANG and it is still running.
pub fn waitid_pidfd(pidfd: BorrowedFd<'_>, options: libc::c_int) -> io::Result<Option<(libc::c_int, libc::c_int)>> {
    loop {
        // SAFETY: siginfo_t is plain old data; all-zero is valid.
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        // SAFETY: waitid writes into the siginfo_t we own.
        let r = unsafe { libc::waitid(libc::P_PIDFD, pidfd.as_raw_fd() as libc::id_t, &mut info, options) };
        if r == -1 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        // SAFETY: after a successful waitid, si_pid/si_status are the SIGCHLD union fields.
        let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
        return Ok(if pid == 0 { None } else { Some((info.si_code, status)) });
    }
}

/// Raw `clone3` (glibc has no wrapper).
///
/// # Safety
/// Behaves like `fork`: the caller must be single-threaded, and the child (return value 0)
/// must finish with `execve` or `_exit` without returning into code that assumes it is the
/// parent.
pub unsafe fn clone3(args: &mut libc::clone_args) -> io::Result<libc::pid_t> {
    // SAFETY: args is a valid clone_args of the size passed; the caller upholds the rest.
    let r =
        unsafe { libc::syscall(libc::SYS_clone3, args as *mut libc::clone_args, mem::size_of::<libc::clone_args>()) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(r as libc::pid_t) }
}

/// A plain `fork` through the raw `clone` syscall (`SIGCHLD`, every other argument 0), so
/// glibc's atfork handlers do not run; aarch64 has no `fork` syscall, and with all-zero
/// arguments the architectures' different `clone` argument orders do not matter.
/// Returns the child's PID in the parent and 0 in the child.
///
/// # Safety
/// The caller must be single-threaded. The child returns into a full copy of the caller's
/// stack, so both sides must keep to code that is correct when run twice: typically one of
/// them ends in `execve` or `_exit` and never unwinds into frames that own shared resources.
pub unsafe fn fork_raw() -> io::Result<libc::pid_t> {
    // SAFETY: clone without CLONE_VM or a new stack behaves like fork; the caller upholds the rest.
    let r = unsafe {
        libc::syscall(
            libc::SYS_clone,
            libc::SIGCHLD as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        )
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(r as libc::pid_t) }
}

/// Whether this process has exactly one thread.
pub fn is_single_threaded() -> bool {
    fs::read_dir("/proc/self/task").map(|d| d.count() == 1).unwrap_or(false)
}

pub fn setgroups(gids: &[u32]) -> io::Result<()> {
    // SAFETY: raw syscall reading `gids.len()` gid_t values. Raw syscalls (not the glibc
    // wrappers) are used for ID changes because glibc's versions broadcast to threads it
    // believes exist, which is wrong in a raw-clone3 child.
    let r = unsafe { libc::syscall(libc::SYS_setgroups, gids.len(), gids.as_ptr()) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub fn setresgid(gid: u32) -> io::Result<()> {
    // SAFETY: raw syscall with integer arguments (see `setgroups`).
    let r = unsafe { libc::syscall(libc::SYS_setresgid, gid, gid, gid) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

pub fn setresuid(uid: u32) -> io::Result<()> {
    // SAFETY: raw syscall with integer arguments (see `setgroups`).
    let r = unsafe { libc::syscall(libc::SYS_setresuid, uid, uid, uid) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// `pivot_root(".", ".")`: stack the old root on top of the cwd, to be detached next.
pub fn pivot_root_cwd() -> io::Result<()> {
    let dot = c".";
    // SAFETY: both arguments are NUL-terminated string literals.
    let r = unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

const OPEN_TREE_CLONE: libc::c_uint = 1;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;

/// `open_tree(OPEN_TREE_CLONE | AT_RECURSIVE)`: a detached copy of the mount tree at `path`
/// (a recursive bind mount not yet attached anywhere). It stays usable after `pivot_root`
/// hides `path`, unlike a plain bind from a path or O_PATH descriptor, which the kernel
/// refuses (EINVAL) once the source mount is no longer in the caller's namespace.
pub fn clone_tree(path: &Path) -> io::Result<OwnedFd> {
    let c = cpath(path)?;
    let flags = OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint | libc::AT_RECURSIVE as libc::c_uint;
    // SAFETY: open_tree reads a NUL-terminated path alive for the call.
    let r = unsafe { libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, c.as_ptr(), flags) };
    if r == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open_tree returned a new descriptor we now own.
    Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) })
}

/// Attach a tree from `clone_tree` at `target`.
pub fn move_mount_to(tree: BorrowedFd<'_>, target: &Path) -> io::Result<()> {
    let t = cpath(target)?;
    let empty = c"";
    // SAFETY: both paths are NUL-terminated strings alive for the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_FDCWD,
            t.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH,
        )
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// `pidfd_open(2)`: a (close-on-exec) pidfd for `pid`.
pub fn pidfd_open(pid: libc::pid_t) -> io::Result<OwnedFd> {
    // SAFETY: pidfd_open with integer arguments.
    let r = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if r == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a new descriptor we now own.
    Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) })
}

/// `MOUNT_ATTR_RDONLY` from `<linux/mount.h>`.
pub const MOUNT_ATTR_RDONLY: u64 = 0x1;
/// `MOUNT_ATTR_NODEV` from `<linux/mount.h>`.
pub const MOUNT_ATTR_NODEV: u64 = 0x4;

/// `struct mount_attr` from `<linux/mount.h>` (`MOUNT_ATTR_SIZE_VER0`).
#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// `mount_setattr(fd, "", AT_EMPTY_PATH | AT_RECURSIVE)`: set `attrs` on every mount of the
/// tree behind `tree` (e.g. a detached tree from `clone_tree`), leaving other flags alone.
pub fn set_tree_attrs(tree: BorrowedFd<'_>, attrs: u64) -> io::Result<()> {
    let attr = MountAttr { attr_set: attrs, attr_clr: 0, propagation: 0, userns_fd: 0 };
    let flags = (libc::AT_EMPTY_PATH | libc::AT_RECURSIVE) as libc::c_uint;
    // SAFETY: the path is a NUL-terminated literal and `attr` is a valid mount_attr of the
    // size passed, both alive for the call.
    let r = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            flags,
            &attr as *const MountAttr,
            mem::size_of::<MountAttr>(),
        )
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Mark every descriptor `>= first` close-on-exec: `close_range(CLOSE_RANGE_CLOEXEC)`, or,
/// on kernels without it, `FD_CLOEXEC` on each descriptor below `RLIMIT_NOFILE`.
/// Uses only async-signal-safe calls.
pub fn cloexec_from(first: RawFd) -> io::Result<()> {
    if close_range(first as libc::c_uint, libc::c_uint::MAX, libc::CLOSE_RANGE_CLOEXEC) == 0 {
        return Ok(());
    }
    // SAFETY: rlimit is plain old data; getrlimit fills it.
    let mut lim: libc::rlimit = unsafe { mem::zeroed() };
    // SAFETY: getrlimit writes into the rlimit we own.
    cvt(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) })?;
    // The soft limit bounds every descriptor number this process can hold.
    let end = lim.rlim_cur.min(i32::MAX as libc::rlim_t) as RawFd;
    cloexec_range(first, end)
}

/// Close every descriptor `>= first` except those in `keep` (ascending order). Uses
/// `close_range`, or, on kernels without it, `close` on each descriptor below
/// `RLIMIT_NOFILE`. Any `OwnedFd`/`File` still wrapping a closed number must never be
/// dropped afterwards; this is meant for a cloned child that ends in execve or _exit.
pub fn close_fds_except(first: RawFd, keep: &[RawFd]) -> io::Result<()> {
    debug_assert!(keep.windows(2).all(|w| w[0] < w[1]), "keep must be ascending");
    let mut lo = first.max(0) as libc::c_uint;
    for &k in keep {
        if k < 0 || (k as libc::c_uint) < lo {
            continue;
        }
        let k = k as libc::c_uint;
        if k > lo {
            close_span(lo, k - 1)?;
        }
        lo = k + 1;
    }
    close_span(lo, libc::c_uint::MAX)
}

/// The raw `close_range` system call: musl's libc has no wrapper for it.
fn close_range(first: libc::c_uint, last: libc::c_uint, flags: libc::c_uint) -> libc::c_long {
    // SAFETY: close_range with integer arguments only.
    unsafe { libc::syscall(libc::SYS_close_range, first, last, flags) }
}

fn close_span(lo: libc::c_uint, hi: libc::c_uint) -> io::Result<()> {
    if close_range(lo, hi, 0) == 0 {
        return Ok(());
    }
    close_span_loop(lo, hi)
}

/// `close_range` fallback: close each descriptor in `lo..=hi` below the soft
/// `RLIMIT_NOFILE` (closed ones are skipped).
fn close_span_loop(lo: libc::c_uint, hi: libc::c_uint) -> io::Result<()> {
    // SAFETY: rlimit is plain old data; getrlimit fills it.
    let mut lim: libc::rlimit = unsafe { mem::zeroed() };
    // SAFETY: getrlimit writes into the rlimit we own.
    cvt(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) })?;
    let end = lim.rlim_cur.min(i32::MAX as libc::rlim_t) as u64;
    for fd in u64::from(lo)..=u64::from(hi).min(end.saturating_sub(1)) {
        // SAFETY: closing a descriptor number; EBADF for unused numbers is harmless.
        unsafe { libc::close(fd as RawFd) };
    }
    Ok(())
}

/// Set `FD_CLOEXEC` on each open descriptor in `first..end` (closed ones are skipped).
pub fn cloexec_range(first: RawFd, end: RawFd) -> io::Result<()> {
    for fd in first..end {
        // SAFETY: fcntl on a descriptor number; no memory is passed.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags == -1 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(e);
        }
        if flags & libc::FD_CLOEXEC == 0 {
            // SAFETY: as above.
            cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloexec_range_marks_open_descriptors() {
        let (r, w) = pipe().unwrap();
        set_cloexec(r.as_raw_fd(), false).unwrap();
        set_cloexec(w.as_raw_fd(), false).unwrap();
        let (lo, hi) = (r.as_raw_fd().min(w.as_raw_fd()), r.as_raw_fd().max(w.as_raw_fd()));
        // Only touch our own two descriptors (plus whatever sits between them).
        cloexec_range(lo, hi + 1).unwrap();
        for fd in [r.as_raw_fd(), w.as_raw_fd()] {
            // SAFETY: fcntl on a live descriptor we own.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_ne!(flags & libc::FD_CLOEXEC, 0, "fd {fd}");
        }
        // Closed descriptors are skipped, not errors.
        let closed = hi + 1000;
        cloexec_range(closed, closed + 1).unwrap();
    }

    /// Run `f` in a forked child (closing descriptors is process-wide, and the harness is
    /// multi-threaded); true if it returned true.
    fn in_fork(f: impl FnOnce() -> bool) -> bool {
        // SAFETY: the child only runs `f` (plain syscalls) and _exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(false);
            // SAFETY: leave the forked test process immediately.
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: reap the child we forked.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
    }

    fn is_open(fd: RawFd) -> bool {
        // SAFETY: fcntl on a descriptor number; no memory is passed.
        unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
    }

    /// Open descriptors at 100..=105 (no close-on-exec), above whatever the harness holds.
    fn open_block() -> Vec<RawFd> {
        (100..=105)
            .map(|n| {
                // SAFETY: F_DUPFD with integer arguments.
                let fd = unsafe { libc::fcntl(0, libc::F_DUPFD, n) };
                assert_eq!(fd, n);
                fd
            })
            .collect()
    }

    #[test]
    fn close_fds_except_keeps_only_the_listed_descriptors() {
        assert!(in_fork(|| {
            let fds = open_block();
            close_fds_except(3, &[101, 104]).unwrap();
            let open: Vec<RawFd> = (3..200).filter(|&fd| is_open(fd)).collect();
            fds.len() == 6 && open == [101, 104] && is_open(0) && is_open(1) && is_open(2)
        }));
    }

    #[test]
    fn close_span_fallback_closes_the_range() {
        assert!(in_fork(|| {
            open_block();
            close_span_loop(101, 103).unwrap();
            [100, 104, 105].iter().all(|&fd| is_open(fd)) && ![101, 102, 103].iter().any(|&fd| is_open(fd))
        }));
    }
}
