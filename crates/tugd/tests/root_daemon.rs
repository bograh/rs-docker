//! End-to-end daemon tests. They start a real `tugd` and real containers, so they need
//! root: `cargo test -p tugd --features tugd/root-tests` (the controller runs them).
#![cfg(feature = "root-tests")]

mod support;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use support::{Daemon, is_mounted, req, run_capture};
use tug_api::ErrorCode;
use tug_api::container::{
    ContainerCreate, ContainerInspect, ContainerStatus, HealthConfig, HealthStatus, LogOptions, MountSpec,
    RestartPolicy, RestartPolicyName, StatsSample,
};
use tug_api::stream::{Frame, FrameDecoder};
use tug_api::volume::Volume;
use tug_client::client::{ClientError, image_path};

#[tokio::test(flavor = "current_thread")]
async fn run_captures_output_and_exit_code() {
    let d = Daemon::start();
    let (out, err, code) = run_capture(&d, req(&["sh", "-c", "echo out; echo err >&2; exit 3"])).await;
    assert_eq!(out, b"out\n");
    assert_eq!(err, b"err\n");
    assert_eq!(code, 3);
}

#[tokio::test(flavor = "current_thread")]
async fn pid1_and_hostname() {
    let d = Daemon::start();
    let id = d.create(&req(&["sh", "-c", "echo $$; cat /etc/hostname"])).await;
    d.start_container(&id).await;
    let (out, _, code) = d.attach_capture(&id, None).await;
    assert_eq!(code, 0);
    assert_eq!(String::from_utf8_lossy(&out), format!("1\n{}\n", &id[..12]));
}

