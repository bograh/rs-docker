#![cfg(feature = "root-tests")]
//! Upper dir → layer with real whiteouts and `trusted.*` xattrs (needs root).
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, lchown, symlink};
use std::path::{Path, PathBuf};

use nix::sys::stat::{Mode, SFlag, UtimensatFlags, mknod, utimensat};
use nix::sys::time::TimeSpec;
use tug_image::UnpackOptions;
use tug_image::layer::{diff_id, sanitize, write_tar};
use tug_image::unpack::{WhiteoutKind, overlay_whiteout, unpack_layer};

const OPAQUE: &str = "trusted.overlay.opaque";

fn set_mtime(p: &Path, secs: i64) {
    let t = TimeSpec::new(secs, 0);
    utimensat(nix::fcntl::AT_FDCWD, p, &t, &t, UtimensatFlags::NoFollowSymlink).unwrap();
}

fn whiteout(p: &Path) {
    mknod(p, SFlag::S_IFCHR, Mode::empty(), 0).unwrap();
}

/// (name, type, mode, size, link target) of every tar entry.
fn entries(data: &[u8]) -> Vec<(String, tar::EntryType, u32, u64, Option<String>)> {
    let mut ar = tar::Archive::new(data);
    ar.entries()
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            let h = e.header();
            let link = e.link_name_bytes().map(|l| String::from_utf8(l.into_owned()).unwrap());
            (
                String::from_utf8(e.path_bytes().into_owned()).unwrap(),
                h.entry_type(),
                h.mode().unwrap(),
                h.size().unwrap(),
                link,
            )
        })
        .collect()
}

#[test]
fn char_0_0_becomes_a_whiteout_entry() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("etc")).unwrap();
    fs::set_permissions(d.path().join("etc"), fs::Permissions::from_mode(0o755)).unwrap();
    whiteout(&d.path().join("etc/gone"));
    lchown(d.path().join("etc/gone"), Some(7), Some(8)).unwrap();
    set_mtime(&d.path().join("etc/gone"), 1234);
    let data = write_tar(d.path(), Vec::new()).unwrap();
    let names: Vec<_> = entries(&data).into_iter().map(|(n, t, m, s, _)| (n, t, m, s)).collect();
    assert_eq!(
        names,
        vec![
            ("etc/".to_string(), tar::EntryType::Directory, 0o755, 0),
            ("etc/.wh.gone".to_string(), tar::EntryType::Regular, 0, 0)
        ]
    );
    let mut ar = tar::Archive::new(&data[..]);
    let e = ar.entries().unwrap().nth(1).unwrap().unwrap();
    assert_eq!((e.header().uid().unwrap(), e.header().gid().unwrap(), e.header().mtime().unwrap()), (7, 8, 1234));
}

#[test]
fn opaque_dir_is_followed_by_its_marker() {
    let d = tempfile::tempdir().unwrap();
    let o = d.path().join("o");
    fs::create_dir(&o).unwrap();
    fs::write(o.join("a"), "a").unwrap();
    xattr::set(&o, OPAQUE, b"y").unwrap();
    let data = write_tar(d.path(), Vec::new()).unwrap();
    let got: Vec<_> = entries(&data).into_iter().map(|(n, t, ..)| (n, t)).collect();
    assert_eq!(
        got,
        vec![
            ("o/".to_string(), tar::EntryType::Directory),
            ("o/.wh..wh..opq".to_string(), tar::EntryType::Regular),
            ("o/a".to_string(), tar::EntryType::Regular),
        ]
    );
    // The overlay xattr itself is not a PAX record.
    let mut ar = tar::Archive::new(&data[..]);
    let mut e = ar.entries().unwrap().next().unwrap().unwrap();
    assert!(e.pax_extensions().unwrap().is_none());
}

#[test]
fn sanitize_strips_overlay_metadata_and_devices() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path().join("dir");
    fs::create_dir(&dir).unwrap();
    xattr::set(&dir, "trusted.overlay.origin", b"\0\xfborigin").unwrap();
    xattr::set(&dir, "trusted.overlay.impure", b"y").unwrap();
    let link = d.path().join("link");
    symlink("/etc/hostname", &link).unwrap();
    xattr::set(&link, "trusted.overlay.origin", b"o").unwrap();
    let opq = d.path().join("opq");
    fs::create_dir(&opq).unwrap();
    xattr::set(&opq, OPAQUE, b"y").unwrap();
    let not_y = d.path().join("not-y");
    fs::create_dir(&not_y).unwrap();
    xattr::set(&not_y, OPAQUE, b"x").unwrap();
    let null = dir.join("null");
    mknod(&null, SFlag::S_IFCHR, Mode::from_bits_truncate(0o666), nix::sys::stat::makedev(1, 3)).unwrap();
    whiteout(&dir.join("gone"));

    sanitize(d.path()).unwrap();
    assert_eq!(xattr::get(&dir, "trusted.overlay.origin").unwrap(), None);
    assert_eq!(xattr::get(&dir, "trusted.overlay.impure").unwrap(), None);
    assert_eq!(xattr::get(&link, "trusted.overlay.origin").unwrap(), None);
    assert_eq!(xattr::get(&opq, OPAQUE).unwrap().as_deref(), Some(&b"y"[..]));
    assert_eq!(xattr::get(&not_y, OPAQUE).unwrap(), None);
    assert!(fs::symlink_metadata(&null).is_err(), "c 1:3 removed");
    let wh = fs::symlink_metadata(dir.join("gone")).unwrap();
    assert!(wh.file_type().is_char_device() && wh.rdev() == 0, "whiteout kept");

    let r = tempfile::tempdir().unwrap();
    fs::create_dir(r.path().join("moved")).unwrap();
    xattr::set(r.path().join("moved"), "trusted.overlay.redirect", b"/old").unwrap();
    assert!(sanitize(r.path()).is_err(), "a redirect fails");
}

