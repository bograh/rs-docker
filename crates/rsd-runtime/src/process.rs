//! Launching container processes with `clone3`, and waiting on / signalling them via pidfd.
use std::fs::{File, OpenOptions};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::error::{IoContext, Result, RuntimeError, SetupError};
use crate::setup;
use crate::spec::{ExecSpec, NetworkMode, RuntimeSpec};
use crate::sys;

/// libc's `CLONE_INTO_CGROUP` constant overflows `c_int`; this is the kernel's value.
pub(crate) const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

/// The shim's ends of a process's stdio.
#[derive(Debug, Default)]
pub struct ContainerIo {
    /// Write end of the stdin pipe (non-TTY with `stdin: true`).
    pub stdin: Option<OwnedFd>,
    /// Read end of the stdout pipe (non-TTY).
    pub stdout: Option<OwnedFd>,
    /// Read end of the stderr pipe (non-TTY).
    pub stderr: Option<OwnedFd>,
    /// The pty master (TTY mode): output to read, input to write.
    pub pty_master: Option<OwnedFd>,
}

/// A running container (or exec) process.
#[derive(Debug)]
pub struct Process {
    /// Host PID.
    pub pid: i32,
    pub pidfd: OwnedFd,
    pub io: ContainerIo,
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitStatus {
    /// Exit status, or 128 + signal number when killed by a signal.
    pub code: i32,
    pub signal: Option<i32>,
}

/// Interpret waitid's `si_code`/`si_status`.
pub fn wait_status(si_code: i32, si_status: i32) -> Option<WaitStatus> {
    match si_code {
        libc::CLD_EXITED => Some(WaitStatus { code: si_status, signal: None }),
        libc::CLD_KILLED | libc::CLD_DUMPED => Some(WaitStatus { code: 128 + si_status, signal: Some(si_status) }),
        _ => None,
    }
}

impl Process {
    /// Send `signal` via pidfd (never hits a recycled PID).
    pub fn signal(&self, signal: i32) -> Result<()> {
        sys::pidfd_send_signal(self.pidfd.as_fd(), signal).ctx(format!("signal {} with {signal}", self.pid))
    }

    /// Reap the process if it has exited.
    pub fn try_wait(&self) -> Result<Option<WaitStatus>> {
        self.wait_with(libc::WEXITED | libc::WNOHANG)
    }

    /// Block until the process exits, and reap it.
    pub fn wait(&self) -> Result<WaitStatus> {
        self.wait_with(libc::WEXITED)?.ok_or_else(|| RuntimeError::Protocol("waitid returned no status".into()))
    }

    fn wait_with(&self, options: libc::c_int) -> Result<Option<WaitStatus>> {
        let r = sys::waitid_pidfd(self.pidfd.as_fd(), options).ctx(format!("wait for {}", self.pid))?;
        Ok(r.and_then(|(code, status)| wait_status(code, status)))
    }
}

/// The child's ends of its stdio, dup'ed onto 0/1/2 during setup.
pub(crate) struct ChildStdio {
    pub(crate) stdin: OwnedFd,
    pub(crate) stdout: OwnedFd,
    pub(crate) stderr: OwnedFd,
    pub(crate) tty: bool,
}

pub(crate) fn make_stdio(tty: bool, stdin: bool) -> Result<(ChildStdio, ContainerIo)> {
    if tty {
        let (master, slave) = sys::openpty().ctx("openpty")?;
        let child = ChildStdio {
            stdin: slave.try_clone().ctx("dup pty")?,
            stdout: slave.try_clone().ctx("dup pty")?,
            stderr: slave,
            tty: true,
        };
        return Ok((child, ContainerIo { pty_master: Some(master), ..ContainerIo::default() }));
    }
    let (child_in, parent_in) = if stdin {
        let (r, w) = sys::pipe().ctx("stdin pipe")?;
        (r, Some(w))
    } else {
        (OwnedFd::from(File::open("/dev/null").ctx("open /dev/null")?), None)
    };
    let (out_r, out_w) = sys::pipe().ctx("stdout pipe")?;
    let (err_r, err_w) = sys::pipe().ctx("stderr pipe")?;
    let child = ChildStdio { stdin: child_in, stdout: out_w, stderr: err_w, tty: false };
    Ok((child, ContainerIo { stdin: parent_in, stdout: Some(out_r), stderr: Some(err_r), pty_master: None }))
}

pub(crate) fn open_dir(path: &Path) -> Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path).ctx(format!("open {}", path.display()))
}

