//! In-root file operations for COPY, ADD and WORKDIR.
//!
//! tugd runs as root, and both the image and the build context are untrusted. So, as in volume
//! copy-up (see `fsat`):
//! - every path in an image or a context is resolved with `openat2(RESOLVE_IN_ROOT)` on a
//!   directory fd of its root, so symlinks and `..` never leave that root;
//! - trees are walked and written with `*at()` calls and single entry names, never following
//!   a symlink at the last component (`O_NOFOLLOW`, `AT_SYMLINK_NOFOLLOW`, and `O_EXCL`,
//!   `mkdirat`, `symlinkat` and `mknodat`, which all fail on an existing name);
//! - tugd's umask applies to every create, so each created entry is `fchmod`ed to its mode.
//!
//! Paths in the image are absolute and cleaned lexically (`..` stops at `/`) before they are
//! resolved, as Docker does.
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use tug_dockerfile::copypath::{Match, Target};
use tug_dockerfile::glob as pattern;

use crate::fsat::{
    MAX_DEPTH, context, copy_data, cvt, entries, file_type, fstat, is_root, lstat_at, open_at, open_beneath,
    open_in_root, open_in_root_with, open_trusted_dir, read_link_at, times,
};

/// The owner given to written entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

impl Owner {
    pub const ROOT: Owner = Owner { uid: 0, gid: 0 };
}

/// What a COPY writes, besides the data.
#[derive(Debug, Clone, Copy)]
pub struct CopyOpts {
    /// Of every written entry: `--chown`, or 0:0.
    pub owner: Owner,
    /// `--chmod`, for files, symlinks and FIFOs; directories keep the source's mode.
    pub chmod: Option<u32>,
    /// Copy extended attributes (`--from` sources only): `security.capability` and `user.*`.
    pub xattrs: bool,
}

/// What `sniff_archive` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Archive {
    /// A tar, plain or compressed with gzip or zstd.
    Tar,
    /// A compression ADD doesn't handle; the message says so.
    Unsupported(&'static str),
    NotArchive,
}

const UNSUPPORTED_COMPRESSION: &str = "ADD: bzip2 and xz archives are not supported yet; use COPY and RUN tar";
const XZ_MAGIC: [u8; 6] = [0xfd, b'7', b'z', b'X', b'Z', 0];

/// An error whose message is complete: `wrap` passes it on without a path in front.
#[derive(Debug)]
struct Plain(String);

impl std::fmt::Display for Plain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Plain {}

fn plain(msg: String) -> io::Error {
    io::Error::other(Plain(msg))
}

/// `context(path, e)`, except for cancellation and `plain` errors.
fn wrap(path: &str, e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::Interrupted || e.get_ref().is_some_and(|i| i.is::<Plain>()) {
        e
    } else {
        context(path, e)
    }
}

fn check(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(io::Error::new(io::ErrorKind::Interrupted, "build cancelled"))
    } else {
        Ok(())
    }
}

/// The components of `path`, cleaned lexically: no empty ones, no `.`, and `..` removes the
/// one before (stopping at the root).
fn parts(path: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for p in path.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            _ => out.push(p),
        }
    }
    out
}

fn join(parts: &[&str]) -> String {
    format!("/{}", parts.join("/"))
}

fn cname(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

fn is_missing(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
}

fn fchmod(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    // SAFETY: `fd` is open for the duration of the call.
    cvt(unsafe { libc::fchmod(fd.as_raw_fd(), mode & 0o7777) }).map(drop)
}

/// `fchown`, as root only: unprivileged (in tests) entries keep the caller's ids.
fn fchown(fd: BorrowedFd<'_>, owner: Owner) -> io::Result<()> {
    if !is_root() {
        return Ok(());
    }
    // SAFETY: `fd` is open for the duration of the call.
    cvt(unsafe { libc::fchown(fd.as_raw_fd(), owner.uid, owner.gid) }).map(drop)
}

fn futimens(fd: BorrowedFd<'_>, t: &[libc::timespec; 2]) -> io::Result<()> {
    // SAFETY: `fd` is open and `t` is two valid timespecs.
    cvt(unsafe { libc::futimens(fd.as_raw_fd(), t.as_ptr()) }).map(drop)
}

fn mkdirat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    // SAFETY: `dir` is open and `name` NUL-terminated for the call. Fails on an existing name,
    // a symlink included.
    cvt(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) }).map(drop)
}

fn open_dir_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    open_at(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// Create the FIFO `name` in `dir` and open it (without blocking) to set its metadata.
fn make_fifo(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is open and `name` NUL-terminated for the call. Fails on an existing name.
    cvt(unsafe { libc::mknodat(dir.as_raw_fd(), name.as_ptr(), libc::S_IFIFO | 0o600, 0) })?;
    open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)
}

