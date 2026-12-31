//! Overlay upper dirs → image layers.
//!
//! A build step's upper dir is the step's diff in overlay format (char 0:0 whiteouts,
//! `trusted.overlay.opaque=y` dirs), which is also the store's format for unpacked layers.
//! `sanitize` strips what must not travel into a lower, and `diff_id` hashes a deterministic
//! tar of the tree, in Docker's layer format, without storing it.
//!
//! Nothing here follows a symlink: metadata is read with `lstat`, xattrs with `l*xattr`, and
//! files are opened with `O_NOFOLLOW`.
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use tar::{EntryType, Header};

use crate::digest::{Digest, Hasher};

const OVERLAY_PREFIX: &[u8] = b"trusted.overlay.";
const OPAQUE: &str = "trusted.overlay.opaque";
const OPAQUE_MARKER: &str = ".wh..wh..opq";
const WHITEOUT_PREFIX: &[u8] = b".wh.";
/// The fixed name of every PAX extended header (only its records matter).
const PAX_NAME: &[u8] = b"././@PaxHeader";

/// The digest and sizes of a layer dir's tar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffInfo {
    /// sha256 of the uncompressed tar: the image config's diff ID.
    pub diff_id: Digest,
    /// Length of the tar in bytes.
    pub tar_size: u64,
    /// The sum of regular file sizes, each hard-linked inode once (`LayerMeta.size`).
    pub file_bytes: u64,
}

/// Make an overlay upper dir fit to be a lower:
/// - removes every `trusted.overlay.*` xattr except `opaque=y` on a directory (overlay adds
///   `origin`/`impure` on copy-up);
/// - fails on a `redirect` or `metacopy` xattr, which build overlays never create;
/// - removes device nodes other than char 0:0 whiteouts, and sockets.
pub fn sanitize(dir: &Path) -> io::Result<()> {
    clean_xattrs(dir, true)?;
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for entry in fs::read_dir(&d)? {
            let path = entry?.path();
            let m = fs::symlink_metadata(&path)?;
            let ft = m.file_type();
            if ft.is_socket() || ft.is_block_device() || (ft.is_char_device() && m.rdev() != 0) {
                fs::remove_file(&path)?;
                continue;
            }
            clean_xattrs(&path, ft.is_dir())?;
            if ft.is_dir() {
                dirs.push(path);
            }
        }
    }
    Ok(())
}

