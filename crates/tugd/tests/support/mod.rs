//! Root-test harness: a real `tugd` on a temp root with the hermetic fixture image.
#![cfg(feature = "root-tests")]
#![allow(dead_code)]

use std::collections::{BTreeMap, HashSet};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::stream::BoxStream;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tug_api::build::{BuildEvent, BuildRequest};
use tug_api::container::{ContainerCreate, ContainerInspect, ContainerStatus, ContainerSummary, CreateResponse};
use tug_api::container::{ExecCreate, NetworkSetting, PortMapping, WaitResponse};
use tug_api::stream::{Frame, FrameDecoder};
use tug_client::client::{Client, ClientError, image_path, ndjson};
use tug_image::oci::ImageConfigFile;
use tug_image::{Digest, Image, Store};
use tug_net::{BridgeNet, NetConfig, Netlink, Nft, Subnet};
use tug_runtime::testing::fixture_image;

/// Reference of the fixture image in the daemon's store.
pub const FIXTURE: &str = "tug-test/fixture:latest";
pub const CGROUP_PARENT: &str = "/sys/fs/cgroup/tug-test";
pub const SHIM_CGROUP: &str = "/sys/fs/cgroup/tug-test-shims";

static DAEMONS: AtomicU32 = AtomicU32::new(0);

/// Host-wide names of one test daemon. Never the defaults: startup reconcile would
/// otherwise delete a real install's rules and links.
#[derive(Debug, Clone)]
pub struct NetNames {
    pub bridge: String,
    pub subnet: Subnet,
    pub nft_table: String,
}

impl NetNames {
    fn unique() -> Self {
        let pid = std::process::id();
        let n = DAEMONS.fetch_add(1, Ordering::Relaxed);
        let third = 100 + (pid.wrapping_add(n) % 100) as u8;
        Self {
            // At most 15 bytes (IFNAMSIZ).
            bridge: format!("tugt{}d{n}", pid % 100_000),
            subnet: format!("172.31.{third}.0/24").parse().expect("test subnet"),
            nft_table: format!("tug_test_d{pid}_{n}"),
        }
    }
}

pub struct Daemon {
    pub root: TempDir,
    pub socket: PathBuf,
    child: Option<Child>,
    pub client: Client,
    pub net: NetNames,
    /// `PATH` of the daemon, when not the test's own.
    path_env: Option<String>,
}

impl Daemon {
    /// Seed a temp root with the fixture image and start `tugd` on it.
    pub fn start() -> Self {
        Self::start_in(None)
    }

    /// `start` with `PATH` overridden for the daemon (e.g. to hide `nft`).
    pub fn start_with_path_env(path: &str) -> Self {
        Self::start_in(Some(path.to_string()))
    }

    fn start_in(path_env: Option<String>) -> Self {
        let root = tempfile::tempdir().expect("temp root");
        {
            // The store lock is exclusive, so release it before the daemon opens the root.
            let store = Store::open(root.path()).expect("open store");
            fixture_image(&store, FIXTURE).expect("fixture image");
        }
        let socket = root.path().join("tug.sock");
        let client = Client::new(socket.clone());
        let mut d = Self { root, socket, child: None, client, net: NetNames::unique(), path_env };
        d.spawn();
        d
    }