fn make_symlink(
    dir: BorrowedFd<'_>,
    name: &CStr,
    target: &CStr,
    owner: Owner,
    t: &[libc::timespec; 2],
) -> io::Result<()> {
    // SAFETY: `target` and `name` are NUL-terminated and `dir` is open for the call. Fails on
    // an existing name; the target is stored, not followed.
    cvt(unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), name.as_ptr()) })?;
    if is_root() {
        // SAFETY: as above; AT_SYMLINK_NOFOLLOW changes the link itself.
        cvt(unsafe {
            libc::fchownat(dir.as_raw_fd(), name.as_ptr(), owner.uid, owner.gid, libc::AT_SYMLINK_NOFOLLOW)
        })?;
    }
    // SAFETY: as above, with two valid timespecs.
    cvt(unsafe { libc::utimensat(dir.as_raw_fd(), name.as_ptr(), t.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(())
}

/// Make room for an entry `name` of `dir` (whose path is `path`): nothing there is fine; a
/// directory where a directory goes is merged (`Ok(true)`); any other non-directory is
/// unlinked. A directory onto a non-directory, or the converse, is an error.
fn make_room(dir: BorrowedFd<'_>, name: &CStr, path: &str, is_dir: bool) -> io::Result<bool> {
    let st = match lstat_at(dir, name) {
        Ok(st) => st,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(false),
        Err(e) => return Err(e),
    };
    match (file_type(&st) == libc::S_IFDIR, is_dir) {
        (true, true) => Ok(true),
        (true, false) => Err(plain(format!("cannot overwrite directory {path} with non-directory"))),
        (false, true) => Err(plain(format!("cannot overwrite non-directory {path} with directory"))),
        (false, false) => {
            // SAFETY: `dir` is open and `name` NUL-terminated for the call. Removes the
            // entry itself, a symlink included, never what it points to.
            cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })?;
            Ok(false)
        }
    }
}

/// Open a tugd-made directory (the build's context or a mount point) as a root for the
/// functions here.
pub fn open_root(path: &Path) -> io::Result<OwnedFd> {
    open_trusted_dir(path)
}