#[tokio::test(flavor = "current_thread")]
async fn memory_limit_oom_kills() {
    let d = Daemon::start();
    let mut r = req(&["dd", "if=/dev/zero", "of=/dev/shm/f", "bs=1M", "count=64"]);
    r.memory = Some(16 << 20);
    let id = d.create(&r).await;
    d.start_container(&id).await;
    let w = d.wait(&id).await;
    assert!(w.oom_killed, "expected an OOM kill, got {w:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn command_not_found_is_127() {
    let d = Daemon::start();
    let id = d.create(&req(&["definitely-not-a-command"])).await;
    let err = d.client.post::<(), ()>(&format!("/containers/{id}/start"), None).await.unwrap_err();
    let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
    assert_eq!(api.code, ErrorCode::Invalid);
    assert_eq!(api.exit_code, Some(127));
    let i = d.inspect(&id).await;
    assert_eq!(i.state.status, ContainerStatus::Exited);
    assert_eq!(i.state.exit_code, Some(127));
}

#[tokio::test(flavor = "current_thread")]
async fn exec_runs_inside_and_returns_code() {
    let d = Daemon::start();
    let id = d.start_sleeper().await;
    let (out, _, code, exec_id) = d.exec_capture(&id, &["sh", "-c", "echo $$; exit 5"]).await;
    assert_eq!(code, 5);
    assert_ne!(String::from_utf8_lossy(&out).trim(), "1", "exec must not be pid 1");
    assert!(exec_id.is_some(), "the 101 response carries X-Tug-Exec-Id");
}

#[tokio::test(flavor = "current_thread")]
async fn stdin_roundtrip_with_interactive() {
    let d = Daemon::start();
    let mut r = req(&["cat"]);
    r.stdin = true;
    let id = d.create(&r).await;
    d.start_container(&id).await;
    let (out, _, code) = d.attach_capture(&id, Some(b"abc")).await;
    assert_eq!(out, b"abc");
    assert_eq!(code, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn tty_mode_sees_a_terminal() {
    let d = Daemon::start();
    let mut r = req(&["sh", "-c", "test -t 1 && echo yes"]);
    r.tty = true;
    let (out, _, _) = run_capture(&d, r).await;
    assert!(String::from_utf8_lossy(&out).contains("yes"), "output: {:?}", String::from_utf8_lossy(&out));
}

#[tokio::test(flavor = "current_thread")]
async fn logs_follow_streams_until_exit() {
    let d = Daemon::start();
    let id = d.create(&req(&["sh", "-c", "echo a; sleep 1; echo b"])).await;
    d.start_container(&id).await;
    let out = tokio::time::timeout(Duration::from_secs(15), d.logs(&id, true)).await.expect("follow ended");
    assert_eq!(out, b"a\nb\n");
}

#[tokio::test(flavor = "current_thread")]
async fn stop_escalates_to_sigkill() {
    let d = Daemon::start();
    let id = d.create(&req(&["sh", "-c", "trap '' TERM; sleep 100"])).await;
    d.start_container(&id).await;
    // Let the shell install its trap.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t = Instant::now();
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    assert!(t.elapsed() < Duration::from_secs(5), "stop took {:?}", t.elapsed());
    let i = d.inspect(&id).await;
    assert_eq!(i.state.status, ContainerStatus::Exited);
    assert_eq!(i.state.exit_code, Some(137));
}

#[tokio::test(flavor = "current_thread")]
async fn container_survives_daemon_restart() {
    let mut d = Daemon::start();
    let id = d.start_sleeper().await;
    let pid = d.inspect(&id).await.state.pid;
    assert!(pid.is_some());
    d.restart();
    let i = d.inspect(&id).await;
    assert_eq!(i.state.status, ContainerStatus::Running);
    assert_eq!(i.state.pid, pid);
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    assert_eq!(d.inspect(&id).await.state.status, ContainerStatus::Exited);
}

#[tokio::test(flavor = "current_thread")]
async fn dead_detected_after_shim_killed_during_downtime() {
    let mut d = Daemon::start();
    let id = d.start_sleeper().await;
    let shim = d.shim_pid(&id);
    d.kill_daemon();
    // SAFETY: plain kill(2) on a pid read from state.json.
    assert_eq!(unsafe { libc::kill(shim, libc::SIGKILL) }, 0, "killing the shim");
    tokio::time::sleep(Duration::from_millis(300)).await;
    d.respawn();
    let i = d.wait_status(&id, ContainerStatus::Dead, 5).await;
    assert_eq!(i.state.status, ContainerStatus::Dead);
    assert!(!std::path::Path::new(support::CGROUP_PARENT).join(&id).exists(), "cgroup dir should be gone");
    assert!(!is_mounted(&d.container_dir(&id).join("merged")), "merged/ should be unmounted");
}

#[tokio::test(flavor = "current_thread")]
async fn auto_remove_cleans_up_state_dir() {
    let d = Daemon::start();
    // The fixture has no `true`; `id` exits 0.
    let mut r = req(&["id"]);
    r.auto_remove = true;
    let id = d.create(&r).await;
    d.start_container(&id).await;
    // The container may already be gone by the time wait resolves it.
    let _ = d.client.post::<(), tug_api::container::WaitResponse>(&format!("/containers/{id}/wait"), None).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gone = matches!(
            d.client.get::<serde_json::Value>(&format!("/containers/{id}")).await,
            Err(ClientError::Api(ref e)) if e.code == ErrorCode::NotFound
        );
        if gone && !d.container_dir(&id).exists() {
            break;
        }
        assert!(Instant::now() < deadline, "container {id} was not removed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn rmi_conflicts_while_container_exists() {
    let d = Daemon::start();
    let _id = d.create(&req(&["true"])).await;
    let err = d.client.delete::<serde_json::Value>(&image_path(support::FIXTURE)).await.unwrap_err();
    let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
    assert_eq!(api.code, ErrorCode::Conflict);
}

#[tokio::test(flavor = "current_thread")]
async fn stats_reports_memory_and_pids() {
    let d = Daemon::start();
    let id = d.start_sleeper().await;
    let s: StatsSample = d.client.get(&format!("/containers/{id}/stats?stream=false")).await.expect("stats");
    assert!(s.pids >= 1, "{s:?}");
    assert!(s.memory_usage > 0, "{s:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn restart_preserves_logs_and_appends() {
    let d = Daemon::start();
    let id = d.create(&req(&["sh", "-c", "echo run"])).await;
    d.start_container(&id).await;
    d.wait(&id).await;
    d.start_container(&id).await;
    d.wait(&id).await;
    let logs = d.logs(&id, false).await;
    assert_eq!(String::from_utf8_lossy(&logs), "run\nrun\n");
}

/// The number of the first line of `out`, after checking that the lines run without gaps or
/// duplicates up to `line-19999`. A leading fragment is skipped: records are chunks of output,
/// so the oldest one kept can start in the middle of a line.
fn first_of_contiguous_lines(out: &[u8]) -> u32 {
    let text = std::str::from_utf8(out).expect("UTF-8 logs");
    assert!(text.ends_with('\n'), "output does not end with a full line");
    let mut lines = text.split_terminator('\n').peekable();
    // A suffix of a `line-N` that starts with `line-` is the whole line.
    lines.next_if(|l| !l.starts_with("line-"));
    let number = |l: &str| -> u32 {
        l.strip_prefix("line-").and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("unexpected line {l:?}"))
    };
    let first = number(lines.next().expect("at least one line"));
    let mut last = first;
    for line in lines {
        let n = number(line);
        assert_eq!(n, last + 1, "gap or duplicate after line-{last}");
        last = n;
    }
    assert_eq!(last, 19999, "output stops early");
    first
}

#[tokio::test(flavor = "current_thread")]
async fn log_rotation_end_to_end() {
    use futures::StreamExt;
    let d = Daemon::start();
    // The first sleep lets the follow attach before any output. The short pauses keep it from
    // falling so far behind that unread files are deleted.
    let script = "sleep 1; i=0; while [ $i -lt 20000 ]; do echo line-$i; i=$((i+1)); \
                  if [ $((i % 2000)) -eq 0 ]; then sleep 0.1; fi; done";
    let mut r = req(&["sh", "-c", script]);
    r.log = Some(LogOptions { max_size: Some(64 << 10), max_files: Some(3) });
    let id = d.create(&r).await;
    d.start_container(&id).await;
    let followed = tokio::time::timeout(Duration::from_secs(60), d.logs(&id, true)).await.expect("follow ended");
    assert_eq!(d.wait(&id).await.status_code, 0);
    first_of_contiguous_lines(&followed);

    let files: Vec<_> = std::fs::read_dir(d.container_dir(&id).join("logs"))
        .expect("logs directory")
        .map(|e| e.expect("logs entry").file_name())
        .collect();
    assert_eq!(files.len(), 3, "{files:?}");

    let logs = d.logs(&id, false).await;
    assert!(first_of_contiguous_lines(&logs) > 0, "the oldest lines were not rotated away");

    let q = format!("/containers/{id}/logs?follow=false&tail=5");
    let mut body = d.client.stream_lines(hyper::Method::GET, &q, None).await.expect("logs --tail");
    let mut dec = FrameDecoder::new();
    let mut tail = Vec::new();
    while let Some(chunk) = body.next().await {
        dec.push(&chunk.expect("logs chunk"));
        while let Some(f) = dec.next().expect("log frame") {
            if let Frame::Stdout(b) = f {
                tail.extend_from_slice(&b);
            }
        }
    }
    assert_eq!(String::from_utf8_lossy(&tail), "line-19995\nline-19996\nline-19997\nline-19998\nline-19999\n");
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "needs the internet (Docker Hub)"]
async fn pulls_busybox_from_docker_hub_and_runs() {
    use futures::StreamExt;
    let d = Daemon::start();
    let body = serde_json::to_vec(&tug_api::image::PullRequest { reference: "busybox:1.36".into() }).unwrap();
    let mut s = d.client.stream_lines(hyper::Method::POST, "/images/pull", Some(body)).await.expect("pull");
    while let Some(chunk) = s.next().await {
        chunk.expect("pull stream");
    }
    let mut r = req(&["busybox", "echo", "ok"]);
    r.image = "busybox:1.36".into();
    let (out, _, code) = run_capture(&d, r).await;
    assert_eq!(out, b"ok\n");
    assert_eq!(code, 0);
}

/// The daemon passes `--security-opt` through to the shim: the default profile is on unless
/// the container asks for `seccomp=unconfined`. Reads the mode the kernel reports.
#[tokio::test(flavor = "current_thread")]
async fn security_opt_selects_the_seccomp_mode() {
    let d = Daemon::start();
    // The fixture has no grep; `read` is a shell builtin, so this reads the shell's own status.
    let script = r#"while IFS= read -r l; do case "$l" in Seccomp:*) echo "$l";; esac; done < /proc/self/status"#;
    let status = ["sh", "-c", script];
    let (out, _, code) = run_capture(&d, req(&status)).await;
    assert_eq!((String::from_utf8_lossy(&out).as_ref(), code), ("Seccomp:\t2\n", 0));

    let unconfined = ContainerCreate { security_opt: vec!["seccomp=unconfined".to_string()], ..req(&status) };
    let (out, _, code) = run_capture(&d, unconfined).await;
    assert_eq!((String::from_utf8_lossy(&out).as_ref(), code), ("Seccomp:\t0\n", 0));
}

/// `req` with a restart policy.
fn req_restart(cmd: &[&str], name: RestartPolicyName, maximum_retry_count: u32) -> ContainerCreate {
    ContainerCreate { restart_policy: Some(RestartPolicy { name, maximum_retry_count }), ..req(cmd) }
}

/// Inspect `id` every 100 ms for `secs` seconds and check it never leaves `status`.
async fn stays(d: &Daemon, id: &str, status: ContainerStatus, secs: u64) -> tug_api::container::ContainerInspect {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let i = d.inspect(id).await;
        assert_eq!(i.state.status, status, "{:?}", i.state);
        if Instant::now() >= deadline {
            return i;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn on_failure_restarts_until_the_limit() {
    let d = Daemon::start();
    let id = d.create(&req_restart(&["sh", "-c", "echo run; exit 3"], RestartPolicyName::OnFailure, 2)).await;
    d.start_container(&id).await;
    // Two restarts, 100 ms and 200 ms apart, then it stays exited.
    let deadline = Instant::now() + Duration::from_secs(15);
    let i = loop {
        let i = d.inspect(&id).await;
        if i.state.status == ContainerStatus::Exited && i.state.restart_count == 2 {
            break i;
        }
        assert!(Instant::now() < deadline, "{:?}", i.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(i.state.exit_code, Some(3));
    assert!(!i.state.manually_stopped);
    let i = stays(&d, &id, ContainerStatus::Exited, 2).await;
    assert_eq!(i.state.restart_count, 2);
    assert_eq!(String::from_utf8_lossy(&d.logs(&id, false).await), "run\nrun\nrun\n");
}

#[tokio::test(flavor = "current_thread")]
async fn always_restarts_after_exit_0() {
    let d = Daemon::start();
    // `id` exits 0 (the fixture has no `true`).
    let id = d.create(&req_restart(&["id"], RestartPolicyName::Always, 0)).await;
    d.start_container(&id).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let i = d.inspect(&id).await;
        if i.state.restart_count >= 3 {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", i.state);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    let i = d.inspect(&id).await;
    assert_eq!(i.state.status, ContainerStatus::Exited);
    assert!(i.state.manually_stopped);
    let count = i.state.restart_count;
    assert_eq!(stays(&d, &id, ContainerStatus::Exited, 2).await.state.restart_count, count);

    // A manual start clears the count and the flag.
    d.start_container(&id).await;
    let i = d.inspect(&id).await;
    assert!(!i.state.manually_stopped);
    assert!(i.state.restart_count < count, "{:?}", i.state);
}

#[tokio::test(flavor = "current_thread")]
async fn stop_ends_always() {
    let d = Daemon::start();
    // During a run.
    let id = d.create(&req_restart(&["sleep", "100"], RestartPolicyName::Always, 0)).await;
    d.start_container(&id).await;
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    let i = stays(&d, &id, ContainerStatus::Exited, 2).await;
    assert!(i.state.manually_stopped);
    assert_eq!(i.state.restart_count, 0);

    // During `Restarting`: the delays grow, so polling catches it.
    let id = d.create(&req_restart(&["sh", "-c", "exit 1"], RestartPolicyName::Always, 0)).await;
    d.start_container(&id).await;
    d.wait_status(&id, ContainerStatus::Restarting, 30).await;
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    let i = d.inspect(&id).await;
    assert_eq!(i.state.status, ContainerStatus::Exited);
    assert!(i.state.manually_stopped);
    // 1 if the stop cancelled the pending restart; 143 if the restart fired first and the
    // stop ended that run.
    assert!(matches!(i.state.exit_code, Some(1) | Some(143)), "{:?}", i.state);
    let count = i.state.restart_count;
    assert_eq!(stays(&d, &id, ContainerStatus::Exited, 2).await.state.restart_count, count);
}

#[tokio::test(flavor = "current_thread")]
async fn unless_stopped_survives_daemon_restart() {
    let mut d = Daemon::start();
    let kept = d.create(&req_restart(&["sleep", "100"], RestartPolicyName::UnlessStopped, 0)).await;
    let left = d.create(&req_restart(&["sleep", "100"], RestartPolicyName::No, 0)).await;
    let mut pids = Vec::new();
    for id in [&kept, &left] {
        d.start_container(id).await;
        pids.push(d.shim_pid(id));
        pids.push(d.inspect(id).await.state.pid.expect("init pid"));
    }
    // A reboot: tugd, the shims and the containers all die.
    d.kill_daemon();
    for pid in pids {
        // SAFETY: plain kill(2) on pids read from state.json and inspect.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    d.respawn();

    let i = d.wait_status(&kept, ContainerStatus::Running, 10).await;
    assert!(!i.state.manually_stopped);
    let i = d.inspect(&left).await;
    assert!(matches!(i.state.status, ContainerStatus::Dead | ContainerStatus::Exited), "{:?}", i.state);
    let status = i.state.status;
    stays(&d, &left, status, 2).await;
}

#[tokio::test(flavor = "current_thread")]
async fn rm_force_during_restarting() {
    let d = Daemon::start();
    let id = d.create(&req_restart(&["sh", "-c", "exit 1"], RestartPolicyName::Always, 0)).await;
    d.start_container(&id).await;
    d.wait_status(&id, ContainerStatus::Restarting, 30).await;
    let err = d.client.delete::<()>(&format!("/containers/{id}")).await.unwrap_err();
    let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
    assert_eq!(api.code, ErrorCode::Conflict);

    d.client.delete::<()>(&format!("/containers/{id}?force=true")).await.expect("rm -f");
    // The cancelled restart never brings it back.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let gone = matches!(
        d.client.get::<serde_json::Value>(&format!("/containers/{id}")).await,
        Err(ClientError::Api(ref e)) if e.code == ErrorCode::NotFound
    );
    assert!(gone, "container {id} still exists");
    assert!(!d.container_dir(&id).exists());
    assert!(!std::path::Path::new(support::CGROUP_PARENT).join(&id).exists(), "cgroup dir should be gone");
}

/// `req` with volume mounts (`source` empty for an anonymous one).
fn req_volumes(cmd: &[&str], mounts: &[(&str, &str)]) -> ContainerCreate {
    let mounts = mounts
        .iter()
        .map(|(source, destination)| MountSpec {
            source: source.to_string(),
            destination: destination.to_string(),
            readonly: false,
        })
        .collect();
    ContainerCreate { mounts, ..req(cmd) }
}

async fn volume_names(d: &Daemon) -> Vec<String> {
    let list: Vec<Volume> = d.client.get("/volumes").await.expect("volume ls");
    list.into_iter().map(|v| v.name).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn named_volume_outlives_its_container() {
    let d = Daemon::start();
    let (_, _, code) = run_capture(&d, req_volumes(&["sh", "-c", "echo kept > /data/f"], &[("vol", "/data")])).await;
    assert_eq!(code, 0);
    let (out, _, code) = run_capture(&d, req_volumes(&["cat", "/data/f"], &[("vol", "/data")])).await;
    assert_eq!((String::from_utf8_lossy(&out).as_ref(), code), ("kept\n", 0));
    assert_eq!(volume_names(&d).await, ["vol"]);
}

#[tokio::test(flavor = "current_thread")]
async fn new_volume_gets_the_image_content() {
    // Copy-up fills a new volume from the image's content at the mount's own destination.
    let d = Daemon::start();
    let r = req_volumes(&["sh", "-c", "cat /etc/passwd.d/real /etc/group"], &[("etc", "/etc")]);
    let (out, _, code) = run_capture(&d, r).await;
    assert_eq!(code, 0);
    let want = format!("{}{}", tug_runtime::testing::PASSWD, tug_runtime::testing::GROUP);
    assert_eq!(String::from_utf8_lossy(&out), want);
    let v: Volume = d.client.get("/volumes/etc").await.expect("volume inspect");
    let data = std::path::Path::new(&v.mountpoint);
    assert_eq!(std::fs::read_link(data.join("passwd")).unwrap(), std::path::Path::new("/etc/passwd.d/real"));

    // Only once: what the first container removed stays removed.
    let r = req_volumes(&["sh", "-c", "cat /etc/group"], &[("etc", "/etc")]);
    std::fs::remove_file(data.join("group")).unwrap();
    let (_, _, code) = run_capture(&d, r).await;
    assert_ne!(code, 0);
}

#[tokio::test(flavor = "current_thread")]
async fn auto_remove_deletes_the_anonymous_volume() {
    let d = Daemon::start();
    let mut r = req_volumes(&["id"], &[("", "/scratch"), ("named", "/named")]);
    r.auto_remove = true;
    let id = d.create(&r).await;
    assert_eq!(volume_names(&d).await.len(), 2);
    d.start_container(&id).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while volume_names(&d).await.len() != 1 {
        assert!(Instant::now() < deadline, "the anonymous volume was not removed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(volume_names(&d).await, ["named"]);
}

#[tokio::test(flavor = "current_thread")]
async fn volume_rm_refuses_a_volume_in_use() {
    let d = Daemon::start();
    let id = d.create(&req_volumes(&["id"], &[("busy", "/b")])).await;
    let err = d.client.delete::<()>("/volumes/busy").await.unwrap_err();
    let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
    assert_eq!(api.code, ErrorCode::Conflict);
    assert_eq!(api.message, format!("volume busy is in use by container {}", &id[..12]));
    d.client.delete::<()>(&format!("/containers/{id}")).await.expect("rm");
    d.client.delete::<()>("/volumes/busy").await.expect("volume rm");
}

/// `req` with a healthcheck.
fn req_health(cmd: &[&str], hc: HealthConfig) -> ContainerCreate {
    ContainerCreate { healthcheck: Some(hc), ..req(cmd) }
}

/// A healthcheck running `test` every second.
fn every_second(test: &[&str]) -> HealthConfig {
    HealthConfig {
        test: test.iter().map(|s| s.to_string()).collect(),
        interval: Duration::from_secs(1).as_nanos() as u64,
        ..HealthConfig::default()
    }
}

/// Poll `inspect` until the health status is `want`, up to `secs` seconds.
async fn wait_health(d: &Daemon, id: &str, want: HealthStatus, secs: u64) -> ContainerInspect {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let i = d.inspect(id).await;
        if i.state.health.as_ref().is_some_and(|h| h.status == want) {
            return i;
        }
        assert!(Instant::now() < deadline, "container {id} has health {:?}, wanted {want:?}", i.state.health);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn health_goes_unhealthy_then_healthy() {
    let d = Daemon::start();
    // What `--health-cmd 'test -f /tmp/ok' --health-interval 1s --health-retries 2` sends.
    let hc = HealthConfig { retries: 2, ..every_second(&["CMD-SHELL", "test -f /tmp/ok"]) };
    let id = d.create(&req_health(&["sleep", "100"], hc.clone())).await;
    d.start_container(&id).await;
    let i = d.inspect(&id).await;
    assert_eq!(i.config.healthcheck, Some(hc));
    let h = i.state.health.expect("health");
    assert_eq!(h.status, HealthStatus::Starting);
    assert!(h.log.is_empty(), "{h:?}");

    let h = wait_health(&d, &id, HealthStatus::Unhealthy, 10).await.state.health.expect("health");
    assert!(h.failing_streak >= 2, "{h:?}");
    assert!(!h.log.is_empty() && h.log.iter().all(|e| e.exit_code == 1), "{h:?}");

    let (_, err, code, _) = d.exec_capture(&id, &["sh", "-c", ": > /tmp/ok"]).await;
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let h = wait_health(&d, &id, HealthStatus::Healthy, 5).await.state.health.expect("health");
    assert_eq!(h.failing_streak, 0, "{h:?}");
    assert_eq!(h.log.last().map(|e| e.exit_code), Some(0), "{h:?}");
}

#[tokio::test(flavor = "current_thread")]
async fn health_timeout_kills_the_check() {
    let d = Daemon::start();
    let hc = HealthConfig {
        timeout: Duration::from_millis(500).as_nanos() as u64,
        retries: 1,
        ..every_second(&["CMD", "sleep", "30"])
    };
    let id = d.create(&req_health(&["sleep", "100"], hc)).await;
    d.start_container(&id).await;
    let h = wait_health(&d, &id, HealthStatus::Unhealthy, 10).await.state.health.expect("health");
    let last = h.log.last().expect("a log entry");
    assert_eq!((last.exit_code, last.output.as_str()), (-1, "Health check exceeded timeout (500ms)"), "{h:?}");

    // A later check may be running right now, so look for a moment without one. Checks that
    // were not killed would overlap (each sleeps 30 s), and there would be no such moment.
    let has = |all: &[u8], cmdline: &[u8]| all.windows(cmdline.len()).any(|w| w == cmdline);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // The exit code is ignored: a process may vanish between the glob and `cat`.
        let (out, _, _, _) = d.exec_capture(&id, &["sh", "-c", "cat /proc/[0-9]*/cmdline"]).await;
        assert!(has(&out, b"sleep\x00100\x00"), "init is missing: {:?}", String::from_utf8_lossy(&out));
        if !has(&out, b"sleep\x0030\x00") {
            break;
        }
        assert!(Instant::now() < deadline, "timed-out checks are still running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn health_survives_daemon_restart() {
    let mut d = Daemon::start();
    let id = d.create(&req_health(&["sleep", "100"], every_second(&["CMD", "true"]))).await;
    d.start_container(&id).await;
    wait_health(&d, &id, HealthStatus::Healthy, 10).await;

    d.kill_daemon();
    // Anything starting after this was run by the new daemon.
    let restarted = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock").as_nanos() as u64;
    d.respawn();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let h = d.inspect(&id).await.state.health.expect("health");
        // The persisted status carries over: never back to starting.
        assert_eq!(h.status, HealthStatus::Healthy, "{h:?}");
        if h.log.iter().any(|e| e.start > restarted) {
            break;
        }
        assert!(Instant::now() < deadline, "no check since the restart: {h:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
    // The log is capped, so compare its content, not its length.
    let stopped = d.inspect(&id).await.state.health;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(d.inspect(&id).await.state.health, stopped);
}

fn req_init(cmd: &[&str]) -> ContainerCreate {
    ContainerCreate { init: Some(true), ..req(cmd) }
}

#[tokio::test(flavor = "current_thread")]
async fn init_is_pid_1() {
    let d = Daemon::start();
    let id = d.create(&req_init(&["sh", "-c", "cat /proc/1/comm; echo $$"])).await;
    d.start_container(&id).await;
    let (out, _, code) = d.attach_capture(&id, None).await;
    assert_eq!(String::from_utf8_lossy(&out), "tug-init\n2\n");
    assert_eq!(code, 0);
    assert_eq!(d.inspect(&id).await.config.init, Some(true));
}

#[tokio::test(flavor = "current_thread")]
async fn init_passes_exit_codes_through() {
    let d = Daemon::start();
    for (script, want) in [("exit 3", 3), ("kill -TERM $$", 143)] {
        let (_, _, code) = run_capture(&d, req_init(&["sh", "-c", script])).await;
        assert_eq!(code, want, "{script}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_with_init_is_quick() {
    let d = Daemon::start();
    let id = d.create(&req_init(&["sleep", "100"])).await;
    d.start_container(&id).await;
    let t = Instant::now();
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=10"), None).await.expect("stop");
    assert!(t.elapsed() < Duration::from_secs(5), "stop took {:?}", t.elapsed());
    assert_eq!(d.inspect(&id).await.state.exit_code, Some(143));
}

#[tokio::test(flavor = "current_thread")]
async fn init_reaps_orphans() {
    let d = Daemon::start();
    let id = d.create(&req_init(&["sh", "-c", "(sleep 0.2 &); exec sleep 100"])).await;
    d.start_container(&id).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let script = r#"for f in /proc/[0-9]*/stat; do cat "$f"; echo; done"#;
    let (out, _, _, _) = d.exec_capture(&id, &["sh", "-c", script]).await;
    let out = String::from_utf8_lossy(&out);
    // The state follows the parenthesised command name.
    let states: Vec<&str> = out.lines().filter_map(|l| l.rsplit_once(") ")?.1.split_whitespace().next()).collect();
    assert!(!states.is_empty(), "no processes listed: {out:?}");
    assert!(!states.contains(&"Z"), "zombie left: {out}");
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
}

/// Prints the bounding set, then makes a block device and fuse in `/dev` and tries to open
/// both. `/dev` because the rootfs is `nodev`; `count=0` reads no host data.
const DEVICE_SCRIPT: &str = "while read k v; do [ \"$k\" = CapBnd: ] && echo $v; done < /proc/self/status; \
     mknod /dev/blk b 7 0 && echo made; dd if=/dev/blk of=/dev/null count=0 2>&1; \
     mknod /dev/fuse2 c 10 229 && echo made; dd if=/dev/fuse2 of=/dev/null count=0 2>&1; true";

fn assert_device_rules(out: &[u8]) {
    let out = String::from_utf8_lossy(out);
    assert!(out.contains("00000000a80425fb"), "{out}");
    assert_eq!(out.matches("made").count(), 2, "{out}");
    assert_eq!(out.matches("Operation not permitted").count(), 2, "{out}");
}

#[tokio::test(flavor = "current_thread")]
async fn containers_get_mknod_but_not_host_devices() {
    let d = Daemon::start();
    let (out, _, code) = run_capture(&d, req(&["sh", "-c", DEVICE_SCRIPT])).await;
    assert_eq!(code, 0);
    assert_device_rules(&out);
}

#[tokio::test(flavor = "current_thread")]
async fn exec_gets_the_same_device_rules() {
    let d = Daemon::start();
    let id = d.start_sleeper().await;
    let (out, _, code, _) = d.exec_capture(&id, &["sh", "-c", DEVICE_SCRIPT]).await;
    assert_eq!(code, 0);
    assert_device_rules(&out);
}

#[tokio::test(flavor = "current_thread")]
async fn tty_containers_still_work() {
    let d = Daemon::start();
    let mut r = req(&["sh", "-c", "echo x >/dev/tty && exec 3<>/dev/ptmx && echo pty-ok"]);
    r.tty = true;
    let (out, _, code) = run_capture(&d, r).await;
    assert_eq!(code, 0);
    assert!(String::from_utf8_lossy(&out).contains("pty-ok"), "output: {:?}", String::from_utf8_lossy(&out));
}