    fn spawn(&mut self) {
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_tugd"));
        let shim = exe.parent().expect("tugd directory").join("tug-shim");
        let mut command = Command::new(&exe);
        if let Some(path) = &self.path_env {
            command.env("PATH", path);
        }
        let child = command
            .arg("--root")
            .arg(self.root.path())
            .arg("--socket")
            .arg(&self.socket)
            .arg("--shim")
            .arg(&shim)
            .args(["--cgroup-parent", CGROUP_PARENT, "--shim-cgroup", SHIM_CGROUP])
            .args(["--bridge-name", &self.net.bridge, "--nft-table", &self.net.nft_table])
            .args(["--bridge-subnet", &self.net.subnet.to_string()])
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn tugd");
        self.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if std::os::unix::net::UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(c) = self.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                panic!("tugd exited during startup: {status}");
            }
            assert!(Instant::now() < deadline, "tugd did not start listening within 5s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGKILL tugd (containers and shims keep running).
    pub fn kill_daemon(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Start tugd again on the same root (after `kill_daemon`).
    pub fn respawn(&mut self) {
        self.spawn();
    }

    /// SIGKILL tugd and start a new one on the same root.
    pub fn restart(&mut self) {
        self.kill_daemon();
        self.spawn();
    }

    /// The daemon's network configuration, for inspecting (or adding to) its state.
    pub fn net_config(&self) -> NetConfig {
        // The daemon canonicalizes its root.
        let root = std::fs::canonicalize(self.root.path()).expect("canonical root");
        let mut cfg = NetConfig::new(root.join("network"));
        cfg.bridge = self.net.bridge.clone();
        cfg.subnet = self.net.subnet;
        cfg.nft_table = self.net.nft_table.clone();
        cfg
    }

    pub fn gateway(&self) -> Ipv4Addr {
        self.net.subnet.gateway()
    }

    /// Remove everything this daemon put on the host: containers' links, namespaces and
    /// rules, the bridge, the table and the Docker accept rules. Best effort.
    fn clean_network(&self) {
        let cfg = self.net_config();
        BridgeNet::new(cfg.clone()).reconcile(&HashSet::new());
        if let Ok(mut nl) = Netlink::open()
            && let Ok(Some(index)) = nl.link_index(&cfg.bridge)
        {
            let _ = nl.del_link(index);
        }
        let _ = Nft::new(&cfg).delete_table();
        tug_net::docker::revoke(&cfg.bridge);
    }

    pub fn container_dir(&self, id: &str) -> PathBuf {
        self.root.path().join("containers").join(id)
    }

    /// The `shim_pid` recorded in the container's `state.json`.
    pub fn shim_pid(&self, id: &str) -> i32 {
        let text = std::fs::read_to_string(self.container_dir(id).join("state.json")).expect("state.json");
        let v: serde_json::Value = serde_json::from_str(&text).expect("state.json is JSON");
        v["shim_pid"].as_i64().expect("shim_pid recorded") as i32
    }

    pub async fn create(&self, req: &ContainerCreate) -> String {
        let r: CreateResponse = self.client.post("/containers", Some(req)).await.expect("create");
        r.id
    }

    pub async fn start_container(&self, id: &str) {
        self.client.post::<(), ()>(&format!("/containers/{id}/start"), None).await.expect("start");
    }

    pub async fn inspect(&self, id: &str) -> ContainerInspect {
        self.client.get(&format!("/containers/{id}")).await.expect("inspect")
    }

    pub async fn wait(&self, id: &str) -> WaitResponse {
        self.client.post::<(), _>(&format!("/containers/{id}/wait"), None).await.expect("wait")
    }

    /// Create and start a container that keeps running (`sleep 100`).
    pub async fn start_sleeper(&self) -> String {
        let id = self.create(&req(&["sleep", "100"])).await;
        self.start_container(&id).await;
        id
    }

    /// Output and exit code of an attach (`logs=true`) on a started container.
    pub async fn attach_capture(&self, id: &str, stdin: Option<&[u8]>) -> (Vec<u8>, Vec<u8>, i32) {
        let q = format!("/containers/{id}/attach?logs=true&stdin={}", stdin.is_some());
        let (_h, io) = self.client.upgrade(&q, None).await.expect("attach");
        collect(io, stdin).await
    }

    /// Run `exec` in a running container; returns output, exit code and the exec ID header.
    pub async fn exec_capture(&self, id: &str, cmd: &[&str]) -> (Vec<u8>, Vec<u8>, i32, Option<String>) {
        let body = ExecCreate {
            cmd: cmd.iter().map(|s| s.to_string()).collect(),
            env: Vec::new(),
            working_dir: None,
            user: None,
            tty: false,
            stdin: false,
            detach: false,
        };
        let body = serde_json::to_vec(&body).expect("encode exec");
        let (headers, io) = self.client.upgrade(&format!("/containers/{id}/exec"), Some(body)).await.expect("exec");
        let exec_id = headers.get("x-tug-exec-id").and_then(|v| v.to_str().ok()).map(str::to_string);
        let (out, err, code) = collect(io, None).await;
        (out, err, code, exec_id)
    }

    /// Container logs (all of them, no follow), stdout and stderr concatenated.
    pub async fn logs(&self, id: &str, follow: bool) -> Vec<u8> {
        use futures::StreamExt;
        let q = format!("/containers/{id}/logs?follow={follow}");
        let mut body = self.client.stream_lines(hyper::Method::GET, &q, None).await.expect("logs");
        let mut dec = FrameDecoder::new();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            dec.push(&chunk.expect("logs chunk"));
            while let Some(f) = dec.next().expect("log frame") {
                if let Frame::Stdout(b) | Frame::Stderr(b) = f {
                    out.extend_from_slice(&b);
                }
            }
        }
        out
    }

    /// Poll `inspect` until `pred` holds for the status, up to `secs` seconds.
    pub async fn wait_status(&self, id: &str, want: ContainerStatus, secs: u64) -> ContainerInspect {
        let deadline = Instant::now() + Duration::from_secs(secs);
        loop {
            let i = self.inspect(id).await;
            if i.state.status == want {
                return i;
            }
            assert!(Instant::now() < deadline, "container {id} is {:?}, wanted {want:?}", i.state.status);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// Options of a test build. The default is untagged, with `--network none`.
#[derive(Debug, Clone)]
pub struct BuildOpts {
    pub tags: Vec<String>,
    pub build_args: BTreeMap<String, String>,
    pub target: Option<String>,
    /// `None` is the daemon's default network.
    pub network: Option<String>,
}

impl Default for BuildOpts {
    fn default() -> Self {
        Self { tags: Vec::new(), build_args: BTreeMap::new(), target: None, network: Some("none".to_string()) }
    }
}

impl BuildOpts {
    pub fn tag(tag: &str) -> Self {
        Self { tags: vec![tag.to_string()], ..Self::default() }
    }
}

/// The events of a running build, as the daemon sends them.
pub type BuildStream = BoxStream<'static, Result<BuildEvent, ClientError>>;

/// What a build printed, and its image ID or error text.
pub type BuildResult = (Vec<BuildEvent>, Result<String, String>);

/// How long a whole test build may take.
const BUILD_TIMEOUT: Duration = Duration::from_secs(180);

impl Daemon {
    /// The root as the daemon sees it (it canonicalizes `--root`).
    pub fn canonical_root(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path()).expect("canonical root")
    }

    /// `<root>/builds`.
    pub fn builds_dir(&self) -> PathBuf {
        self.canonical_root().join("builds")
    }

    /// Build `dockerfile` with a temp context holding `files` (parents are created).
    /// Reads the stream to EOF, so the build's leftovers are gone when this returns.
    pub async fn build(&self, dockerfile: &str, files: &[(&str, &[u8])], opts: BuildOpts) -> BuildResult {
        let ctx = tempfile::tempdir().expect("context dir");
        write_context(ctx.path(), files);
        self.build_in(dockerfile, ctx.path(), opts).await
    }

    /// `build` with a context directory the test prepared.
    pub async fn build_in(&self, dockerfile: &str, ctx: &Path, opts: BuildOpts) -> BuildResult {
        match self.build_stream(dockerfile, ctx, opts).await {
            Ok(stream) => collect_build(stream).await,
            Err(e) => (Vec::new(), Err(e)),
        }
    }

    /// Start a build; the stream of its events. An `Err` is a refused request (the 400's text).
    /// `ctx` must outlive the upload, which is over once this returns.
    pub async fn build_stream(&self, dockerfile: &str, ctx: &Path, opts: BuildOpts) -> Result<BuildStream, String> {
        let ignore = tug_client::build::read_ignore(ctx, &ctx.join("Dockerfile")).expect("read .dockerignore");
        let context = tug_client::build::walk(ctx, &ignore).expect("walk the context");
        let req = BuildRequest {
            dockerfile: dockerfile.to_string(),
            dockerfile_name: "Dockerfile".to_string(),
            tags: opts.tags,
            build_args: opts.build_args,
            target: opts.target,
            no_cache: false,
            network: opts.network,
        };
        let (body, _sent) = tug_client::build::body(&req, context);
        match self.client.post_stream("/build", tug_api::build::CONTENT_TYPE, body).await {
            Ok(chunks) => Ok(ndjson::<BuildEvent, _>(chunks).boxed()),
            Err(ClientError::Api(e)) => Err(e.message),
            Err(e) => Err(e.to_string()),
        }
    }

    /// The diff dir of a layer in the daemon's store.
    pub fn layer_dir(&self, chain_id: &Digest) -> PathBuf {
        self.root.path().join("layers").join(chain_id.hex()).join("diff")
    }

    /// The config blob of image `id` (`sha256:<hex>`), read from the store.
    pub fn image_config(&self, id: &str) -> ImageConfigFile {
        let digest = Digest::parse(id).expect("image ID");
        let path = self.root.path().join("blobs/sha256").join(digest.hex());
        let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        serde_json::from_slice(&bytes).expect("image config JSON")
    }

    /// `GET /images/<reference>`.
    pub async fn image(&self, reference: &str) -> Image {
        self.client.get(&image_path(reference)).await.expect("image inspect")
    }
}

/// Write `files` under `dir`, making parent directories.
pub fn write_context(dir: &Path, files: &[(&str, &[u8])]) {
    for (name, data) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("context parent dir");
        }
        std::fs::write(&path, data).expect("context file");
    }
}

/// Read a build's events to EOF. The result comes from the last event: `Done` or `Error`.
pub async fn collect_build(mut stream: BuildStream) -> BuildResult {
    let read = async {
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            match event {
                Ok(e) => events.push(e),
                Err(e) => return (events, Err(format!("reading the build stream: {e}"))),
            }
        }
        let result = match events.last() {
            Some(BuildEvent::Done { image_id, .. }) => Ok(image_id.clone()),
            Some(BuildEvent::Error { message, .. }) => Err(message.clone()),
            _ => Err("the build stream ended without a result".to_string()),
        };
        (events, result)
    };
    tokio::time::timeout(BUILD_TIMEOUT, read).await.expect("build timed out")
}

