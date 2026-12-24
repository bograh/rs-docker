//! Root-test harness: a real `rsdd` on a temp root with the hermetic fixture image.
#![cfg(feature = "root-tests")]
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rsd::client::Client;
use rsd_api::container::{ContainerCreate, ContainerInspect, ContainerStatus, ContainerSummary, CreateResponse};
use rsd_api::container::{ExecCreate, WaitResponse};
use rsd_api::stream::{Frame, FrameDecoder};
use rsd_image::Store;
use rsd_runtime::testing::fixture_image;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Reference of the fixture image in the daemon's store.
pub const FIXTURE: &str = "rsd-test/fixture:latest";
pub const CGROUP_PARENT: &str = "/sys/fs/cgroup/rsd-test";
pub const SHIM_CGROUP: &str = "/sys/fs/cgroup/rsd-test-shims";

pub struct Daemon {
    pub root: TempDir,
    pub socket: PathBuf,
    child: Option<Child>,
    pub client: Client,
}

impl Daemon {
    /// Seed a temp root with the fixture image and start `rsdd` on it.
    pub fn start() -> Self {
        let root = tempfile::tempdir().expect("temp root");
        {
            // The store lock is exclusive, so release it before the daemon opens the root.
            let store = Store::open(root.path()).expect("open store");
            fixture_image(&store, FIXTURE).expect("fixture image");
        }
        let socket = root.path().join("rsd.sock");
        let client = Client::new(socket.clone());
        let mut d = Self { root, socket, child: None, client };
        d.spawn();
        d
    }

    fn spawn(&mut self) {
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_rsdd"));
        let shim = exe.parent().expect("rsdd directory").join("rsd-shim");
        let child = Command::new(&exe)
            .arg("--root")
            .arg(self.root.path())
            .arg("--socket")
            .arg(&self.socket)
            .arg("--shim")
            .arg(&shim)
            .args(["--cgroup-parent", CGROUP_PARENT, "--shim-cgroup", SHIM_CGROUP])
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn rsdd");
        self.child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if std::os::unix::net::UnixStream::connect(&self.socket).is_ok() {
                return;
            }
            if let Some(c) = self.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                panic!("rsdd exited during startup: {status}");
            }
            assert!(Instant::now() < deadline, "rsdd did not start listening within 5s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGKILL rsdd (containers and shims keep running).
    pub fn kill_daemon(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// Start rsdd again on the same root (after `kill_daemon`).
    pub fn respawn(&mut self) {
        self.spawn();
    }

    /// SIGKILL rsdd and start a new one on the same root.
    pub fn restart(&mut self) {
        self.kill_daemon();
        self.spawn();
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
        let exec_id = headers.get("x-rsd-exec-id").and_then(|v| v.to_str().ok()).map(str::to_string);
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
        network: Some(rsd_api::container::NetworkSetting::None),
        ports: Vec::new(),
        hostname: None,
        auto_remove: false,
    }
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
