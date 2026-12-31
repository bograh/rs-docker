//! End-to-end `tug build` tests: a real daemon builds from a Dockerfile, then the image is
//! checked in the store's layer dirs and config blobs and by running it. They need root:
//! `cargo test -p tugd --features tugd/root-tests` (the controller runs them).
//!
//! The fixture has no `ls`, `stat` or `tar`, so file metadata is read from the host.
#![cfg(feature = "root-tests")]

mod support;

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use support::{BuildOpts, BuildResult, CGROUP_PARENT, Daemon, FIXTURE, SHIM_CGROUP, read_until, req, req_net};
use tug_api::build::BuildEvent;
use tug_api::container::{ContainerCreate, HealthStatus, ImageDeleteResponse, PruneResponse};
use tug_api::image::ImageSummary;
use tug_client::client::image_path;
use tug_image::Digest;

/// The fixture image has two layers.
const FIXTURE_LAYERS: usize = 2;
/// A fixed source mtime for context files.
const MTIME: u64 = 1_500_000_000;

// ---- helpers ----

/// The image ID of a build that must succeed; panics with everything it printed otherwise.
fn expect_ok(r: &BuildResult) -> String {
    match &r.1 {
        Ok(id) => id.clone(),
        Err(e) => panic!("build failed: {e}\n{}", printed(&r.0)),
    }
}

/// The error text of a build that must fail.
fn expect_err(r: &BuildResult) -> String {
    match &r.1 {
        Ok(id) => panic!("build succeeded ({id}), expected a failure\n{}", printed(&r.0)),
        Err(e) => e.clone(),
    }
}

/// Everything the build printed, as the CLI would show it.
fn printed(events: &[BuildEvent]) -> String {
    let mut s = String::new();
    for e in events {
        match e {
            BuildEvent::Status { text } | BuildEvent::Output { text } => s.push_str(text),
            BuildEvent::Warning { message } => s.push_str(&format!("[Warning] {message}\n")),
            BuildEvent::Done { image_id, .. } => s.push_str(&format!("<done {image_id}>\n")),
            BuildEvent::Error { message, code } => s.push_str(&format!("<error {message} code={code:?}>\n")),
        }
    }
    s
}

