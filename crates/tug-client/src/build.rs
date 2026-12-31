//! The CLI's side of `POST /v1/build`: reading `.dockerignore`, walking the context directory and
//! streaming the request body (length, [`BuildRequest`] JSON, context tar).
//!
//! The walk never follows a symlink below the context root: symlinks are sent as symlinks.
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use futures::stream::{self, BoxStream};
use futures::{StreamExt, TryStreamExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tug_api::build::BuildRequest;
use tug_dockerfile::ignore::Ignore;

/// The size of the tar chunks handed to the request body.
const CHUNK: usize = 64 * 1024;

/// What [`walk`] found: what goes into the context tar.
#[derive(Debug)]
pub struct Context {
    /// The context directory, with symlinks resolved.
    pub root: PathBuf,
    /// In tar order: sorted, and a directory before what it holds.
    pub entries: Vec<Entry>,
    /// One per file left out because of its type.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the root, `/`-separated.
    pub path: String,
    pub kind: EntryKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    /// Another name of the earlier entry at this path.
    HardLink(String),
}

/// The ignore patterns of a build: `<dockerfile>.dockerignore` if there is one, as BuildKit has it,
/// else `<root>/.dockerignore`, else none.
pub fn read_ignore(root: &Path, dockerfile: &Path) -> io::Result<Ignore> {
    let mut own = OsString::from(dockerfile);
    own.push(".dockerignore");
    for path in [PathBuf::from(own), root.join(".dockerignore")] {
        match fs::read_to_string(&path) {
            Ok(text) => {
                return Ignore::parse(&text)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display())));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(context_error(&path, e)),
        }
    }
    Ok(Ignore::default())
}

/// List the context under `root`, leaving out what `ignore` excludes. Every file to be sent is
/// opened once, so an unreadable one fails here, before the upload starts.
pub fn walk(root: &Path, ignore: &Ignore) -> io::Result<Context> {
    let root = fs::canonicalize(root).map_err(|e| context_error(root, e))?;
    let mut walker =
        Walker { ignore, entries: Vec::new(), warnings: Vec::new(), pending: Vec::new(), inodes: HashMap::new() };
    walker.dir(&root, "")?;
    let Walker { entries, warnings, .. } = walker;
    Ok(Context { root, entries, warnings })
}

struct Walker<'a> {
    ignore: &'a Ignore,
    entries: Vec<Entry>,
    warnings: Vec<String>,
    /// Excluded directories being walked: each is sent only if something below it is.
    pending: Vec<String>,
    /// The first path of each file that has more than one name.
    inodes: HashMap<(u64, u64), String>,
}

impl Walker<'_> {
    fn dir(&mut self, dir: &Path, prefix: &str) -> io::Result<()> {
        let mut names = fs::read_dir(dir)
            .and_then(|read| read.map(|e| e.map(|e| e.file_name())).collect::<io::Result<Vec<_>>>())
            .map_err(|e| context_error(dir, e))?;
        names.sort();
        for name in names {
            self.entry(&dir.join(&name), prefix, &name)?;
        }
        Ok(())
    }

    fn entry(&mut self, path: &Path, prefix: &str, name: &std::ffi::OsStr) -> io::Result<()> {
        let rel = format!("{prefix}{}", name.to_string_lossy());
        let excluded = self.ignore.excluded(&rel);
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(_) if excluded => return Ok(()),
            Err(e) => return Err(context_error(path, e)),
        };
        let kind = meta.file_type();
        if excluded && !(kind.is_dir() && self.ignore.may_include_under(&rel)) {
            return Ok(());
        }
        if name.to_str().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("error checking context: file name is not valid UTF-8: '{}'", path.display()),
            ));
        }

        if kind.is_dir() {
            if excluded {
                self.pending.push(rel.clone());
            } else {
                self.push(rel.clone(), EntryKind::Dir);
            }
            self.dir(path, &format!("{rel}/"))?;
            if self.pending.last() == Some(&rel) {
                self.pending.pop();
            }
        } else if kind.is_symlink() {
            self.push(rel, EntryKind::Symlink);
        } else if kind.is_file() {
            let id = (meta.dev(), meta.ino());
            if let Some(first) = self.inodes.get(&id) {
                let first = first.clone();
                self.push(rel, EntryKind::HardLink(first));
            } else {
                open_file(path).map_err(|e| context_error(path, e))?;
                if meta.nlink() > 1 {
                    self.inodes.insert(id, rel.clone());
                }
                self.push(rel, EntryKind::File);
            }
        } else {
            self.warnings.push(format!("skipping {rel}: sockets, FIFOs and device files are not sent"));
        }
        Ok(())
    }

    fn push(&mut self, path: String, kind: EntryKind) {
        self.entries.extend(self.pending.drain(..).map(|path| Entry { path, kind: EntryKind::Dir }));
        self.entries.push(Entry { path, kind });
    }
}

/// Neither follows a symlink nor waits on a FIFO, should the file have been replaced by one.
fn open_file(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
}

fn context_error(path: &Path, e: io::Error) -> io::Error {
    let message = if e.kind() == io::ErrorKind::PermissionDenied {
        format!("error checking context: no permission to read from '{}'", path.display())
    } else {
        format!("error checking context: '{}': {e}", path.display())
    };
    io::Error::new(e.kind(), message)
}

