#![cfg(feature = "root-tests")]
mod support;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use tug_runtime::cgroup::Limits;
use tug_runtime::logfmt::Stream;
use tug_runtime::overlay;
use tug_runtime::proto::{self, Request, Response, ShimClient, StartReply};
use support::{Ctr, read_stream, shim_bin, start, status_kb};

#[test]
fn logs_output_writes_exit_json_and_cleans_up() {
    let c = start(&["sh", "-c", "echo out; echo err >&2; exit 3"], Limits::default(), |_| {});
    let exit = c.wait();
    assert_eq!((exit.code, exit.signal, exit.oom_killed), (3, None, false));
    assert!(exit.finished_at > 0);
    assert_eq!(c.output(Stream::Stdout), "out\n");
    assert_eq!(c.output(Stream::Stderr), "err\n");
    assert!(c.logs().iter().all(|r| r.ts_nanos > 0));
    assert_eq!(proto::read_exit_file(&c.spec.exit_path()).unwrap(), Some(exit));
    assert!(!c.spec.cgroup.exists(), "cgroup removed");
    assert!(!overlay::is_mounted(&c.spec.rootfs).unwrap(), "rootfs unmounted");
    assert!(!c.spec.socket_path().exists(), "socket removed");
}

#[test]
fn state_kill_and_pid1_signal_semantics() {
    let c = start(&["sleep", "30"], Limits::default(), |_| {});
    let (resp, _) = c.request(Request::State);
    let Response::State { state } = resp else { panic!("{resp:?}") };
    assert_eq!((state.pid, state.shim_pid, state.exit), (c.pid, c.shim_pid, None));
    let mode = fs::metadata(c.spec.socket_path()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "shim.sock mode {mode:o}");
    let resp = c.request(Request::Resize { rows: 24, cols: 80 }).0;
    assert!(matches!(resp, Response::Error { .. }), "resize without a tty: {resp:?}");

    // PID 1 ignores signals it has no handler for, so SIGTERM does not stop `sleep`.
    assert_eq!(c.request(Request::Kill { signal: libc::SIGTERM }).0, Response::Ok);
    thread::sleep(Duration::from_millis(300));
    let Response::State { state } = c.request(Request::State).0 else { panic!() };
    assert_eq!(state.exit, None);

    assert_eq!(c.request(Request::Kill { signal: libc::SIGKILL }).0, Response::Ok);
    let exit = c.wait();
    assert_eq!((exit.code, exit.signal), (137, Some(libc::SIGKILL)));
}

#[test]
fn failed_start_reports_setup_error() {
    let base = tempfile::tempdir().unwrap();
    let id = tug_runtime::testing::unique_id("shimfail");
    let spec = tug_runtime::testing::prepare(base.path(), &id, &["no-such-binary"], &Limits::default()).unwrap();
    let reply = proto::launch_shim(shim_bin(), &spec).unwrap();
    tug_runtime::testing::teardown(&spec);
    match reply {
        StartReply::Failed { setup: Some(e), .. } => assert_eq!(e.exit_code(), 127),
        other => panic!("{other:?}"),
    }
    assert!(!spec.socket_path().exists());
}

