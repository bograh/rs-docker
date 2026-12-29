#![allow(dead_code)]
//! Helpers for root-only runtime tests.
//!
//! `spawn`/`exec_in` refuse multi-threaded callers, and the test harness is multi-threaded,
//! so each container is driven from a forked, single-threaded child process that reports
//! back an `Outcome` as JSON through a pipe.
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};

use serde::{Deserialize, Serialize};
use tug_runtime::process::{Process, WaitStatus};
use tug_runtime::{ExecSpec, RuntimeError, RuntimeSpec, SetupError};

#[derive(Debug, Serialize, Deserialize)]
pub enum Outcome {
    Ran { stdout: String, stderr: String, code: i32, signal: Option<i32> },
    Setup(SetupError),
    Other(String),
}

impl Outcome {
    pub fn stdout(&self) -> &str {
        match self {
            Outcome::Ran { stdout, code, .. } => {
                assert_eq!(*code, 0, "container failed: {self:?}");
                stdout
            }
            other => panic!("container did not run: {other:?}"),
        }
    }
}

/// Run `f` in a forked child (single-threaded) and return the string it produced.
pub fn in_child(f: impl FnOnce() -> String) -> String {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two fresh descriptors into the array.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    // SAFETY: both descriptors are fresh and owned here.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    // SAFETY: the child only runs `f` (which spawns/reads/waits) and then _exits; glibc's
    // fork resets malloc locks, so allocating in the child is fine.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork failed");
    if pid == 0 {
        drop(r);
        let out = catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| "child panicked".into());
        let _ = File::from(w).write_all(out.as_bytes());
        // SAFETY: leave the forked test process immediately.
        unsafe { libc::_exit(0) };
    }
    drop(w);
    let mut out = String::new();
    File::from(r).read_to_string(&mut out).unwrap();
    let mut status = 0;
    // SAFETY: reap the child we forked.
    unsafe { libc::waitpid(pid, &mut status, 0) };
    out
}

/// `tug_runtime::spawn` with the filter the spec asks for.
pub fn spawn(spec: &RuntimeSpec) -> Result<Process, RuntimeError> {
    tug_runtime::spawn(spec, program(spec)?.as_deref())
}

/// `tug_runtime::exec_in` with the filter the spec asks for.
pub fn exec_in(container: BorrowedFd<'_>, spec: &RuntimeSpec, exec: &ExecSpec) -> Result<Process, RuntimeError> {
    tug_runtime::exec_in(container, spec, exec, program(spec)?.as_deref())
}

fn program(spec: &RuntimeSpec) -> Result<Option<Vec<libc::sock_filter>>, RuntimeError> {
    spec.seccomp.program().map_err(|e| RuntimeError::Setup(SetupError::msg("compile seccomp profile", e.to_string())))
}

pub fn read_all(fd: Option<OwnedFd>) -> String {
    let mut s = String::new();
    if let Some(fd) = fd {
        let mut bytes = Vec::new();
        let _ = File::from(fd).read_to_end(&mut bytes);
        s = String::from_utf8_lossy(&bytes).into_owned();
    }
    s
}

/// Read a pty master until the slave side is gone (EIO).
pub fn read_pty(fd: Option<OwnedFd>) -> String {
    let mut out = Vec::new();
    if let Some(fd) = fd {
        let mut f = File::from(fd);
        let mut buf = [0u8; 4096];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Drain a started process's pipes and wait for it.
pub fn collect(mut p: Process) -> Outcome {
    let stdout = read_all(p.io.stdout.take());
    let stderr = read_all(p.io.stderr.take());
    match p.wait() {
        Ok(WaitStatus { code, signal }) => Outcome::Ran { stdout, stderr, code, signal },
        Err(e) => Outcome::Other(e.to_string()),
    }
}

pub fn outcome_of(r: Result<Outcome, RuntimeError>) -> Outcome {
    match r {
        Ok(o) => o,
        Err(RuntimeError::Setup(e)) => Outcome::Setup(e),
        Err(e) => Outcome::Other(e.to_string()),
    }
}

/// Spawn `spec` in a forked child, drain its output and wait for it.
pub fn run(spec: &RuntimeSpec) -> Outcome {
    let json = in_child(|| {
        let o = outcome_of(spawn(spec).map(collect));
        serde_json::to_string(&o).unwrap()
    });
    match serde_json::from_str(&json) {
        Ok(o) => o,
        Err(_) => Outcome::Other(json),
    }
}