/// The `stat` of `path` in `root`, following a final symlink (inside `root`) if `follow`;
/// `None` if it, or a directory on the way, doesn't exist.
pub fn stat_in_root(root: BorrowedFd<'_>, path: &str, follow: bool) -> io::Result<Option<libc::stat>> {
    let p = parts(path);
    let r = match p.split_last() {
        Some((name, parent)) if !follow => open_in_root_with(root, &join(parent), libc::O_PATH | libc::O_DIRECTORY)
            .and_then(|dir| lstat_at(dir.as_fd(), &cname(name)?)),
        _ => open_in_root_with(root, &join(&p), libc::O_PATH).and_then(|fd| fstat(fd.as_fd())),
    };
    match r {
        Ok(st) => Ok(Some(st)),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Open the regular file `path` of `root` for reading, following symlinks inside `root`.
/// Anything else is refused before it is opened for reading, so a FIFO can't block and a
/// device is never opened. `None` if it doesn't exist.
pub fn open_regular_in_root(root: BorrowedFd<'_>, path: &str) -> io::Result<Option<File>> {
    let path = join(&parts(path));
    let probe = match open_in_root_with(root, &path, libc::O_PATH) {
        Ok(fd) => fd,
        Err(e) if is_missing(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    let st = fstat(probe.as_fd())?;
    if file_type(&st) != libc::S_IFREG {
        return Err(plain(format!("{path}: not a regular file")));
    }
    // O_NONBLOCK: never hang on a FIFO swapped in since the check.
    let fd = open_in_root_with(root, &path, libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOCTTY)?;
    let now = fstat(fd.as_fd())?;
    if file_type(&now) != libc::S_IFREG || (now.st_dev, now.st_ino) != (st.st_dev, st.st_ino) {
        return Err(plain(format!("{path}: changed while being opened")));
    }
    Ok(Some(File::from(fd)))
}

/// The content of the regular file `path` of `root` (symlinks followed inside `root`), at most
/// `max` bytes; `None` if it doesn't exist. Anything but a regular file is an error.
pub fn read_in_root(root: BorrowedFd<'_>, path: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_regular_in_root(root, path)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(plain(format!("{}: larger than {max} bytes", join(&parts(path)))));
    }
    Ok(Some(bytes))
}

/// `mkdir -p` of the cleaned `parts` in `root`, symlinks on the way followed inside `root`.
/// Created directories get `mode` and `owner`; existing ones are left alone, but for their
/// times when `keep_times` (the entry created in them would change their mtime). Returns the
/// last directory.
fn mkdir_parts(root: BorrowedFd<'_>, parts: &[&str], mode: u32, owner: Owner, keep_times: bool) -> io::Result<OwnedFd> {
    let mut cur = open_in_root(root, "/")?;
    for i in 0..parts.len() {
        let prefix = join(&parts[..=i]);
        match open_in_root(root, &prefix) {
            Ok(fd) => {
                cur = fd;
                continue;
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {}
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => {
                return Err(plain(format!("cannot overwrite non-directory {prefix} with directory")));
            }
            Err(e) => return Err(wrap(&prefix, e)),
        }
        let name = cname(parts[i])?;
        let saved = if keep_times { Some(fstat(cur.as_fd())?) } else { None };
        // A dangling symlink at `name` makes this fail (EEXIST).
        mkdirat(cur.as_fd(), &name).map_err(|e| wrap(&prefix, e))?;
        let fd = open_dir_at(cur.as_fd(), &name).map_err(|e| wrap(&prefix, e))?;
        fchown(fd.as_fd(), owner)?;
        fchmod(fd.as_fd(), mode)?;
        if let Some(st) = saved {
            futimens(cur.as_fd(), &times(&st))?;
        }
        cur = fd;
    }
    Ok(cur)
}

/// `mkdir -p` of `path` in `root`: missing directories are created with `mode` and `owner`;
/// existing ones are untouched. Returns the directory.
pub fn mkdir_all(root: BorrowedFd<'_>, path: &str, mode: u32, owner: Owner) -> io::Result<OwnedFd> {
    mkdir_parts(root, &parts(path), mode, owner, false)
}

/// The init-layer rule: make each path that doesn't exist in `root` (an `lstat`, so a dangling
/// symlink exists), as a directory (0755) or an empty file (0644), with missing parents as
/// 0755 directories, all owned by root. Existing directories something is created in keep
/// their times.
pub fn ensure_runtime_paths(root: BorrowedFd<'_>, paths: &[(&str, bool)]) -> io::Result<()> {
    for &(path, is_dir) in paths {
        let p = parts(path);
        let Some((name, parent)) = p.split_last() else { continue };
        if stat_in_root(root, path, false).map_err(|e| wrap(path, e))?.is_some() {
            continue;
        }
        let dir = mkdir_parts(root, parent, 0o755, Owner::ROOT, true)?;
        let saved = fstat(dir.as_fd())?;
        let cn = cname(name)?;
        let fd = if is_dir {
            mkdirat(dir.as_fd(), &cn).map_err(|e| wrap(path, e))?;
            open_dir_at(dir.as_fd(), &cn)
        } else {
            open_at(dir.as_fd(), &cn, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)
        }
        .map_err(|e| wrap(path, e))?;
        fchown(fd.as_fd(), Owner::ROOT)?;
        fchmod(fd.as_fd(), if is_dir { 0o755 } else { 0o644 })?;
        futimens(dir.as_fd(), &times(&saved))?;
    }
    Ok(())
}

/// Whether a `--from` copy keeps an xattr: the rule of layers (`tug_image::layer`), so
/// `security.capability` and `user.*` only. Host-specific ones (`security.selinux`, POSIX
/// ACLs) and overlay's `trusted.overlay.*` stay behind.
fn keep_xattr(name: &[u8]) -> bool {
    name == b"security.capability" || name.starts_with(b"user.")
}

/// Copy the extended attributes of `from` that `keep_xattr` allows onto `to`.
fn copy_xattrs(from: BorrowedFd<'_>, to: BorrowedFd<'_>) -> io::Result<()> {
    let names = loop {
        // SAFETY: a null buffer of size 0 asks for the size only.
        let n = unsafe { libc::flistxattr(from.as_raw_fd(), std::ptr::null_mut(), 0) };
        if n < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENOTSUP) { Ok(()) } else { Err(e) };
        }
        let mut buf = vec![0u8; n as usize];
        // SAFETY: `buf` is writable for `buf.len()` bytes.
        let m = unsafe { libc::flistxattr(from.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if m >= 0 {
            buf.truncate(m as usize);
            break buf;
        }
        // ERANGE: the list grew since the size was asked for.
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ERANGE) {
            return Err(e);
        }
    };
    for name in names.split(|&b| b == 0).filter(|n| !n.is_empty()) {
        if !keep_xattr(name) {
            continue;
        }
        let cn = CString::new(name).map_err(|_| io::Error::other("xattr name contains NUL"))?;
        let value = loop {
            // SAFETY: as above.
            let n = unsafe { libc::fgetxattr(from.as_raw_fd(), cn.as_ptr(), std::ptr::null_mut(), 0) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u8; n as usize];
            // SAFETY: `buf` is writable for `buf.len()` bytes; `cn` is NUL-terminated.
            let m = unsafe { libc::fgetxattr(from.as_raw_fd(), cn.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if m >= 0 {
                buf.truncate(m as usize);
                break buf;
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ERANGE) {
                return Err(e);
            }
        };
        // SAFETY: `to` is open, `cn` NUL-terminated and `value` readable for its length.
        cvt(unsafe { libc::fsetxattr(to.as_raw_fd(), cn.as_ptr(), value.as_ptr().cast(), value.len(), 0) })
            .map_err(|e| context(&format!("setting xattr {}", cn.to_string_lossy()), e))?;
    }
    Ok(())
}

struct Copier<'a> {
    opts: &'a CopyOpts,
    cancel: &'a AtomicBool,
    warn: &'a mut dyn FnMut(String),
    /// The destination directory of a directory copy, and its path in the image.
    top: Option<(OwnedFd, String)>,
    /// Regular files with more than one link already copied: `(st_dev, st_ino)` to the path of
    /// the copy, relative to `top`.
    links: HashMap<(libc::dev_t, libc::ino_t), String>,
}

impl Copier<'_> {
    /// Owner, xattrs, mode (after chown, which clears set-id bits and capabilities), then times.
    fn apply(&self, fd: BorrowedFd<'_>, mode: u32, st: &libc::stat, xattrs: Option<BorrowedFd<'_>>) -> io::Result<()> {
        fchown(fd, self.opts.owner)?;
        if let Some(from) = xattrs
            && self.opts.xattrs
        {
            copy_xattrs(from, fd)?;
        }
        fchmod(fd, mode)?;
        futimens(fd, &times(st))
    }

    fn file_mode(&self, st: &libc::stat) -> u32 {
        self.opts.chmod.unwrap_or(st.st_mode & 0o7777)
    }

    /// Write the regular file `from` (stat `st`) as the new entry `name` of `dir`.
    fn write_file(&self, dir: BorrowedFd<'_>, name: &CStr, from: &File, st: &libc::stat) -> io::Result<()> {
        let to = File::from(open_at(dir, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?);
        let cancel = self.cancel;
        copy_data(from, &to, st.st_size as u64, &mut |_| check(cancel))?;
        self.apply(to.as_fd(), self.file_mode(st), st, Some(from.as_fd()))
    }

    fn write_fifo(&self, dir: BorrowedFd<'_>, name: &CStr, st: &libc::stat) -> io::Result<()> {
        let fd = make_fifo(dir, name)?;
        self.apply(fd.as_fd(), self.file_mode(st), st, None)
    }

    /// Copy the entries of the directory `src` into the directory `dst`, whose path relative to
    /// `top` is `rel`. `src_path` names `src` in warnings.
    fn copy_dir(
        &mut self,
        src: BorrowedFd<'_>,
        dst: BorrowedFd<'_>,
        src_path: &str,
        rel: &str,
        depth: usize,
    ) -> io::Result<()> {
        let mut names = entries(src).map_err(|e| wrap(src_path, e))?;
        names.sort();
        for name in names {
            check(self.cancel)?;
            let n = name.to_str().map_err(|_| plain(format!("{src_path}: a name is not UTF-8")))?;
            let src_path = if src_path.is_empty() { n.to_string() } else { format!("{src_path}/{n}") };
            let rel = if rel.is_empty() { n.to_string() } else { format!("{rel}/{n}") };
            let top = self.top.as_ref().map_or("", |(_, p)| p.as_str());
            let dst_path = format!("{}/{rel}", top.trim_end_matches('/'));
            self.copy_entry(src, dst, &name, &src_path, &dst_path, &rel, depth).map_err(|e| wrap(&dst_path, e))?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_entry(
        &mut self,
        src: BorrowedFd<'_>,
        dst: BorrowedFd<'_>,
        name: &CStr,
        src_path: &str,
        dst_path: &str,
        rel: &str,
        depth: usize,
    ) -> io::Result<()> {
        let st = lstat_at(src, name)?;
        match file_type(&st) {
            libc::S_IFDIR => {
                if depth >= MAX_DEPTH {
                    return Err(plain(format!("{src_path}: directories nested more than {MAX_DEPTH} deep")));
                }
                let s = open_dir_at(src, name)?;
                // What was opened, which O_NOFOLLOW | O_DIRECTORY made a real directory.
                let st = fstat(s.as_fd())?;
                if make_room(dst, name, dst_path, true)? {
                    // An existing directory keeps its metadata.
                    let d = open_dir_at(dst, name)?;
                    return self.copy_dir(s.as_fd(), d.as_fd(), src_path, rel, depth + 1);
                }
                mkdirat(dst, name)?;
                let d = open_dir_at(dst, name)?;
                self.copy_dir(s.as_fd(), d.as_fd(), src_path, rel, depth + 1)?;
                // Last: the mode may forbid writing, and the copy changed the mtime.
                self.apply(d.as_fd(), st.st_mode & 0o7777, &st, Some(s.as_fd()))
            }
            libc::S_IFREG => {
                // O_NONBLOCK: never hang on a FIFO swapped in since the stat.
                let s = open_at(src, name, libc::O_RDONLY | libc::O_NOCTTY | libc::O_NONBLOCK, 0)?;
                let st = fstat(s.as_fd())?;
                if file_type(&st) != libc::S_IFREG {
                    return Err(io::Error::other("changed type during the copy"));
                }
                make_room(dst, name, dst_path, false)?;
                let key = (st.st_dev, st.st_ino);
                if st.st_nlink > 1
                    && let Some(first) = self.links.get(&key)
                    && let Some((top, _)) = &self.top
                {
                    // Another name of a file already copied: link to the copy. Its directory
                    // is reached from `top` without crossing a symlink; the link itself is not
                    // followed (no AT_SYMLINK_FOLLOW). Fails on an existing name.
                    let (parent, first_name) = first.rsplit_once('/').unwrap_or(("", first));
                    let p = open_beneath(top.as_fd(), parent, libc::O_PATH | libc::O_DIRECTORY)?;
                    let first_name = cname(first_name)?;
                    // SAFETY: both fds are open and both names NUL-terminated for the call.
                    cvt(unsafe {
                        libc::linkat(p.as_raw_fd(), first_name.as_ptr(), dst.as_raw_fd(), name.as_ptr(), 0)
                    })?;
                    return Ok(());
                }
                self.write_file(dst, name, &File::from(s), &st)?;
                if st.st_nlink > 1 {
                    self.links.insert(key, rel.to_string());
                }
                Ok(())
            }
            libc::S_IFLNK => {
                let target = read_link_at(src, name)?;
                make_room(dst, name, dst_path, false)?;
                make_symlink(dst, name, &target, self.opts.owner, &times(&st))
            }
            libc::S_IFIFO => {
                make_room(dst, name, dst_path, false)?;
                self.write_fifo(dst, name, &st)
            }
            _ => {
                (self.warn)(format!("skipping {src_path}: device nodes and sockets are not copied"));
                Ok(())
            }
        }
    }
}

/// Copy the source `src` (relative to `src_root`; `""` is the root) to `target` in `dst_root`,
/// as COPY does. Symlinks in `src` are followed inside `src_root`; symlinks inside a copied
/// directory are copied as symlinks. A cancelled copy fails with `ErrorKind::Interrupted`.
/// `Target::Extract` is for `extract`, and is refused here.
pub fn copy_into(
    src_root: BorrowedFd<'_>,
    src: &str,
    dst_root: BorrowedFd<'_>,
    target: &Target,
    opts: &CopyOpts,
    cancel: &AtomicBool,
    warn: &mut dyn FnMut(String),
) -> io::Result<()> {
    check(cancel)?;
    let src_path = join(&parts(src));
    let src_name = src_path.trim_start_matches('/');
    let probe = open_in_root_with(src_root, &src_path, libc::O_PATH).map_err(|e| wrap(&format!("stat {src}"), e))?;
    let st = fstat(probe.as_fd())?;
    let mut copier = Copier { opts, cancel, warn, top: None, links: HashMap::new() };
    match target {
        Target::Extract(_) => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "an archive to extract is for fsops::extract"))
        }
        Target::DirContents(dest) => {
            if file_type(&st) != libc::S_IFDIR {
                return Err(plain(format!("{src}: not a directory")));
            }
            let s = open_in_root(src_root, &src_path).map_err(|e| wrap(src, e))?;
            let now = fstat(s.as_fd())?;
            if (now.st_dev, now.st_ino) != (st.st_dev, st.st_ino) {
                return Err(plain(format!("{src}: changed during the copy")));
            }
            let dp = parts(dest);
            let d = mkdir_parts(dst_root, &dp, 0o755, opts.owner, false)?;
            copier.top = Some((d.try_clone()?, join(&dp)));
            copier.copy_dir(s.as_fd(), d.as_fd(), src_name, "", 0)
        }
        Target::File(dest) => {
            let dp = parts(dest);
            let dst_path = join(&dp);
            let Some((name, parent)) = dp.split_last() else {
                return Err(plain("cannot overwrite directory / with non-directory".to_string()));
            };
            let d = mkdir_parts(dst_root, parent, 0o755, opts.owner, false)?;
            let name = cname(name)?;
            match file_type(&st) {
                libc::S_IFREG => {
                    let from = open_regular_in_root(src_root, &src_path)?
                        .ok_or_else(|| plain(format!("{src}: removed during the copy")))?;
                    let st = fstat(from.as_fd())?;
                    make_room(d.as_fd(), &name, &dst_path, false)?;
                    copier.write_file(d.as_fd(), &name, &from, &st).map_err(|e| wrap(&dst_path, e))
                }
                libc::S_IFIFO => {
                    make_room(d.as_fd(), &name, &dst_path, false)?;
                    copier.write_fifo(d.as_fd(), &name, &st).map_err(|e| wrap(&dst_path, e))
                }
                libc::S_IFDIR => Err(plain(format!("{src}: is a directory"))),
                _ => {
                    (copier.warn)(format!("skipping {src_name}: device nodes and sockets are not copied"));
                    Ok(())
                }
            }
        }
    }
}

/// The matches of the cleaned source `pattern` in `src_root`, sorted by path. Without
/// wildcards it is the path itself, if it exists (symlinks followed inside `src_root`); with
/// them, the walk starts at the pattern's literal directory prefix, and no match is no error.
/// A cancelled walk fails with `ErrorKind::Interrupted`.
pub fn glob(src_root: BorrowedFd<'_>, pattern: &str, cancel: &AtomicBool) -> io::Result<Vec<Match>> {
    check(cancel)?;
    let pattern = pattern.trim_start_matches('/');
    if !pattern::has_wildcard(pattern) {
        return Ok(match stat_in_root(src_root, pattern, true)? {
            Some(st) => vec![make_match(src_root, pattern.to_string(), &st)?],
            None => Vec::new(),
        });
    }
    let segs: Vec<&str> = pattern.split('/').collect();
    let prefix = pattern::literal_prefix(pattern).trim_start_matches('/');
    let start = if prefix.is_empty() { 0 } else { prefix.split('/').count() };
    let dir = match open_in_root(src_root, prefix) {
        Ok(fd) => fd,
        Err(e) if is_missing(&e) => return Ok(Vec::new()),
        Err(e) => return Err(wrap(prefix, e)),
    };
    let mut out = Vec::new();
    walk_glob(src_root, dir.as_fd(), prefix, &segs, start, cancel, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk_glob(
    root: BorrowedFd<'_>,
    dir: BorrowedFd<'_>,
    rel: &str,
    segs: &[&str],
    i: usize,
    cancel: &AtomicBool,
    out: &mut Vec<Match>,
) -> io::Result<()> {
    let bad = |_| io::Error::new(io::ErrorKind::InvalidInput, "syntax error in pattern");
    for name in entries(dir).map_err(|e| wrap(rel, e))? {
        check(cancel)?;
        // A name that isn't UTF-8 can't be written in a Dockerfile either.
        let Ok(name) = name.to_str() else { continue };
        if !pattern::matches(segs[i], name).map_err(bad)? {
            continue;
        }
        let path = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
        if i + 1 == segs.len() {
            let st = match stat_in_root(root, &path, true)? {
                Some(st) => st,
                // A dangling symlink: copying it fails with a clear error.
                None => {
                    out.push(Match { path, is_dir: false, archive: false });
                    continue;
                }
            };
            out.push(make_match(root, path, &st)?);
        } else {
            match open_in_root(root, &path) {
                Ok(sub) => walk_glob(root, sub.as_fd(), &path, segs, i + 1, cancel, out)?,
                Err(e) if is_missing(&e) => {}
                Err(e) => return Err(wrap(&path, e)),
            }
        }
    }
    Ok(())
}

fn make_match(root: BorrowedFd<'_>, path: String, st: &libc::stat) -> io::Result<Match> {
    let is_dir = file_type(st) == libc::S_IFDIR;
    let archive = file_type(st) == libc::S_IFREG
        && match open_regular_in_root(root, &path)? {
            Some(f) => sniff_archive(&f)? == Archive::Tar,
            None => false,
        };
    Ok(Match { path, is_dir, archive })
}

/// Reads a file from an offset with `pread`, leaving the file position alone.
struct ReadAt<'a> {
    file: &'a File,
    off: u64,
}

impl Read for ReadAt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read_at(buf, self.off)?;
        self.off += n as u64;
        Ok(n)
    }
}

/// Fill `buf` as far as `r` goes; the count read.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

/// Whether `block` is a tar header: its checksum field holds the sum of its bytes, the field
/// itself counted as spaces (unsigned, or signed as some old tars did).
fn is_tar_header(block: &[u8; 512]) -> bool {
    let field = &block[148..156];
    let digits: Vec<u8> = field.iter().copied().filter(|b| !matches!(b, 0 | b' ')).collect();
    if digits.is_empty() || !digits.iter().all(|b| (b'0'..=b'7').contains(b)) {
        return false;
    }
    let Ok(want) = std::str::from_utf8(&digits).map_err(drop).and_then(|s| i64::from_str_radix(s, 8).map_err(drop))
    else {
        return false;
    };
    let (mut unsigned, mut signed) = (0i64, 0i64);
    for (i, &b) in block.iter().enumerate() {
        let b = if (148..156).contains(&i) { b' ' } else { b };
        unsigned += i64::from(b);
        signed += i64::from(b as i8);
    }
    want == unsigned || want == signed
}

/// Whether `file` is a tar (plain, gzip or zstd), by content. Reads with `pread`, so the file
/// position is unchanged.
pub fn sniff_archive(file: &File) -> io::Result<Archive> {
    let mut head = [0u8; 6];
    let n = read_full(&mut ReadAt { file, off: 0 }, &mut head)?;
    let head = &head[..n];
    if (head.len() >= 4 && head.starts_with(b"BZh") && (b'1'..=b'9').contains(&head[3])) || head == XZ_MAGIC {
        return Ok(Archive::Unsupported(UNSUPPORTED_COMPRESSION));
    }
    let Ok(mut reader) = tug_image::unpack::decompressed(ReadAt { file, off: 0 }) else {
        return Ok(Archive::NotArchive);
    };
    let mut block = [0u8; 512];
    match read_full(&mut reader, &mut block) {
        Ok(512) if is_tar_header(&block) => Ok(Archive::Tar),
        // Short, not a tar, or a decompression error: not an archive.
        _ => Ok(Archive::NotArchive),
    }
}

/// The cleaned components of an archive entry name; `..` and absolute names are errors.
fn entry_parts(raw: &[u8]) -> io::Result<Vec<&str>> {
    let name = std::str::from_utf8(raw).map_err(|_| plain("ADD: an archive entry name is not UTF-8".to_string()))?;
    if name.starts_with('/') {
        return Err(plain(format!("ADD: archive entry {name} has an absolute name")));
    }
    let mut out = Vec::new();
    for p in name.split('/') {
        match p {
            "" | "." => {}
            ".." => return Err(plain(format!("ADD: archive entry {name} has a .. component"))),
            _ => out.push(p),
        }
    }
    Ok(out)
}

/// A numeric header field: an empty one (all NULs or spaces) is 0, as Go's archive/tar reads it.
fn numeric(parsed: io::Result<u64>, raw: &[u8]) -> io::Result<u64> {
    match parsed {
        Err(_) if raw.iter().all(|&b| b == 0 || b == b' ') => Ok(0),
        r => r,
    }
}

/// Unpack the tar `reader` (already decompressed) into `dest` of `dst_root`, creating `dest`.
/// Each entry's parent is resolved inside `dst_root`, so a symlink in the archive can't lead
/// outside it. Device nodes are skipped; `.wh.` names are ordinary files; hard links must
/// name an entry under `dest`. Modes, mtimes and the archive's ids are kept, unless `owner`
/// (`--chown`) replaces the ids. A cancelled extraction fails with `ErrorKind::Interrupted`.
pub fn extract(
    reader: impl Read,
    dst_root: BorrowedFd<'_>,
    dest: &str,
    owner: Option<Owner>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    let dp = parts(dest);
    let parent_owner = owner.unwrap_or(Owner::ROOT);
    mkdir_parts(dst_root, &dp, 0o755, parent_owner, false)?;
    let mut archive = tar::Archive::new(reader);
    // Directory mtimes are set at the end, once nothing more is written in them.
    let mut dirs: Vec<(String, i64)> = Vec::new();
    for entry in archive.entries()? {
        check(cancel)?;
        let mut entry = entry?;
        let raw = entry.path_bytes().into_owned();
        let rel = entry_parts(&raw)?;
        if rel.is_empty() {
            continue;
        }
        let full: Vec<&str> = dp.iter().copied().chain(rel.iter().copied()).collect();
        let path = join(&full);
        let header = entry.header();
        let kind = header.entry_type();
        let old = header.as_old();
        let mode = numeric(header.mode().map(u64::from), &old.mode)? as u32 & 0o7777;
        let mtime = numeric(header.mtime(), &old.mtime)? as i64;
        let ids = match owner {
            Some(o) => o,
            None => {
                let id = |v: u64| u32::try_from(v).map_err(|_| plain(format!("ADD: {path}: id {v} out of range")));
                Owner { uid: id(numeric(header.uid(), &old.uid)?)?, gid: id(numeric(header.gid(), &old.gid)?)? }
            }
        };
        let t = [libc::timespec { tv_sec: mtime as _, tv_nsec: 0 }, libc::timespec { tv_sec: mtime as _, tv_nsec: 0 }];
        let link = entry.link_name_bytes().map(|l| l.into_owned());
        let Some((name, parent)) = full.split_last() else { continue };
        let result = (|| {
            let dir = mkdir_parts(dst_root, parent, 0o755, parent_owner, false)?;
            let dir = dir.as_fd();
            let cn = cname(name)?;
            use tar::EntryType as E;
            match kind {
                E::Directory => {
                    if !make_room(dir, &cn, &path, true)? {
                        mkdirat(dir, &cn)?;
                    }
                    let fd = open_dir_at(dir, &cn)?;
                    fchown(fd.as_fd(), ids)?;
                    fchmod(fd.as_fd(), mode)?;
                    dirs.push((path.clone(), mtime));
                }
                E::Regular | E::Continuous | E::GNUSparse => {
                    make_room(dir, &cn, &path, false)?;
                    let fd = open_at(dir, &cn, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
                    let mut to = File::from(fd);
                    let mut buf = vec![0u8; 128 << 10];
                    loop {
                        check(cancel)?;
                        let n = entry.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        to.write_all(&buf[..n])?;
                    }
                    fchown(to.as_fd(), ids)?;
                    fchmod(to.as_fd(), mode)?;
                    futimens(to.as_fd(), &t)?;
                }
                E::Symlink => {
                    let target = link.ok_or_else(|| plain(format!("ADD: symlink {path} has no target")))?;
                    let target = CString::new(target).map_err(|_| io::Error::other("symlink target contains NUL"))?;
                    make_room(dir, &cn, &path, false)?;
                    make_symlink(dir, &cn, &target, ids, &t)?;
                }
                E::Link => {
                    let target = link.ok_or_else(|| plain(format!("ADD: hard link {path} has no target")))?;
                    let trel = entry_parts(&target)?;
                    let tfull: Vec<&str> = dp.iter().copied().chain(trel.iter().copied()).collect();
                    let Some((tname, tparent)) = tfull.split_last().filter(|_| !trel.is_empty()) else {
                        return Err(plain(format!("ADD: hard link {path} points at the destination itself")));
                    };
                    let tdir = open_in_root_with(dst_root, &join(tparent), libc::O_PATH | libc::O_DIRECTORY)?;
                    let tname = cname(tname)?;
                    make_room(dir, &cn, &path, false)?;
                    // SAFETY: both fds are open and both names NUL-terminated for the call. The
                    // target is not followed if it is a symlink (no AT_SYMLINK_FOLLOW).
                    cvt(unsafe { libc::linkat(tdir.as_raw_fd(), tname.as_ptr(), dir.as_raw_fd(), cn.as_ptr(), 0) })?;
                }
                E::Fifo => {
                    make_room(dir, &cn, &path, false)?;
                    let fd = make_fifo(dir, &cn)?;
                    fchown(fd.as_fd(), ids)?;
                    fchmod(fd.as_fd(), mode)?;
                    futimens(fd.as_fd(), &t)?;
                }
                // Device nodes, and anything else.
                _ => {}
            }
            Ok(())
        })();
        result.map_err(|e| wrap(&path, e))?;
    }
    for (path, mtime) in dirs.iter().rev() {
        let fd = match open_in_root(dst_root, path) {
            Ok(fd) => fd,
            // Replaced by a later entry.
            Err(e) if is_missing(&e) => continue,
            Err(e) => return Err(wrap(path, e)),
        };
        let t =
            [libc::timespec { tv_sec: *mtime as _, tv_nsec: 0 }, libc::timespec { tv_sec: *mtime as _, tv_nsec: 0 }];
        futimens(fd.as_fd(), &t).map_err(|e| wrap(path, e))?;
    }
    Ok(())
}

/// `--chown=user[:group]`, names or numbers. Names are looked up in the destination's
/// `/etc/passwd` and `/etc/group` text. Without a group, a user name takes the group of the
/// same name, and a numeric uid the gid of the same number.
pub fn parse_chown(spec: &str, passwd: Option<&str>, group: Option<&str>) -> Result<Owner, String> {
    let (user, grp) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let id = |s: &str| s.parse::<u32>().ok().filter(|&v| v != u32::MAX);
    let is_number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if user.is_empty() {
        return Err(format!("invalid --chown value {spec}"));
    }
    let users = tug_runtime::user::parse_passwd(passwd.unwrap_or_default());
    let groups = tug_runtime::user::parse_group(group.unwrap_or_default());
    let find_group = |g: &str| {
        groups
            .iter()
            .find(|e| e.name == g)
            .map(|e| e.gid)
            .ok_or_else(|| format!("unable to find group {g}: no matching entries in group file"))
    };
    let uid = if is_number(user) {
        id(user).ok_or_else(|| format!("invalid --chown value {spec}"))?
    } else {
        users
            .iter()
            .find(|e| e.name == user)
            .map(|e| e.uid)
            .ok_or_else(|| format!("unable to find user {user}: no matching entries in passwd file"))?
    };
    let gid = match grp.filter(|g| !g.is_empty()) {
        Some(g) if is_number(g) => id(g).ok_or_else(|| format!("invalid --chown value {spec}"))?,
        Some(g) => find_group(g)?,
        None if is_number(user) => uid,
        None => find_group(user)?,
    };
    Ok(Owner { uid, gid })
}

/// `--chmod`: octal only, at most 0o7777.
pub fn parse_chmod(spec: &str) -> Result<u32, String> {
    let err = || "invalid --chmod value".to_string();
    if spec.is_empty() || !spec.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(err());
    }
    u32::from_str_radix(spec, 8).ok().filter(|&m| m <= 0o7777).ok_or_else(err)
}

#[cfg(test)]
mod tests;
