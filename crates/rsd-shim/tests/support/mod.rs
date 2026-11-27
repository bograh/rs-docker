#![allow(dead_code)]
//! Starting containers through the real rsd-shim binary, for root-only tests.
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use rsd_runtime::cgroup::Limits;
use rsd_runtime::logfmt::{Reader, Record, Stream};
use rsd_runtime::proto::{self, ExitStatus, Request, Response, ShimClient, StartReply};
use rsd_runtime::spec::RuntimeSpec;
use rsd_runtime::testing;

pub fn shim_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_rsd-shim"))
}

/// A container started by rsd-shim; torn down (best effort) when dropped.
pub struct Ctr {
    pub spec: RuntimeSpec,
    pub pid: i32,
    pub shim_pid: i32,
    _base: tempfile::TempDir,
}

/// Prepare the fixture image with `limits`, let `customize` adjust the spec, and start it.
pub fn start(args: &[&str], limits: Limits, customize: impl FnOnce(&mut RuntimeSpec)) -> Ctr {
    let base = tempfile::tempdir().unwrap();
    let mut spec = testing::prepare(base.path(), &testing::unique_id("shim"), args, &limits).unwrap();
    customize(&mut spec);
    start_spec(base, spec)
}

pub fn start_spec(base: tempfile::TempDir, spec: RuntimeSpec) -> Ctr {
    match proto::launch_shim(shim_bin(), &spec) {
        Ok(StartReply::Started { pid, shim_pid, .. }) => Ctr { spec, pid, shim_pid, _base: base },
        other => {
            testing::teardown(&spec);
            panic!("start failed: {other:?}");
        }
    }
}

impl Ctr {
    /// Wrap a container started some other way.
    pub fn adopt(base: tempfile::TempDir, spec: RuntimeSpec, pid: i32, shim_pid: i32) -> Self {
        Ctr { spec, pid, shim_pid, _base: base }
    }

    pub fn request(&self, req: Request) -> (Response, Vec<OwnedFd>) {
        let mut c = ShimClient::connect(&self.spec.socket_path()).unwrap();
        c.set_timeout(Some(Duration::from_secs(10))).unwrap();
        c.request(&req).unwrap()
    }

    /// Wait for exit via `Wait`, falling back to `exit.json` if the shim is already gone.
    pub fn wait(&self) -> ExitStatus {
        if let Ok(mut c) = ShimClient::connect(&self.spec.socket_path()) {
            c.set_timeout(Some(Duration::from_secs(30))).unwrap();
            if let Ok((Response::Exited { exit }, _)) = c.request(&Request::Wait) {
                return exit;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(exit) = proto::read_exit_file(&self.spec.exit_path()).unwrap() {
                return exit;
            }
            assert!(Instant::now() < deadline, "container did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn logs(&self) -> Vec<Record> {
        Reader::new(File::open(self.spec.log_path()).unwrap()).map(Result::unwrap).collect()
    }

    /// Concatenated log output of one stream.
    pub fn output(&self, stream: Stream) -> String {
        let bytes: Vec<u8> = self.logs().into_iter().filter(|r| r.stream == stream).flat_map(|r| r.data).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

/// Read records from an attach/exec socket until the `Exit` record (or EOF).
pub fn read_stream(fd: OwnedFd) -> (String, String, Option<i32>) {
    let (mut out, mut err, mut code) = (Vec::new(), Vec::new(), None);
    let sock = std::os::unix::net::UnixStream::from(fd);
    sock.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    for rec in Reader::new(sock) {
        let rec = rec.unwrap();
        match rec.stream {
            Stream::Stdout => out.extend_from_slice(&rec.data),
            Stream::Stderr => err.extend_from_slice(&rec.data),
            Stream::Exit => {
                code = rec.exit_code();
                break;
            }
            Stream::Stdin => {}
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned(), code)
}

/// `key:` value (in kB) from /proc/<pid>/status.
pub fn status_kb(pid: i32, key: &str) -> u64 {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or_else(|| panic!("{key} missing in status of {pid}"))
}