/// The request body for `req` and `ctx`, and a count of the context tar's bytes handed out so far.
/// The tar is written on a blocking thread as the body is read, which needs a tokio runtime.
pub fn body(req: &BuildRequest, ctx: Context) -> (BoxStream<'static, Result<Bytes, io::Error>>, Arc<AtomicU64>) {
    let sent = Arc::new(AtomicU64::new(0));
    let count = sent.clone();
    // Lazy, so that nothing runs before the body is read.
    let tar = stream::once(async move { tar_stream(ctx) }).flatten().inspect_ok(move |chunk| {
        count.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    });
    (stream::iter([frame(req)]).chain(tar).boxed(), sent)
}

/// The length and JSON that precede the tar.
fn frame(req: &BuildRequest) -> io::Result<Bytes> {
    let json = serde_json::to_vec(req)?;
    let len = u32::try_from(json.len()).map_err(|_| io::Error::other("the build request is too large"))?;
    Ok([&len.to_be_bytes()[..], &json].concat().into())
}

type Chunk = io::Result<Bytes>;

fn tar_stream(ctx: Context) -> BoxStream<'static, Chunk> {
    let (tx, rx) = mpsc::channel(4);
    let task = tokio::task::spawn_blocking(move || {
        let mut out = ChannelWriter { tx, buf: Vec::with_capacity(CHUNK) };
        if let Err(e) = write_tar(&ctx, &mut out) {
            // If the receiver is gone, nobody is waiting for the error either.
            let _ = out.tx.blocking_send(Err(e));
        }
    });
    stream::unfold((rx, Some(task)), next_chunk).boxed()
}

/// A closed channel ends the tar only if the writer did not panic: a cut-off body must not look whole.
async fn next_chunk(
    (mut rx, mut task): (mpsc::Receiver<Chunk>, Option<JoinHandle<()>>),
) -> Option<(Chunk, (mpsc::Receiver<Chunk>, Option<JoinHandle<()>>))> {
    if let Some(chunk) = rx.recv().await {
        return Some((chunk, (rx, task)));
    }
    let e = task.take()?.await.err()?;
    Some((Err(io::Error::other(format!("packing the build context failed: {e}"))), (rx, task)))
}

/// The blocking end of the body: what is written here comes out of the stream in chunks.
struct ChannelWriter {
    tx: mpsc::Sender<Chunk>,
    buf: Vec<u8>,
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(CHUNK - self.buf.len());
        self.buf.extend_from_slice(&data[..n]);
        if self.buf.len() == CHUNK {
            self.flush()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(CHUNK));
        self.tx.blocking_send(Ok(chunk.into())).map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

fn write_tar(ctx: &Context, out: &mut ChannelWriter) -> io::Result<()> {
    let mut tar = tar::Builder::new(out);
    for entry in &ctx.entries {
        let path = ctx.root.join(&entry.path);
        append(&mut tar, entry, &path).map_err(|e| context_error(&path, e))?;
    }
    tar.into_inner()?.flush()
}

fn append<W: Write>(tar: &mut tar::Builder<W>, entry: &Entry, path: &Path) -> io::Result<()> {
    let changed = || io::Error::other("the file changed while the context was being sent");
    match &entry.kind {
        EntryKind::File => {
            let file = open_file(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(changed());
            }
            let mut head = header(tar::EntryType::Regular, &meta);
            head.set_size(meta.len());
            tar.append_data(&mut head, &entry.path, Exact { inner: file, left: meta.len() })
        }
        EntryKind::Dir => {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() {
                return Err(changed());
            }
            tar.append_data(&mut header(tar::EntryType::Directory, &meta), &entry.path, io::empty())
        }
        EntryKind::Symlink => {
            let meta = fs::symlink_metadata(path)?;
            let target = fs::read_link(path)?;
            let mut head = header(tar::EntryType::Symlink, &meta);
            let bytes = target.as_os_str().as_bytes();
            // `append_link` tidies the target (`./a` to `a`), so one that fits the header is set as is.
            if bytes.len() <= head.as_old().linkname.len() {
                head.set_link_name_literal(bytes)?;
                tar.append_data(&mut head, &entry.path, io::empty())
            } else {
                tar.append_link(&mut head, &entry.path, &target)
            }
        }
        EntryKind::HardLink(first) => {
            let meta = fs::symlink_metadata(path)?;
            tar.append_link(&mut header(tar::EntryType::Link, &meta), &entry.path, first)
        }
    }
}

/// Owned by 0:0, with no names; the file's mode and mtime.
fn header(kind: tar::EntryType, meta: &Metadata) -> tar::Header {
    let mut head = tar::Header::new_gnu();
    head.set_entry_type(kind);
    head.set_mode(meta.mode() & 0o7777);
    head.set_mtime(u64::try_from(meta.mtime()).unwrap_or(0));
    head.set_uid(0);
    head.set_gid(0);
    head.set_size(0);
    head
}

/// Reads exactly the size in the header: more would corrupt the archive, and so would less.
struct Exact {
    inner: File,
    left: u64,
}

impl Read for Exact {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = usize::try_from(self.left).map_or(buf.len(), |left| left.min(buf.len()));
        let n = self.inner.read(&mut buf[..max])?;
        if n == 0 && max > 0 {
            return Err(io::Error::other("the file shrank while the context was being sent"));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests;
