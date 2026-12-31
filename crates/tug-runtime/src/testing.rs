//! Hermetic container fixtures for tests (feature `test-support`).
//!
//! Builds a two-layer image in an `tug_image::Store` from the host's own binaries and their
//! shared libraries (found with `ldd`), so root tests need neither the network nor busybox.
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use tug_image::oci::{ContainerConfig, ImageConfigFile, RootFs};
use tug_image::{Digest, ImageRecord, LayerMeta, Platform, Store};

use crate::cgroup::{Cgroup, Limits};
use crate::overlay;
use crate::spec::{Cleanup, NetworkMode, ProcessSpec, RuntimeSpec};

pub const TEST_CGROUP_PARENT: &str = "/sys/fs/cgroup/tug-test";
pub const HOSTNAME: &str = "tug-test";
/// Copied from the host into the image's `/bin` (with their libraries).
pub const BINARIES: [&str; 11] = ["sh", "cat", "sleep", "id", "dd", "mknod", "nc", "true", "unshare", "mkdir", "rm"];
/// The image's real passwd; `/etc/passwd` is an absolute symlink to it.
pub const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\n\
                          app:x:1000:1000:app:/home/app:/bin/sh\n\
                          ghost:x:4242:4242:ghost:/:/bin/sh\n";
pub const GROUP: &str = "root:x:0:\napp:x:1000:\nextra:x:2000:app\nghost:x:4242:\n";

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A container ID unique within this test run.
pub fn unique_id(tag: &str) -> String {
    format!("{tag}-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed))
}

const BIN_LAYER: &str = "tug-test-layer-bin-v5";
const ETC_LAYER: &str = "tug-test-layer-etc-v1";

/// Commit the fixture image's layers to `store` (idempotent); returns layer dirs top-first.
pub fn image_layers(store: &Store) -> io::Result<Vec<PathBuf>> {
    let bin = commit(store, BIN_LAYER, None, build_bin_layer)?;
    let etc = commit(store, ETC_LAYER, Some(&bin), build_etc_layer)?;
    Ok(vec![store.layer_dir(&etc), store.layer_dir(&bin)])
}

/// Register the fixture image in `store` under `reference` (`Cmd: ["sh"]`, `PATH=/bin`),
/// committing its layers first. The record's `chain_ids` are bottom to top: `[bin, etc]`.
pub fn fixture_image(store: &Store, reference: &str) -> io::Result<ImageRecord> {
    image_layers(store)?;
    let chain_ids = vec![Digest::of(BIN_LAYER.as_bytes()), Digest::of(ETC_LAYER.as_bytes())];
    let host = Platform::host();
    let config = ImageConfigFile {
        architecture: host.architecture,
        os: "linux".to_string(),
        created: None,
        config: ContainerConfig {
            env: Some(vec!["PATH=/bin".to_string()]),
            cmd: Some(vec!["sh".to_string()]),
            ..ContainerConfig::default()
        },
        rootfs: RootFs { kind: "layers".to_string(), diff_ids: chain_ids.clone() },
        ..ImageConfigFile::default()
    };
    let config_bytes = serde_json::to_vec(&config).map_err(io::Error::other)?;
    let config_digest = store.put_blob(&config_bytes).map_err(io::Error::other)?;
    let manifest_digest =
        store.put_blob(format!("tug-test manifest for {reference}").as_bytes()).map_err(io::Error::other)?;
    let rec = ImageRecord {
        reference: reference.to_string(),
        manifest_digest,
        config_digest,
        chain_ids,
        size: config_bytes.len() as u64,
        created: None,
    };
    store.put_image(rec.clone()).map_err(io::Error::other)?;
    Ok(rec)
}

fn commit(store: &Store, name: &str, parent: Option<&Digest>, fill: fn(&Path) -> io::Result<()>) -> io::Result<Digest> {
    let chain_id = Digest::of(name.as_bytes());
    if store.has_layer(&chain_id) {
        return Ok(chain_id);
    }
    let tmp = store.temp_dir().map_err(io::Error::other)?;
    let staged = tmp.path().join("diff");
    fs::create_dir(&staged)?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))?;
    fill(&staged)?;
    let meta = LayerMeta { chain_id: chain_id.clone(), diff_id: chain_id.clone(), parent: parent.cloned(), size: 0 };
    store.commit_layer(&staged, &meta).map_err(io::Error::other)?;
    Ok(chain_id)
}

fn build_bin_layer(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("bin"))?;
    for name in BINARIES {
        let host = host_binary(name)?;
        fs::copy(&host, root.join("bin").join(name))?;
        for lib in shared_libs(&host)? {
            let dst = root.join(lib.strip_prefix("/").unwrap_or(&lib));
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if !dst.exists() {
                fs::copy(&lib, &dst)?;
            }
        }
    }
    for d in ["proc", "sys", "dev", "tmp", "root", "home/app"] {
        fs::create_dir_all(root.join(d))?;
    }
    fs::set_permissions(root.join("tmp"), fs::Permissions::from_mode(0o1777))
}

fn build_etc_layer(root: &Path) -> io::Result<()> {
    fs::create_dir_all(root.join("etc/passwd.d"))?;
    fs::write(root.join("etc/passwd.d/real"), PASSWD)?;
    // Absolute on purpose: user lookup must resolve it inside the container.
    symlink("/etc/passwd.d/real", root.join("etc/passwd"))?;
    fs::write(root.join("etc/group"), GROUP)
}