/// Start the container's init process: `clone3` into new PID/mount/UTS/IPC/cgroup (and,
/// for `NetworkMode::None`, network) namespaces directly inside `spec.cgroup`; the child
/// sets up the rootfs and execs `spec.process`. Returns once `execve` succeeded; a setup
/// or exec failure is returned as `RuntimeError::Setup`.
///
/// The caller must be single-threaded (rsd-shim is); the cgroup and rootfs must be prepared.
pub fn spawn(spec: &RuntimeSpec) -> Result<Process> {
    spec.validate()?;
    if !sys::is_single_threaded() {
        return Err(RuntimeError::NotSingleThreaded);
    }
    let cgroup = open_dir(&spec.cgroup)?;
    let netns = match &spec.network {
        NetworkMode::Netns(p) => Some(File::open(p).ctx(format!("open netns {}", p.display()))?),
        _ => None,
    };
    let (child_io, io) = make_stdio(spec.process.tty, spec.process.stdin)?;
    let (sync_r, sync_w) = sys::pipe().ctx("sync pipe")?;
    // SAFETY: getpid has no preconditions.
    let parent = sys::pidfd_open(unsafe { libc::getpid() }).ctx("pidfd_open self")?;

    let mut flags = (libc::CLONE_NEWPID
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWUTS
        | libc::CLONE_NEWIPC
        | libc::CLONE_NEWCGROUP
        | libc::CLONE_PIDFD) as u64
        | CLONE_INTO_CGROUP;
    if spec.network == NetworkMode::None {
        flags |= libc::CLONE_NEWNET as u64;
    }
    let mut pidfd: libc::c_int = -1;
    // SAFETY: clone_args is plain old data; all-zero is valid (no stack, no tls).
    let mut args: libc::clone_args = unsafe { mem::zeroed() };
    args.flags = flags;
    args.pidfd = &mut pidfd as *mut libc::c_int as u64;
    args.exit_signal = libc::SIGCHLD as u64;
    args.cgroup = cgroup.as_raw_fd() as u64;
    // SAFETY: we checked that this process is single-threaded, and the child branch below
    // never returns: `child_main` ends in execve or _exit.
    let pid = unsafe { sys::clone3(&mut args) }.ctx("clone3")?;
    if pid == 0 {
        drop(sync_r);
        setup::child_main(spec, &child_io, netns.as_ref(), &parent, sync_w);
    }
    // SAFETY: CLONE_PIDFD made the kernel store a new descriptor we now own.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
    drop(child_io);
    drop(sync_w);
    finish_start(Process { pid, pidfd, io }, sync_r)
}

