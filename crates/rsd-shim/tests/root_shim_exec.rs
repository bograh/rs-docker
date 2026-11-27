#![cfg(feature = "root-tests")]
mod support;

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;

use rsd_runtime::cgroup::{Cgroup, Limits};
use rsd_runtime::logfmt::Stream;
use rsd_runtime::proto::{Request, Response};
use rsd_runtime::spec::ExecSpec;
use rsd_runtime::testing;
use support::{read_stream, start, start_spec};

fn exec_spec(args: &[&str]) -> ExecSpec {
    ExecSpec {
        args: args.iter().map(|s| s.to_string()).collect(),
        env: vec![],
        cwd: None,
        user: None,
        tty: false,
        stdin: false,
    }
}

#[test]
fn exec_runs_inside_the_container() {
    let c = start(&["sleep", "30"], Limits::default(), |_| {});
    let mut e = exec_spec(&["sh", "-c", "echo $$; cat /proc/sys/kernel/hostname; id -u; echo oops >&2; exit 4"]);
    e.user = Some("app".into());
    let (resp, mut fds) = c.request(Request::Exec { spec: e });
    let Response::ExecStarted { exec_id, pid } = resp else { panic!("{resp:?}") };
    assert!(exec_id >= 1 && pid > 0);
    let (out, err, code) = read_stream(fds.remove(0));
    let lines: Vec<&str> = out.lines().collect();
    assert_ne!(lines[0], "1");
    assert_eq!(&lines[1..], ["rsd-test", "1000"]);
    assert_eq!((err.as_str(), code), ("oops\n", Some(4)));

    let (resp, fds) = c.request(Request::Exec { spec: exec_spec(&["no-such-binary"]) });
    match resp {
        Response::Error { setup: Some(s), .. } => assert_eq!(s.exit_code(), 127),
        other => panic!("{other:?}"),
    }
    assert!(fds.is_empty());

    // exec output is not part of the container log.
    assert_eq!(c.output(Stream::Stdout), "");
    c.request(Request::Kill { signal: libc::SIGKILL });
    c.wait();
}

#[test]
fn exec_with_stdin_and_tty() {
    let c = start(&["sleep", "30"], Limits::default(), |_| {});
    let mut e = exec_spec(&["cat"]);
    e.stdin = true;
    let (_, mut fds) = c.request(Request::Exec { spec: e });
    let fd = fds.remove(0);
    let mut sock = UnixStream::from(fd.try_clone().unwrap());
    sock.write_all(b"via exec\n").unwrap();
    sock.shutdown(std::net::Shutdown::Write).unwrap();
    drop(sock);
    assert_eq!(read_stream(fd), ("via exec\n".to_string(), String::new(), Some(0)));

    let mut e = exec_spec(&["sh", "-c", "[ -t 1 ] && echo exec-tty"]);
    e.tty = true;
    let (resp, mut fds) = c.request(Request::Exec { spec: e });
    let Response::ExecStarted { exec_id, .. } = resp else { panic!("{resp:?}") };
    // Resizing may race with the session ending; either answer is acceptable.
    let _ = c.request(Request::ResizeExec { exec_id, rows: 30, cols: 90 });
    let (out, _, code) = read_stream(fds.remove(0));
    assert!(out.contains("exec-tty"), "{out:?}");
    assert_eq!(code, Some(0));

    c.request(Request::Kill { signal: libc::SIGKILL });
    c.wait();
}

#[test]
fn exec_client_hangup_closes_the_exec_stdin() {
    let c = start(&["sleep", "30"], Limits::default(), |_| {});
    let mut e = exec_spec(&["cat"]);
    e.stdin = true;
    let (resp, fds) = c.request(Request::Exec { spec: e });
    let Response::ExecStarted { pid, .. } = resp else { panic!("{resp:?}") };
    drop(fds);
    // `cat` sees EOF once the shim notices the hang-up, exits and is reaped.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::path::Path::new(&format!("/proc/{pid}")).exists() {
        assert!(std::time::Instant::now() < deadline, "exec {pid} still running after its client left");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    c.request(Request::Kill { signal: libc::SIGKILL });
    c.wait();
}

/// Opt-in: pulls busybox from Docker Hub and runs it through the shim.
#[test]
#[ignore = "pulls busybox:1.36 from Docker Hub"]
fn runs_busybox_from_docker_hub() {
    use rsd_image::{PullOptions, Puller, Reference, RegistryClient, Store};

    let base = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(base.path().join("store")).unwrap());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let record = rt
        .block_on(async {
            let puller = Puller::new(store.clone(), Arc::new(RegistryClient::new()?), PullOptions::for_host());
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            puller.pull(&Reference::parse("busybox:1.36")?, &tx).await
        })
        .unwrap();
    let layers: Vec<PathBuf> = record.chain_ids.iter().rev().map(|c| store.layer_dir(c)).collect();
    let id = testing::unique_id("busybox");
    let mut spec = testing::prepare_with_layers(
        base.path(),
        &id,
        &layers,
        &["sh", "-c", "echo hello from $(uname -s) busybox; ls /bin | wc -l"],
        &Limits::default(),
    )
    .unwrap();
    spec.process.env = vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".into()];
    let c = start_spec(base, spec);
    assert_eq!(c.wait().code, 0);
    let out = c.output(Stream::Stdout);
    assert!(out.starts_with("hello from Linux busybox\n"), "{out}");
    assert!(!Cgroup::open(&c.spec.cgroup).path().exists());
}
