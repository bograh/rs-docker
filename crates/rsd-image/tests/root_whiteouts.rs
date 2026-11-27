#![cfg(feature = "root-tests")]
use std::os::unix::fs::{FileTypeExt, MetadataExt};

use rsd_image::unpack::{WhiteoutKind, overlay_whiteout};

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
    assert_eq!(
        xattr::get(dir.path(), "trusted.overlay.opaque").unwrap().as_deref(),
        Some(&b"y"[..])
    );
}
