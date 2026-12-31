//! Copy-up: the one-time copy of an image directory into a new volume, at the first start
//! of a container that mounts it.
//!
//! tugd runs as root and the image content is untrusted, so nothing here builds a path from
//! image content:
//! - the destination is opened with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS |
//!   RESOLVE_NO_XDEV)` on a directory fd of the merged rootfs, so `..` and symlinks (absolute
//!   or relative) resolve inside the rootfs, as they would for the container;
//! - the tree is walked with `*at()` calls on directory fds and single entry names from
//!   `readdir`. Every open uses `O_NOFOLLOW`, every stat `AT_SYMLINK_NOFOLLOW`, and the
//!   metadata copied is that of the fd actually opened, so an entry swapped for a symlink
//!   mid-copy is either refused or copied as a symlink, never followed;
//! - entries are created in a fresh temporary directory next to `_data` with `O_EXCL` /
//!   `mkdirat` / `symlinkat` (all fail on an existing name), then the whole directory is
//!   renamed over the empty `_data`. An error removes the temporary directory, so a volume is
//!   never left half copied.
//!
//! Nor can the image make the copy much bigger than its own content: hard-linked files are
//! linked again in the copy (`linkat` inside the temporary tree, which is ours and holds no
//! symlink on the way), only the data regions of sparse files are written, and the bytes
//! written are bounded by the free space of the volumes filesystem, minus a reserve.
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use tug_api::ApiError;

use super::VolumeStore;

/// Deepest directory nesting copied; deeper trees fail the copy (and bound the fds held).
pub const MAX_DEPTH: usize = 128;
/// The temporary directory, inside the volume's own directory, next to `_data`.
const TEMP_NAME: &str = ".copyup.tmp";
/// Least space a copy-up leaves free on the volumes filesystem: this, or 5% of it if more.
const MIN_RESERVE: u64 = 256 << 20;
/// Buffer for copying file data.
const CHUNK: usize = 128 << 10;

/// Serializes `populate`, so two containers starting with the same new volume don't both
/// copy into it.
static POPULATE: Mutex<()> = Mutex::new(());

/// What `copy_up` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The image directory was copied into `_data` (also when it was empty: `_data` then
    /// only took its mode, owner and times).
    Copied,
    /// `_data` already had content; it was left alone.
    NotEmpty,
    /// The destination does not exist in the image.
    NoSource,
    /// The destination (or a path component) is not a directory in the image.
    NotADirectory,
}

/// Copy-up for volume `name` mounted at `destination` of the mounted rootfs `rootfs`, unless
/// already done in the volume's life; then record that it was done.
pub fn populate(store: &VolumeStore, name: &str, rootfs: &Path, destination: &str) -> Result<(), ApiError> {
    // The usual case, without waiting on another volume's copy.
    if store.get(name)?.populated {
        return Ok(());
    }
    let _lock = POPULATE.lock().unwrap_or_else(PoisonError::into_inner);
    if store.get(name)?.populated {
        return Ok(());
    }
    let outcome = copy_up(rootfs, destination, &store.data_path(name))
        .map_err(|e| ApiError::internal(format!("copying {destination} from the image into volume {name}: {e}")))?;
    tracing::debug!("volume {name}: copy-up of {destination}: {outcome:?}");
    store.mark_populated(name)
}

/// Copy the directory at `destination` inside `rootfs` into the empty directory `data`.
pub fn copy_up(rootfs: &Path, destination: &str, data: &Path) -> io::Result<Outcome> {
    copy_up_limited(rootfs, destination, data, None)
}