/// Whether `dir` has no entries.
pub fn is_empty(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

/// Hash the deterministic tar of `dir` (see `write_tar`) without storing it.
pub fn diff_id(dir: &Path) -> io::Result<DiffInfo> {
    let (out, file_bytes) = write_tar_counting(dir, HashWriter { hasher: Hasher::new(), len: 0 })?;
    Ok(DiffInfo { diff_id: out.hasher.finish(), tar_size: out.len, file_bytes })
}

/// Write the deterministic tar of `dir` (a sanitized upper or layer dir) to `out`; the bytes
/// `diff_id` hashes.
///
/// - Depth-first: each directory's entries sorted by name bytes, a parent before its children,
///   the root itself not emitted. Names are relative; directories end in `/`.
/// - Headers: mode `& 0o7777`, numeric uid/gid, mtime in whole seconds, size; no user or group
///   names, no device numbers.
/// - A char 0:0 whiteout becomes a regular `.wh.<name>` (mode 0, size 0, the node's owner and
///   mtime); an opaque dir is followed by `<dir>/.wh..wh..opq` (the dir's owner and mtime).
/// - Hard-linked regular files: the first in walk order is a file, the rest `Link` entries.
/// - xattrs except `trusted.overlay.*`, sorted, as PAX `SCHILY.xattr.*` records; none on
///   symlinks or hard links.
///
/// Other device nodes and sockets are an error: `sanitize` removes them.
pub fn write_tar<W: Write>(dir: &Path, out: W) -> io::Result<W> {
    Ok(write_tar_counting(dir, out)?.0)
}

fn write_tar_counting<W: Write>(dir: &Path, out: W) -> io::Result<(W, u64)> {
    let mut b = tar::Builder::new(out);
    let mut first_links: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut file_bytes = 0u64;
    // A stack of (absolute, relative) paths; children are pushed in reverse sorted order.
    let mut stack = children(dir, Path::new(""))?;
    stack.reverse();
    while let Some((abs, rel)) = stack.pop() {
        let m = fs::symlink_metadata(&abs)?;
        let ft = m.file_type();
        if ft.is_dir() {
            append_pax(&mut b, &xattrs(&abs)?)?;
            let mut h = header(&m, EntryType::Directory, m.mode(), 0);
            b.append_data(&mut h, with_trailing_slash(&rel), io::empty())?;
            if is_opaque(&abs)? {
                let mut h = header(&m, EntryType::Regular, 0, 0);
                b.append_data(&mut h, rel.join(OPAQUE_MARKER), io::empty())?;
            }
            let mut kids = children(&abs, &rel)?;
            kids.reverse();
            stack.extend(kids);
        } else if ft.is_file() {
            if m.nlink() > 1 {
                let key = (m.dev(), m.ino());
                if let Some(first) = first_links.get(&key) {
                    let mut h = header(&m, EntryType::Link, m.mode(), 0);
                    b.append_link(&mut h, &rel, first)?;
                    continue;
                }
                first_links.insert(key, rel.clone());
            }
            let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NOCTTY).open(&abs)?;
            let fm = file.metadata()?;
            if !fm.file_type().is_file() || fm.ino() != m.ino() || fm.dev() != m.dev() {
                return Err(io::Error::other(format!("{} changed while being read", abs.display())));
            }
            append_pax(&mut b, &xattrs(&abs)?)?;
            let size = fm.size();
            let mut h = header(&fm, EntryType::Regular, fm.mode(), size);
            b.append_data(&mut h, &rel, Exact { file, left: size, path: &abs })?;
            file_bytes += size;
        } else if ft.is_symlink() {
            let target = fs::read_link(&abs)?;
            let mut h = header(&m, EntryType::Symlink, m.mode(), 0);
            b.append_link(&mut h, &rel, target)?;
        } else if ft.is_fifo() {
            append_pax(&mut b, &xattrs(&abs)?)?;
            let mut h = header(&m, EntryType::Fifo, m.mode(), 0);
            b.append_data(&mut h, &rel, io::empty())?;
        } else if ft.is_char_device() && m.rdev() == 0 {
            let mut h = header(&m, EntryType::Regular, 0, 0);
            b.append_data(&mut h, whiteout_name(&rel), io::empty())?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: device node or socket in a layer dir (not sanitized)", abs.display()),
            ));
        }
    }
    let out = b.into_inner()?;
    Ok((out, file_bytes))
}

/// The entries of `abs` as (absolute, relative) paths, sorted by name bytes.
fn children(abs: &Path, rel: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    let mut names: Vec<OsString> = fs::read_dir(abs)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<_>>()?;
    names.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    Ok(names.into_iter().map(|n| (abs.join(&n), rel.join(&n))).collect())
}

/// A header with the fixed fields: mode, numeric owner, whole-second mtime, size.
fn header(m: &Metadata, kind: EntryType, mode: u32, size: u64) -> Header {
    let mut h = Header::new_gnu();
    h.set_entry_type(kind);
    h.set_mode(mode & 0o7777);
    h.set_uid(u64::from(m.uid()));
    h.set_gid(u64::from(m.gid()));
    h.set_mtime(u64::try_from(m.mtime()).unwrap_or(0));
    h.set_size(size);
    h
}

fn with_trailing_slash(rel: &Path) -> PathBuf {
    let mut bytes = rel.as_os_str().as_bytes().to_vec();
    bytes.push(b'/');
    PathBuf::from(OsString::from_vec(bytes))
}

fn whiteout_name(rel: &Path) -> PathBuf {
    let name = rel.file_name().map(|n| n.as_bytes()).unwrap_or_default();
    let mut bytes = WHITEOUT_PREFIX.to_vec();
    bytes.extend_from_slice(name);
    rel.with_file_name(OsString::from_vec(bytes))
}

