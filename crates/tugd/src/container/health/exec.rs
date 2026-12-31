//! The real check runner: an exec through the container's shim.
use std::path::PathBuf;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::time::Instant;
use tug_runtime::logfmt;
use tug_runtime::proto::{Request, Response};
use tug_runtime::spec::ExecSpec;

use super::{MAX_OUTPUT, RunOutcome, Runner};
use crate::api::streams::{fd_stream, shim_call, shim_error};

/// Bytes read from the exec socket at a time.
const CHUNK: usize = 8 * 1024;

/// Runs checks through the shim listening on `sock`, as the container's own user, with its
/// environment and working directory.
pub struct ShimRunner {
    pub sock: PathBuf,
}

impl Runner for ShimRunner {
    fn run(&self, argv: Vec<String>, timeout: Duration) -> impl Future<Output = RunOutcome> + Send {
        run_exec(self.sock.clone(), argv, timeout)
    }
}

/// One check. The deadline covers the exec setup too; past it the exec is killed.
async fn run_exec(sock: PathBuf, argv: Vec<String>, timeout: Duration) -> RunOutcome {
    let deadline = Instant::now() + timeout;
    let spec = ExecSpec { args: argv, env: vec![], cwd: None, user: None, tty: false, stdin: false };
    if let Err(e) = spec.validate() {
        return RunOutcome::Failed(e.to_string());
    }
    let (exec_id, fds) = match shim_call(sock.clone(), Request::Exec { spec }).await {
        Ok((Response::ExecStarted { exec_id, .. }, fds)) => (exec_id, fds),
        Ok((Response::Error { message, setup }, _)) => {
            return RunOutcome::Failed(shim_error("exec", message, setup).message);
        }
        Ok((other, _)) => return RunOutcome::Failed(format!("exec: unexpected shim reply {other:?}")),
        Err(e) => return RunOutcome::Failed(e.message),
    };
    // The setup cannot be interrupted (the shim bounds it); a reply after the deadline is
    // a timeout straight away.
    if Instant::now() >= deadline {
        drop(fds);
        kill_exec(sock, exec_id).await;
        return RunOutcome::TimedOut;
    }
    let mut stream = match fd_stream(fds) {
        Ok(s) => s,
        Err(e) => {
            kill_exec(sock, exec_id).await;
            return RunOutcome::Failed(e.message);
        }
    };
    match tokio::time::timeout_at(deadline, read_output(&mut stream)).await {
        Ok(outcome) => outcome,
        Err(_) => {
            kill_exec(sock, exec_id).await;
            drop(stream);
            RunOutcome::TimedOut
        }
    }
}

/// SIGKILL a timed-out check. A shim older than `KillExec` closes the connection; the
/// exec then runs on until it ends by itself. A session the shim no longer knows has ended
/// on its own at the deadline.
async fn kill_exec(sock: PathBuf, exec_id: u32) {
    let req = Request::KillExec { exec_id, signal: libc::SIGKILL };
    let err = match shim_call(sock, req).await {
        Ok((Response::Ok, _)) => return,
        Ok((Response::Error { message, .. }, _)) if message.contains("no running exec session") => {
            tracing::debug!("health check (exec {exec_id}) ended at its deadline: {message}");
            return;
        }
        Ok((Response::Error { message, .. }, _)) => message,
        Ok((other, _)) => format!("unexpected shim reply {other:?}"),
        Err(e) => e.message,
    };
    tracing::warn!("killing timed-out health check (exec {exec_id}): {err}");
}

