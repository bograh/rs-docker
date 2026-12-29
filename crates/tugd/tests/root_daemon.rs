//! End-to-end daemon tests. They start a real `tugd` and real containers, so they need
//! root: `cargo test -p tugd --features tugd/root-tests` (the controller runs them).
#![cfg(feature = "root-tests")]

mod support;

use std::time::{Duration, Instant};

use support::{Daemon, is_mounted, req, run_capture};
use tug_api::ErrorCode;
use tug_api::container::{ContainerCreate, ContainerStatus, LogOptions, StatsSample};
use tug_api::stream::{Frame, FrameDecoder};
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