fn is_opaque(path: &Path) -> io::Result<bool> {
    match xattr::get(path, OPAQUE) {
        Ok(v) => Ok(v.as_deref() == Some(b"y")),
        Err(e) if is_unsupported(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether an xattr belongs in a layer: `security.capability` (file capabilities, the one
/// Docker keeps) and `user.*` (application data). Host-specific ones such as
/// `security.selinux` or POSIX ACLs would make the diffID differ between hosts and could fail
/// to apply where the image is pulled; `trusted.overlay.*` is overlay's own metadata.
fn keep_xattr(name: &[u8]) -> bool {
    name == b"security.capability" || name.starts_with(b"user.")
}

/// The xattrs of `path` (never following a symlink) that [`keep_xattr`] keeps, sorted by name.
fn xattrs(path: &Path) -> io::Result<Vec<(String, Vec<u8>)>> {
    let names = match xattr::list(path) {
        Ok(names) => names,
        Err(e) if is_unsupported(&e) => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for name in names {
        if !keep_xattr(name.as_bytes()) {
            continue;
        }
        let Some(key) = name.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: xattr name {name:?} is not UTF-8", path.display()),
            ));
        };
        if let Some(value) = xattr::get(path, &name)? {
            out.push((key.to_string(), value));
        }
    }
    out.sort();
    Ok(out)
}

/// Remove `trusted.overlay.*` xattrs from `path` except `opaque=y` on a directory; fail on
/// `redirect` and `metacopy`.
fn clean_xattrs(path: &Path, is_dir: bool) -> io::Result<()> {
    let names = match xattr::list(path) {
        Ok(names) => names,
        Err(e) if is_unsupported(&e) => return Ok(()),
        Err(e) => return Err(e),
    };
    for name in names {
        let Some(suffix) = name.as_bytes().strip_prefix(OVERLAY_PREFIX) else { continue };
        match suffix {
            b"redirect" | b"metacopy" => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: unexpected overlay xattr {name:?}", path.display()),
                ));
            }
            b"opaque" if is_dir && xattr::get(path, &name)?.as_deref() == Some(b"y") => {}
            _ => match xattr::remove(path, &name) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::ENODATA) => {}
                Err(e) => return Err(e),
            },
        }
    }
    Ok(())
}

fn is_unsupported(e: &io::Error) -> bool {
    // ENOTSUP and EOPNOTSUPP are the same value on Linux.
    matches!(e.raw_os_error(), Some(libc::ENOTSUP))
}

/// A PAX extended header carrying `xattrs` as `SCHILY.xattr.<name>` records for the next entry.
fn append_pax<W: Write>(b: &mut tar::Builder<W>, xattrs: &[(String, Vec<u8>)]) -> io::Result<()> {
    if xattrs.is_empty() {
        return Ok(());
    }
    let mut data = Vec::new();
    for (name, value) in xattrs {
        let key = format!("SCHILY.xattr.{name}");
        // "<len> <key>=<value>\n", where <len> counts its own digits too.
        let body = 1 + key.len() + 1 + value.len() + 1;
        let mut len = body + 1;
        while len.to_string().len() + body != len {
            len = len.to_string().len() + body;
        }
        data.extend_from_slice(format!("{len} {key}=").as_bytes());
        data.extend_from_slice(value);
        data.push(b'\n');
    }
    let mut h = Header::new_ustar();
    h.as_old_mut().name[..PAX_NAME.len()].copy_from_slice(PAX_NAME);
    h.set_entry_type(EntryType::XHeader);
    h.set_mode(0o644);
    h.set_uid(0);
    h.set_gid(0);
    h.set_mtime(0);
    h.set_size(data.len() as u64);
    h.set_cksum();
    b.append(&h, &data[..])
}