fn host_binary(name: &str) -> io::Result<PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].iter().map(|d| Path::new(d).join(name)).find(|p| p.exists()).ok_or_else(
        || {
            let message = match name {
                "nc" => "nc is required for the networking root tests (apt install netcat-openbsd)".to_string(),
                _ => format!("host binary {name} not found"),
            };
            io::Error::new(io::ErrorKind::NotFound, message)
        },
    )
}

fn shared_libs(bin: &Path) -> io::Result<Vec<PathBuf>> {
    let out = Command::new("ldd").arg(bin).output()?;
    if !out.status.success() {
        return Ok(Vec::new()); // static binary
    }
    Ok(parse_ldd(&String::from_utf8_lossy(&out.stdout)))
}

/// Absolute library paths from `ldd` output.
pub fn parse_ldd(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|l| {
            let rest = l.split_once("=>").map_or(l, |(_, r)| r);
            rest.split_whitespace().next().filter(|p| p.starts_with('/')).map(PathBuf::from)
        })
        .collect()
}

/// Build the fixture image under `base/store`, then `prepare_with_layers`.
pub fn prepare(base: &Path, id: &str, args: &[&str], limits: &Limits) -> io::Result<RuntimeSpec> {
    let store = Store::open(base.join("store")).map_err(io::Error::other)?;
    let layers = image_layers(&store)?;
    prepare_with_layers(base, id, &layers, args, limits)
}

/// Mount an overlay of `layers` (top-first) at `base/containers/<id>/merged`, create the
/// cgroup `TEST_CGROUP_PARENT/<id>` with `limits`, and return a spec running `args` as root
/// with `PATH=/bin`, hostname `tug-test` and `NetworkMode::None`.
pub fn prepare_with_layers(
    base: &Path,
    id: &str,
    layers: &[PathBuf],
    args: &[&str],
    limits: &Limits,
) -> io::Result<RuntimeSpec> {
    let state_dir = base.join("containers").join(id);
    let rootfs = state_dir.join("merged");
    overlay::mount_overlay(layers, &state_dir.join("upper"), &state_dir.join("work"), &rootfs)
        .map_err(io::Error::other)?;
    let cgroup = match create_cgroup(id, limits) {
        Ok(cg) => cg,
        Err(e) => {
            let _ = overlay::unmount(&rootfs);
            return Err(io::Error::other(e));
        }
    };
    Ok(RuntimeSpec {
        id: id.to_string(),
        state_dir,
        rootfs,
        cgroup: cgroup.path().to_path_buf(),
        hostname: HOSTNAME.to_string(),
        process: ProcessSpec {
            args: args.iter().map(|s| s.to_string()).collect(),
            env: vec!["PATH=/bin".to_string()],
            cwd: "/".to_string(),
            user: String::new(),
            tty: false,
            stdin: false,
        },
        mounts: Vec::new(),
        network: NetworkMode::None,
        cleanup: Cleanup::default(),
        log: Default::default(),
        seccomp: Default::default(),
        init: false,
        // Root tests run as root on cgroup v2, so they exercise the filter by default.
        device_filter: true,
    })
}

/// `Cgroup::create` under `TEST_CGROUP_PARENT`, retried when a concurrent `teardown`
/// removed the (then empty) parent between its creation and the child's.
fn create_cgroup(id: &str, limits: &Limits) -> crate::Result<Cgroup> {
    let mut attempt = 0;
    loop {
        match Cgroup::create(Path::new(TEST_CGROUP_PARENT), id, limits) {
            Err(crate::RuntimeError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound && attempt < 5 => {
                attempt += 1;
            }
            r => return r,
        }
    }
}

/// Best-effort: kill everything in the cgroup, remove it, unmount the rootfs, and remove
/// `TEST_CGROUP_PARENT` once no test cgroup is left in it (EBUSY while others are).
pub fn teardown(spec: &RuntimeSpec) {
    let _ = Cgroup::open(&spec.cgroup).remove();
    let _ = overlay::unmount(&spec.rootfs);
    let _ = fs::remove_dir(TEST_CGROUP_PARENT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ldd_output() {
        let out = "\tlinux-vdso.so.1 (0x00007ffd)\n\
                   \tlibselinux.so.1 => /lib/x86_64-linux-gnu/libselinux.so.1 (0x00007f)\n\
                   \tlibc.so.6 => /lib/x86_64-linux-gnu/libc.so.6 (0x00007f)\n\
                   \t/lib64/ld-linux-x86-64.so.2 (0x00007f)\n";
        assert_eq!(
            parse_ldd(out),
            vec![
                PathBuf::from("/lib/x86_64-linux-gnu/libselinux.so.1"),
                PathBuf::from("/lib/x86_64-linux-gnu/libc.so.6"),
                PathBuf::from("/lib64/ld-linux-x86-64.so.2"),
            ]
        );
        assert!(parse_ldd("\tnot a dynamic executable\n").is_empty());
    }

    #[test]
    fn builds_fixture_layers_unprivileged() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("store")).unwrap();
        let layers = image_layers(&store).unwrap();
        assert_eq!(layers.len(), 2);
        assert!(layers[1].join("bin/sh").exists());
        assert!(layers[1].join("bin/id").exists());
        assert_eq!(fs::read_link(layers[0].join("etc/passwd")).unwrap(), Path::new("/etc/passwd.d/real"));
        assert_eq!(image_layers(&store).unwrap(), layers, "idempotent");
    }
}