fn status_lines(events: &[BuildEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            BuildEvent::Status { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The 12-hex ID in the ` ---> Running in <id>` line.
fn running_in(events: &[BuildEvent]) -> String {
    status_lines(events)
        .iter()
        .find_map(|t| t.trim().strip_prefix("---> Running in ").map(str::to_string))
        .unwrap_or_else(|| panic!("no Running in line\n{}", printed(events)))
}

/// A create request for `image` with its own command, or `cmd`.
fn run_req(image: &str, cmd: Option<&[&str]>) -> ContainerCreate {
    ContainerCreate {
        image: image.to_string(),
        cmd: cmd.map(|c| c.iter().map(|s| s.to_string()).collect()),
        ..req(&[])
    }
}

/// Run `image` and return its stdout and exit code.
async fn run_image(d: &Daemon, image: &str, cmd: Option<&[&str]>) -> (String, i32) {
    let (out, err, code) = support::run_capture(d, run_req(image, cmd)).await;
    if !err.is_empty() {
        eprintln!("stderr of {image}: {}", String::from_utf8_lossy(&err));
    }
    (String::from_utf8_lossy(&out).into_owned(), code)
}

async fn chain_ids(d: &Daemon, id: &str) -> Vec<Digest> {
    d.image(id).await.chain_ids
}

/// The layer dir of the image's top layer.
async fn top_layer(d: &Daemon, id: &str) -> PathBuf {
    d.layer_dir(chain_ids(d, id).await.last().expect("a layer"))
}

/// The topmost layer entry for `path` (absolute, in the image), or `None`.
async fn find(d: &Daemon, id: &str, path: &str) -> Option<PathBuf> {
    let rel = path.trim_start_matches('/');
    chain_ids(d, id).await.iter().rev().map(|c| d.layer_dir(c).join(rel)).find(|p| p.symlink_metadata().is_ok())
}

async fn meta(d: &Daemon, id: &str, path: &str) -> std::fs::Metadata {
    let p = find(d, id, path).await.unwrap_or_else(|| panic!("{path} is in no layer of {id}"));
    p.symlink_metadata().expect("lstat")
}

/// Every entry under `dir`, relative, sorted; directories end in `/`.
fn tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            let rel = path.strip_prefix(base).expect("under base").to_string_lossy().into_owned();
            if entry.file_type().expect("file type").is_dir() {
                out.push(format!("{rel}/"));
                walk(base, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The value of xattr `name` on `path` (not following symlinks).
fn xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    let p = CString::new(path.as_os_str().as_bytes()).expect("path");
    let n = CString::new(name).expect("name");
    let mut buf = vec![0u8; 256];
    // SAFETY: both strings are NUL-terminated and `buf` is valid for `buf.len()` bytes.
    let len = unsafe { libc::lgetxattr(p.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if len < 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some(buf)
}

fn set_mtime(path: &Path, secs: u64) {
    let f = std::fs::File::options().write(true).open(path).expect("open for mtime");
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs)).expect("set mtime");
}

fn chown(path: &Path, uid: u32, gid: u32) {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid)).expect("chown");
}

/// Mount points at or under `dir`, from this process's mountinfo.
fn mounts_under(dir: &Path) -> Vec<String> {
    let dir = dir.to_string_lossy().into_owned();
    let info = std::fs::read_to_string("/proc/self/mountinfo").expect("mountinfo");
    info.lines()
        .filter_map(|l| l.split_whitespace().nth(4))
        .filter(|m| *m == dir || m.starts_with(&format!("{dir}/")))
        .map(str::to_string)
        .collect()
}

/// Cgroup leaves under the daemon's parent whose name starts with `short`.
fn cgroups_of(short: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(CGROUP_PARENT) else { return Vec::new() };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(short))
        .collect()
}

fn builds_left(d: &Daemon) -> Vec<String> {
    match std::fs::read_dir(d.builds_dir()) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => Vec::new(),
    }
}

/// PIDs in the shim cgroup.
fn shim_procs() -> Vec<i32> {
    std::fs::read_to_string(Path::new(SHIM_CGROUP).join("cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// The shims of this daemon's RUN steps: shim-cgroup processes holding a file under
/// `<root>/builds` (the RUN's log), or parents of a process in the RUN's cgroup. Other
/// tests' shims share the cgroup, so they are told apart this way.
fn build_shims(d: &Daemon, short: &str) -> Vec<i32> {
    let builds = d.builds_dir();
    let mut parents = Vec::new();
    for leaf in cgroups_of(short) {
        let procs =
            std::fs::read_to_string(Path::new(CGROUP_PARENT).join(leaf).join("cgroup.procs")).unwrap_or_default();
        for pid in procs.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            if let Some(ppid) = ppid(pid) {
                parents.push(ppid);
            }
        }
    }
    shim_procs()
        .into_iter()
        .filter(|pid| {
            parents.contains(pid)
                || std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                    fds.filter_map(|e| e.ok())
                        .filter_map(|e| std::fs::read_link(e.path()).ok())
                        .any(|target| target.starts_with(&builds))
                })
        })
        .collect()
}

fn ppid(pid: i32) -> Option<i32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find_map(|l| l.strip_prefix("PPid:")).and_then(|v| v.trim().parse().ok())
}

/// Whether `pid` exists and is not a zombie.
fn alive(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return false };
    // The state follows the parenthesized command name.
    let state = stat.rsplit_once(')').and_then(|(_, rest)| rest.trim_start().chars().next());
    state.is_some_and(|s| s != 'Z' && s != 'X')
}

/// Wait up to `secs` for `cond`, then assert it with `what`.
async fn eventually(secs: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < deadline, "{what} (after {secs}s)");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Nothing of the build with RUN `short` is left: no build dir, no mount, no cgroup, no shim.
async fn assert_build_gone(d: &Daemon, short: &str, shims: &[i32], secs: u64) {
    let builds = d.builds_dir();
    eventually(secs, "the build dir is left", || builds_left(d).is_empty()).await;
    eventually(secs, "a mount under builds/ is left", || mounts_under(&builds).is_empty()).await;
    eventually(secs, "the RUN's cgroup is left", || cgroups_of(short).is_empty()).await;
    eventually(secs, "the RUN's shim is alive", || shims.iter().all(|&p| !alive(p))).await;
}

