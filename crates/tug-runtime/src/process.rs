//! Launching container processes with `clone3`, and waiting on / signalling them via pidfd.
use std::fs::{File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::devices;
use crate::error::{IoContext, Result, RuntimeError, SetupError};
use crate::setup;
use crate::spec::{ExecSpec, NetworkMode, RuntimeSpec, SeccompMode};
use crate::sys;

/// How long `exec_in` waits for the exec child to `execve` or report a setup error. A root
/// process in the container can SIGSTOP the child before it execs; without a bound that
/// would block the (single-threaded) caller forever.
pub const EXEC_SETUP_TIMEOUT: Duration = Duration::from_secs(10);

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
/// `seccomp` is the compiled filter of `spec.seccomp` (see `SeccompMode::program`), installed
/// right before `execve`: `Some` for `Default`, `None` for `Unconfined`. Anything else is
/// refused, so a `Default` container never runs unfiltered.
///
/// With `spec.init`, the child forks right before `execve`, under the filter: it stays PID 1
/// as a minimal init that forwards signals to the command and reaps orphans, and exits with
/// the command's code (128 + signal if it was killed). The returned `Process` is then the
/// init, so a command killed by a signal is reported as an exit code with `signal: None`.
///
/// With `spec.device_filter`, the device cgroup filter (`devices::attach_default`, Docker's
/// default device rules) is attached to `spec.cgroup` before `clone3`, so it is in force from
/// the child's first instruction, and the container keeps `CAP_MKNOD`. A failed attach fails
/// the start: the filter is what makes `CAP_MKNOD` safe, so there is no fallback without it.
///
/// The caller must be single-threaded (tug-shim is); the cgroup and rootfs must be prepared.
pub fn spawn(spec: &RuntimeSpec, seccomp: Option<&[libc::sock_filter]>) -> Result<Process> {
    spec.validate()?;
    check_seccomp(spec.seccomp, seccomp)?;
    if !sys::is_single_threaded() {
        return Err(RuntimeError::NotSingleThreaded);
    }
    let cgroup = open_dir(&spec.cgroup)?;
    if spec.device_filter {
        devices::attach_default(cgroup.as_fd()).ctx(format!("attach device filter to {}", spec.cgroup.display()))?;
    }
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
        setup::child_main(spec, &child_io, netns.as_ref(), &parent, sync_w, seccomp);
    }
    // SAFETY: CLONE_PIDFD made the kernel store a new descriptor we now own.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
    drop(child_io);
    drop(sync_w);
    finish_start(Process { pid, pidfd, io }, sync_r, None)
}

/// Start `exec` inside the running container whose init is `container` (its pidfd).
///
/// The new process is born in the container's PID namespace (this process temporarily
/// joins it for children with `setns(CLONE_NEWPID)`, restored right after `clone3`) and in
/// its cgroup; the child then joins the mount, UTS, IPC, cgroup and network namespaces,
/// resolves the user from the container's files, drops privileges and execs, under the
/// `seccomp` filter as for `spawn`.
///
/// Nothing is attached here: born in the container's cgroup, the exec is covered by the device
/// filter `spawn` attached there (with `spec.device_filter`), which stays for the cgroup's
/// lifetime, and it gets `CAP_MKNOD` from the same flag.
///
/// The child is non-dumpable until `execve` and closes every descriptor inherited from the
/// caller except the container's pidfd (until it has joined the namespaces) and the sync
/// pipe, so container processes cannot reach host files through it.
///
/// Known limits:
/// - A root process in the container can still stop or kill the exec child before its
///   `execve` (it is in the container's PID namespace); that only denies the exec, the
///   same as with runc.
/// - The child must `execve` (or report an error) within [`EXEC_SETUP_TIMEOUT`];
///   otherwise it is SIGKILLed, reaped, and an error is returned (e.g. if it was stopped).
/// - In TTY mode the pty comes from the caller's (host) devpts, not the container's
///   `/dev/pts` instance, so e.g. `tty` inside the container cannot name it.
///
/// The caller must be single-threaded (tug-shim is).
pub fn exec_in(
    container: BorrowedFd<'_>,
    spec: &RuntimeSpec,
    exec: &ExecSpec,
    seccomp: Option<&[libc::sock_filter]>,
) -> Result<Process> {
    exec.validate()?;
    check_seccomp(spec.seccomp, seccomp)?;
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
        setup::exec_child_main(container, spec, exec, &child_io, &parent, sync_w, seccomp);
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
    finish_start(process, sync_r, Some(EXEC_SETUP_TIMEOUT))
}

/// The filter passed in must be the one the spec asks for.
fn check_seccomp(mode: SeccompMode, program: Option<&[libc::sock_filter]>) -> Result<()> {
    match (mode, program) {
        (SeccompMode::Default, Some(_)) | (SeccompMode::Unconfined, None) => Ok(()),
        (SeccompMode::Default, None) => Err(RuntimeError::InvalidSpec("seccomp filter is missing".into())),
        (SeccompMode::Unconfined, Some(_)) => {
            Err(RuntimeError::InvalidSpec("seccomp filter given for an unconfined container".into()))
        }
    }
}

