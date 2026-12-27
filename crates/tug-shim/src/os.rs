//! Process-level plumbing: detaching, stdio redirection, SIGCHLD via signalfd, reaping.
use std::fs::{File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::ptr;

use tug_runtime::sys;

/// Double-fork and `setsid` so the shim is re-parented away from its launcher and has no
/// controlling terminal; then become a child subreaper. Returns in the grandchild only.
pub fn detach() -> io::Result<()> {
    // SAFETY: the shim is single-threaded here, so fork is safe; the parent only _exits.
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => {}
        // SAFETY: leave immediately; the launcher's stdout stays open in the grandchild.
        _ => unsafe { libc::_exit(0) },
    }
    // SAFETY: setsid takes no arguments.
    sys::cvt(unsafe { libc::setsid() })?;
    // SAFETY: as above.
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => {}
        // SAFETY: as above.
        _ => unsafe { libc::_exit(0) },
    }
    // SAFETY: prctl with integer arguments only.
    sys::cvt(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong, 0, 0, 0) })?;
    std::env::set_current_dir("/")
}

/// Open /dev/null for `redirect_stdio`. Done before the start reply, so that failing to
/// open it can still be reported to the launcher.
pub fn open_null() -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open("/dev/null")
}

/// Point stdin/stdout at `null` (closing the launcher's pipe, which is how it learns the
/// reply is complete) and stderr at `stderr_path`. Stdin/stdout are always detached from the
/// launcher, even if a dup fails (the descriptor is then closed); if the stderr log cannot be
/// opened, stderr goes to `null` and the error is returned.
pub fn redirect_stdio(null: &File, stderr_path: &Path) -> io::Result<()> {
    for fd in [0, 1] {
        if sys::dup_onto(null.as_raw_fd(), fd).is_err() {
            // SAFETY: closing our own stdin/stdout; nothing else holds them as owned fds.
            unsafe { libc::close(fd) };
        }
    }
    match OpenOptions::new().create(true).append(true).mode(0o640).open(stderr_path) {
        Ok(log) => sys::dup_onto(log.as_raw_fd(), 2),
        Err(e) => {
            let _ = sys::dup_onto(null.as_raw_fd(), 2);
            Err(e)
        }
    }
}

/// Bind a unix socket with umask 077, so it is never accessible to others, even briefly.
pub fn bind_private(path: &Path) -> io::Result<UnixListener> {
    // SAFETY: umask only swaps this (single-threaded) process's file-creation mask.
    let old = unsafe { libc::umask(0o077) };
    let res = UnixListener::bind(path);
    // SAFETY: as above; restores the previous mask.
    unsafe { libc::umask(old) };
    res
}

/// Block SIGCHLD and return a non-blocking signalfd for it.
pub fn sigchld_fd() -> io::Result<OwnedFd> {
    // SAFETY: sigset_t is plain old data initialised by sigemptyset; the calls only touch
    // our own signal mask.
    unsafe {
        let mut set: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        sys::cvt(libc::sigprocmask(libc::SIG_BLOCK, &set, ptr::null_mut()))?;
        let fd = sys::cvt(libc::signalfd(-1, &set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// Consume all pending signalfd records.
pub fn drain_signalfd(fd: &OwnedFd) {
    let mut buf = [0u8; mem::size_of::<libc::signalfd_siginfo>()];
    while matches!(sys::read(fd.as_fd(), &mut buf), Ok(n) if n > 0) {}
}

/// PID of an exited child, without reaping it.
pub fn peek_exited_child() -> Option<i32> {
    // SAFETY: siginfo_t is plain old data; all-zero is valid.
    let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
    // SAFETY: waitid writes into the siginfo_t we own.
    let r = unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    if r != 0 {
        return None;
    }
    // SAFETY: after a successful waitid, si_pid is the SIGCHLD union field (0 if none).
    let pid = unsafe { info.si_pid() };
    (pid != 0).then_some(pid)
}

/// Reap `pid` if it has exited.
pub fn reap(pid: i32) {
    let mut status = 0;
    // SAFETY: waitpid writes the status integer we own.
    unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
}