#[test]
fn shim_outlives_its_launcher_and_stays_small() {
    let base = tempfile::tempdir().unwrap();
    let id = tug_runtime::testing::unique_id("detach");
    let spec = tug_runtime::testing::prepare(base.path(), &id, &["sleep", "30"], &Limits::default()).unwrap();
    let spec_path = base.path().join("spec.json");
    let reply_path = base.path().join("reply.json");
    fs::write(&spec_path, serde_json::to_vec(&spec).unwrap()).unwrap();
    // The "daemon" here is a shell that starts the shim and exits.
    let status = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{} < {} > {}", shim_bin().display(), spec_path.display(), reply_path.display()))
        .status()
        .unwrap();
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    let reply = loop {
        let text = fs::read_to_string(&reply_path).unwrap_or_default();
        if let Ok(r) = serde_json::from_str::<StartReply>(text.trim()) {
            break r;
        }
        assert!(Instant::now() < deadline, "no start reply: {text:?}");
        thread::sleep(Duration::from_millis(20));
    };
    let StartReply::Started { pid, shim_pid, .. } = reply else { panic!("{reply:?}") };
    let c = Ctr::adopt(base, spec, pid, shim_pid);

    let Response::State { state } = c.request(Request::State).0 else { panic!() };
    assert_eq!(state.exit, None, "container still running after the launcher exited");
    let stat = fs::read_to_string(format!("/proc/{shim_pid}/stat")).unwrap();
    let fields: Vec<&str> = stat.rsplit_once(") ").unwrap().1.split(' ').collect();
    let (ppid, sid): (i32, i32) = (fields[1].parse().unwrap(), fields[3].parse().unwrap());
    assert_ne!(ppid, std::process::id() as i32);
    assert_ne!(sid, shim_pid, "the shim is not a session leader (it double-forked after setsid)");
    let rss_anon = status_kb(shim_pid, "RssAnon:");
    assert!(rss_anon < 1024, "shim anonymous RSS {rss_anon} kB");

    c.request(Request::Kill { signal: libc::SIGKILL });
    assert_eq!(c.wait().signal, Some(libc::SIGKILL));
}

#[test]
fn tty_output_is_logged_as_stdout_and_resize_works() {
    let c = start(&["sh", "-c", "[ -t 1 ] && echo tty-yes; sleep 30"], Limits::default(), |s| s.process.tty = true);
    assert_eq!(c.request(Request::Resize { rows: 40, cols: 100 }).0, Response::Ok);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !c.output(Stream::Stdout).contains("tty-yes") {
        assert!(Instant::now() < deadline, "no tty output");
        thread::sleep(Duration::from_millis(20));
    }
    c.request(Request::Kill { signal: libc::SIGKILL });
    c.wait();
    assert_eq!(c.output(Stream::Stderr), "");
}

#[test]
fn memory_limit_oom_kills() {
    let limits = Limits { memory_bytes: Some(32 << 20), ..Limits::default() };
    let c = start(&["dd", "if=/dev/zero", "of=/dev/null", "bs=128M", "count=1"], limits, |_| {});
    let exit = c.wait();
    assert!(exit.oom_killed, "{exit:?}");
    assert_eq!(exit.signal, Some(libc::SIGKILL));
}

#[test]
fn pids_limit_stops_forks() {
    let limits = Limits { pids: Some(8), ..Limits::default() };
    let script = "i=0; while [ $i -lt 20 ]; do sleep 5 & i=$((i+1)); done; wait";
    let c = start(&["sh", "-c", script], limits, |_| {});
    c.wait();
    let err = c.output(Stream::Stderr).to_lowercase();
    assert!(err.contains("fork"), "expected fork failures: {err}");
}

#[test]
fn attach_streams_output_and_forwards_stdin() {
    let c = start(&["cat"], Limits::default(), |s| s.process.stdin = true);
    let (resp, mut fds) = c.request(Request::Attach);
    assert_eq!(resp, Response::Attached);
    assert_eq!(fds.len(), 1);
    let fd = fds.remove(0);
    let mut sock = UnixStream::from(fd.try_clone().unwrap());
    sock.write_all(b"hello\n").unwrap();
    sock.shutdown(std::net::Shutdown::Write).unwrap();
    drop(sock);
    let (out, err, code) = read_stream(fd);
    assert_eq!((out.as_str(), err.as_str(), code), ("hello\n", "", Some(0)));
    assert_eq!(c.wait().code, 0);
    assert_eq!(c.output(Stream::Stdout), "hello\n", "attached output is logged too");
}

