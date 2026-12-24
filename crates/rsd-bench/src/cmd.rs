//! Running external commands with a deadline, and the harness error type.
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

/// Deadline for every command but `pull`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Deadline for `pull`.
pub const PULL_TIMEOUT: Duration = Duration::from_secs(600);

/// Most bytes of stderr kept in an error.
const STDERR_TAIL: usize = 2048;
/// Longest sleep between exit checks, which bounds the timing error.
const MAX_POLL: Duration = Duration::from_millis(1);

#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("timed out: {cmdline}")]
    Timeout { cmdline: String },
    /// `status` is the exit code, or 128 + signal number.
    #[error("command failed with status {status}: {cmdline}\n{stderr_tail}")]
    Failed { cmdline: String, status: i32, stderr_tail: String },
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("parse error: {0}")]
    Parse(String),
    /// The machine or an engine is not in the state a measurement needs.
    #[error("{0}")]
    Unexpected(String),
}

/// Run `program` to completion, killing it when `timeout` expires.
pub fn run_cmd(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<Output, BenchError> {
    run_timed(program, args, env, timeout).map(|(_, output)| output)
}

/// Like [`run_cmd`], also returning the wall time from spawn to reap.
pub fn run_timed(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<(Duration, Output), BenchError> {
    let cmdline = cmdline(program, args);
    let io_err = |source| BenchError::Io { context: cmdline.clone(), source };
    let start = Instant::now();
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(io_err)?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let status = wait_deadline(&mut child, start, timeout).map_err(io_err)?;
    let elapsed = start.elapsed();
    let Some(status) = status else {
        return Err(BenchError::Timeout { cmdline });
    };

    // A grandchild can keep a pipe open after the child exits, so collecting is bounded too.
    let collect = |rx: Receiver<io::Result<Vec<u8>>>| match rx.recv_timeout(timeout.saturating_sub(start.elapsed())) {
        Ok(read) => read.map_err(io_err),
        Err(_) => Err(BenchError::Timeout { cmdline: cmdline.clone() }),
    };
    let output = Output { status, stdout: collect(stdout)?, stderr: collect(stderr)? };
    if !output.status.success() {
        return Err(BenchError::Failed {
            status: exit_code(output.status),
            stderr_tail: tail(&output.stderr),
            cmdline,
        });
    }
    Ok((elapsed, output))
}

/// Wait for `child`; `None` means the deadline passed and it was killed and reaped.
fn wait_deadline(child: &mut Child, start: Instant, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let mut poll = Duration::from_micros(50);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if start.elapsed() >= timeout {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        thread::sleep(poll);
        poll = (poll * 2).min(MAX_POLL);
    }
}

/// Read a pipe to its end on a thread, so a full pipe never stalls the child.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Receiver<io::Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let read = match pipe {
            Some(mut pipe) => pipe.read_to_end(&mut buf).map(|_| buf),
            None => Ok(buf),
        };
        // The receiver is gone when the command timed out.
        let _ = tx.send(read);
    });
    rx
}

fn cmdline(program: &OsStr, args: &[&str]) -> String {
    let mut line = program.to_string_lossy().into_owned();
    for arg in args {
        line.push(' ');
        line.push_str(arg);
    }
    line
}

fn exit_code(status: ExitStatus) -> i32 {
    status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut from = text.len().saturating_sub(STDERR_TAIL);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    text[from..].trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, timeout: Duration) -> Result<Output, BenchError> {
        run_cmd(OsStr::new("sh"), &["-c", script], &[], timeout)
    }

    #[test]
    fn run_cmd_times_out_and_kills() {
        let start = Instant::now();
        let err = run_cmd(OsStr::new("sleep"), &["5"], &[], Duration::from_millis(100)).unwrap_err();
        assert!(matches!(err, BenchError::Timeout { .. }), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn run_cmd_deadline_applies_when_a_grandchild_holds_the_pipe() {
        let start = Instant::now();
        let err = sh("sleep 5 & exit 0", Duration::from_millis(100)).unwrap_err();
        assert!(matches!(err, BenchError::Timeout { .. }), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn run_cmd_reports_failure_tail() {
        match sh("echo boom >&2; exit 3", DEFAULT_TIMEOUT).unwrap_err() {
            BenchError::Failed { cmdline, status, stderr_tail } => {
                assert_eq!(status, 3);
                assert!(stderr_tail.contains("boom"));
                assert!(cmdline.starts_with("sh -c "));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn run_timed_passes_env_and_drains_large_output() {
        let script = "head -c 1000000 /dev/zero; printf %s \"$X\" >&2";
        let env = [("X", OsStr::new("y"))];
        let (elapsed, out) = run_timed(OsStr::new("sh"), &["-c", script], &env, DEFAULT_TIMEOUT).unwrap();
        assert_eq!(out.stdout.len(), 1_000_000);
        assert_eq!(out.stderr, b"y");
        assert!(elapsed > Duration::ZERO);
    }

    #[test]
    fn stderr_tail_is_bounded() {
        let long = "é".repeat(3000) + "end";
        let t = tail(long.as_bytes());
        assert!(t.len() <= STDERR_TAIL && t.ends_with("end"));
    }
}
