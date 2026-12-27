//! Running external commands with a deadline, and the harness error type.
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdout, Command, ExitStatus, Output, Stdio};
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
    let (elapsed, done) = run_with(program, args, env, timeout, read_all)?;
    Ok((elapsed, Output { status: done.status, stdout: done.stdout, stderr: done.stderr }))
}

/// Like [`run_timed`], but stdout is counted and thrown away as it arrives, so that large output
/// does not add the cost of buffering it to the time.
pub fn run_counted(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<(Duration, u64), BenchError> {
    let count = |mut pipe: ChildStdout| io::copy(&mut pipe, &mut io::sink());
    run_with(program, args, env, timeout, count).map(|(elapsed, output)| (elapsed, output.stdout))
}

struct Finished<T> {
    status: ExitStatus,
    stdout: T,
    stderr: Vec<u8>,
}

fn run_with<T: Default + Send + 'static>(
    program: &OsStr,
    args: &[&str],
    env: &[(&str, &OsStr)],
    timeout: Duration,
    read_stdout: impl FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
) -> Result<(Duration, Finished<T>), BenchError> {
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
    let stdout = drain(child.stdout.take(), read_stdout);
    let stderr = drain(child.stderr.take(), read_all);

    let status = wait_deadline(&mut child, start, timeout).map_err(io_err)?;
    let elapsed = start.elapsed();
    let Some(status) = status else {
        return Err(BenchError::Timeout { cmdline });
    };

    // A grandchild can keep a pipe open after the child exits, so collecting is bounded too.
    let left = || timeout.saturating_sub(start.elapsed());
    let timed_out = |_| BenchError::Timeout { cmdline: cmdline.clone() };
    let stdout = stdout.recv_timeout(left()).map_err(timed_out)?.map_err(io_err)?;
    let stderr = stderr.recv_timeout(left()).map_err(timed_out)?.map_err(io_err)?;
    let output = Finished { status, stdout, stderr };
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

/// Consume a pipe on a thread, so a full pipe never stalls the child.
fn drain<R, T>(pipe: Option<R>, read: impl FnOnce(R) -> io::Result<T> + Send + 'static) -> Receiver<io::Result<T>>
where
    R: Send + 'static,
    T: Default + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        // The receiver is gone when the command timed out.
        let _ = tx.send(pipe.map_or_else(|| Ok(T::default()), read));
    });
    rx
}

fn read_all<R: Read>(mut pipe: R) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.read_to_end(&mut buf)?;
    Ok(buf)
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
