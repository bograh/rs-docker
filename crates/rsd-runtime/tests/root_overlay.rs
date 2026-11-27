#![cfg(feature = "root-tests")]
use std::fs;
use std::path::PathBuf;

use rsd_runtime::overlay::{is_mounted, mount_overlay, unmount};

#[test]
fn mounts_sixty_store_style_layers() {
    let base = tempfile::tempdir().unwrap();
    // Store-style paths: layers/<64 hex>/diff, bottom layer i = 0.
    let mut layers = Vec::new();
    for i in 0..60u32 {
        let dir = base.path().join("layers").join(format!("{i:064x}")).join("diff");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("f{i}")), i.to_string()).unwrap();
        fs::write(dir.join("same"), i.to_string()).unwrap();
        layers.push(dir);
    }
    layers.reverse(); // top first
    let absolute: usize = layers.iter().map(|p| p.as_os_str().len() + 1).sum();
    assert!(absolute > 4096, "fixture must exceed the page-size limit with absolute paths");

    let c = base.path().join("containers/c1");
    let merged = c.join("merged");
    mount_overlay(&layers, &c.join("upper"), &c.join("work"), &merged).unwrap();
    assert!(is_mounted(&merged).unwrap());
    for i in 0..60 {
        assert_eq!(fs::read_to_string(merged.join(format!("f{i}"))).unwrap(), i.to_string());
    }
    assert_eq!(fs::read_to_string(merged.join("same")).unwrap(), "59", "top layer wins");
    fs::write(merged.join("new"), "x").unwrap();
    assert!(c.join("upper/new").exists(), "writes land in upper");
    assert!(!layers[0].join("new").exists());

    unmount(&merged).unwrap();
    assert!(!is_mounted(&merged).unwrap());
    unmount(&merged).unwrap();
}

#[test]
fn missing_layer_is_an_error() {
    let base = tempfile::tempdir().unwrap();
    let c = base.path().join("c");
    let r = mount_overlay(&[PathBuf::from("/nonexistent/layer")], &c.join("upper"), &c.join("work"), &c.join("m"));
    assert!(r.is_err());
}
