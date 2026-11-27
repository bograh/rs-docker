//! Streaming layer extraction into an overlayfs lower dir.
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhiteoutKind {
    /// `.wh.<name>`: hide `<name>` from lower layers.
    File,
    /// `.wh..wh..opq`: hide everything from lower layers in this directory.
    Opaque,
}

#[derive(Debug, Clone, Copy)]
pub struct UnpackOptions {
    /// chown entries and restore xattrs (requires root).
    pub preserve_ownership: bool,
    /// Tells the caller (the puller) whether its `on_whiteout` callback should materialize
    /// whiteouts in overlayfs format via `overlay_whiteout` (requires root). `unpack_layer`
    /// itself always reports whiteouts through `on_whiteout`, regardless of this flag.
    pub overlay_whiteouts: bool,
}

impl UnpackOptions {
    pub fn root() -> Self {
        Self { preserve_ownership: true, overlay_whiteouts: true }
    }
    pub fn unprivileged() -> Self {
        Self { preserve_ownership: false, overlay_whiteouts: false }
    }
}

/// Wrap `reader` in a gzip or zstd decoder based on its magic bytes; plain tar passes through.
pub fn decompressed<'a, R: Read + 'a>(mut reader: R) -> io::Result<Box<dyn Read + 'a>> {
    let mut magic = [0u8; 4];
    let mut n = 0;
    while n < magic.len() {
        let k = reader.read(&mut magic[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    let joined = io::Cursor::new(magic).take(n as u64).chain(reader);
    let head = &magic[..n];
    if head.starts_with(&[0x1f, 0x8b]) {
        Ok(Box::new(flate2::read::MultiGzDecoder::new(joined)))
    } else if head.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Ok(Box::new(zstd::stream::read::Decoder::new(joined)?))
    } else {
        Ok(Box::new(joined))
    }
}

/// Extract a (decompressed) layer tar into `dest`. Whiteout entries are not written;
/// instead their resolved absolute paths are handed to `on_whiteout`.
/// Returns the total size of regular files.
pub fn unpack_layer<R: Read>(
    tar_stream: R,
    dest: &Path,
    opts: &UnpackOptions,
    on_whiteout: &mut dyn FnMut(&Path, WhiteoutKind) -> io::Result<()>,
) -> io::Result<u64> {
    let root = dest.canonicalize()?;
    let mut archive = tar::Archive::new(tar_stream);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(opts.preserve_ownership);
    // xattrs are applied by hand after each entry so `trusted.overlay.*` can be filtered out.
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(true);

    let mut size = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_string();
        if name == ".wh..wh..opq" {
            let parent = path.parent().unwrap_or(Path::new(""));
            let dir = resolve_inside(&root, parent, true)?;
            on_whiteout(&dir, WhiteoutKind::Opaque)?;
        } else if path.components().any(|c| c.as_os_str().to_str().is_some_and(|c| c.starts_with(".wh..wh."))) {
            // AUFS metadata (`.wh..wh.plnk`, `.wh..wh.aufs`, ...): skipped like Docker does.
        } else if let Some(target) = name.strip_prefix(".wh.") {
            if matches!(target, "" | "." | "..") {
                return Err(unsafe_path(&path, "invalid whiteout name"));
            }
            let p = resolve_inside(&root, &path.with_file_name(target), false)?;
            on_whiteout(&p, WhiteoutKind::File)?;
        } else {
            let kind = entry.header().entry_type();
            if kind.is_character_special() || kind.is_block_special() {
                // Device nodes are dropped: containers get a fresh /dev, and an image-supplied
                // device anywhere else would be a door to host hardware.
                continue;
            }
            if kind.is_fifo() {
                // The tar crate would write a FIFO as an empty regular file.
                let h = entry.header();
                let owner = if opts.preserve_ownership { Some((h.uid()? as u32, h.gid()? as u32)) } else { None };
                make_fifo(&resolve_inside(&root, &path, false)?, h.mode()? & 0o7777, owner)?;
                continue;
            }
            // Symlinks carry no xattrs we restore (and must never be followed to set them).
            let xattrs = if opts.preserve_ownership && !kind.is_symlink() && !kind.is_hard_link() {
                layer_xattrs(&mut entry)?
            } else {
                Vec::new()
            };
            let file_size = if kind.is_file() { entry.size() } else { 0 };
            // unpack_in refuses symlink escapes itself, and returns Ok(false) (skipping the
            // entry) when the path contains `..`; treat that as a hard error.
            if !entry.unpack_in(&root)? {
                return Err(unsafe_path(&path, "contains .."));
            }
            if !xattrs.is_empty() {
                let dst = root.join(normal_components(&path));
                for (name, value) in &xattrs {
                    set_xattr_nofollow(&dst, name, value)?;
                }
            }
            size += file_size;
        }
    }
    Ok(size)
}