async fn images(d: &Daemon) -> Vec<ImageSummary> {
    d.client.get("/images").await.expect("images")
}

async fn prune(d: &Daemon) -> PruneResponse {
    d.client.post::<(), _>("/images/prune", None).await.expect("image prune")
}

async fn rmi(d: &Daemon, reference: &str) -> ImageDeleteResponse {
    d.client.delete(&image_path(reference)).await.expect("rmi")
}

/// A gzipped tar holding `x/` and `x/1` ("one\n"), both owned by 42:42.
fn tar_gz() -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut b = tar::Builder::new(gz);
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_uid(42);
    dir.set_gid(42);
    dir.set_size(0);
    dir.set_mtime(MTIME);
    b.append_data(&mut dir, "x/", std::io::empty()).expect("tar dir");
    let mut file = tar::Header::new_gnu();
    file.set_entry_type(tar::EntryType::Regular);
    file.set_mode(0o644);
    file.set_uid(42);
    file.set_gid(42);
    file.set_size(4);
    file.set_mtime(MTIME);
    b.append_data(&mut file, "x/1", &b"one\n"[..]).expect("tar file");
    let mut gz = b.into_inner().expect("finish tar");
    gz.flush().expect("flush");
    gz.finish().expect("finish gzip")
}

// ---- tests ----

#[tokio::test(flavor = "current_thread")]
async fn copy_run_and_metadata_make_a_runnable_image() {
    let d = Daemon::start();
    let dockerfile = format!(
        "FROM {FIXTURE}\nENV GREETING=hi\nWORKDIR /app\nCOPY hello.txt .\n\
         RUN echo \"$GREETING\" > out && cat hello.txt >> out\nCMD [\"cat\", \"/app/out\"]\n"
    );
    let r = d.build(&dockerfile, &[("hello.txt", b"hello file\n")], BuildOpts::tag("built:1")).await;
    let id = expect_ok(&r);
    let text = printed(&r.0);
    assert!(text.contains("Running in"), "{text}");
    assert!(text.contains("Removing intermediate container"), "{text}");
    assert!(text.contains("Successfully tagged built:1"), "{text}");

    let (out, code) = run_image(&d, "built:1", None).await;
    assert_eq!((out.as_str(), code), ("hi\nhello file\n", 0));
    let list = images(&d).await;
    let row = list.iter().find(|i| i.id == id).expect("built image listed");
    assert!(row.repo_tags.contains(&"built:1".to_string()), "{row:?}");
    assert_eq!(chain_ids(&d, &id).await.len(), FIXTURE_LAYERS + 3);
}