/// Wait for the child's verdict on the sync pipe: EOF without data means its `execve`
/// succeeded (closing the close-on-exec write end); otherwise it sent a `SetupError`.
/// If the pipe cannot be read, or no verdict arrives within `timeout`, the child is killed
/// and reaped before the error is returned.
pub(crate) fn finish_start(process: Process, sync_r: OwnedFd, timeout: Option<Duration>) -> Result<Process> {
    let report = match read_to_eof(sync_r.as_fd(), timeout.map(|t| Instant::now() + t)) {
        Ok(r) => r,
        Err(e) => {
            let _ = process.signal(libc::SIGKILL);
            let _ = process.wait();
            return Err(e).ctx("read sync pipe");
        }
    };
    if report.is_empty() {
        return Ok(process);
    }
    // The child _exits right after reporting; SIGKILL makes sure the wait cannot hang
    // even if it was stopped in between.
    let _ = process.signal(libc::SIGKILL);
    let _ = process.wait();
    let err = serde_json::from_slice::<SetupError>(&report)
        .unwrap_or_else(|_| SetupError::msg("setup", String::from_utf8_lossy(&report)));
    Err(RuntimeError::Setup(err))
}

/// Read `fd` until EOF. With a `deadline`, fail with `TimedOut` if EOF has not been seen
/// by then (the descriptor may be blocking: it is only read after poll() reports it ready).
pub fn read_to_eof(fd: BorrowedFd<'_>, deadline: Option<Instant>) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            // Round up so a sub-millisecond remainder still waits.
            let ms = left.as_micros().div_ceil(1000).min(libc::c_int::MAX as u128) as libc::c_int;
            let mut pfd = [libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            if ms == 0 || sys::poll(&mut pfd, ms)? == 0 {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "timed out waiting for the child"));
            }
        }
        let n = sys::read(fd, &mut buf)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&buf[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seccomp_program_must_match_the_mode() {
        let prog = [libc::sock_filter { code: 0, jt: 0, jf: 0, k: 0 }];
        assert!(check_seccomp(SeccompMode::Default, Some(&prog)).is_ok());
        assert!(check_seccomp(SeccompMode::Unconfined, None).is_ok());
        assert!(check_seccomp(SeccompMode::Default, None).is_err());
        assert!(check_seccomp(SeccompMode::Unconfined, Some(&prog)).is_err());
    }

    #[test]
    fn decodes_wait_status() {
        assert_eq!(wait_status(libc::CLD_EXITED, 3), Some(WaitStatus { code: 3, signal: None }));
        assert_eq!(wait_status(libc::CLD_KILLED, 9), Some(WaitStatus { code: 137, signal: Some(9) }));
        assert_eq!(wait_status(libc::CLD_DUMPED, 11), Some(WaitStatus { code: 139, signal: Some(11) }));
        assert_eq!(wait_status(libc::CLD_STOPPED, 19), None);
    }

    /// Fork a child that just waits for a signal, with a pidfd for it.
    fn paused_child() -> Process {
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
        Process { pid, pidfd, io: ContainerIo::default() }
    }

    /// Assert `pid` was already reaped; kill and reap it first if not.
    fn assert_reaped(pid: i32) {
        let mut status = 0;
        // SAFETY: waitpid on our own child; WNOHANG never blocks.
        let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if r != -1 {
            // SAFETY: clean up the still-running (or unreaped) child before failing.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            panic!("child {pid} not reaped after a finish_start error (waitpid returned {r})");
        }
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ECHILD));
    }

    #[test]
    fn finish_start_error_kills_and_reaps_the_child() {
        let child = paused_child();
        let pid = child.pid;
        // Reading from a pipe's write end fails (EBADF): a sync-pipe read error.
        let (_r, w) = sys::pipe().unwrap();
        let err = finish_start(child, w, None).unwrap_err();
        assert!(err.to_string().contains("sync pipe"), "{err}");
        assert_reaped(pid);
    }

    #[test]
    fn read_to_eof_reads_until_eof_within_the_deadline() {
        let (r, w) = sys::pipe().unwrap();
        sys::write(w.as_fd(), b"verdict").unwrap();
        drop(w);
        let deadline = Instant::now() + Duration::from_secs(5);
        assert_eq!(read_to_eof(r.as_fd(), Some(deadline)).unwrap(), b"verdict");
    }

    #[test]
    fn read_to_eof_times_out_on_a_pipe_that_is_never_written() {
        let (r, _w) = sys::pipe().unwrap();
        let started = Instant::now();
        let err = read_to_eof(r.as_fd(), Some(started + Duration::from_millis(200))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(200) && took < Duration::from_secs(5), "{took:?}");
        // An expired deadline fails without reading, even if data is ready.
        let (r, w) = sys::pipe().unwrap();
        sys::write(w.as_fd(), b"late").unwrap();
        assert_eq!(read_to_eof(r.as_fd(), Some(Instant::now())).unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn finish_start_timeout_kills_and_reaps_a_stopped_child() {
        let child = paused_child();
        let pid = child.pid;
        // A stopped child never closes its end of the sync pipe (we hold `_w` open).
        child.signal(libc::SIGSTOP).unwrap();
        let (r, _w) = sys::pipe().unwrap();
        let started = Instant::now();
        let err = finish_start(child, r, Some(Duration::from_millis(200))).unwrap_err();
        assert!(err.to_string().contains("sync pipe") && err.to_string().contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_reaped(pid);
    }
}