/// Whether an xattr from a layer tar may be restored. `trusted.overlay.*` is overlayfs's own
/// metadata (opaque dirs, redirects, metacopy); honouring it from an image would let a layer
/// forge whiteouts or redirect lookups into other layers.
pub fn is_allowed_xattr(name: &str) -> bool {
    !name.starts_with("trusted.overlay.")
}

/// The allowed `SCHILY.xattr.*` PAX records of `entry`.
fn layer_xattrs<R: Read>(entry: &mut tar::Entry<'_, R>) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    if let Some(exts) = entry.pax_extensions()? {
        for ext in exts {
            let ext = ext?;
            let Ok(key) = ext.key() else { continue };
            if let Some(name) = key.strip_prefix("SCHILY.xattr.")
                && is_allowed_xattr(name)
            {
                out.push((name.to_string(), ext.value_bytes().to_vec()));
            }
        }
    }
    Ok(out)
}

/// Whether `e` means the filesystem has no xattr support (such xattrs are skipped).
fn is_xattr_unsupported(e: &io::Error) -> bool {
    // ENOTSUP and EOPNOTSUPP are the same value on Linux.
    e.raw_os_error() == Some(nix::libc::ENOTSUP) || e.raw_os_error() == Some(nix::libc::EOPNOTSUPP)
}

/// `lsetxattr(2)`: never follows a final symlink. Unsupported-xattr errors are ignored.
fn set_xattr_nofollow(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let invalid = |_| io::Error::new(io::ErrorKind::InvalidData, "xattr name or path contains NUL");
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(invalid)?;
    let c_name = CString::new(name).map_err(invalid)?;
    // SAFETY: both strings are valid NUL-terminated C strings that outlive the call, and
    // `value` is a valid readable buffer of `value.len()` bytes.
    let rc = unsafe { nix::libc::lsetxattr(c_path.as_ptr(), c_name.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if is_xattr_unsupported(&err) { Ok(()) } else { Err(err) }
}

/// Create a FIFO at `dst` (replacing a non-directory already there) with exact `mode`.
fn make_fifo(dst: &Path, mode: u32, owner: Option<(u32, u32)>) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    match fs::symlink_metadata(dst) {
        Ok(m) if !m.is_dir() => fs::remove_file(dst)?,
        _ => {}
    }
    nix::unistd::mkfifo(dst, nix::sys::stat::Mode::from_bits_truncate(mode))?;
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::lchown(dst, Some(uid), Some(gid))?;
    }
    // mkfifo applies the umask; set the mode from the tar header exactly.
    fs::set_permissions(dst, fs::Permissions::from_mode(mode))
}

/// `rel` with `.`, `/` and other non-name components removed, as `unpack_in` writes it.
fn normal_components(rel: &Path) -> PathBuf {
    rel.components().filter(|c| matches!(c, Component::Normal(_))).collect()
}

/// Create an overlayfs whiteout at `path`.
pub fn overlay_whiteout(path: &Path, kind: WhiteoutKind) -> io::Result<()> {
    use nix::sys::stat::{Mode, SFlag, mknod};
    match kind {
        WhiteoutKind::File => Ok(mknod(path, SFlag::S_IFCHR, Mode::empty(), 0)?),
        WhiteoutKind::Opaque => xattr::set(path, "trusted.overlay.opaque", b"y"),
    }
}

fn unsafe_path(rel: &Path, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("unsafe path in layer {}: {why}", rel.display()))
}