/// Read events until a `Status` line contains `needle`; the events so far, that line included.
pub async fn read_until(stream: &mut BuildStream, needle: &str) -> Vec<BuildEvent> {
    let read = async {
        let mut events = Vec::new();
        loop {
            let event = stream.next().await.unwrap_or_else(|| panic!("stream ended before {needle:?}: {events:?}"));
            let event = event.unwrap_or_else(|e| panic!("reading the build stream: {e}; so far {events:?}"));
            let found = matches!(&event, BuildEvent::Status { text } if text.contains(needle));
            events.push(event);
            if found {
                return events;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(60), read).await.unwrap_or_else(|_| panic!("no {needle:?} within 60s"))
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let client = self.client.clone();
        // Own thread: this may run inside a tokio test runtime.
        let cleanup = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
            rt.block_on(async {
                let Ok(list) = client.get::<Vec<ContainerSummary>>("/containers?all=true").await else { return };
                for c in list {
                    let _ = client.delete::<()>(&format!("/containers/{}?force=true", c.id)).await;
                }
            });
        });
        let _ = cleanup.join();
        self.kill_daemon();
        self.clean_network();
    }
}

/// A create request for the fixture image running `cmd`.
pub fn req(cmd: &[&str]) -> ContainerCreate {
    ContainerCreate {
        image: FIXTURE.to_string(),
        name: None,
        cmd: Some(cmd.iter().map(|s| s.to_string()).collect()),
        entrypoint: None,
        env: Vec::new(),
        working_dir: None,
        user: None,
        tty: false,
        stdin: false,
        mounts: Vec::new(),
        memory: None,
        cpus: None,
        pids_limit: None,
        network: Some(NetworkSetting::None),
        ports: Vec::new(),
        hostname: None,
        auto_remove: false,
        log: None,
        security_opt: Vec::new(),
        restart_policy: None,
        healthcheck: None,
        init: None,
    }
}

