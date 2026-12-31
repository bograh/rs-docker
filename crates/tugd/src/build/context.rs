//! The `POST /v1/build` request body: the frame (a 4-byte big-endian length, then that many
//! bytes of [`BuildRequest`] JSON) and the context tar after it, extracted into
//! `<build>/context/`.
//!
//! The body is always read to its end, after the tar's end marker too, and also after an
//! error, so the client never gets its answer in the middle of the upload. An error in the
//! body anywhere fails the build: the client may cut it off after a packing error.
//!
//! The context is untrusted input to a root daemon. It is unpacked with the `tar` crate's
//! `unpack_in`, which keeps every write inside the context dir (it refuses `..`, and checks
//! that each entry's parent and each hard link's target resolve inside). On top of that,
//! names with `..` are refused here, absolute names are made relative, device nodes and
//! FIFOs are dropped, and directory mtimes are set in a second pass, in-root.
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::path::{Component, Path, PathBuf};

use axum::body::Body;
use bytes::{Buf, Bytes, BytesMut};
use http_body_util::BodyExt;
use tokio::sync::mpsc;
use tug_api::ApiError;
use tug_api::build::BuildRequest;

use super::BuildDir;
use crate::fsat::{cvt, open_in_root, open_trusted_dir};

/// The most bytes of `BuildRequest` JSON accepted.
pub const MAX_REQUEST: usize = 1 << 20;

/// Body chunks in flight to the unpacking thread.
const CHANNEL_CHUNKS: usize = 16;

/// The rest of a request body, after what has been read of it.
pub struct BodyStream {
    body: Body,
    /// Read from `body` but not handed out yet.
    head: Bytes,
}

impl std::fmt::Debug for BodyStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BodyStream").field("head", &self.head.len()).finish_non_exhaustive()
    }
}

impl BodyStream {
    pub fn new(body: Body) -> Self {
        Self { body, head: Bytes::new() }
    }

    /// The next non-empty chunk; `None` at the end. After an `Err`, stop reading.
    pub async fn next(&mut self) -> Option<io::Result<Bytes>> {
        if !self.head.is_empty() {
            return Some(Ok(std::mem::take(&mut self.head)));
        }
        loop {
            match self.body.frame().await? {
                Ok(frame) => match frame.into_data() {
                    Ok(data) if !data.is_empty() => return Some(Ok(data)),
                    // Empty data, or trailers.
                    _ => continue,
                },
                Err(e) => return Some(Err(io::Error::other(e))),
            }
        }
    }

    /// Read and drop the rest of the body. Returns the bytes read, or the body's error.
    pub async fn drain(mut self) -> io::Result<u64> {
        let mut n = 0;
        while let Some(chunk) = self.next().await {
            n += chunk?.len() as u64;
        }
        Ok(n)
    }
}

fn body_error(what: &str, e: io::Error) -> ApiError {
    ApiError::invalid(format!("{what}: {e}"))
}

/// Read the frame at the start of `body`: the request, and the rest of the body (the context
/// tar). On an error, the rest of the body has been drained.
pub async fn read_request(body: Body) -> Result<(BuildRequest, BodyStream), ApiError> {
    let mut rest = BodyStream::new(body);
    let mut buf = BytesMut::new();
    let mut need = 4;
    let mut len = None;
    loop {
        while buf.len() < need {
            match rest.next().await {
                Some(Ok(chunk)) => buf.extend_from_slice(&chunk),
                Some(Err(e)) => return Err(body_error("reading the build request", e)),
                None => return Err(ApiError::invalid("the build request is truncated")),
            }
        }
        if len.is_some() {
            break;
        }
        let n = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        if n > MAX_REQUEST {
            let _ = rest.drain().await;
            return Err(ApiError::invalid(format!(
                "the build request is too large: {n} bytes, the limit is {MAX_REQUEST}"
            )));
        }
        len = Some(n);
        need = 4 + n;
    }
    buf.advance(4);
    let json = buf.split_to(need - 4);
    rest.head = buf.freeze();
    match serde_json::from_slice::<BuildRequest>(&json) {
        Ok(req) => Ok((req, rest)),
        Err(e) => {
            let _ = rest.drain().await;
            Err(ApiError::invalid(format!("invalid build request: {e}")))
        }
    }
}