/// Start `exec` inside the running container whose init is `container` (its pidfd).
///
/// The new process is born in the container's PID namespace (this process temporarily
/// joins it for children with `setns(CLONE_NEWPID)`, restored right after `clone3`) and in
/// its cgroup; the child then joins the mount, UTS, IPC, cgroup and network namespaces,
/// resolves the user from the container's files, drops privileges and execs.
///
/// The child is non-dumpable until `execve` and closes every descriptor inherited from the
/// caller except the container's pidfd (until it has joined the namespaces) and the sync
/// pipe, so container processes cannot reach host files through it.
///
/// Known limits:
/// - A root process in the container can still stop or kill the exec child before its
///   `execve` (it is in the container's PID namespace); that only denies the exec, the
///   same as with runc.
/// - In TTY mode the pty comes from the caller's (host) devpts, not the container's
///   `/dev/pts` instance, so e.g. `tty` inside the container cannot name it.
///
/// The caller must be single-threaded (rsd-shim is).
pub fn exec_in(container: BorrowedFd<'_>, spec: &RuntimeSpec, exec: &ExecSpec) -> Result<Process> {
    exec.validate()?;
    if !sys::is_single_threaded() {
        return Err(RuntimeError::NotSingleThreaded);
    }
    let cgroup = open_dir(&spec.cgroup)?;
    let own_pidns = File::open("/proc/self/ns/pid").ctx("open own pid namespace")?;
    let (child_io, io) = make_stdio(exec.tty, exec.stdin)?;
    let (sync_r, sync_w) = sys::pipe().ctx("sync pipe")?;
    // SAFETY: getpid has no preconditions.
    let parent = sys::pidfd_open(unsafe { libc::getpid() }).ctx("pidfd_open self")?;

    sys::setns(container, libc::CLONE_NEWPID).ctx("join container pid namespace")?;
    let mut pidfd: libc::c_int = -1;
    // SAFETY: clone_args is plain old data; all-zero is valid (no stack, no tls).
    let mut args: libc::clone_args = unsafe { mem::zeroed() };
    args.flags = libc::CLONE_PIDFD as u64 | CLONE_INTO_CGROUP;
    args.pidfd = &mut pidfd as *mut libc::c_int as u64;
    args.exit_signal = libc::SIGCHLD as u64;
    args.cgroup = cgroup.as_raw_fd() as u64;
    // SAFETY: single-threaded (checked above); the child branch never returns:
    // `exec_child_main` ends in execve or _exit.
    let cloned = unsafe { sys::clone3(&mut args) };
    if let Ok(0) = cloned {
        // The child does not need these; drop them before anything else can look.
        drop(cgroup);
        drop(own_pidns);
        drop(sync_r);
        setup::exec_child_main(container, spec, exec, &child_io, &parent, sync_w);
    }
    // Restore pid_for_children whatever happened, so later children are born here again.
    let restored = sys::setns(own_pidns.as_fd(), libc::CLONE_NEWPID);
    let pid = match cloned {
        Ok(pid) => pid,
        Err(e) => {
            restored.ctx("restore pid namespace")?;
            return Err(e).ctx("clone3");
        }
    };
    // SAFETY: CLONE_PIDFD made the kernel store a new descriptor we now own.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
    drop(child_io);
    drop(sync_w);
    let process = Process { pid, pidfd, io };
    if let Err(e) = restored {
        let _ = process.signal(libc::SIGKILL);
        let _ = process.wait();
        return Err(e).ctx("restore pid namespace");
    }
    finish_start(process, sync_r)
}

/// Wait for the child's verdict on the sync pipe: EOF without data means its `execve`
/// succeeded (closing the close-on-exec write end); otherwise it sent a `SetupError`.
/// If the pipe cannot be read, the child is killed and reaped before the error is returned.
pub(crate) fn finish_start(process: Process, sync_r: OwnedFd) -> Result<Process> {
    let mut report = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = match sys::read(sync_r.as_fd(), &mut buf).ctx("read sync pipe") {
            Ok(n) => n,
            Err(e) => {
                let _ = process.signal(libc::SIGKILL);
                let _ = process.wait();
                return Err(e);
            }
        };
        if n == 0 {
            break;
        }
        report.extend_from_slice(&buf[..n]);
    }
    if report.is_empty() {
        return Ok(process);
    }
    let _ = process.wait();
    let err = serde_json::from_slice::<SetupError>(&report)
        .unwrap_or_else(|_| SetupError::msg("setup", String::from_utf8_lossy(&report)));
    Err(RuntimeError::Setup(err))
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn decodes_wait_status() {
        assert_eq!(wait_status(libc::CLD_EXITED, 3), Some(WaitStatus { code: 3, signal: None }));
        assert_eq!(wait_status(libc::CLD_KILLED, 9), Some(WaitStatus { code: 137, signal: Some(9) }));
        assert_eq!(wait_status(libc::CLD_DUMPED, 11), Some(WaitStatus { code: 139, signal: Some(11) }));
        assert_eq!(wait_status(libc::CLD_STOPPED, 19), None);
    }

    #[test]
    fn finish_start_error_kills_and_reaps_the_child() {
        // SAFETY: the child only calls pause() and _exit, both async-signal-safe.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // SAFETY: async-signal-safe calls only; never returns into the test harness.
            unsafe {
                libc::pause();
                libc::_exit(0);
            }
        }
        // SAFETY: pidfd_open with integer arguments.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(raw >= 0);
        // SAFETY: pidfd_open returned a new descriptor we own.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw as libc::c_int) };
        // Reading from a pipe's write end fails (EBADF): a sync-pipe read error.
        let (_r, w) = sys::pipe().unwrap();
        let err = finish_start(Process { pid, pidfd, io: ContainerIo::default() }, w).unwrap_err();
        assert!(err.to_string().contains("sync pipe"), "{err}");
        let mut status = 0;
        // SAFETY: waitpid on our own child; WNOHANG never blocks.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r == 0 {
            // SAFETY: clean up the still-running child before failing.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            panic!("child left running after a finish_start error");
        }
        assert_eq!(r, -1, "child must already be reaped");
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }
}
