use std::os::unix::fs::PermissionsExt;

use super::*;

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn create_makes_the_layout_private() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    assert_eq!(mode(&builds_dir(root.path())), 0o700);
    let dir = BuildDir::create(&d.config.root).unwrap();
    assert_eq!(dir.id.len(), 64);
    assert!(dir.id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(dir.path, builds_dir(root.path()).join(&dir.id));
    for p in [dir.path.clone(), dir.context(), dir.empty()] {
        assert_eq!(mode(&p), 0o700, "{}", p.display());
    }
    assert_eq!(fs::read_dir(dir.empty()).unwrap().count(), 0);
    let other = BuildDir::create(&d.config.root).unwrap();
    assert_ne!(other.id, dir.id);
}

fn populate(dir: &BuildDir) {
    fs::write(dir.context().join("Dockerfile"), "FROM scratch\n").unwrap();
    make_dir(&dir.path.join(STEP), 0o700).unwrap();
    make_dir(&dir.path.join(STEP).join("upper"), 0o755).unwrap();
    fs::write(dir.path.join(STEP).join("upper/f"), "x").unwrap();
}

#[tokio::test]
async fn cleanup_removes_the_dir_and_the_lease() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    populate(&dir);
    {
        let g = d.image_gate.clone().read_owned().await;
        d.build_leases.hold(&g, &dir.id, [tug_image::Digest::of(b"l")]);
    }
    cleanup(&d, &dir);
    assert!(!dir.path.exists());
    assert!(d.build_leases.chains().is_empty());
    // A second cleanup is harmless.
    cleanup(&d, &dir);
}

fn write_run_json(dir: &BuildDir) {
    let run_id = "ab".repeat(32);
    fs::write(dir.run_json(), format!(r#"{{"id":"{run_id}"}}"#)).unwrap();
    make_dir(&dir.run_dir(), 0o700).unwrap();
    assert_eq!(read_run_id(&dir.path).as_deref(), Some(run_id.as_str()));
}

#[test]
fn cleanup_without_a_shim_still_removes_the_dir() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    populate(&dir);
    write_run_json(&dir);
    cleanup(&d, &dir);
    assert!(!dir.path.exists());
}

#[tokio::test]
async fn recover_removes_every_build_dir() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let plain = BuildDir::create(&d.config.root).unwrap();
    populate(&plain);
    let running = BuildDir::create(&d.config.root).unwrap();
    populate(&running);
    write_run_json(&running);
    recover(&d).await;
    assert!(!plain.path.exists() && !running.path.exists());
    assert!(builds_dir(root.path()).is_dir());
    assert_eq!(fs::read_dir(builds_dir(root.path())).unwrap().count(), 0);
}

#[test]
fn run_ids_that_are_not_hex_are_ignored() {
    let root = tempfile::tempdir().unwrap();
    for bad in [r#"{"id":"../../etc"}"#, r#"{"id":"abc"}"#, "not json"] {
        fs::write(root.path().join(RUN_JSON), bad).unwrap();
        assert_eq!(read_run_id(root.path()), None, "{bad}");
    }
    fs::remove_file(root.path().join(RUN_JSON)).unwrap();
    assert_eq!(read_run_id(root.path()), None);
}

#[test]
fn mounts_under_are_deepest_first() {
    let info = "\
22 1 8:1 / / rw - ext4 /dev/sda1 rw
30 22 0:40 / /var/lib/tug/builds/b1/step/merged rw - overlay overlay rw
31 22 0:41 / /var/lib/tug/builds/b1/step/init-merged rw - overlay overlay rw
32 22 0:42 / /var/lib/tug/builds/b1/src/merged rw - overlay overlay rw
33 30 0:43 / /var/lib/tug/builds/b1/step/merged/proc rw - proc proc rw
34 22 0:44 / /var/lib/tug/builds/b10/step/merged rw - overlay overlay rw
35 22 0:45 / /var/lib/tug/builds/b1/with\\040space rw - overlay overlay rw
36 22 0:46 / /var/lib/tug/containers/c/merged rw - overlay overlay rw
37 30 0:47 / /var/lib/tug/builds/b1/step/merged rw - overlay overlay rw
";
    let got = mounts_under(info, Path::new("/var/lib/tug/builds/b1"));
    let want = [
        "/var/lib/tug/builds/b1/with space",
        "/var/lib/tug/builds/b1/step/merged/proc",
        "/var/lib/tug/builds/b1/step/merged",
        "/var/lib/tug/builds/b1/step/merged",
        "/var/lib/tug/builds/b1/step/init-merged",
        "/var/lib/tug/builds/b1/src/merged",
    ];
    assert_eq!(got, want.iter().map(PathBuf::from).collect::<Vec<_>>());
    // Every mount comes before any mount it sits on.
    for (i, a) in got.iter().enumerate() {
        assert!(got[i + 1..].iter().all(|b| !b.starts_with(a) || b == a), "{a:?} before a child");
    }
    assert!(mounts_under(info, Path::new("/var/lib/tug/builds/none")).is_empty());
}

#[test]
fn unmount_and_remove_refuses_a_dir_still_mounted() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("b1");
    make_dir(&dir, 0o700).unwrap();
    make_dir(&dir.join("merged"), 0o700).unwrap();
    // The unmount "fails" (does nothing), so the mount is still listed afterwards.
    let info =
        format!("22 1 8:1 / / rw - ext4 /dev/sda1 rw\n30 22 0:40 / {}/merged rw - overlay overlay rw\n", dir.display());
    let err = unmount_and_remove_with(&dir, |_| Ok(()), || Ok(info.clone())).unwrap_err();
    assert!(err.to_string().contains("still mounted"), "{err}");
    assert!(dir.join("merged").is_dir());
    // With nothing mounted under it, it goes.
    unmount_and_remove_with(&dir, |_| Ok(()), || Ok(String::new())).unwrap();
    assert!(!dir.exists());
}
