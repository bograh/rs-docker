//! A minimal init for `--init`: PID 1 of the container forwards signals to the command and
//! reaps zombies, as Docker's `--init` (tini) does.
//!
//! It is not a separate binary: the container's setup child forks right before `execve`
//! (after the seccomp filter is installed). The parent stays PID 1 and becomes the init; the
//! child gets its own process group (and the terminal's foreground, with a TTY), resets its
//! signal mask and goes on to `execve`.
//!
//! The setup child is a copy of the single-threaded shim, so forking there is safe. Still,
//! the init loop only makes raw libc calls and never allocates, so it cannot panic or
//! deadlock: it is meant to run for the container's whole lifetime.
use std::io;
use std::mem;
use std::ptr;

use crate::error::SetupError;
use crate::setup;
use crate::sys;

/// What `/proc/1/comm` shows.
pub(crate) const COMM: &[u8] = b"tug-init\0";

pub(crate) struct Options {
    /// The process has a controlling terminal on fd 0 (`ProcessSpec.tty`).
    pub(crate) tty: bool,
}

/// Fork the command process. Returns `Ok(())` in the child, which must go on to execve.
/// The caller becomes the init and never returns. Errors come only from the child's
/// process-group setup, or from the fork itself (in the caller, before it is an init).
pub(crate) fn start(opts: Options) -> Result<(), SetupError> {
    // Block everything before the fork, so a signal that arrives at any point after this is
    // queued for `sigwaitinfo`, not lost: the kernel drops a signal sent to a PID-namespace
    // init whose disposition is SIG_DFL unless the signal is blocked. Blocking the fault
    // signals is fine: a real fault force-unblocks its signal and kills the task anyway.
    // SAFETY: sigset_t is plain old data; sigfillset initialises it.
    let mut set: libc::sigset_t = unsafe { mem::zeroed() };
    // SAFETY: set is a valid sigset_t we own.
    unsafe { libc::sigfillset(&mut set) };
    // SAFETY: set is initialised; the old mask is not needed.
    let r = unsafe { libc::sigprocmask(libc::SIG_SETMASK, &set, ptr::null_mut()) };
    sys::cvt(r).map_err(|e| SetupError::new("block signals", &e))?;
    // SAFETY: this process is a copy of the single-threaded shim (or, in tests, a forked
    // single-threaded child). The parent below never returns (`run` ends in `_exit`); the
    // child returns into the caller, which execs or reports an error and `_exit`s.
    let pid = unsafe { sys::fork_raw() }.map_err(|e| SetupError::new("start init", &e))?;
    if pid == 0 {
        return command_setup(&opts);
    }
    run(pid, &set)
}

/// The command process: its own process group, the terminal's foreground with a TTY, and a
/// clean signal mask and dispositions for `execve`.
fn command_setup(opts: &Options) -> Result<(), SetupError> {
    // SAFETY: setpgid with integer arguments only.
    sys::cvt(unsafe { libc::setpgid(0, 0) }).map_err(|e| SetupError::new("setpgid", &e))?;
    if opts.tty {
        // SIGTTOU is still blocked, which the kernel treats as ignored, so this background
        // group may take the foreground.
        // SAFETY: tcsetpgrp and getpid with integer arguments only.
        let r = unsafe { libc::tcsetpgrp(0, libc::getpid()) };
        sys::cvt(r).map_err(|e| SetupError::new("set foreground process group", &e))?;
    }
    setup::reset_signals();
    Ok(())
}