/// `copy_up`, with `limit` (in tests) replacing the budget taken from the free space.
fn copy_up_limited(rootfs: &Path, destination: &str, data: &Path, limit: Option<u64>) -> io::Result<Outcome> {
    if fs::read_dir(data)?.next().transpose()?.is_some() {
        return Ok(Outcome::NotEmpty);
    }
    let root = open_trusted_dir(rootfs)?;
    let src = match open_in_root(root.as_fd(), destination) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(Outcome::NoSource),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(Outcome::NotADirectory),
        Err(e) => return Err(context(&format!("opening {destination} in the image"), e)),
    };
    let top = fstat(src.as_fd())?;

    let parent = data.parent().ok_or_else(|| io::Error::other(format!("{} has no parent", data.display())))?;
    let tmp = parent.join(TEMP_NAME);
    // Left by a crash during an earlier copy.
    remove_tree(&tmp)?;
    DirBuilder::new().mode(0o700).create(&tmp).map_err(|e| context(&format!("creating {}", tmp.display()), e))?;

    let result = (|| {
        let dst = open_trusted_dir(&tmp)?;
        let budget = match limit {
            Some(limit) => Budget { limit, free: limit, reserve: 0 },
            None => {
                Budget::of(dst.as_fd()).map_err(|e| context(&format!("checking free space on {}", tmp.display()), e))?
            }
        };
        let mut copier = Copier { chown: is_root(), root: dst.as_fd(), budget, written: 0, links: HashMap::new() };
        copier.copy_dir(src.as_fd(), dst.as_fd(), Path::new(destination), Path::new(""), 0)?;
        copier.apply(dst.as_fd(), &top).map_err(|e| context(destination, e))?;
        // The data reaches the disk before the volume is marked populated.
        // SAFETY: `dst` is an open fd for the duration of the call.
        cvt(unsafe { libc::syncfs(dst.as_raw_fd()) })?;
        // Atomic: `_data` is empty, so the rename replaces it.
        fs::rename(&tmp, data).map_err(|e| context(&format!("renaming into {}", data.display()), e))?;
        File::open(parent)?.sync_all()
    })();
    if let Err(e) = result {
        if let Err(e) = remove_tree(&tmp) {
            tracing::warn!("removing {}: {e}", tmp.display());
        }
        return Err(e);
    }
    Ok(Outcome::Copied)
}

fn context(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

/// `remove_dir_all` (which does not follow symlinks), with a missing `path` being fine.
fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(context(&format!("removing {}", path.display()), e)),
        _ => Ok(()),
    }
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

/// A directory tugd itself made (never one from the image), opened without following a
/// final symlink.
fn open_trusted_dir(path: &Path) -> io::Result<OwnedFd> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| context(&format!("opening {}", path.display()), e))?;
    Ok(f.into())
}

/// Open directory `path` (absolute, in container terms) under `root`, resolving every
/// component, symlinks and `..` included, as if `root` were `/`.
fn open_in_root(root: BorrowedFd<'_>, path: &str) -> io::Result<OwnedFd> {
    let rel = path.trim_start_matches('/');
    let rel = CString::new(if rel.is_empty() { "." } else { rel })
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: open_how is plain integers (and non_exhaustive, so it can't be built with a
    // literal); all-zero is valid and means no flags.
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT | libc::RESOLVE_NO_MAGICLINKS | libc::RESOLVE_NO_XDEV;
    // EAGAIN: a concurrent rename somewhere on the host; the kernel asks for a retry.
    for _ in 0..16 {
        // SAFETY: `root` is an open fd, `rel` a NUL-terminated string and `how` a valid
        // open_how whose size is passed; all outlive the call.
        let r = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_raw_fd(),
                rel.as_ptr(),
                &how as *const libc::open_how,
                mem::size_of::<libc::open_how>(),
            )
        };
        if r >= 0 {
            // SAFETY: openat2 returned a new fd that nothing else owns.
            return Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOSYS) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the kernel has no openat2: Linux 5.6 or newer is needed for volume copy-up",
            ));
        }
        if !matches!(e.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
            return Err(e);
        }
    }
    Err(io::Error::other("openat2 kept failing with EAGAIN"))
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: stat is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `fd` is open and `st` writable for the duration of the call.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// `lstat` of the entry `name` of `dir`.
fn lstat_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: stat is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `dir` is open, `name` NUL-terminated and `st` writable for the call.
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

