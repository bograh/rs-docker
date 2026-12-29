//! Stream drivers for `run`, `attach` and `exec`: frames in, stdout/stderr out, stdin up.
use std::io;

use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::signal::unix::{SignalKind, signal};
use tug_api::stream::{Frame, FrameDecoder};

use crate::client::{Client, ClientError};
use crate::tty;

/// Exit code reported when our own stdout/stderr went away mid-stream (128 + SIGPIPE).
const BROKEN_OUTPUT: i32 = 141;

/// Copy an upgraded stream's frames to stdout/stderr. Returns the exit frame's code, or
/// `None` if the stream ended without one. With `stdin`, the process's stdin is copied to
/// the connection and half-closed at EOF.
///
/// SIGTERM, SIGHUP and SIGQUIT end the pump with `128 + signal`, so the caller can drop its
/// raw-mode guard and restore the terminal instead of dying with it left raw.
pub async fn pump(io: TokioIo<Upgraded>, stdin: bool) -> Result<Option<i32>, ClientError> {
    let input = stdin.then(tokio::io::stdin);
    tokio::select! {
        r = pump_with(io, input, tokio::io::stdout(), tokio::io::stderr()) => r,
        sig = terminating_signal() => Ok(Some(128 + sig)),
    }
}

/// Resolves with the number of the first SIGTERM/SIGHUP/SIGQUIT received. Never resolves
/// if the handlers cannot be installed.
async fn terminating_signal() -> i32 {
    let (Ok(mut term), Ok(mut hup), Ok(mut quit)) =
        (signal(SignalKind::terminate()), signal(SignalKind::hangup()), signal(SignalKind::quit()))
    else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => libc::SIGTERM,
        _ = hup.recv() => libc::SIGHUP,
        _ = quit.recv() => libc::SIGQUIT,
    }
}

/// `pump` with injectable stdin and output writers.
pub async fn pump_with<IO, I, O, E>(
    io: IO,
    stdin: Option<I>,
    mut out: O,
    mut err: E,
) -> Result<Option<i32>, ClientError>
where
    IO: AsyncRead + AsyncWrite + Unpin,
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let (mut r, mut w) = tokio::io::split(io);
    // Never completes: once stdin is exhausted it only waits, so the read side decides the end.
    let mut input = Box::pin(async move {
        if let Some(mut i) = stdin {
            let _ = tokio::io::copy(&mut i, &mut w).await;
            let _ = w.shutdown().await;
        }
        std::future::pending::<()>().await
    });
    let mut dec = FrameDecoder::new();
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = tokio::select! {
            n = r.read(&mut buf) => n.map_err(|e| ClientError::Http(format!("reading the stream: {e}")))?,
            () = &mut input => unreachable!("the stdin pump never completes"),
        };
        if n == 0 {
            return Ok(None);
        }
        dec.push(&buf[..n]);
        while let Some(frame) = dec.next_run().map_err(|e| ClientError::Decode(e.message))? {
            let written = match frame {
                Frame::Stdout(b) => write_flush(&mut out, &b).await,
                Frame::Stderr(b) => write_flush(&mut err, &b).await,
                Frame::Exit(code) => return Ok(Some(code)),
            };
            if written.is_err() {
                return Ok(Some(BROKEN_OUTPUT));
            }
        }
    }
}

async fn write_flush<W: AsyncWrite + Unpin>(w: &mut W, data: &[u8]) -> io::Result<()> {
    w.write_all(data).await?;
    w.flush().await
}

/// Send the terminal size to `resize_path` now and after every SIGWINCH. Runs until aborted.
pub async fn forward_resize(client: Client, resize_path: String) {
    let Ok(mut winch) = signal(SignalKind::window_change()) else { return };
    loop {
        if let Some((rows, cols)) = tty::window_size(0).or_else(|| tty::window_size(1)) {
            let _ = client.post::<(), ()>(&format!("{resize_path}?h={rows}&w={cols}"), None).await;
        }
        if winch.recv().await.is_none() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_api::stream::{STDERR, STDOUT, encode_exit, encode_frame};

    #[tokio::test]
    async fn pump_writes_frames_and_returns_exit() {
        let (client_end, mut daemon_end) = tokio::io::duplex(1024);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let daemon = tokio::spawn(async move {
            let mut wire = Vec::new();
            encode_frame(STDOUT, b"hello ", &mut wire);
            encode_frame(STDERR, b"oops", &mut wire);
            encode_frame(STDOUT, b"world", &mut wire);
            encode_exit(7, &mut wire);
            daemon_end.write_all(&wire).await.unwrap();
            // Stdin bytes arrive, then EOF as a half-close.
            let mut got = Vec::new();
            daemon_end.read_to_end(&mut got).await.unwrap();
            got
        });
        let stdin: &[u8] = b"typed";
        let code = pump_with(client_end, Some(stdin), &mut out, &mut err).await.unwrap();
        assert_eq!(code, Some(7));
        assert_eq!(out, b"hello world");
        assert_eq!(err, b"oops");
        drop(daemon);
    }

    #[tokio::test]
    async fn pump_without_exit_frame_returns_none() {
        let (client_end, mut daemon_end) = tokio::io::duplex(1024);
        let mut wire = Vec::new();
        encode_frame(STDOUT, b"partial", &mut wire);
        daemon_end.write_all(&wire).await.unwrap();
        drop(daemon_end);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = pump_with(client_end, None::<&[u8]>, &mut out, &mut err).await.unwrap();
        assert_eq!(code, None);
        assert_eq!(out, b"partial");
    }
}
