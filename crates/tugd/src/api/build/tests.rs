use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::http::{StatusCode, header};
use futures::{StreamExt, TryStreamExt};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tug_api::build::{BuildRequest, CONTENT_TYPE};

use super::*;
use crate::build::builds_dir;
use crate::build::context::tests::{Member, body_of, tar_of};
use crate::daemon::Daemon;

fn req(dockerfile: &str) -> BuildRequest {
    BuildRequest { dockerfile: dockerfile.into(), dockerfile_name: "Dockerfile".into(), ..Default::default() }
}

fn frame(req: &BuildRequest) -> Vec<u8> {
    let json = serde_json::to_vec(req).unwrap();
    let mut out = (json.len() as u32).to_be_bytes().to_vec();
    out.extend(json);
    out
}

async fn post(state: AppState, body: Body) -> (StatusCode, Bytes) {
    let request = Request::builder()
        .method("POST")
        .uri("/v1/build")
        .header(header::CONTENT_TYPE, CONTENT_TYPE)
        .body(body)
        .unwrap();
    let resp = crate::api::router(state).oneshot(request).await.unwrap();
    let status = resp.status();
    (status, resp.into_body().collect().await.unwrap().to_bytes())
}

/// A body of `chunks` that counts the bytes read from it.
fn counted(chunks: Vec<Vec<u8>>) -> (Body, Arc<AtomicU64>, u64) {
    let total = chunks.iter().map(|c| c.len() as u64).sum();
    let read = Arc::new(AtomicU64::new(0));
    let counter = read.clone();
    let stream = futures::stream::iter(chunks).map(move |c| {
        counter.fetch_add(c.len() as u64, Ordering::SeqCst);
        Ok::<_, io::Error>(Bytes::from(c))
    });
    (Body::from_stream(stream), read, total)
}

fn error_message(body: &[u8]) -> String {
    serde_json::from_slice::<ApiError>(body).unwrap().message
}

fn no_builds(root: &Path) {
    assert_eq!(fs::read_dir(builds_dir(root)).unwrap().count(), 0, "a build dir was left behind");
}

/// A large context after the frame: it must be drained before the answer.
fn padding() -> Vec<Vec<u8>> {
    (0..64).map(|_| vec![0u8; 64 * 1024]).collect()
}

#[tokio::test]
async fn validation_errors_are_400_after_draining_the_body() {
    let cases = [
        (req("FROM scratch\nFOO bar\n"), "Dockerfile parse error line 2: unknown instruction: FOO"),
        (
            BuildRequest { tags: vec!["Bad/UPPER".into()], ..req("FROM scratch") },
            "invalid argument \"Bad/UPPER\" for \"-t, --tag\" flag: invalid reference format: repository name (UPPER) \
             must be lowercase",
        ),
        (BuildRequest { network: Some("nope".into()), ..req("FROM scratch") }, "network mode \"nope\" not supported"),
        (
            BuildRequest { target: Some("nope".into()), ..req("FROM scratch AS a") },
            "failed to reach build target nope in Dockerfile",
        ),
    ];
    for (r, want) in cases {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let mut chunks = vec![frame(&r)];
        chunks.extend(padding());
        let (body, read, total) = counted(chunks);
        let (status, body) = post(d, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{want}");
        assert_eq!(error_message(&body), want);
        assert_eq!(read.load(Ordering::SeqCst), total, "{want}: body not drained");
        no_builds(root.path());
    }
}

#[tokio::test]
async fn a_frame_over_1_mib_is_400() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let mut chunks = vec![((MAX_LEN + 1) as u32).to_be_bytes().to_vec()];
    chunks.extend(padding());
    let (body, read, total) = counted(chunks);
    let (status, body) = post(d, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(error_message(&body).starts_with("the build request is too large"));
    assert_eq!(read.load(Ordering::SeqCst), total);
}

const MAX_LEN: usize = crate::build::context::MAX_REQUEST;

/// Post `tar` after a valid frame; returns the status, the error text and whether the
/// whole body was read.
async fn post_context(root: &Path, tar: Vec<u8>) -> (StatusCode, String) {
    let d = Daemon::for_tests(root);
    let mut chunks = vec![frame(&req("FROM scratch")), tar];
    chunks.extend(padding());
    let (body, read, total) = counted(chunks);
    let (status, body) = post(d, body).await;
    assert_eq!(read.load(Ordering::SeqCst), total, "body not drained");
    let message = if status.is_success() { String::new() } else { error_message(&body) };
    (status, message)
}

#[tokio::test]
async fn a_dotdot_name_is_400_and_leaves_no_build_dir() {
    let root = tempfile::tempdir().unwrap();
    let (status, message) = post_context(root.path(), tar_of(&[Member::File("../x", b"x", 0o644)])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message, "invalid build context: \"../x\": a path with `..` is not allowed");
    no_builds(root.path());
    assert!(!builds_dir(root.path()).join("x").exists() && !root.path().join("x").exists());
}

#[tokio::test]
async fn writes_through_a_symlink_out_of_the_context_are_400() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().to_str().unwrap();
    let (status, message) =
        post_context(root.path(), tar_of(&[Member::Symlink("d", target), Member::File("d/x", b"x", 0o644)])).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.starts_with("invalid build context: "), "{message}");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    no_builds(root.path());
}