/// `openat` of the entry `name` of `dir`; `O_NOFOLLOW` and `O_CLOEXEC` are always added.
fn open_at(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    // SAFETY: `dir` is open and `name` NUL-terminated for the duration of the call.
    let fd = cvt(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })?;
    // SAFETY: openat returned a new fd that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The entry names of `dir`, without `.` and `..`. Single path components: `readdir`
/// never returns `/` or NUL in a name.
fn entries(dir: BorrowedFd<'_>) -> io::Result<Vec<CString>> {
    // fdopendir takes ownership of the fd it is given, so give it a duplicate.
    // SAFETY: `dir` is open; F_DUPFD_CLOEXEC returns a new fd or -1.
    let dup = cvt(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    // SAFETY: `dup` is an open directory fd that nothing else uses; on success the DIR owns it.
    let dirp = unsafe { libc::fdopendir(dup) };
    if dirp.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so `dup` is still ours to close.
        unsafe { libc::close(dup) };
        return Err(e);
    }
    struct Dir(*mut libc::DIR);
    impl Drop for Dir {
        fn drop(&mut self) {
            // SAFETY: the pointer came from a successful fdopendir and is closed only here.
            unsafe { libc::closedir(self.0) };
        }
    }
    let dirp = Dir(dirp);
    // The duplicate shares the original's offset.
    // SAFETY: `dirp.0` is a valid, open DIR.
    unsafe { libc::rewinddir(dirp.0) };
    let mut names = Vec::new();
    loop {
        // readdir signals errors only through errno.
        // SAFETY: __errno_location returns this thread's errno, always valid to write.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `dirp.0` is a valid, open DIR used by this thread only.
        let ent = unsafe { libc::readdir(dirp.0) };
        if ent.is_null() {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(0) { Ok(names) } else { Err(e) };
        }
        // SAFETY: `ent` points to a dirent valid until the next readdir; d_name is
        // NUL-terminated. It is copied out at once.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
}

/// The target of the symlink `name` in `dir`, as bytes (never resolved).
fn read_link_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<CString> {
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    // SAFETY: `dir` is open, `name` NUL-terminated and `buf` writable for `buf.len()` bytes.
    let n = unsafe { libc::readlinkat(dir.as_raw_fd(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    if n >= buf.len() {
        return Err(io::Error::other("symlink target too long"));
    }
    buf.truncate(n);
    CString::new(buf).map_err(|_| io::Error::other("symlink target contains NUL"))
}

fn times(st: &libc::stat) -> [libc::timespec; 2] {
    [
        libc::timespec { tv_sec: st.st_atime, tv_nsec: st.st_atime_nsec as _ },
        libc::timespec { tv_sec: st.st_mtime, tv_nsec: st.st_mtime_nsec as _ },
    ]
}

fn file_type(st: &libc::stat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}

/// How many bytes of file data a copy-up may write.
#[derive(Debug, Clone, Copy)]
struct Budget {
    limit: u64,
    /// Free space at the start (for messages).
    free: u64,
    /// Space the copy must leave free (for messages).
    reserve: u64,
}

impl Budget {
    /// The free space on the filesystem of `fd`, less a reserve of 5% of it or
    /// `MIN_RESERVE`, whichever is larger.
    fn of(fd: BorrowedFd<'_>) -> io::Result<Budget> {
        // SAFETY: statvfs is plain data; all-zero is a valid value.
        let mut st: libc::statvfs = unsafe { mem::zeroed() };
        // SAFETY: `fd` is open and `st` writable for the duration of the call.
        cvt(unsafe { libc::fstatvfs(fd.as_raw_fd(), &mut st) })?;
        let block = st.f_frsize as u64;
        let free = (st.f_bavail as u64).saturating_mul(block);
        let reserve = ((st.f_blocks as u64).saturating_mul(block) / 20).max(MIN_RESERVE);
        Ok(Budget { limit: free.saturating_sub(reserve), free, reserve })
    }
}

struct Copier<'a> {
    /// Keep uid/gid (only possible as root).
    chown: bool,
    /// The temporary directory the copy is made in.
    root: BorrowedFd<'a>,
    budget: Budget,
    /// File data written so far.
    written: u64,
    /// Regular files with more than one link already copied: `(st_dev, st_ino)` to the path
    /// of the copy, relative to `root`.
    links: HashMap<(libc::dev_t, libc::ino_t), CString>,
}

impl Copier<'_> {
    /// Count `n` more bytes about to be written, failing if over the budget.
    fn charge(&mut self, n: u64) -> io::Result<()> {
        let written = self.written.saturating_add(n);
        if written > self.budget.limit {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                format!(
                    "not enough space on the volumes filesystem: the image content is over {} bytes, which would \
                     leave less than {} bytes free ({} bytes were free)",
                    self.budget.limit, self.budget.reserve, self.budget.free
                ),
            ));
        }
        self.written = written;
        Ok(())
    }

    /// Copy the first `size` bytes of `from` into the empty `to`: only the data regions,
    /// so holes stay holes, then extend `to` to `size`.
    fn copy_data(&mut self, from: &File, to: &File, size: u64) -> io::Result<()> {
        let mut buf = vec![0u8; CHUNK];
        let mut pos = 0u64;
        while pos < size {
            // SAFETY: `from` is an open fd for the duration of the call.
            let start = unsafe { libc::lseek(from.as_raw_fd(), pos as libc::off_t, libc::SEEK_DATA) };
            let (start, end) = if start < 0 {
                match io::Error::last_os_error().raw_os_error() {
                    // No data past `pos`.
                    Some(libc::ENXIO) => break,
                    // No SEEK_DATA on this filesystem: copy the rest.
                    Some(libc::EINVAL) => (pos, size),
                    _ => return Err(io::Error::last_os_error()),
                }
            } else {
                // SAFETY: as above.
                let end = unsafe { libc::lseek(from.as_raw_fd(), start, libc::SEEK_HOLE) };
                if end < 0 {
                    return Err(io::Error::last_os_error());
                }
                (start as u64, (end as u64).min(size))
            };
            if start >= size {
                break;
            }
            let mut off = start;
            while off < end {
                let want = ((end - off) as usize).min(buf.len());
                let n = from.read_at(&mut buf[..want], off)?;
                if n == 0 {
                    // Shrunk since the fstat.
                    break;
                }
                self.charge(n as u64)?;
                to.write_all_at(&buf[..n], off)?;
                off += n as u64;
            }
            if off < end {
                break;
            }
            pos = end.max(pos + 1);
        }
        to.set_len(size)
    }

    /// Owner, then mode (chown clears set-id bits), then times, of the open `fd`.
    fn apply(&self, fd: BorrowedFd<'_>, st: &libc::stat) -> io::Result<()> {
        if self.chown {
            // SAFETY: `fd` is open for the duration of the call.
            cvt(unsafe { libc::fchown(fd.as_raw_fd(), st.st_uid, st.st_gid) })?;
        }
        // SAFETY: as above.
        cvt(unsafe { libc::fchmod(fd.as_raw_fd(), st.st_mode & 0o7777) })?;
        let t = times(st);
        // SAFETY: `fd` is open and `t` is two valid timespecs.
        cvt(unsafe { libc::futimens(fd.as_raw_fd(), t.as_ptr()) })?;
        Ok(())
    }

    /// Copy the entries of `src` into the empty `dst`. `rel` names `src` in messages only;
    /// `dst_rel` is the path of `dst` relative to `root`.
    fn copy_dir(
        &mut self,
        src: BorrowedFd<'_>,
        dst: BorrowedFd<'_>,
        rel: &Path,
        dst_rel: &Path,
        depth: usize,
    ) -> io::Result<()> {
        for name in entries(src).map_err(|e| context(&format!("reading {}", rel.display()), e))? {
            let name_os = std::ffi::OsStr::from_bytes(name.as_bytes());
            let path = rel.join(name_os);
            let dst_path = dst_rel.join(name_os);
            self.copy_entry(src, dst, &name, &path, &dst_path, depth)
                .map_err(|e| context(&path.display().to_string(), e))?;
        }
        Ok(())
    }

    fn copy_entry(
        &mut self,
        src: BorrowedFd<'_>,
        dst: BorrowedFd<'_>,
        name: &CStr,
        path: &Path,
        dst_path: &Path,
        depth: usize,
    ) -> io::Result<()> {
        let st = lstat_at(src, name)?;
        match file_type(&st) {
            libc::S_IFDIR => {
                if depth >= MAX_DEPTH {
                    return Err(io::Error::other(format!("directories nested more than {MAX_DEPTH} deep")));
                }
                let s = open_at(src, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                // What was opened, which O_NOFOLLOW | O_DIRECTORY made a real directory.
                let st = fstat(s.as_fd())?;
                // SAFETY: `dst` is open and `name` NUL-terminated for the call. Fails on an
                // existing name.
                cvt(unsafe { libc::mkdirat(dst.as_raw_fd(), name.as_ptr(), 0o700) })?;
                let d = open_at(dst, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
                self.copy_dir(s.as_fd(), d.as_fd(), path, dst_path, depth + 1)?;
                // Last: the mode may forbid writing, and the copy changed the mtime.
                self.apply(d.as_fd(), &st)
            }
            libc::S_IFREG => {
                // O_NONBLOCK: never hang on a FIFO swapped in since the stat.
                let s = open_at(src, name, libc::O_RDONLY | libc::O_NOCTTY | libc::O_NONBLOCK, 0)?;
                let st = fstat(s.as_fd())?;
                if file_type(&st) != libc::S_IFREG {
                    return Err(io::Error::other("changed type during the copy"));
                }
                let key = (st.st_dev, st.st_ino);
                if st.st_nlink > 1
                    && let Some(first) = self.links.get(&key)
                {
                    // Another name of a file already copied: link to the copy. Relative to
                    // our own temporary tree (no symlink on the way), the link itself not
                    // followed (no AT_SYMLINK_FOLLOW); fails on an existing name.
                    // SAFETY: both fds are open and both names NUL-terminated for the call.
                    cvt(unsafe {
                        libc::linkat(self.root.as_raw_fd(), first.as_ptr(), dst.as_raw_fd(), name.as_ptr(), 0)
                    })?;
                    return Ok(());
                }
                let d = open_at(dst, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
                let from = File::from(s);
                let to = File::from(d);
                self.copy_data(&from, &to, st.st_size as u64)?;
                self.apply(to.as_fd(), &st)?;
                if st.st_nlink > 1 {
                    let first = CString::new(dst_path.as_os_str().as_bytes())
                        .map_err(|_| io::Error::other("path contains NUL"))?;
                    self.links.insert(key, first);
                }
                Ok(())
            }
            libc::S_IFLNK => {
                let target = read_link_at(src, name)?;
                // SAFETY: `target` and `name` are NUL-terminated and `dst` is open for the
                // call. Fails on an existing name; the target is stored, not followed.
                cvt(unsafe { libc::symlinkat(target.as_ptr(), dst.as_raw_fd(), name.as_ptr()) })?;
                if self.chown {
                    // SAFETY: as above; AT_SYMLINK_NOFOLLOW changes the link itself.
                    cvt(unsafe {
                        libc::fchownat(dst.as_raw_fd(), name.as_ptr(), st.st_uid, st.st_gid, libc::AT_SYMLINK_NOFOLLOW)
                    })?;
                }
                let t = times(&st);
                // SAFETY: as above, with two valid timespecs.
                cvt(unsafe { libc::utimensat(dst.as_raw_fd(), name.as_ptr(), t.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })?;
                Ok(())
            }
            _ => {
                tracing::warn!("copy-up: skipping {}: not a file, directory or symlink", path.display());
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    /// A rootfs and an empty `_data` inside a volume dir.
    struct Fixture {
        _dir: tempfile::TempDir,
        rootfs: PathBuf,
        data: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let rootfs = dir.path().join("merged");
        let data = dir.path().join("vol/_data");
        fs::create_dir_all(&rootfs).unwrap();
        fs::create_dir_all(&data).unwrap();
        Fixture { rootfs, data, _dir: dir }
    }

    fn set_mtime(path: &Path, secs: u64) {
        let f = File::open(path).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    fn mtime(path: &Path) -> i64 {
        fs::symlink_metadata(path).unwrap().mtime()
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn leftovers(f: &Fixture) -> bool {
        f.data.parent().unwrap().join(TEMP_NAME).exists()
    }

    #[test]
    fn copies_files_dirs_symlinks_modes_and_times() {
        let f = fixture();
        let src = f.rootfs.join("srv/data");
        fs::create_dir_all(src.join("sub/deeper")).unwrap();
        fs::write(src.join("file"), b"hello").unwrap();
        fs::set_permissions(src.join("file"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(src.join("sub/script"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(src.join("sub/script"), fs::Permissions::from_mode(0o4755)).unwrap();
        symlink("/etc/passwd", src.join("abs")).unwrap();
        // A FIFO is skipped.
        let fifo = CString::new(src.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        symlink("../file", src.join("sub/rel")).unwrap();
        set_mtime(&src.join("file"), 1_000_000);
        set_mtime(&src.join("sub/deeper"), 2_000_000);
        fs::set_permissions(src.join("sub/deeper"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o750)).unwrap();
        set_mtime(&src, 3_000_000);

        assert_eq!(copy_up(&f.rootfs, "/srv/data", &f.data).unwrap(), Outcome::Copied);
        let d = &f.data;
        assert_eq!(fs::read(d.join("file")).unwrap(), b"hello");
        assert_eq!(mode(&d.join("file")), 0o640);
        assert_eq!(mtime(&d.join("file")), 1_000_000);
        assert_eq!(mode(&d.join("sub/script")), 0o4755);
        assert_eq!(fs::read_link(d.join("abs")).unwrap(), Path::new("/etc/passwd"));
        assert_eq!(fs::read_link(d.join("sub/rel")).unwrap(), Path::new("../file"));
        assert_eq!(mode(&d.join("sub/deeper")), 0o555);
        assert_eq!(mtime(&d.join("sub/deeper")), 2_000_000);
        assert!(!d.join("fifo").exists());
        // `_data` itself takes the image directory's mode and times.
        assert_eq!(mode(d), 0o750);
        assert_eq!(mtime(d), 3_000_000);
        let (s, c) = (fs::metadata(src.join("file")).unwrap(), fs::metadata(d.join("file")).unwrap());
        if is_root() {
            assert_eq!((c.uid(), c.gid()), (s.uid(), s.gid()));
        } else {
            // SAFETY: geteuid has no preconditions.
            assert_eq!(c.uid(), unsafe { libc::geteuid() });
        }
        assert!(!leftovers(&f));
        // Test cleanup must be able to delete it.
        fs::set_permissions(d.join("sub/deeper"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(src.join("sub/deeper"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn symlinks_resolve_inside_the_rootfs() {
        let f = fixture();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"host").unwrap();
        // An absolute and a relative escape: both resolve inside the rootfs, where nothing
        // is, and the host directory is never read.
        symlink(outside.path(), f.rootfs.join("abs")).unwrap();
        symlink("../../../../../../../..", f.rootfs.join("rel")).unwrap();
        assert_eq!(copy_up(&f.rootfs, "/abs", &f.data).unwrap(), Outcome::NoSource);
        let rel = format!("/rel{}", outside.path().display());
        assert_eq!(copy_up(&f.rootfs, &rel, &f.data).unwrap(), Outcome::NoSource);
        assert_eq!(fs::read_dir(&f.data).unwrap().count(), 0);

        // A symlink inside the rootfs is followed within it, as the container would.
        fs::create_dir_all(f.rootfs.join("real")).unwrap();
        fs::write(f.rootfs.join("real/x"), b"in").unwrap();
        symlink("/real", f.rootfs.join("link")).unwrap();
        // A symlink in the tree pointing out is copied as a symlink, not followed.
        symlink(outside.path().join("secret"), f.rootfs.join("real/escape")).unwrap();
        assert_eq!(copy_up(&f.rootfs, "/link", &f.data).unwrap(), Outcome::Copied);
        assert_eq!(fs::read(f.data.join("x")).unwrap(), b"in");
        assert!(fs::symlink_metadata(f.data.join("escape")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn missing_or_non_directory_sources_copy_nothing() {
        let f = fixture();
        fs::write(f.rootfs.join("file"), b"x").unwrap();
        assert_eq!(copy_up(&f.rootfs, "/nope", &f.data).unwrap(), Outcome::NoSource);
        assert_eq!(copy_up(&f.rootfs, "/file", &f.data).unwrap(), Outcome::NotADirectory);
        assert_eq!(copy_up(&f.rootfs, "/file/sub", &f.data).unwrap(), Outcome::NotADirectory);
        assert!(!leftovers(&f));
    }

    #[test]
    fn a_non_empty_data_dir_is_left_alone() {
        let f = fixture();
        fs::create_dir_all(f.rootfs.join("d")).unwrap();
        fs::write(f.rootfs.join("d/image"), b"image").unwrap();
        fs::write(f.data.join("mine"), b"user").unwrap();
        assert_eq!(copy_up(&f.rootfs, "/d", &f.data).unwrap(), Outcome::NotEmpty);
        assert!(!f.data.join("image").exists());
        assert_eq!(fs::read(f.data.join("mine")).unwrap(), b"user");
    }

    #[test]
    fn an_error_leaves_nothing_behind() {
        let f = fixture();
        let mut deep = f.rootfs.join("d");
        for _ in 0..=MAX_DEPTH {
            deep.push("n");
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(f.rootfs.join("d/file"), b"x").unwrap();
        // A leftover from a crash is cleared first.
        fs::create_dir_all(f.data.parent().unwrap().join(TEMP_NAME).join("junk")).unwrap();
        let e = copy_up(&f.rootfs, "/d", &f.data).unwrap_err();
        assert!(e.to_string().contains("nested more than"), "{e}");
        assert_eq!(fs::read_dir(&f.data).unwrap().count(), 0);
        assert!(!leftovers(&f));
    }

    #[test]
    fn hard_links_stay_links() {
        let f = fixture();
        let src = f.rootfs.join("d");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a"), b"shared").unwrap();
        fs::hard_link(src.join("a"), src.join("sub/b")).unwrap();
        fs::hard_link(src.join("a"), src.join("c")).unwrap();
        fs::write(src.join("single"), b"one").unwrap();
        assert_eq!(copy_up(&f.rootfs, "/d", &f.data).unwrap(), Outcome::Copied);
        let meta = |p: &str| fs::symlink_metadata(f.data.join(p)).unwrap();
        let (a, b, c) = (meta("a"), meta("sub/b"), meta("c"));
        assert_eq!((a.ino(), a.nlink()), (b.ino(), 3));
        assert_eq!(c.ino(), a.ino());
        assert_eq!(fs::read(f.data.join("sub/b")).unwrap(), b"shared");
        assert_eq!(meta("single").nlink(), 1);
        assert!(!leftovers(&f));
    }

    #[test]
    fn sparse_files_keep_their_holes() {
        const SIZE: u64 = 64 << 20;
        let f = fixture();
        fs::create_dir_all(f.rootfs.join("d")).unwrap();
        let path = f.rootfs.join("d/sparse");
        let file = File::create(&path).unwrap();
        file.set_len(SIZE).unwrap();
        file.write_all_at(b"head", 0).unwrap();
        file.write_all_at(b"middle", SIZE / 2).unwrap();
        drop(file);
        // Holes are not counted: 64 MiB fits a 1 MiB budget.
        assert_eq!(copy_up_limited(&f.rootfs, "/d", &f.data, Some(1 << 20)).unwrap(), Outcome::Copied);
        let copy = f.data.join("sparse");
        let data = fs::read(&copy).unwrap();
        assert_eq!(data.len() as u64, SIZE);
        assert_eq!(&data[..4], b"head");
        assert_eq!(&data[SIZE as usize / 2..SIZE as usize / 2 + 6], b"middle");
        assert!(data[4..SIZE as usize / 2].iter().all(|&b| b == 0));
        assert!(data[SIZE as usize / 2 + 6..].iter().all(|&b| b == 0));
        let (s, c) = (fs::metadata(&path).unwrap(), fs::metadata(&copy).unwrap());
        if s.blocks() * 512 < 1 << 20 {
            // The filesystem keeps holes: so does the copy.
            assert!(c.blocks() * 512 < 1 << 20, "{} blocks", c.blocks());
        }
    }

    #[test]
    fn the_copy_is_bounded_by_the_budget() {
        let f = fixture();
        fs::create_dir_all(f.rootfs.join("d/sub")).unwrap();
        fs::write(f.rootfs.join("d/sub/big"), vec![7u8; 100]).unwrap();
        let e = copy_up_limited(&f.rootfs, "/d", &f.data, Some(99)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::StorageFull);
        assert!(e.to_string().contains("not enough space on the volumes filesystem"), "{e}");
        assert_eq!(fs::read_dir(&f.data).unwrap().count(), 0);
        assert!(!leftovers(&f));
        assert_eq!(copy_up_limited(&f.rootfs, "/d", &f.data, Some(100)).unwrap(), Outcome::Copied);
        assert_eq!(fs::read(f.data.join("sub/big")).unwrap(), vec![7u8; 100]);
    }

    #[test]
    fn a_populated_volume_skips_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = VolumeStore::open(dir.path()).unwrap();
        store.create(Some("vol"), false).unwrap();
        store.mark_populated("vol").unwrap();
        let rootfs = dir.path().join("merged");
        // Another copy-up in progress holds the lock; this start doesn't wait for it.
        let _held = POPULATE.lock().unwrap_or_else(PoisonError::into_inner);
        let (tx, rx) = std::sync::mpsc::channel();
        let store = std::sync::Arc::new(store);
        let s = store.clone();
        std::thread::spawn(move || tx.send(populate(&s, "vol", &rootfs, "/data").is_ok()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn populate_runs_once_per_volume() {
        let dir = tempfile::tempdir().unwrap();
        let store = VolumeStore::open(dir.path()).unwrap();
        let rootfs = dir.path().join("merged");
        fs::create_dir_all(rootfs.join("data")).unwrap();
        fs::write(rootfs.join("data/a"), b"1").unwrap();
        store.create(Some("vol"), false).unwrap();

        populate(&store, "vol", &rootfs, "/data").unwrap();
        assert!(store.get("vol").unwrap().populated);
        assert_eq!(fs::read(store.data_path("vol").join("a")).unwrap(), b"1");

        // Not again, even once the volume is emptied.
        fs::remove_file(store.data_path("vol").join("a")).unwrap();
        populate(&store, "vol", &rootfs, "/data").unwrap();
        assert_eq!(fs::read_dir(store.data_path("vol")).unwrap().count(), 0);

        // A volume the user filled is only marked.
        store.create(Some("filled"), false).unwrap();
        fs::write(store.data_path("filled").join("mine"), b"x").unwrap();
        populate(&store, "filled", &rootfs, "/data").unwrap();
        assert!(store.get("filled").unwrap().populated);
        assert!(!store.data_path("filled").join("a").exists());

        // A failed copy leaves it unpopulated, for the next start to retry.
        store.create(Some("bad"), false).unwrap();
        let mut deep = rootfs.join("deep");
        for _ in 0..=MAX_DEPTH {
            deep.push("n");
        }
        fs::create_dir_all(&deep).unwrap();
        let e = populate(&store, "bad", &rootfs, "/deep").unwrap_err();
        assert!(e.message.starts_with("copying /deep from the image into volume bad: "), "{}", e.message);
        assert!(!store.get("bad").unwrap().populated);
        assert_eq!(populate(&store, "nosuch", &rootfs, "/data").unwrap_err().code, tug_api::ErrorCode::NotFound);
    }
}