/// The init's exit code for the command's wait status: WEXITSTATUS, or 128 + WTERMSIG.
/// `None` for anything else (stopped or continued, which `waitpid` without WUNTRACED
/// never reports).
pub(crate) fn exit_code(status: libc::c_int) -> Option<libc::c_int> {
    if libc::WIFEXITED(status) {
        Some(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Some(128 + libc::WTERMSIG(status))
    } else {
        None
    }
}

/// errno of the last failed call; `last_os_error` does not allocate.
fn errno() -> libc::c_int {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The init loop: reap every child, forward every signal but SIGCHLD to `child`, and exit
/// with the command's code once it has been reaped. All signals are blocked (`set` is the
/// full set). Raw libc calls only, no allocation.
fn run(child: libc::pid_t, set: &libc::sigset_t) -> ! {
    // The init never execs, so close-on-exec does not help: without this it would keep the
    // shim's descriptors (the sync pipe, the host cgroup directory, the netns file, the
    // parent's pidfd) for the container's lifetime. stdio stays, as with tini.
    if sys::close_fds_except(3, &[]).is_err() {
        // SAFETY: kill and _exit with integer arguments only.
        unsafe {
            libc::kill(child, libc::SIGKILL);
            libc::_exit(125);
        }
    }
    // SAFETY: COMM is NUL-terminated and outlives the call. Errors are ignored.
    unsafe { libc::prctl(libc::PR_SET_NAME, COMM.as_ptr() as libc::c_ulong, 0, 0, 0) };
    // A no-op as PID 1, but it makes a non-namespace init (the unit tests) behave the same.
    // SAFETY: prctl with integer arguments only. Errors are ignored.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1 as libc::c_ulong, 0, 0, 0) };
    let mut code = None;
    loop {
        // Reap everything that has exited; remember the command's status.
        let no_children = loop {
            let mut status = 0;
            // SAFETY: waitpid writes into the status we own.
            let r = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if r == child {
                code = exit_code(status).or(code);
            } else if r > 0 {
                // An orphan: reaped, nothing else to do.
            } else if r == -1 && errno() == libc::EINTR {
                continue;
            } else {
                break r == -1 && errno() == libc::ECHILD; // else 0: none ready
            }
        };
        if let Some(c) = code {
            // SAFETY: _exit ends the init; the kernel kills whatever is left in the namespace.
            unsafe { libc::_exit(c) };
        }
        if no_children {
            // The command is gone without a status: no SIGCHLD will ever wake us.
            // SAFETY: _exit with an integer argument.
            unsafe { libc::_exit(125) };
        }
        // SAFETY: siginfo_t is plain old data; all-zero is valid.
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        // SAFETY: set is an initialised sigset_t and info is ours to fill.
        let sig = unsafe { libc::sigwaitinfo(set, &mut info) };
        if sig > 0 && sig != libc::SIGCHLD {
            // To the command's PID only, as tini does without -g. ESRCH (already gone) is fine.
            // SAFETY: kill with integer arguments only.
            unsafe { libc::kill(child, sig) };
        }
        // -1 (EINTR) just loops.
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn exit_code_maps_statuses() {
        assert_eq!(exit_code(7 << 8), Some(7));
        assert_eq!(exit_code(libc::SIGKILL), Some(137));
        assert_eq!(exit_code(libc::SIGSEGV | 0x80), Some(139), "core dumped");
        assert_eq!(exit_code(0x137f), None, "stopped");
    }

    /// Fork a test child T that runs `argv` (an absolute path first) under `start`: T is the
    /// init (and a subreaper), its child execs the command. `stdout` becomes fd 1 in T.
    fn run_init(argv: &[&str], stdout: Option<OwnedFd>) -> libc::pid_t {
        let c_args: Vec<CString> = argv.iter().map(|a| CString::new(*a).unwrap()).collect();
        let ptrs: Vec<*const libc::c_char> = c_args.iter().map(|a| a.as_ptr()).chain([ptr::null()]).collect();
        // SAFETY: the child is single-threaded and ends in execv or _exit (or never
        // returns from `start`, as the init).
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            if let Some(fd) = &stdout {
                // SAFETY: dup2 with descriptors we own.
                unsafe { libc::dup2(fd.as_raw_fd(), 1) };
            }
            match start(Options { tty: false }) {
                Ok(()) => {
                    // SAFETY: ptrs is a NUL-terminated array of C strings that outlive the call.
                    unsafe { libc::execv(ptrs[0], ptrs.as_ptr()) };
                    // SAFETY: leave the forked process immediately.
                    unsafe { libc::_exit(127) };
                }
                // SAFETY: as above.
                Err(_) => unsafe { libc::_exit(126) },
            }
        }
        drop(stdout);
        pid
    }

    /// Wait for T to exit within `timeout` (SIGKILLing it and failing otherwise) and return
    /// its exit code; fails if it was killed by a signal.
    fn wait_exit(pid: libc::pid_t, timeout: Duration) -> libc::c_int {
        let deadline = Instant::now() + timeout;
        loop {
            let mut status = 0;
            // SAFETY: reap the child we forked; status is ours.
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            assert!(r >= 0, "waitpid: {}", io::Error::last_os_error());
            if r == pid {
                assert!(libc::WIFEXITED(status), "T did not exit normally: {status:#x}");
                return libc::WEXITSTATUS(status);
            }
            if Instant::now() >= deadline {
                // SAFETY: kill and reap the child we forked.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                    libc::waitpid(pid, &mut status, 0);
                }
                panic!("T did not exit within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn signal(pid: libc::pid_t, sig: libc::c_int) {
        // SAFETY: kill with integer arguments only.
        assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
    }

    /// Read from `fd` until the data contains `needle` (fails after 10 s or at EOF).
    fn read_until(fd: &OwnedFd, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        while !String::from_utf8_lossy(&out).contains(needle) {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as libc::c_int;
            let mut pfd = [libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            assert!(left > 0, "no {needle:?} in {out:?}");
            match sys::poll(&mut pfd, left) {
                Ok(ready) => assert!(ready > 0, "no {needle:?} in {out:?}"),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("poll: {e}"),
            }
            let n = sys::read(fd.as_fd(), &mut buf).unwrap();
            assert!(n > 0, "EOF before {needle:?}: {:?}", String::from_utf8_lossy(&out));
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Everything already in the pipe, without waiting for EOF (forked processes of
    /// concurrent tests may briefly hold copies of the write end).
    fn drain(fd: &OwnedFd) -> String {
        sys::set_nonblocking(fd.as_fd(), true).unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = sys::read(fd.as_fd(), &mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The fields of a `/proc/<pid>/stat` line after the command name: state, ppid, pgrp,
    /// session, tty_nr, tpgid, …
    fn stat_fields(stat: &str) -> Vec<&str> {
        stat[stat.rfind(')').unwrap() + 1..].split_whitespace().collect()
    }

    #[test]
    fn init_exits_with_the_commands_code() {
        let t = run_init(&["/bin/sh", "-c", "exit 7"], None);
        assert_eq!(wait_exit(t, Duration::from_secs(10)), 7);
        let t = run_init(&["/bin/sh", "-c", "kill -KILL $$"], None);
        assert_eq!(wait_exit(t, Duration::from_secs(10)), 137);
    }

    #[test]
    fn init_forwards_signals() {
        let (r, w) = sys::pipe().unwrap();
        let t = run_init(&["/bin/sh", "-c", "echo ready; exec sleep 30"], Some(w));
        read_until(&r, "ready\n");
        signal(t, libc::SIGTERM);
        assert_eq!(wait_exit(t, Duration::from_secs(5)), 143);

        let (r, w) = sys::pipe().unwrap();
        let script = r#"trap "echo usr1; exit 5" USR1; echo ready; while :; do sleep 0.1; done"#;
        let t = run_init(&["/bin/sh", "-c", script], Some(w));
        read_until(&r, "ready\n");
        signal(t, libc::SIGUSR1);
        assert_eq!(wait_exit(t, Duration::from_secs(10)), 5);
        assert!(drain(&r).contains("usr1"));
    }

    #[test]
    fn init_reaps_orphans_and_names_itself() {
        let (r, w) = sys::pipe().unwrap();
        let t = run_init(&["/bin/sh", "-c", "(sleep 0.1 &); echo ready; exec sleep 30"], Some(w));
        read_until(&r, "ready\n");
        std::thread::sleep(Duration::from_secs(1));
        let mut children = Vec::new();
        for entry in fs::read_dir("/proc").unwrap().flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else { continue };
            let f = stat_fields(&stat);
            if f[1] == t.to_string() {
                children.push(f[0].to_string());
            }
        }
        let comm = fs::read_to_string(format!("/proc/{t}/comm")).unwrap();
        signal(t, libc::SIGTERM);
        assert_eq!(wait_exit(t, Duration::from_secs(5)), 143);
        assert_eq!(children.len(), 1, "only the command is left: {children:?}");
        assert!(!children.iter().any(|s| s == "Z"), "{children:?}");
        assert_eq!(comm, "tug-init\n");
    }

    #[test]
    fn command_gets_its_own_group_and_a_clean_mask() {
        let (r, w) = sys::pipe().unwrap();
        // No shell, which would change the mask and dispositions: cat is the command itself.
        let t = run_init(&["/bin/cat", "/proc/self/stat", "/proc/self/status"], Some(w));
        assert_eq!(wait_exit(t, Duration::from_secs(10)), 0);
        let out = drain(&r);
        let stat = out.lines().next().unwrap();
        let pid = stat.split_whitespace().next().unwrap();
        let f = stat_fields(stat);
        assert_eq!(f[1], t.to_string(), "ppid is T: {stat}");
        assert_eq!(f[2], pid, "pgrp is the command's pid: {stat}");
        assert!(out.contains(&format!("\nPid:\t{pid}\n")), "status is the command's: {out}");
        let blocked = out.lines().find_map(|l| l.strip_prefix("SigBlk:")).unwrap().trim();
        assert!(blocked.bytes().all(|b| b == b'0'), "SigBlk: {blocked}");
        // The test harness ignores SIGPIPE, so this shows the dispositions were reset.
        let ignored = out.lines().find_map(|l| l.strip_prefix("SigIgn:")).unwrap().trim();
        assert!(ignored.bytes().all(|b| b == b'0'), "SigIgn: {ignored}");
    }
}