/// Resolve `rel` beneath canonical `root`, creating missing parent directories one
/// component at a time and refusing `..` or any symlink that leads outside `root`.
/// With `is_dir`, `rel` itself is the directory to resolve; otherwise its parent is.
fn resolve_inside(root: &Path, rel: &Path, is_dir: bool) -> io::Result<PathBuf> {
    let mut clean = PathBuf::new();
    for c in rel.components() {
        match c {
            Component::Normal(p) => clean.push(p),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return Err(unsafe_path(rel, "contains ..")),
        }
    }
    let (dir_part, leaf) =
        if is_dir { (clean.as_path(), None) } else { (clean.parent().unwrap_or(Path::new("")), clean.file_name()) };

    let mut cur = root.to_path_buf();
    for c in dir_part.components() {
        let next = cur.join(c);
        match fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                let resolved = next.canonicalize()?;
                if !resolved.starts_with(root) {
                    return Err(unsafe_path(rel, "symlink escapes layer root"));
                }
                cur = resolved;
            }
            Ok(m) if m.is_dir() => cur = next,
            Ok(_) => return Err(unsafe_path(rel, "parent is not a directory")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&next)?;
                cur = next;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(match leaf {
        Some(l) => cur.join(l),
        None => cur,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    type B = tar::Builder<Vec<u8>>;

    fn build(f: impl FnOnce(&mut B)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        f(&mut b);
        b.into_inner().unwrap()
    }
    fn file(b: &mut B, path: &str, data: &[u8]) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, path, data).unwrap();
    }
    fn dir(b: &mut B, path: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(0o755);
        b.append_data(&mut h, path, io::empty()).unwrap();
    }
    fn symlink(b: &mut B, path: &str, target: &str) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_size(0);
        h.set_mode(0o777);
        b.append_link(&mut h, path, target).unwrap();
    }
    /// Writes a header with an arbitrary raw name, bypassing tar's own path checks.
    fn raw(b: &mut B, name: &[u8]) {
        let mut h = tar::Header::new_old();
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(0);
        h.set_mode(0o644);
        h.set_cksum();
        b.append(&h, io::empty()).unwrap();
    }

    fn unpack(data: &[u8]) -> (tempfile::TempDir, io::Result<u64>, Vec<(PathBuf, WhiteoutKind)>) {
        let dest = tempfile::tempdir().unwrap();
        let mut seen = Vec::new();
        let res = unpack_layer(
            decompressed(data).unwrap(),
            dest.path(),
            &UnpackOptions::unprivileged(),
            &mut |p: &Path, k: WhiteoutKind| {
                seen.push((p.to_path_buf(), k));
                Ok(())
            },
        );
        (dest, res, seen)
    }

    fn special(b: &mut B, path: &str, kind: tar::EntryType) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_size(0);
        h.set_mode(0o666);
        h.set_device_major(1).unwrap();
        h.set_device_minor(3).unwrap();
        b.append_data(&mut h, path, io::empty()).unwrap();
    }

    #[test]
    fn skips_device_nodes_but_keeps_fifos() {
        let data = build(|b| {
            dir(b, "dev/");
            special(b, "dev/evil-null", tar::EntryType::Char);
            special(b, "disk", tar::EntryType::Block);
            special(b, "run/fifo", tar::EntryType::Fifo);
            file(b, "keep", b"k");
        });
        let (dest, res, _) = unpack(&data);
        res.unwrap();
        assert!(fs::symlink_metadata(dest.path().join("dev/evil-null")).is_err());
        assert!(fs::symlink_metadata(dest.path().join("disk")).is_err());
        use std::os::unix::fs::FileTypeExt;
        let fifo = fs::symlink_metadata(dest.path().join("run/fifo")).unwrap();
        assert!(fifo.file_type().is_fifo());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fifo.permissions().mode() & 0o7777, 0o666);
        assert!(dest.path().join("keep").exists());
    }

    #[test]
    fn unsupported_xattr_errors_are_ignored() {
        assert!(is_xattr_unsupported(&io::Error::from_raw_os_error(nix::libc::ENOTSUP)));
        assert!(is_xattr_unsupported(&io::Error::from_raw_os_error(nix::libc::EOPNOTSUPP)));
        assert!(!is_xattr_unsupported(&io::Error::from_raw_os_error(nix::libc::EPERM)));
        assert!(!is_xattr_unsupported(&io::Error::other("x")));
    }

    #[test]
    fn overlay_xattrs_are_not_allowed() {
        assert!(!is_allowed_xattr("trusted.overlay.opaque"));
        assert!(!is_allowed_xattr("trusted.overlay.redirect"));
        assert!(is_allowed_xattr("user.comment"));
        assert!(is_allowed_xattr("security.capability"));
    }

    #[test]
    fn unpacks_files_dirs_and_symlinks() {
        let data = build(|b| {
            dir(b, "etc/");
            file(b, "etc/hello", b"hi");
            dir(b, "bin/");
            symlink(b, "bin/sh", "busybox");
        });
        let (dest, res, seen) = unpack(&data);
        assert_eq!(res.unwrap(), 2);
        assert!(seen.is_empty());
        assert_eq!(fs::read_to_string(dest.path().join("etc/hello")).unwrap(), "hi");
        assert_eq!(fs::read_link(dest.path().join("bin/sh")).unwrap(), Path::new("busybox"));
    }

    #[test]
    fn reports_whiteouts_without_materializing_them() {
        let data = build(|b| {
            file(b, "etc/keep", b"k");
            file(b, "etc/.wh.gone", b"");
            file(b, "var/.wh..wh..opq", b"");
        });
        let (dest, res, seen) = unpack(&data);
        res.unwrap();
        let root = dest.path().canonicalize().unwrap();
        assert_eq!(seen, vec![(root.join("etc/gone"), WhiteoutKind::File), (root.join("var"), WhiteoutKind::Opaque)]);
        assert!(!root.join("etc/.wh.gone").exists());
        assert!(root.join("var").is_dir());
    }

    #[test]
    fn detects_gzip_and_zstd() {
        let plain = build(|b| file(b, "hello", b"compressed"));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&plain).unwrap();
        let gz = gz.finish().unwrap();
        let zst = zstd::encode_all(&plain[..], 1).unwrap();
        for data in [plain.clone(), gz, zst] {
            let (dest, res, _) = unpack(&data);
            res.unwrap();
            assert_eq!(fs::read_to_string(dest.path().join("hello")).unwrap(), "compressed");
        }
    }

    #[test]
    fn rejects_whiteout_with_parent_dir() {
        let data = build(|b| raw(b, b"../.wh.evil"));
        let (_dest, res, seen) = unpack(&data);
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(seen.is_empty());
    }

    #[test]
    fn rejects_non_whiteout_entry_with_parent_dir() {
        let data = build(|b| raw(b, b"../../escape"));
        let (dest, res, seen) = unpack(&data);
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(seen.is_empty());
        let parent = dest.path().parent().unwrap();
        assert!(!parent.join("escape").exists());
        assert!(!parent.parent().unwrap().join("escape").exists());
    }

    #[test]
    fn skips_aufs_metadata() {
        let data = build(|b| {
            file(b, ".wh..wh.aufs", b"");
            dir(b, ".wh..wh.plnk/");
            file(b, ".wh..wh.plnk/123.456", b"x");
            file(b, "keep", b"k");
        });
        let (dest, res, seen) = unpack(&data);
        res.unwrap();
        assert!(seen.is_empty());
        assert!(!dest.path().join(".wh..wh.aufs").exists());
        assert!(!dest.path().join(".wh..wh.plnk").exists());
        assert!(dest.path().join("keep").exists());
    }

    #[test]
    fn rejects_whiteout_of_dot_or_empty() {
        for name in [&b"d/.wh."[..], &b"d/.wh.."[..]] {
            let data = build(|b| raw(b, name));
            let (_dest, res, seen) = unpack(&data);
            assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData, "{name:?}");
            assert!(seen.is_empty());
        }
    }

    #[test]
    fn rejects_whiteout_under_regular_file() {
        let data = build(|b| {
            file(b, "etc", b"x");
            raw(b, b"etc/.wh.y");
        });
        let (_dest, res, seen) = unpack(&data);
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(seen.is_empty());
    }

    #[test]
    fn rejects_whiteout_through_escaping_symlink() {
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().to_str().unwrap().to_string();
        let data = build(|b| {
            symlink(b, "link", &target);
            raw(b, b"link/sub/.wh.x");
        });
        let (_dest, res, seen) = unpack(&data);
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(seen.is_empty());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0, "nothing created outside");
    }
}