#[derive(Debug, PartialEq)]
struct Node {
    kind: &'static str,
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: Option<i64>,
}

/// Every entry below `root` (not following symlinks), by relative path.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Node> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            let ft = m.file_type();
            let kind = if ft.is_dir() {
                stack.push(p.clone());
                "dir"
            } else if ft.is_file() {
                "file"
            } else if ft.is_symlink() {
                "symlink"
            } else if ft.is_fifo() {
                "fifo"
            } else if ft.is_char_device() && m.rdev() == 0 {
                "whiteout"
            } else {
                panic!("unexpected {}", p.display())
            };
            // Only regular files' mtimes survive unpacking (`unpack_layer` makes FIFOs with
            // mkfifo and doesn't restore their mtime); whiteouts are made fresh, so only their
            // type is compared.
            let node = if kind == "whiteout" {
                Node { kind, mode: 0, uid: 0, gid: 0, mtime: None }
            } else {
                Node {
                    kind,
                    mode: m.mode() & 0o7777,
                    uid: m.uid(),
                    gid: m.gid(),
                    mtime: (kind == "file").then_some(m.mtime()),
                }
            };
            out.insert(p.strip_prefix(root).unwrap().to_path_buf(), node);
        }
    }
    out
}

/// Give everything below `root` but regular files the same mtime.
fn normalize_mtimes(root: &Path) {
    for (rel, node) in snapshot(root) {
        if node.kind != "file" {
            set_mtime(&root.join(rel), 5_000_000);
        }
    }
}

#[test]
fn round_trips_through_unpack_layer() {
    let src = tempfile::tempdir().unwrap();
    let s = src.path();
    fs::create_dir_all(s.join("home/app")).unwrap();
    fs::write(s.join("home/app/notes"), "notes").unwrap();
    for p in ["home/app", "home/app/notes"] {
        lchown(s.join(p), Some(1000), Some(1000)).unwrap();
    }
    fs::set_permissions(s.join("home/app"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(s.join("suid"), "x").unwrap();
    fs::set_permissions(s.join("suid"), fs::Permissions::from_mode(0o4755)).unwrap();
    fs::write(s.join("h1"), "hard").unwrap();
    fs::hard_link(s.join("h1"), s.join("h2")).unwrap();
    symlink("home/app/notes", s.join("ln")).unwrap();
    lchown(s.join("ln"), Some(1000), Some(1000)).unwrap();
    symlink("y".repeat(300), s.join("long")).unwrap();
    nix::unistd::mkfifo(&s.join("fifo"), Mode::from_bits_truncate(0o600)).unwrap();
    fs::set_permissions(s.join("fifo"), fs::Permissions::from_mode(0o600)).unwrap();
    whiteout(&s.join("gone"));
    fs::create_dir(s.join("opq")).unwrap();
    fs::write(s.join("opq/kept"), "k").unwrap();
    xattr::set(s.join("opq"), OPAQUE, b"y").unwrap();
    whiteout(&s.join("opq/also-gone"));
    let user_xattr = xattr::set(s.join("suid"), "user.tug_test", b"v").is_ok();
    for p in ["home/app/notes", "suid", "h1", "fifo", "opq/kept"] {
        set_mtime(&s.join(p), 1_500_000);
    }

    let data = write_tar(s, Vec::new()).unwrap();
    let names: Vec<_> = entries(&data).into_iter().map(|(n, ..)| n).collect();
    assert!(names.contains(&".wh.gone".to_string()) && names.contains(&"opq/.wh.also-gone".to_string()), "{names:?}");

    let dst = tempfile::tempdir().unwrap();
    unpack_layer(&data[..], dst.path(), &UnpackOptions::root(), &mut |p: &Path, k: WhiteoutKind| {
        overlay_whiteout(p, k)
    })
    .unwrap();

    assert_eq!(snapshot(dst.path()), snapshot(s));
    assert_eq!(xattr::get(dst.path().join("opq"), OPAQUE).unwrap().as_deref(), Some(&b"y"[..]));
    assert_eq!(fs::read_link(dst.path().join("long")).unwrap(), Path::new(&"y".repeat(300)));
    assert_eq!(fs::metadata(dst.path().join("h1")).unwrap().ino(), fs::metadata(dst.path().join("h2")).unwrap().ino());
    if user_xattr {
        assert_eq!(xattr::get(dst.path().join("suid"), "user.tug_test").unwrap().as_deref(), Some(&b"v"[..]));
    }

    normalize_mtimes(s);
    normalize_mtimes(dst.path());
    let (a, b) = (diff_id(s).unwrap(), diff_id(dst.path()).unwrap());
    assert_eq!(a, b);
    assert_eq!(a.file_bytes, 5 + 1 + 4 + 1);
}
