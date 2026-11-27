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
    archive.set_unpack_xattrs(opts.preserve_ownership);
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
            let file_size = if entry.header().entry_type().is_file() { entry.size() } else { 0 };
            // unpack_in refuses symlink escapes itself, and returns Ok(false) (skipping the
            // entry) when the path contains `..`; treat that as a hard error.
            if !entry.unpack_in(&root)? {
                return Err(unsafe_path(&path, "contains .."));
            }
            size += file_size;
        }
    }
    Ok(size)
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
    let (dir_part, leaf) = if is_dir {
        (clean.as_path(), None)
    } else {
        (clean.parent().unwrap_or(Path::new("")), clean.file_name())
    };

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
        assert_eq!(
            seen,
            vec![(root.join("etc/gone"), WhiteoutKind::File), (root.join("var"), WhiteoutKind::Opaque)]
        );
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
