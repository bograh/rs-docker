//! The tasks against a fake daemon. Time is paused, so waits and delays are exact and instant.

use std::collections::BTreeSet;
use std::time::Duration;

use tokio::sync::mpsc::{self, Receiver};
use tokio::time::{Instant, sleep, timeout};
use tug_api::ApiError;
use tug_api::container::{EventType, StatsSample};
use tug_api::image::PullProgress;
use tug_api::stream::{Frame, STDOUT, encode_frame};
use tug_tui::app::{Action, Effect, Message};
use tug_tui::tasks::{CHANNEL_CAPACITY, Tasks};
use tug_tui::testing::{FakeDaemon, Feed};

const LIST_C: &str = "GET /containers?all=true";
const LIST_I: &str = "GET /images";

async fn next(rx: &mut Receiver<Message>) -> Message {
    timeout(Duration::from_secs(60), rx.recv()).await.expect("no message").expect("channel closed")
}

/// Everything that arrives during `time`.
async fn during(rx: &mut Receiver<Message>, time: Duration) -> Vec<Message> {
    let end = Instant::now() + time;
    let mut messages = Vec::new();
    while let Ok(Some(message)) = tokio::time::timeout_at(end, rx.recv()).await {
        messages.push(message);
    }
    messages
}

/// Tasks that are connected, with both lists loaded and the event stream open.
async fn connected() -> (FakeDaemon, Tasks, Receiver<Message>) {
    let daemon = FakeDaemon::new().unwrap();
    let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
    let tasks = Tasks::new(daemon.client(), tx);
    expect_load(&mut rx).await;
    (daemon, tasks, rx)
}

async fn expect_load(rx: &mut Receiver<Message>) {
    assert!(matches!(next(rx).await, Message::Connected));
    assert!(matches!(next(rx).await, Message::Containers(_)));
    assert!(matches!(next(rx).await, Message::Images(_)));
}

fn watch(ids: &[&str]) -> Effect {
    Effect::WatchStats(ids.iter().map(|id| id.to_string()).collect::<BTreeSet<_>>())
}

fn stats(ids: &[&str]) -> Vec<Feed> {
    std::iter::once(Feed::Events).chain(ids.iter().map(|id| Feed::Stats(id.to_string()))).collect()
}

fn sample(cpu_percent: f64) -> StatsSample {
    StatsSample {
        read_at: 0,
        cpu_percent,
        cpu_usage_usec: 0,
        memory_usage: 1,
        memory_limit: None,
        pids: 1,
        io_read_bytes: 0,
        io_write_bytes: 0,
        net_rx_bytes: 0,
        net_tx_bytes: 0,
    }
}

fn frame(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode_frame(STDOUT, text.as_bytes(), &mut bytes);
    bytes
}

#[tokio::test(start_paused = true)]
async fn event_burst_causes_one_reload() {
    let (daemon, _tasks, mut rx) = connected().await;
    let start = Instant::now();
    for action in ["create", "start", "die"] {
        daemon.emit(EventType::Container, action, "a");
    }
    assert!(matches!(next(&mut rx).await, Message::Containers(_)));
    assert!(start.elapsed() >= Duration::from_millis(100));
    assert!(during(&mut rx, Duration::from_secs(1)).await.is_empty());
    assert_eq!((daemon.count(LIST_C), daemon.count(LIST_I)), (2, 1));
}

