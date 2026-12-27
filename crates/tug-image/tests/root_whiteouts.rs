#![cfg(feature = "root-tests")]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

use tug_image::unpack::{WhiteoutKind, overlay_whiteout};

#[test]
fn file_whiteout_is_char_device_0_0() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("gone");
    overlay_whiteout(&p, WhiteoutKind::File).unwrap();
    let m = std::fs::symlink_metadata(&p).unwrap();
    assert!(m.file_type().is_char_device());
    assert_eq!(m.rdev(), 0);
}

#[test]
fn opaque_whiteout_sets_trusted_xattr() {
    let dir = tempfile::tempdir().unwrap();
    overlay_whiteout(dir.path(), WhiteoutKind::Opaque).unwrap();
    assert_eq!(xattr::get(dir.path(), "trusted.overlay.opaque").unwrap().as_deref(), Some(&b"y"[..]));
}

/// A PAX extended header whose records apply to the next entry.
fn pax(b: &mut tar::Builder<Vec<u8>>, records: &[(&str, &[u8])]) {
    let mut data = Vec::new();
    for (key, value) in records {
        // Each record is "<len> <key>=<value>\n", where <len> counts its own digits too.
        let body = 1 + key.len() + 1 + value.len() + 1;
        let mut len = body + 1;
        while len.to_string().len() + body != len {
            len = len.to_string().len() + body;
        }
        data.extend_from_slice(format!("{len} {key}=").as_bytes());
        data.extend_from_slice(value);
        data.push(b'\n');
    }
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(tar::EntryType::XHeader);
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    b.append_data(&mut h, "PaxHeaders/d", &data[..]).unwrap();
}

#[test]
fn restores_xattrs_except_trusted_overlay() {
    let mut b = tar::Builder::new(Vec::new());
    pax(&mut b, &[("SCHILY.xattr.user.keep", b"1"), ("SCHILY.xattr.trusted.overlay.opaque", b"y")]);
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(tar::EntryType::Directory);
    h.set_size(0);
    h.set_mode(0o755);
    h.set_uid(0);
    h.set_gid(0);
    b.append_data(&mut h, "d/", std::io::empty()).unwrap();
    let data = b.into_inner().unwrap();

    let dest = tempfile::tempdir().unwrap();
    tug_image::unpack::unpack_layer(&data[..], dest.path(), &tug_image::UnpackOptions::root(), &mut |_, _| Ok(()))
        .unwrap();
    let d = dest.path().join("d");
    assert_eq!(xattr::get(&d, "user.keep").unwrap().as_deref(), Some(&b"1"[..]));
    assert_eq!(xattr::get(&d, "trusted.overlay.opaque").unwrap(), None);
}

fn entry(b: &mut tar::Builder<Vec<u8>>, kind: tar::EntryType, path: &str, link: Option<&str>, data: &[u8]) {
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(kind);
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    h.set_uid(0);
    h.set_gid(0);
    match link {
        Some(t) => b.append_link(&mut h, path, t).unwrap(),
        None => b.append_data(&mut h, path, data).unwrap(),
    }
}

#[test]
fn xattrs_never_follow_symlinks_out_of_the_root() {
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().join("victim");
    std::fs::write(&outside, b"host").unwrap();
    let target = outside.to_str().unwrap();

    let mut b = tar::Builder::new(Vec::new());
    pax(&mut b, &[("SCHILY.xattr.user.tug_test", b"evil")]);
    entry(&mut b, tar::EntryType::Symlink, "x", Some(target), b"");
    entry(&mut b, tar::EntryType::Symlink, "y", Some(target), b"");
    pax(&mut b, &[("SCHILY.xattr.user.tug_test", b"evil2")]);
    entry(&mut b, tar::EntryType::Regular, "y", None, b"data");
    pax(&mut b, &[("SCHILY.xattr.user.tug_test", b"ok")]);
    entry(&mut b, tar::EntryType::Regular, "good", None, b"data");
    let data = b.into_inner().unwrap();

    let dest = tempfile::tempdir().unwrap();
    tug_image::unpack::unpack_layer(&data[..], dest.path(), &tug_image::UnpackOptions::root(), &mut |_, _| Ok(()))
        .unwrap();
    assert_eq!(xattr::get(&outside, "user.tug_test").unwrap(), None);
    assert_eq!(xattr::get(dest.path().join("good"), "user.tug_test").unwrap().as_deref(), Some(&b"ok"[..]));
    assert_eq!(xattr::get(dest.path().join("y"), "user.tug_test").unwrap().as_deref(), Some(&b"evil2"[..]));
    assert_eq!(std::fs::read(&outside).unwrap(), b"host");
}