/// Unpack the context tar in `rest` into `dir`'s context dir, reading the body to its end.
/// Returns the body's bytes. On an error, the body has been drained (unless it failed) and
/// the unpacking thread has finished; the caller removes the build dir.
pub async fn extract(mut rest: BodyStream, dir: &BuildDir) -> Result<u64, ApiError> {
    let (tx, rx) = mpsc::channel::<Bytes>(CHANNEL_CHUNKS);
    let context = dir.context();
    let unpacking = tokio::task::spawn_blocking(move || unpack(ChannelReader { rx, chunk: Bytes::new() }, &context));

    let mut tx = Some(tx);
    let mut bytes = 0u64;
    let mut body_err = None;
    // Read every chunk, also after the unpacking has stopped (the tar's end marker, or an
    // error): the rest is drained.
    while let Some(chunk) = rest.next().await {
        match chunk {
            Ok(chunk) => {
                bytes += chunk.len() as u64;
                if let Some(sender) = &tx
                    && sender.send(chunk).await.is_err()
                {
                    tx = None;
                }
            }
            Err(e) => {
                body_err = Some(e);
                break;
            }
        }
    }
    drop(tx);
    // Always awaited, so nothing writes into the context dir once this returns.
    let unpacked = unpacking.await;
    if let Some(e) = body_err {
        return Err(body_error("reading the build context", e));
    }
    match unpacked {
        Ok(Ok(())) => Ok(bytes),
        Ok(Err(e)) => Err(unpack_error(e)),
        Err(e) => Err(ApiError::internal(format!("unpacking the build context failed: {e}"))),
    }
}

fn unpack_error(e: io::Error) -> ApiError {
    let message = format!("invalid build context: {e}");
    match e.kind() {
        io::ErrorKind::StorageFull
        | io::ErrorKind::QuotaExceeded
        | io::ErrorKind::ReadOnlyFilesystem
        | io::ErrorKind::OutOfMemory => ApiError::internal(format!("unpacking the build context: {e}")),
        _ => ApiError::invalid(message),
    }
}

/// The blocking side of the body: chunks from the async side, read with `blocking_recv`.
/// The end of the channel is the end of the stream.
struct ChannelReader {
    rx: mpsc::Receiver<Bytes>,
    chunk: Bytes,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                Some(chunk) => self.chunk = chunk,
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len());
        buf[..n].copy_from_slice(&self.chunk[..n]);
        self.chunk.advance(n);
        Ok(n)
    }
}

fn refused(name: &str, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{name:?}: {why}"))
}

/// `name` made relative: leading `/` and `.` components dropped. `None` for the root itself;
/// an error for a `..` component.
fn clean_name(name: &Path) -> io::Result<Option<PathBuf>> {
    let mut out = PathBuf::new();
    for part in name.components() {
        match part {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => return Err(refused(&name.to_string_lossy(), "a path with `..` is not allowed")),
            Component::Normal(p) => out.push(p),
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

/// Unpack the tar from `reader` into `dst`, which is empty. Blocking. Stops at the end marker.
fn unpack(reader: impl Read, dst: &Path) -> io::Result<()> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(false);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(true);
    archive.set_preserve_mtime(true);

    let mut dirs = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let Some(name) = clean_name(&path)? else {
            continue;
        };
        if kind.is_dir() {
            dirs.push((name.clone(), entry.header().mtime()?));
        }
        if !entry.unpack_in(dst)? {
            return Err(refused(&path.to_string_lossy(), "the path leaves the context"));
        }
    }
    set_dir_times(dst, &dirs)
}

/// Set the mtime (and atime) of each dir in `dirs`, deepest first, after everything is
/// written: an entry written later bumps its parent's. Paths resolve inside `dst`, so a dir
/// a later entry replaced with a symlink can't point outside.
fn set_dir_times(dst: &Path, dirs: &[(PathBuf, u64)]) -> io::Result<()> {
    if dirs.is_empty() {
        return Ok(());
    }
    let root = open_trusted_dir(dst)?;
    for (path, mtime) in dirs.iter().rev() {
        let Some(path) = path.to_str() else { continue };
        let fd = match open_in_root(root.as_fd(), path) {
            Ok(fd) => fd,
            // Replaced by a later entry.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => continue,
            Err(e) => return Err(e),
        };
        let t = libc::timespec { tv_sec: (*mtime).min(i64::MAX as u64) as libc::time_t, tv_nsec: 0 };
        // SAFETY: `fd` is open and the array holds two valid timespecs.
        cvt(unsafe { libc::futimens(std::os::fd::AsRawFd::as_raw_fd(&fd), [t, t].as_ptr()) })?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