#[tokio::test(start_paused = true)]
async fn image_event_reloads_only_images() {
    let (daemon, _tasks, mut rx) = connected().await;
    daemon.emit(EventType::Image, "pull", "sha256:a");
    assert!(matches!(next(&mut rx).await, Message::Images(_)));
    assert!(during(&mut rx, Duration::from_secs(1)).await.is_empty());
    assert_eq!((daemon.count(LIST_C), daemon.count(LIST_I)), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn periodic_reload_without_events() {
    let (daemon, _tasks, mut rx) = connected().await;
    assert!(during(&mut rx, Duration::from_secs(9)).await.is_empty());
    assert_eq!(during(&mut rx, Duration::from_secs(2)).await.len(), 2);
    assert_eq!(during(&mut rx, Duration::from_secs(10)).await.len(), 2);
    assert_eq!((daemon.count(LIST_C), daemon.count(LIST_I)), (3, 3));
}

#[tokio::test(start_paused = true)]
async fn reconnects_with_backoff_and_reloads() {
    let (mut daemon, _tasks, mut rx) = connected().await;
    daemon.stop().await;
    assert!(matches!(next(&mut rx).await, Message::Disconnected(_)));
    let mut last = Instant::now();
    for wait in [1, 2, 5, 5] {
        assert!(matches!(next(&mut rx).await, Message::Disconnected(_)));
        assert_eq!(last.elapsed().as_secs(), wait);
        last = Instant::now();
    }
    daemon.start().unwrap();
    expect_load(&mut rx).await;

    // The wait starts over after a successful connection.
    daemon.end(&Feed::Events);
    assert!(matches!(next(&mut rx).await, Message::Disconnected(_)));
    let lost = Instant::now();
    expect_load(&mut rx).await;
    assert_eq!(lost.elapsed().as_secs(), 1);
}

#[tokio::test(start_paused = true)]
async fn slow_list_counts_as_disconnected() {
    let daemon = FakeDaemon::new().unwrap();
    daemon.stall_lists(true);
    let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
    let _tasks = Tasks::new(daemon.client(), tx);
    let start = Instant::now();
    assert!(matches!(next(&mut rx).await, Message::Connected));
    let Message::Disconnected(reason) = next(&mut rx).await else { panic!("expected Disconnected") };
    assert!(reason.contains("in time"), "{reason}");
    assert_eq!(start.elapsed().as_secs(), 10);
    daemon.stall_lists(false);
    expect_load(&mut rx).await;
}

#[tokio::test(start_paused = true)]
async fn stats_streams_follow_the_wanted_set() {
    let (daemon, mut tasks, _rx) = connected().await;
    tasks.start(watch(&["a", "b"]));
    sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon.open(), stats(&[]));
    daemon.until("two streams", |d| d.open() == stats(&["a", "b"])).await;

    // Fast changes settle to the last set, and only the difference opens and closes.
    for ids in [&["c"][..], &["d", "e"], &["b", "c"]] {
        tasks.start(watch(ids));
        sleep(Duration::from_millis(50)).await;
    }
    daemon.until("the last set", |d| d.open() == stats(&["b", "c"])).await;
    let opened = |id: &str| daemon.count(&format!("GET /containers/{id}/stats?stream=true"));
    assert_eq!(["a", "b", "c", "d", "e"].map(opened), [1, 1, 1, 0, 0]);

    // A stream that ended is started again when asked for.
    daemon.end(&Feed::Stats("b".into()));
    sleep(Duration::from_millis(50)).await;
    tasks.start(watch(&["b", "c"]));
    daemon.until("the restart", |d| d.open() == stats(&["b", "c"])).await;
    assert_eq!(["b", "c"].map(opened), [2, 1]);

    tasks.start(watch(&[]));
    daemon.until("none", |d| d.open() == stats(&[])).await;
}

#[tokio::test(start_paused = true)]
async fn first_stats_sample_is_dropped() {
    let (daemon, mut tasks, mut rx) = connected().await;
    tasks.start(watch(&["a"]));
    daemon.until("the stream", |d| d.open() == stats(&["a"])).await;
    let feed = Feed::Stats("a".into());
    daemon.send_json(&feed, &sample(0.0));
    daemon.send_json(&feed, &sample(7.0));
    let Message::Stats { id, sample } = next(&mut rx).await else { panic!("expected Stats") };
    assert_eq!((id.as_str(), sample.cpu_percent), ("a", 7.0));
    daemon.end(&feed);
    assert!(matches!(next(&mut rx).await, Message::StatsEnded { error: None, .. }));
}

#[tokio::test(start_paused = true)]
async fn failed_stats_stream_carries_the_message() {
    let (daemon, mut tasks, mut rx) = connected().await;
    daemon.fail("GET /containers/a/stats?stream=true", ApiError::conflict("container a is not running"));
    tasks.start(watch(&["a"]));
    let Message::StatsEnded { id, error } = next(&mut rx).await else { panic!("expected StatsEnded") };
    assert_eq!((id.as_str(), error.as_deref()), ("a", Some("container a is not running")));
}

#[tokio::test(start_paused = true)]
async fn opening_logs_closes_the_previous_stream() {
    let (daemon, mut tasks, mut rx) = connected().await;
    tasks.start(Effect::OpenLogs { id: "a".into(), stream: 1 });
    daemon.until("the first log", |d| d.open() == [Feed::Events, Feed::Logs("a".into())]).await;
    tasks.start(Effect::OpenLogs { id: "b".into(), stream: 2 });
    daemon.until("the second log", |d| d.open() == [Feed::Events, Feed::Logs("b".into())]).await;
    assert_eq!(daemon.count("GET /containers/b/logs?follow=true&tail=1000"), 1);

    // All frames of a chunk arrive in one message, even with the chunk ending inside a frame.
    let feed = Feed::Logs("b".into());
    let mut bytes = [frame("one\n"), frame("two\n"), frame("three\n")].concat();
    let rest = bytes.split_off(bytes.len() - 2);
    daemon.send(&feed, bytes);
    let Message::Logs { stream: 2, frames } = next(&mut rx).await else { panic!("expected Logs") };
    assert_eq!(frames, [Frame::Stdout(b"one\n".to_vec()), Frame::Stdout(b"two\n".to_vec())]);
    daemon.send(&feed, rest);
    let Message::Logs { stream: 2, frames } = next(&mut rx).await else { panic!("expected Logs") };
    assert_eq!(frames, [Frame::Stdout(b"three\n".to_vec())]);
    daemon.end(&feed);
    assert!(matches!(next(&mut rx).await, Message::LogsEnded { stream: 2, error: None }));

    tasks.start(Effect::OpenLogs { id: "b".into(), stream: 3 });
    daemon.until("the third log", |d| d.open() == [Feed::Events, feed.clone()]).await;
    tasks.start(Effect::CloseLogs);
    daemon.until("no log", |d| d.open() == [Feed::Events]).await;
}

#[tokio::test(start_paused = true)]
async fn log_stream_waits_when_the_channel_is_full() {
    let daemon = FakeDaemon::new().unwrap();
    let (tx, mut rx) = mpsc::channel(1);
    let mut tasks = Tasks::new(daemon.client(), tx);
    expect_load(&mut rx).await;
    tasks.start(Effect::OpenLogs { id: "a".into(), stream: 1 });
    let feed = Feed::Logs("a".into());
    daemon.until("the log", |d| d.open().contains(&feed)).await;
    for i in 0..20 {
        daemon.send(&feed, frame(&format!("{i}\n")));
        sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(rx.len(), 1);

    // Nothing was lost: the frames are all there, in order.
    let mut seen = Vec::new();
    while seen.len() < 20 {
        let Message::Logs { frames, .. } = next(&mut rx).await else { panic!("expected Logs") };
        seen.extend(frames);
    }
    let expected: Vec<Frame> = (0..20).map(|i| Frame::Stdout(format!("{i}\n").into_bytes())).collect();
    assert_eq!(seen, expected);
}

#[tokio::test(start_paused = true)]
async fn action_error_carries_the_daemon_message() {
    let (daemon, mut tasks, mut rx) = connected().await;
    daemon.fail("POST /containers/a/start", ApiError::conflict("port is already allocated"));
    tasks.start(Effect::Act { id: "a".into(), action: Action::Start });
    let Message::ActionDone { id, action, result } = next(&mut rx).await else { panic!("expected ActionDone") };
    assert_eq!((id.as_str(), action), ("a", Action::Start));
    assert_eq!(result, Err("port is already allocated".to_string()));

    for (action, request) in
        [(Action::Stop, "POST /containers/a/stop"), (Action::Restart, "POST /containers/a/restart")]
    {
        tasks.start(Effect::Act { id: "a".into(), action });
        assert!(matches!(next(&mut rx).await, Message::ActionDone { result: Ok(()), .. }));
        assert_eq!(daemon.count(request), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn remove_sends_force_only_when_asked() {
    let (daemon, mut tasks, mut rx) = connected().await;
    for force in [false, true] {
        tasks.start(Effect::Act { id: "a".into(), action: Action::Remove { force } });
        assert!(matches!(next(&mut rx).await, Message::ActionDone { result: Ok(()), .. }));
    }
    assert_eq!(daemon.count("DELETE /containers/a"), 1);
    assert_eq!(daemon.count("DELETE /containers/a?force=true"), 1);
}

#[tokio::test(start_paused = true)]
async fn inspect_reports_the_result() {
    let (_daemon, mut tasks, mut rx) = connected().await;
    tasks.start(Effect::Inspect("a".into()));
    let Message::Inspected { id, result } = next(&mut rx).await else { panic!("expected Inspected") };
    assert_eq!((id.as_str(), result.unwrap_err().as_str()), ("a", "no such container: a"));
}

#[tokio::test(start_paused = true)]
async fn pull_reports_progress_and_error() {
    let (daemon, mut tasks, mut rx) = connected().await;
    tasks.start(Effect::Pull("alpine".into()));
    daemon.until("the pull", |d| d.open().contains(&Feed::Pull)).await;
    assert_eq!(daemon.count(r#"POST /images/pull {"reference":"alpine"}"#), 1);
    let steps = [
        PullProgress::LayerDone { digest: "sha256:a".into() },
        PullProgress::Error { message: "no such image".into() },
    ];
    for step in &steps {
        daemon.send_json(&Feed::Pull, step);
    }
    for step in steps {
        let Message::Pull(progress) = next(&mut rx).await else { panic!("expected Pull") };
        assert_eq!(progress, step);
    }
    daemon.end(&Feed::Pull);
    assert!(during(&mut rx, Duration::from_secs(1)).await.is_empty());

    // A pull that stops short, or is refused, still finishes.
    tasks.start(Effect::Pull("alpine".into()));
    daemon.until("the second pull", |d| d.open().contains(&Feed::Pull)).await;
    daemon.end(&Feed::Pull);
    assert!(matches!(next(&mut rx).await, Message::Pull(PullProgress::Error { .. })));
    daemon.fail("POST /images/pull", ApiError::invalid("invalid reference"));
    tasks.start(Effect::Pull("!".into()));
    let Message::Pull(progress) = next(&mut rx).await else { panic!("expected Pull") };
    assert_eq!(progress, PullProgress::Error { message: "invalid reference".into() });
}

#[tokio::test(start_paused = true)]
async fn untagged_image_is_removed_by_id() {
    let (daemon, mut tasks, mut rx) = connected().await;
    let id = format!("sha256:{}", "b".repeat(64));
    tasks.start(Effect::RemoveImage { name: "bbbbbbbbbbbb".into(), target: id.clone() });
    let Message::ImageRemoved { name, result } = next(&mut rx).await else { panic!("expected ImageRemoved") };
    assert_eq!((name.as_str(), result), ("bbbbbbbbbbbb", Ok(())));
    assert_eq!(daemon.count(&format!("DELETE /images/{id}")), 1);
}