#[tokio::test]
async fn a_hard_link_through_a_symlink_out_of_the_context_is_400() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("hostname"), "host\n").unwrap();
    let target = outside.path().to_str().unwrap();
    let tar = tar_of(&[Member::Symlink("d", target), Member::Hard("y", "d/hostname")]);
    let (status, message) = post_context(root.path(), tar).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert_eq!(fs::metadata(outside.path().join("hostname")).unwrap().nlink(), 1);
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
    no_builds(root.path());
}

#[tokio::test]
async fn a_huge_long_name_is_400_after_draining_the_body() {
    let root = tempfile::tempdir().unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::GNULongName);
    h.set_path("././@LongLink").unwrap();
    h.set_size(64 << 30);
    h.set_cksum();
    // `post_context` sends 4 MiB after it, and checks all of it was read.
    let (status, message) = post_context(root.path(), h.as_bytes().to_vec()).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(message, "invalid build context: a GNU long name entry of 68719476736 bytes, over the limit of 1048576");
    no_builds(root.path());
}

#[tokio::test]
async fn a_body_error_while_unpacking_is_400() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let tar = tar_of(&[Member::File("f", b"x", 0o644)]);
    let body = body_of(vec![Ok(frame(&req("FROM scratch"))), Ok(tar), Err(io::Error::other("packing failed"))]);
    let (status, body) = post(d, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&body), "reading the build context: packing failed");
    no_builds(root.path());
}

#[tokio::test]
async fn the_last_line_is_the_result_and_comes_after_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let ctx = tempfile::tempdir().unwrap();
    fs::write(ctx.path().join("hello.txt"), "hi\n").unwrap();
    symlink("hello.txt", ctx.path().join("link")).unwrap();
    let packed = tug_client::build::walk(ctx.path(), &Default::default()).unwrap();
    let (stream, _) = tug_client::build::body(&req("FROM scratch\nCOPY hello.txt missing.txt /\n"), packed);

    let request = Request::builder()
        .method("POST")
        .uri("/v1/build")
        .header(header::CONTENT_TYPE, CONTENT_TYPE)
        .body(Body::from_stream(stream))
        .unwrap();
    let resp = crate::api::router(d).oneshot(request).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/x-ndjson");
    let mut chunks = resp.into_body().into_data_stream();
    let mut text = Vec::new();
    while let Some(chunk) = chunks.try_next().await.unwrap() {
        text.extend_from_slice(&chunk);
    }
    // Read to EOF: the build dir is already gone.
    no_builds(root.path());
    let text = String::from_utf8(text).unwrap();
    let last = text.lines().rfind(|l| !l.is_empty()).unwrap();
    let event: BuildEvent = serde_json::from_str(last).unwrap();
    // The context arrived (hello.txt matched); the missing source fails the build before any mount.
    let message = "COPY failed: file not found in build context or excluded by .dockerignore: stat missing.txt: file \
                   does not exist";
    assert_eq!(event, BuildEvent::Error { message: message.into(), code: None });
}

#[tokio::test(start_paused = true)]
async fn a_quiet_stream_gets_a_heartbeat_and_dropping_it_closes_the_channel() {
    let (tx, rx) = mpsc::channel(1);
    let mut lines = Box::pin(with_heartbeat(rx, HEARTBEAT));
    let started = Instant::now();
    let line = tokio::time::timeout(Duration::from_secs(3), lines.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(&line[..], b"\n");
    assert!(started.elapsed() >= HEARTBEAT);

    tx.send(BuildEvent::Status { text: "Step 1/1\n".into() }).await.unwrap();
    let line = lines.next().await.unwrap().unwrap();
    assert_eq!(&line[..], b"{\"type\":\"status\",\"text\":\"Step 1/1\\n\"}\n");

    // The client is gone: the build sees `out` closed.
    drop(lines);
    tokio::time::timeout(Duration::from_secs(1), tx.closed()).await.unwrap();
}

#[tokio::test]
async fn the_stream_ends_with_the_last_sender() {
    let (tx, rx) = mpsc::channel(1);
    tx.send(BuildEvent::Warning { message: "w".into() }).await.unwrap();
    drop(tx);
    let lines: Vec<Bytes> = with_heartbeat(rx, HEARTBEAT).map(|l| l.unwrap()).collect().await;
    assert_eq!(lines, [Bytes::from_static(b"{\"type\":\"warning\",\"message\":\"w\"}\n")]);
}