/// Reads exactly `left` bytes of a file, failing if it ends early (a truncated file would
/// otherwise corrupt the tar).
struct Exact<'a> {
    file: File,
    left: u64,
    path: &'a Path,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{} shrank while being read", self.path.display()),
            ));
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Hashes and counts what is written to it.
struct HashWriter {
    hasher: Hasher,
    len: u64,
}

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.len += buf.len() as u64;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use nix::sys::stat::{UtimensatFlags, utimensat};
    use nix::sys::time::TimeSpec;

    fn set_mtime(p: &Path, secs: i64) {
        let t = TimeSpec::new(secs, 0);
        utimensat(nix::fcntl::AT_FDCWD, p, &t, &t, UtimensatFlags::NoFollowSymlink).unwrap();
    }

    fn mkfifo(p: &Path) {
        nix::unistd::mkfifo(p, nix::sys::stat::Mode::from_bits_truncate(0o640)).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o640)).unwrap();
    }

    const LONG_TARGET_LEN: usize = 200;

    /// files, nested dirs, a short and a 200-byte symlink, a FIFO and a hard-link pair; every
    /// mtime fixed.
    fn tree(root: &Path) {
        fs::create_dir_all(root.join("b/c")).unwrap();
        fs::write(root.join("a.txt"), "hello").unwrap();
        fs::write(root.join("b/c/deep"), "deeper").unwrap();
        fs::set_permissions(root.join("b/c/deep"), fs::Permissions::from_mode(0o4755)).unwrap();
        fs::write(root.join("b/h1"), "linked!").unwrap();
        fs::hard_link(root.join("b/h1"), root.join("b/h2")).unwrap();
        symlink("a.txt", root.join("s")).unwrap();
        symlink("x".repeat(LONG_TARGET_LEN), root.join("long")).unwrap();
        mkfifo(&root.join("b/fifo"));
        // Explicit modes, whatever the umask.
        for (p, mode) in [("a.txt", 0o644), ("b/h1", 0o644), ("b/c", 0o755), ("b", 0o750)] {
            fs::set_permissions(root.join(p), fs::Permissions::from_mode(mode)).unwrap();
        }
        for p in ["a.txt", "b/c/deep", "b/h1", "s", "long", "b/fifo"] {
            set_mtime(&root.join(p), 1_000_000);
        }
        for p in ["b/c", "b"] {
            set_mtime(&root.join(p), 2_000_000);
        }
    }

    /// (name, type, mode, mtime, size, link target)
    type Row<'a> = (&'a str, EntryType, u32, u64, u64, Option<&'a str>);

    fn tar_of(dir: &Path) -> Vec<u8> {
        write_tar(dir, Vec::new()).unwrap()
    }

    #[test]
    fn write_tar_order_and_fields() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let data = tar_of(d.path());
        let mut ar = tar::Archive::new(&data[..]);
        let mut seen = Vec::new();
        for e in ar.entries().unwrap() {
            let e = e.unwrap();
            let h = e.header();
            let name = String::from_utf8(e.path_bytes().into_owned()).unwrap();
            let link = e.link_name_bytes().map(|l| String::from_utf8(l.into_owned()).unwrap());
            seen.push((name, h.entry_type(), h.mode().unwrap(), h.mtime().unwrap(), h.size().unwrap(), link));
            assert_eq!(h.uid().unwrap(), u64::from(fs::metadata(d.path()).unwrap().uid()));
            assert_eq!(h.username_bytes().unwrap_or_default(), b"");
        }
        use EntryType::*;
        let long = "x".repeat(LONG_TARGET_LEN);
        let want: Vec<Row> = vec![
            ("a.txt", Regular, 0o644, 1_000_000, 5, None),
            ("b/", Directory, 0o750, 2_000_000, 0, None),
            ("b/c/", Directory, 0o755, 2_000_000, 0, None),
            ("b/c/deep", Regular, 0o4755, 1_000_000, 6, None),
            ("b/fifo", Fifo, 0o640, 1_000_000, 0, None),
            ("b/h1", Regular, 0o644, 1_000_000, 7, None),
            ("b/h2", Link, 0o644, 1_000_000, 0, Some("b/h1")),
            ("long", Symlink, 0o777, 1_000_000, 0, Some(&long)),
            ("s", Symlink, 0o777, 1_000_000, 0, Some("a.txt")),
        ];
        let got: Vec<_> = seen.iter().map(|(n, t, m, mt, s, l)| (n.as_str(), *t, *m, *mt, *s, l.as_deref())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn diff_id_hashes_the_tar_and_counts_hard_links_once() {
        let d = tempfile::tempdir().unwrap();
        tree(d.path());
        let info = diff_id(d.path()).unwrap();
        let data = tar_of(d.path());
        assert_eq!(info.diff_id, Digest::of(&data));
        assert_eq!(info.tar_size, data.len() as u64);
        assert_eq!(info.file_bytes, 5 + 6 + 7, "the hard-linked pair counts once");
    }

    #[test]
    fn diff_id_is_deterministic_and_sensitive() {
        let a = tempfile::tempdir().unwrap();
        tree(a.path());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let b = tempfile::tempdir().unwrap();
        tree(b.path());
        let base = diff_id(a.path()).unwrap().diff_id;
        assert_eq!(diff_id(b.path()).unwrap().diff_id, base, "same tree, made later");

        let f = b.path().join("a.txt");
        set_mtime(&f, 1_000_001);
        assert_ne!(diff_id(b.path()).unwrap().diff_id, base, "mtime");
        set_mtime(&f, 1_000_000);
        assert_eq!(diff_id(b.path()).unwrap().diff_id, base);

        fs::set_permissions(&f, fs::Permissions::from_mode(0o600)).unwrap();
        assert_ne!(diff_id(b.path()).unwrap().diff_id, base, "mode");
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(diff_id(b.path()).unwrap().diff_id, base);

        fs::write(&f, "HELLO").unwrap();
        set_mtime(&f, 1_000_000);
        assert_ne!(diff_id(b.path()).unwrap().diff_id, base, "content");
    }

    #[test]
    fn user_xattrs_become_pax_records() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "x").unwrap();
        if let Err(e) = xattr::set(&f, "user.tug_b", b"2").and_then(|()| xattr::set(&f, "user.tug_a", b"1")) {
            eprintln!("skipped: the filesystem refuses user xattrs ({e})");
            return;
        }
        let data = tar_of(d.path());
        let mut ar = tar::Archive::new(&data[..]);
        let mut entries = ar.entries().unwrap();
        let mut e = entries.next().unwrap().unwrap();
        assert_eq!(&*e.path_bytes(), b"f");
        let records: Vec<(String, Vec<u8>)> = e
            .pax_extensions()
            .unwrap()
            .unwrap()
            .map(|r| {
                let r = r.unwrap();
                (r.key().unwrap().to_string(), r.value_bytes().to_vec())
            })
            .collect();
        assert_eq!(
            records,
            vec![
                ("SCHILY.xattr.user.tug_a".to_string(), b"1".to_vec()),
                ("SCHILY.xattr.user.tug_b".to_string(), b"2".to_vec())
            ]
        );
    }

    #[test]
    fn is_empty_sees_any_entry() {
        let d = tempfile::tempdir().unwrap();
        assert!(is_empty(d.path()).unwrap());
        symlink("nowhere", d.path().join("dangling")).unwrap();
        assert!(!is_empty(d.path()).unwrap());
        let info = diff_id(&d.path().join("missing"));
        assert!(info.is_err());
    }

    #[test]
    fn sanitize_removes_sockets() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("run")).unwrap();
        let sock = d.path().join("run/sock");
        drop(std::os::unix::net::UnixListener::bind(&sock).unwrap());
        fs::write(d.path().join("keep"), "k").unwrap();
        assert!(write_tar(d.path(), Vec::new()).is_err(), "write_tar refuses an unsanitized dir");
        sanitize(d.path()).unwrap();
        assert!(fs::symlink_metadata(&sock).is_err());
        assert!(d.path().join("keep").exists());
        assert!(d.path().join("run").is_dir());
    }

    #[test]
    fn empty_dir_tar_is_just_the_trailer() {
        let d = tempfile::tempdir().unwrap();
        let info = diff_id(d.path()).unwrap();
        assert_eq!(info.tar_size, 1024);
        assert_eq!(info.file_bytes, 0);
    }

    #[test]
    fn only_capabilities_and_user_xattrs_go_into_a_layer() {
        for kept in ["security.capability", "user.tug_a", "user.x.y"] {
            assert!(keep_xattr(kept.as_bytes()), "{kept}");
        }
        for dropped in ["security.selinux", "system.posix_acl_access", "trusted.overlay.opaque", "trusted.x", "user"] {
            assert!(!keep_xattr(dropped.as_bytes()), "{dropped}");
        }
    }
}