#[tokio::test(flavor = "current_thread")]
async fn run_layer_has_no_runtime_artifacts() {
    let d = Daemon::start();
    let r = d.build(&format!("FROM {FIXTURE}\nRUN echo x > /tmp/x\n"), &[], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let layer = top_layer(&d, &id).await;
    assert_eq!(tree(&layer), ["tmp/", "tmp/x"]);

    let r = d.build(&format!("FROM {FIXTURE}\nRUN echo y > /etc/y\n"), &[], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let layer = top_layer(&d, &id).await;
    assert_eq!(tree(&layer), ["etc/", "etc/y"]);
    let fixture = d.image(FIXTURE).await;
    let base_etc = d.layer_dir(&fixture.chain_ids[1]).join("etc").symlink_metadata().expect("fixture /etc");
    let etc = layer.join("etc").symlink_metadata().expect("layer etc");
    assert_eq!(etc.mode(), base_etc.mode());
    assert_eq!((etc.uid(), etc.gid()), (base_etc.uid(), base_etc.gid()));
    assert!(layer.join("etc/hosts").symlink_metadata().is_err(), "etc/hosts leaked into the layer");
}

#[tokio::test(flavor = "current_thread")]
async fn whiteouts_and_opaque_dirs() {
    let d = Daemon::start();
    let dockerfile = format!(
        "FROM {FIXTURE}\nRUN mkdir /d && echo a > /d/a\nRUN rm -rf /d && mkdir /d && echo b > /d/b\nRUN rm /etc/group\n"
    );
    let r = d.build(&dockerfile, &[], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let (out, _) = run_image(&d, &id, Some(&["sh", "-c", "cat /d/a /d/b 2>/dev/null"])).await;
    assert_eq!(out, "b\n");
    let (out, _) = run_image(&d, &id, Some(&["sh", "-c", "test -e /etc/group || echo gone"])).await;
    assert_eq!(out, "gone\n");

    let chains = chain_ids(&d, &id).await;
    assert_eq!(chains.len(), FIXTURE_LAYERS + 3);
    let opaque = d.layer_dir(&chains[FIXTURE_LAYERS + 1]).join("d");
    assert_eq!(xattr(&opaque, "trusted.overlay.opaque").as_deref(), Some(&b"y"[..]), "d is not opaque");
    let group = d.layer_dir(&chains[FIXTURE_LAYERS + 2]).join("etc/group").symlink_metadata().expect("whiteout");
    assert!(group.file_type().is_char_device(), "etc/group is not a whiteout: {group:?}");
    assert_eq!(group.rdev(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn multi_stage_and_target() {
    let d = Daemon::start();
    let file = |from: &str| {
        format!(
            "FROM {FIXTURE} AS build\nRUN echo built > /artifact\nFROM {FIXTURE}\nCOPY --from={from} /artifact /artifact\n"
        )
    };
    for from in ["build", "0"] {
        let r = d.build(&file(from), &[], BuildOpts::default()).await;
        let id = expect_ok(&r);
        let (out, code) = run_image(&d, &id, Some(&["cat", "/artifact"])).await;
        assert_eq!((out.as_str(), code), ("built\n", 0), "--from={from}");
    }

    let opts = BuildOpts { target: Some("build".to_string()), ..BuildOpts::default() };
    let r = d.build(&file("build"), &[], opts).await;
    let id = expect_ok(&r);
    let (out, code) = run_image(&d, &id, Some(&["cat", "/artifact"])).await;
    assert_eq!((out.as_str(), code), ("built\n", 0));
    let steps: Vec<String> = status_lines(&r.0).into_iter().filter(|t| t.starts_with("Step ")).collect();
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert!(steps.iter().all(|s| s.contains("/2 : ")), "{steps:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn build_args_and_scoping() {
    let d = Daemon::start();
    let dockerfile = format!("ARG BASE={FIXTURE}\nFROM $BASE\nARG MSG=default\nRUN echo $MSG > /msg\n");
    let args = |pairs: &[(&str, &str)]| BuildOpts {
        build_args: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>(),
        ..BuildOpts::default()
    };

    let r = d.build(&dockerfile, &[], args(&[("MSG", "hello")])).await;
    let id = expect_ok(&r);
    assert_eq!(run_image(&d, &id, Some(&["cat", "/msg"])).await.0, "hello\n");
    let env = d.image_config(&id).config.env.unwrap_or_default();
    assert!(!env.iter().any(|e| e.starts_with("MSG=")), "{env:?}");

    let r = d.build(&dockerfile, &[], args(&[])).await;
    let id = expect_ok(&r);
    assert_eq!(run_image(&d, &id, Some(&["cat", "/msg"])).await.0, "default\n");

    let r = d.build(&dockerfile, &[], args(&[("NOPE", "1")])).await;
    expect_ok(&r);
    let warned = r.0.iter().any(|e| {
        matches!(e, BuildEvent::Warning { message } if message.contains("[NOPE]") && message.contains("not consumed"))
    });
    assert!(warned, "{}", printed(&r.0));
}

#[tokio::test(flavor = "current_thread")]
async fn chown_chmod_and_dockerignore() {
    let d = Daemon::start();
    let ctx = tempfile::tempdir().expect("context");
    let files: &[(&str, &[u8])] = &[
        ("f", b"f\n"),
        ("g", b"g\n"),
        ("h", b"h\n"),
        ("s", b"#!/bin/sh\n"),
        ("secret.txt", b"no\n"),
        ("secret-ok", b"yes\n"),
        (".dockerignore", b"secret*\n!secret-ok\n"),
    ];
    support::write_context(ctx.path(), files);
    std::fs::set_permissions(ctx.path().join("s"), std::fs::Permissions::from_mode(0o4755)).expect("setuid");
    // Not root's, so that 0:0 in the image shows COPY's default owner.
    chown(&ctx.path().join("secret-ok"), 555, 555);
    for (name, _) in files {
        set_mtime(&ctx.path().join(name), MTIME);
    }

    let dockerfile = format!(
        "FROM {FIXTURE}\nCOPY --chown=app:extra --chmod=640 f /f\nCOPY --chown=1234 g /g\nCOPY --chown=app h /h\n\
         COPY --chown=app s /s\nCOPY . /ctx\n"
    );
    let r = d.build_in(&dockerfile, ctx.path(), BuildOpts::default()).await;
    let id = expect_ok(&r);

    let f = meta(&d, &id, "/f").await;
    assert_eq!((f.uid(), f.gid(), f.mode() & 0o7777), (1000, 2000, 0o640));
    let g = meta(&d, &id, "/g").await;
    assert_eq!((g.uid(), g.gid()), (1234, 1234));
    let h = meta(&d, &id, "/h").await;
    assert_eq!((h.uid(), h.gid()), (1000, 1000));
    // chown(2) clears setuid; the copy must set the mode after the owner.
    let s = meta(&d, &id, "/s").await;
    assert_eq!((s.uid(), s.gid(), s.mode() & 0o7777), (1000, 1000, 0o4755));

    assert!(find(&d, &id, "/ctx/secret-ok").await.is_some(), "secret-ok was excluded");
    assert!(find(&d, &id, "/ctx/secret.txt").await.is_none(), "secret.txt was sent");
    let ok = meta(&d, &id, "/ctx/secret-ok").await;
    assert_eq!((ok.uid(), ok.gid()), (0, 0));
    assert_eq!(ok.mtime(), MTIME as i64);
    let plain = meta(&d, &id, "/ctx/f").await;
    assert_eq!((plain.uid(), plain.gid(), plain.mtime()), (0, 0, MTIME as i64));
}

#[tokio::test(flavor = "current_thread")]
async fn add_extracts_local_archives() {
    let d = Daemon::start();
    let archive = tar_gz();
    let dockerfile = format!("FROM {FIXTURE}\nADD a.tar.gz /opt/\nADD plain.txt /p\n");
    let r = d.build(&dockerfile, &[("a.tar.gz", &archive), ("plain.txt", b"plain\n")], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let one = meta(&d, &id, "/opt/x/1").await;
    assert_eq!((one.uid(), one.gid()), (42, 42));
    let x = meta(&d, &id, "/opt/x").await;
    assert_eq!((x.uid(), x.gid()), (42, 42));
    assert_eq!(run_image(&d, &id, Some(&["cat", "/opt/x/1", "/p"])).await.0, "one\nplain\n");
    assert!(find(&d, &id, "/opt/a.tar.gz").await.is_none(), "the archive itself was copied");

    let bz = b"BZh91AY&SY\x00\x00\x00\x00 not really bzip2";
    let dockerfile = format!(
        "FROM {FIXTURE}
ADD a.tar.bz2-magic /
"
    );
    let r = d.build(&dockerfile, &[("a.tar.bz2-magic", bz)], BuildOpts::default()).await;
    let e = expect_err(&r);
    assert!(e.contains("bzip2 and xz archives are not supported"), "{e}");
}

#[tokio::test(flavor = "current_thread")]
async fn user_and_healthcheck() {
    let d = Daemon::start();
    let dockerfile = format!(
        "FROM {FIXTURE}\nUSER app\nRUN id -u > /tmp/uid\nWORKDIR /wd\nHEALTHCHECK --interval=1s CMD true\n\
         CMD [\"sleep\", \"30\"]\n"
    );
    let r = d.build(&dockerfile, &[], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let uid = find(&d, &id, "/tmp/uid").await.expect("/tmp/uid");
    assert_eq!(std::fs::read_to_string(uid).expect("read uid"), "1000\n");
    // WORKDIR creates the dir as USER, as BuildKit does.
    let wd = meta(&d, &id, "/wd").await;
    assert!(wd.is_dir());
    assert_eq!((wd.uid(), wd.gid()), (1000, 1000));

    let cid = d.create(&run_req(&id, None)).await;
    d.start_container(&cid).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let i = d.inspect(&cid).await;
        if i.state.health.as_ref().is_some_and(|h| h.status == HealthStatus::Healthy) {
            break;
        }
        assert!(Instant::now() < deadline, "not healthy within 10s: {:?}", i.state.health);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn failed_run_cleans_up() {
    let d = Daemon::start();
    let before = images(&d).await.len();
    let r = d.build(&format!("FROM {FIXTURE}\nRUN echo before; exit 3\n"), &[], BuildOpts::tag("fail:1")).await;
    let e = expect_err(&r);
    assert!(e.contains("returned a non-zero code: 3"), "{e}");
    assert!(matches!(r.0.last(), Some(BuildEvent::Error { code: Some(3), .. })), "{:?}", r.0.last());
    let text = printed(&r.0);
    assert!(text.contains("before"), "{text}");
    assert!(!text.contains("Removing intermediate container"), "{text}");

    // The stream was read to EOF: cleanup is already over.
    let short = running_in(&r.0);
    assert!(builds_left(&d).is_empty(), "{:?}", builds_left(&d));
    assert!(mounts_under(&d.builds_dir()).is_empty(), "{:?}", mounts_under(&d.builds_dir()));
    assert!(cgroups_of(&short).is_empty(), "{:?}", cgroups_of(&short));
    assert_eq!(images(&d).await.len(), before, "an image was recorded");
}

#[tokio::test(flavor = "current_thread")]
async fn bridge_network_run() {
    let d = Daemon::start();
    // The harness's bridge must work on this host: probe it with a container first.
    let probe_req = req_net(&["true"], vec![]);
    let probe = d.client.post::<_, tug_api::container::CreateResponse>("/containers", Some(&probe_req));
    let started = match probe.await {
        Ok(c) => d.client.post::<(), ()>(&format!("/containers/{}/start", c.id), None).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = started {
        eprintln!("skipping bridge_network_run: the bridge network doesn't work here: {e}");
        return;
    }
    let dockerfile = format!("FROM {FIXTURE}\nRUN cat /etc/resolv.conf /etc/hosts > /dev/null && echo ok\n");
    let opts = BuildOpts { network: None, ..BuildOpts::default() };
    let r = d.build(&dockerfile, &[], opts).await;
    expect_ok(&r);
    let output: String =
        r.0.iter()
            .filter_map(|e| match e {
                BuildEvent::Output { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
    assert!(output.contains("ok"), "{}", printed(&r.0));
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_on_disconnect() {
    let d = Daemon::start();
    let ctx = tempfile::tempdir().expect("context");
    let mut stream = d
        .build_stream(&format!("FROM {FIXTURE}\nRUN sleep 60\n"), ctx.path(), BuildOpts::default())
        .await
        .expect("build started");
    let events = read_until(&mut stream, "Running in").await;
    let short = running_in(&events);
    let shims = build_shims(&d, &short);
    assert!(!shims.is_empty(), "the RUN's shim was not found");
    drop(stream);

    assert_build_gone(&d, &short, &shims, 10).await;
    assert_eq!(images(&d).await.len(), 1, "an image was recorded");
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_crash_recovery() {
    let mut d = Daemon::start();
    let ctx = tempfile::tempdir().expect("context");
    let mut stream = d
        .build_stream(&format!("FROM {FIXTURE}\nRUN sleep 60\n"), ctx.path(), BuildOpts::default())
        .await
        .expect("build started");
    let events = read_until(&mut stream, "Running in").await;
    let short = running_in(&events);
    let shims = build_shims(&d, &short);
    assert!(!shims.is_empty(), "the RUN's shim was not found");

    d.kill_daemon();
    drop(stream);
    assert!(!builds_left(&d).is_empty(), "the build dir should outlive a SIGKILL");
    d.respawn();

    assert_build_gone(&d, &short, &shims, 10).await;
    assert_eq!(images(&d).await.len(), 1, "an image was recorded");
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_builds_and_prune() {
    let d = Daemon::start();
    let other = d.build(&format!("FROM {FIXTURE}\nCOPY o /o\n"), &[("o", b"o\n")], BuildOpts::tag("other:1")).await;
    expect_ok(&other);

    let dockerfile = |n: &str| format!("FROM {FIXTURE}\nCOPY f /f\nRUN sleep 2 && echo {n} > /n\n");
    let (ca, cb) = (tempfile::tempdir().expect("ctx a"), tempfile::tempdir().expect("ctx b"));
    support::write_context(ca.path(), &[("f", b"a\n")]);
    support::write_context(cb.path(), &[("f", b"b\n")]);
    let (fa, fb) = (dockerfile("a"), dockerfile("b"));
    let (a, b) = tokio::join!(
        d.build_stream(&fa, ca.path(), BuildOpts::tag("conc:a")),
        d.build_stream(&fb, cb.path(), BuildOpts::tag("conc:b")),
    );
    let (mut a, mut b) = (a.expect("build a"), b.expect("build b"));
    let (ea, eb) = tokio::join!(read_until(&mut a, "Running in"), read_until(&mut b, "Running in"));

    prune(&d).await;
    rmi(&d, "other:1").await;

    let ((mut ra, resa), (mut rb, resb)) = tokio::join!(support::collect_build(a), support::collect_build(b));
    ra.splice(0..0, ea);
    rb.splice(0..0, eb);
    let ida = expect_ok(&(ra, resa));
    let idb = expect_ok(&(rb, resb));
    assert_eq!(run_image(&d, &ida, Some(&["cat", "/f", "/n"])).await.0, "a\na\n");
    assert_eq!(run_image(&d, &idb, Some(&["cat", "/f", "/n"])).await.0, "b\nb\n");
    assert_eq!(run_image(&d, "conc:a", Some(&["cat", "/n"])).await.0, "a\n");
}

#[tokio::test(flavor = "current_thread")]
async fn built_image_is_a_base() {
    let d = Daemon::start();
    let base = d.build(&format!("FROM {FIXTURE}\nCOPY a /a\n"), &[("a", b"a\n")], BuildOpts::tag("base:1")).await;
    let base = expect_ok(&base);
    let r = d.build("FROM base:1\nRUN echo x > /x\n", &[], BuildOpts::default()).await;
    let id = expect_ok(&r);

    let (base_chains, chains) = (chain_ids(&d, &base).await, chain_ids(&d, &id).await);
    assert_eq!(chains.len(), base_chains.len() + 1);
    assert_eq!(chains[..base_chains.len()], base_chains[..]);
    let diff_id = d.image_config(&id).rootfs.diff_ids.last().cloned().expect("a diff ID");
    let want = tugd::build::state::next_chain(base_chains.last(), &diff_id);
    assert_eq!(chains.last(), Some(&want));
    assert_eq!(run_image(&d, &id, Some(&["cat", "/a", "/x"])).await.0, "a\nx\n");
}

#[tokio::test(flavor = "current_thread")]
async fn rmi_of_own_base_mid_build() {
    let d = Daemon::start();
    let base = d.build(&format!("FROM {FIXTURE}\nCOPY a /a\n"), &[("a", b"a\n")], BuildOpts::tag("base:1")).await;
    expect_ok(&base);

    let ctx = tempfile::tempdir().expect("context");
    let mut stream = d
        .build_stream("FROM base:1\nRUN sleep 2\nRUN echo y > /y\n", ctx.path(), BuildOpts::tag("child:1"))
        .await
        .expect("build started");
    let mut events = read_until(&mut stream, "Running in").await;
    rmi(&d, "base:1").await;
    let (rest, result) = support::collect_build(stream).await;
    events.extend(rest);
    let id = expect_ok(&(events, result));
    assert_eq!(run_image(&d, &id, Some(&["cat", "/a", "/y"])).await.0, "a\ny\n");
}

#[tokio::test(flavor = "current_thread")]
async fn workdir_removed_by_run_does_not_leak() {
    let d = Daemon::start();
    let dockerfile = format!(
        "FROM {FIXTURE}
WORKDIR /w
RUN rm -rf /w
RUN echo > /tmp/z
"
    );
    let id = expect_ok(&d.build(&dockerfile, &[], BuildOpts::default()).await);
    assert_eq!(tree(&top_layer(&d, &id).await), ["tmp/", "tmp/z"]);
}

#[tokio::test(flavor = "current_thread")]
async fn diff_ids_match_layer_dirs() {
    let d = Daemon::start();
    let archive = tar_gz();
    let dockerfile = format!(
        "FROM {FIXTURE}\nWORKDIR /app\nCOPY f /app/f\nADD a.tar.gz /opt/\nRUN mkdir /d && echo a > /d/a\n\
         RUN rm -rf /d && mkdir /d && rm /etc/group\n"
    );
    let r = d.build(&dockerfile, &[("f", b"f\n"), ("a.tar.gz", &archive)], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let chains = chain_ids(&d, &id).await;
    let diff_ids = d.image_config(&id).rootfs.diff_ids;
    assert_eq!(chains.len(), diff_ids.len());
    assert_eq!(chains.len(), FIXTURE_LAYERS + 5);
    for (chain, want) in chains.iter().zip(&diff_ids).skip(FIXTURE_LAYERS) {
        let got = tug_image::layer::diff_id(&d.layer_dir(chain)).expect("diff ID of the layer dir");
        assert_eq!(&got.diff_id, want, "layer {chain}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn untagged_and_scratch() {
    let d = Daemon::start();
    let r = d.build("FROM scratch\nCOPY a /a\n", &[("a", b"a\n")], BuildOpts::default()).await;
    let id = expect_ok(&r);
    let lines = status_lines(&r.0);
    let first_arrow = lines.iter().position(|l| l.starts_with(" ---> ")).expect("a ---> line");
    let step2 = lines.iter().position(|l| l.starts_with("Step 2/2")).expect("step 2");
    assert!(first_arrow > step2, "FROM scratch printed a ---> line: {lines:?}");

    let row = images(&d).await.into_iter().find(|i| i.id == id).expect("listed");
    assert_eq!(row.repo_tags, ["<none>:<none>"]);
    assert_eq!(chain_ids(&d, &id).await.len(), 1);
    let pruned = prune(&d).await;
    assert!(pruned.deleted.contains(&id), "{pruned:?}");
    assert!(!images(&d).await.iter().any(|i| i.id == id), "prune left the image");

    let r = d.build(&format!("FROM {FIXTURE}\n"), &[], BuildOpts::tag("alias:1")).await;
    let id = expect_ok(&r);
    assert_eq!(id, d.image(FIXTURE).await.id.to_string());
    assert_eq!(d.image("alias:1").await.id.to_string(), id);
}

#[tokio::test(flavor = "current_thread")]
async fn duplicate_stage_names_are_refused() {
    let d = Daemon::start();
    let r = d.build(&format!("FROM {FIXTURE} AS a\nFROM {FIXTURE} AS a\n"), &[], BuildOpts::default()).await;
    let e = expect_err(&r);
    assert!(e.contains("duplicate stage name"), "{e}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_directory_onto_a_symlink_fails() {
    // A known deviation: Docker replaces the symlink; tug refuses (Task 7).
    let d = Daemon::start();
    let ctx = tempfile::tempdir().expect("context");
    support::write_context(ctx.path(), &[("rootfs/lnk/tool", b"t\n")]);
    std::os::unix::fs::symlink("usr/bin", ctx.path().join("lnk")).expect("symlink");
    let r = d.build_in("FROM scratch\nCOPY lnk /lnk\nCOPY rootfs/ /\n", ctx.path(), BuildOpts::default()).await;
    let e = expect_err(&r);
    eprintln!("directory onto a symlink: {e}");
    assert!(builds_left(&d).is_empty(), "{:?}", builds_left(&d));
}