/// Read the exec socket's records to the exit record: stdout and stderr interleaved in
/// arrival order, the first `MAX_OUTPUT` bytes kept, the rest read and dropped.
pub(super) async fn read_output<R: AsyncRead + Unpin>(r: &mut R) -> RunOutcome {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; CHUNK];
    let mut output = Vec::new();
    loop {
        loop {
            match logfmt::decode(&buf) {
                Ok(Some((rec, used))) => {
                    buf.drain(..used);
                    if let Some(code) = rec.exit_code() {
                        return RunOutcome::Exited { code, output };
                    }
                    let room = MAX_OUTPUT.saturating_sub(output.len());
                    output.extend_from_slice(&rec.data[..rec.data.len().min(room)]);
                }
                Ok(None) => break,
                Err(e) => return RunOutcome::Failed(format!("health check output: {e}")),
            }
        }
        match r.read(&mut chunk).await {
            Ok(0) => return RunOutcome::Failed("health check ended without an exit status".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) => return RunOutcome::Failed(format!("reading health check output: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::streams::tests::fake_shim;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream as StdUnixStream;
    use std::sync::{Arc, Mutex};
    use tug_runtime::SetupError;
    use tug_runtime::logfmt::Stream;

    fn records(parts: &[(Stream, &[u8])], exit: Option<i32>) -> Vec<u8> {
        let mut out = Vec::new();
        for (stream, data) in parts {
            logfmt::encode(*stream, 1, data, &mut out);
        }
        if let Some(code) = exit {
            logfmt::encode_exit(code, &mut out);
        }
        out
    }

    #[tokio::test]
    async fn reader_interleaves_streams_in_order() {
        let bytes = records(&[(Stream::Stdout, b"a"), (Stream::Stderr, b"b"), (Stream::Stdout, b"c\n")], Some(3));
        let out = read_output(&mut bytes.as_slice()).await;
        assert_eq!(out, RunOutcome::Exited { code: 3, output: b"abc\n".to_vec() });
    }

    #[tokio::test]
    async fn reader_truncates_but_reaches_the_exit_code() {
        let big = vec![b'x'; MAX_OUTPUT + 1000];
        let bytes = records(&[(Stream::Stdout, &big), (Stream::Stderr, b"tail")], Some(0));
        let out = read_output(&mut bytes.as_slice()).await;
        assert_eq!(out, RunOutcome::Exited { code: 0, output: vec![b'x'; MAX_OUTPUT] });
    }

    #[tokio::test]
    async fn reader_eof_without_exit_is_a_failure() {
        let bytes = records(&[(Stream::Stdout, b"partial")], None);
        let out = read_output(&mut bytes.as_slice()).await;
        assert_eq!(out, RunOutcome::Failed("health check ended without an exit status".into()));
    }

    #[tokio::test]
    async fn a_check_past_its_timeout_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("shim.sock");
        let seen: Arc<Mutex<Vec<Request>>> = Arc::default();
        // Our ends of the exec sockets, kept open: the exec never finishes.
        let kept: Arc<Mutex<Vec<StdUnixStream>>> = Arc::default();
        let (seen2, kept2) = (seen.clone(), kept.clone());
        fake_shim(&sock, move |req| {
            seen2.lock().unwrap().push(req.clone());
            match req {
                Request::Exec { .. } => {
                    let (ours, theirs) = StdUnixStream::pair().unwrap();
                    kept2.lock().unwrap().push(ours);
                    (Response::ExecStarted { exec_id: 7, pid: 42 }, vec![OwnedFd::from(theirs)])
                }
                _ => (Response::Ok, vec![]),
            }
        });

        let runner = ShimRunner { sock };
        let out = runner.run(vec!["sleep".into()], Duration::from_millis(200)).await;
        assert_eq!(out, RunOutcome::TimedOut);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        let spec =
            ExecSpec { args: vec!["sleep".into()], env: vec![], cwd: None, user: None, tty: false, stdin: false };
        assert_eq!(seen[0], Request::Exec { spec });
        assert_eq!(seen[1], Request::KillExec { exec_id: 7, signal: 9 });
    }

    #[tokio::test]
    async fn exec_errors_are_failures() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("shim.sock");
        let runner = ShimRunner { sock: sock.clone() };
        let out = runner.run(vec!["true".into()], Duration::from_secs(5)).await;
        assert_eq!(out, RunOutcome::Failed("container is not running".into()));
        let out = runner.run(vec![], Duration::from_secs(5)).await;
        assert!(matches!(&out, RunOutcome::Failed(m) if m.contains("invalid")), "{out:?}");

        fake_shim(&sock, |_| {
            (Response::Error { message: "exec: nope".into(), setup: Some(SetupError::not_found("nope")) }, vec![])
        });
        let out = runner.run(vec!["nope".into()], Duration::from_secs(5)).await;
        assert!(matches!(&out, RunOutcome::Failed(m) if m.contains("nope")), "{out:?}");
    }
}