/// `req` on the bridge network, publishing `ports`.
pub fn req_net(cmd: &[&str], ports: Vec<PortMapping>) -> ContainerCreate {
    ContainerCreate { network: Some(NetworkSetting::Bridge), ports, ..req(cmd) }
}

/// A host port that was free a moment ago.
pub fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|l| l.local_addr()).expect("free port").port()
}

/// Output of a host command, or an empty string if it fails.
pub fn host_output(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    }
}

/// `nft list table ip <name>`; empty when the table is missing.
pub fn host_nft_table(name: &str) -> String {
    host_output("nft", &["list", "table", "ip", name])
}

/// Docker's user chain as `iptables -S` prints it; empty without Docker.
pub fn docker_user_rules() -> String {
    host_output("iptables", &["-w", "5", "-S", "DOCKER-USER"])
}

pub fn link_exists(name: &str) -> bool {
    Netlink::open().and_then(|mut nl| nl.link_index(name)).expect("query link").is_some()
}

/// Create, start and attach; returns stdout, stderr and the exit code.
pub async fn run_capture(d: &Daemon, req: ContainerCreate) -> (Vec<u8>, Vec<u8>, i32) {
    let stdin = req.stdin;
    let id = d.create(&req).await;
    d.start_container(&id).await;
    d.attach_capture(&id, stdin.then_some(&b""[..])).await
}

/// Read frames from an upgraded stream until the exit frame, after optionally sending
/// `stdin` and half-closing.
pub async fn collect<IO>(io: IO, stdin: Option<&[u8]>) -> (Vec<u8>, Vec<u8>, i32)
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut r, mut w) = tokio::io::split(io);
    if let Some(data) = stdin {
        w.write_all(data).await.expect("send stdin");
        w.shutdown().await.expect("half-close");
    }
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut dec = FrameDecoder::new();
    let mut buf = [0u8; 8192];
    let read = async {
        loop {
            let n = r.read(&mut buf).await.expect("read stream");
            assert!(n > 0, "stream ended without an exit frame");
            dec.push(&buf[..n]);
            while let Some(f) = dec.next().expect("frame") {
                match f {
                    Frame::Stdout(b) => out.extend_from_slice(&b),
                    Frame::Stderr(b) => err.extend_from_slice(&b),
                    Frame::Exit(code) => return code,
                }
            }
        }
    };
    let code = tokio::time::timeout(Duration::from_secs(30), read).await.expect("stream timed out");
    (out, err, code)
}

/// Whether `path` is a mount point in this mount namespace.
pub fn is_mounted(path: &Path) -> bool {
    let want = path.to_string_lossy();
    std::fs::read_to_string("/proc/self/mounts")
        .map(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(&*want)))
        .unwrap_or(false)
}