#[test]
fn attached_client_gets_the_exit_record_at_exit() {
    let c = start(&["sh", "-c", "read x; echo \"got $x\"; exit 4"], Limits::default(), |s| s.process.stdin = true);
    let (resp, mut fds) = c.request(Request::Attach);
    assert_eq!(resp, Response::Attached);
    let fd = fds.remove(0);
    // Stdin stays open: the container exits on its own and the Exit record ends the stream.
    let mut sock = UnixStream::from(fd.try_clone().unwrap());
    sock.write_all(b"hi\n").unwrap();
    let (out, err, code) = read_stream(fd);
    assert_eq!((out.as_str(), err.as_str(), code), ("got hi\n", "", Some(4)));
    assert_eq!(c.wait().code, 4);
}

#[test]
fn unwritable_shim_log_still_replies_promptly() {
    let base = tempfile::tempdir().unwrap();
    let id = tug_runtime::testing::unique_id("shimlog");
    let spec = tug_runtime::testing::prepare(base.path(), &id, &["sh", "-c", "echo ok; sleep 30"], &Limits::default())
        .unwrap();
    // A directory where shim.log should be: the shim cannot open its stderr log.
    fs::create_dir_all(spec.shim_log_path()).unwrap();
    let t = Instant::now();
    let reply = proto::launch_shim(shim_bin(), &spec);
    let elapsed = t.elapsed();
    let Ok(StartReply::Started { pid, shim_pid, .. }) = reply else {
        tug_runtime::testing::teardown(&spec);
        panic!("{reply:?}");
    };
    let c = Ctr::adopt(base, spec, pid, shim_pid);
    // The reply must not wait for the container to exit (the launcher's pipe is closed).
    assert!(elapsed < Duration::from_secs(5), "launch took {elapsed:?}");
    let Response::State { state } = c.request(Request::State).0 else { panic!() };
    assert_eq!(state.exit, None);
    c.request(Request::Kill { signal: libc::SIGKILL });
    assert_eq!(c.wait().signal, Some(libc::SIGKILL));
    assert_eq!(c.output(Stream::Stdout), "ok\n");
}

#[test]
fn control_connections_are_capped_and_hung_up_waiters_pruned() {
    let c = start(&["sleep", "30"], Limits::default(), |_| {});
    let wait = proto::encode_frame(&Request::Wait).unwrap();
    let parked: Vec<UnixStream> = (0..64)
        .map(|_| {
            let mut s = UnixStream::connect(c.spec.socket_path()).unwrap();
            s.write_all(&wait).unwrap();
            s
        })
        .collect();
    let mut extra = ShimClient::connect(&c.spec.socket_path()).unwrap();
    extra.set_timeout(Some(Duration::from_secs(5))).unwrap();
    assert!(extra.request(&Request::State).is_err(), "connection beyond the cap is refused");

    drop(parked);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let mut client = ShimClient::connect(&c.spec.socket_path()).unwrap();
        client.set_timeout(Some(Duration::from_secs(5))).unwrap();
        if let Ok((Response::State { .. }, _)) = client.request(&Request::State) {
            break;
        }
        assert!(Instant::now() < deadline, "hung-up waiters were not pruned");
        thread::sleep(Duration::from_millis(50));
    }
    c.request(Request::Kill { signal: libc::SIGKILL });
    c.wait();
}

#[test]
fn stale_exit_file_is_removed_on_start() {
    let base = tempfile::tempdir().unwrap();
    let id = tug_runtime::testing::unique_id("restart");
    let spec = tug_runtime::testing::prepare(base.path(), &id, &["sleep", "30"], &Limits::default()).unwrap();
    // Left by a previous run of the same container.
    let old = proto::ExitStatus::new(3, None, false, 1);
    proto::write_exit_file(&spec.exit_path(), &old).unwrap();
    let c = support::start_spec(base, spec);

    assert!(!c.spec.exit_path().exists(), "stale exit.json still present while running");
    let Response::State { state } = c.request(Request::State).0 else { panic!() };
    assert_eq!(state.exit, None);
    assert_eq!(c.request(Request::Kill { signal: libc::SIGKILL }).0, Response::Ok);
    let exit = c.wait();
    assert_eq!((exit.code, exit.signal), (137, Some(libc::SIGKILL)));
    assert_eq!(proto::read_exit_file(&c.spec.exit_path()).unwrap(), Some(exit));
}
