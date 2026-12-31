mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use support::Mode;
use tokio::sync::mpsc;
use tug_api::image::PullProgress;
use tug_image::{ImageError, Platform, PullOptions, Puller, Reference, RegistryClient, Store, UnpackOptions};

fn puller(store: Arc<Store>, platform: Platform) -> Puller {
    Puller::new(
        store,
        Arc::new(RegistryClient::new().unwrap()),
        PullOptions { platform, concurrency: 4, unpack: UnpackOptions::unprivileged() },
    )
}

fn amd64() -> Platform {
    Platform::new("linux", "amd64", None)
}

async fn pull_collect(p: &Puller, r: &Reference) -> (Result<tug_image::ImageRecord, ImageError>, Vec<PullProgress>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let res = p.pull(r, &tx).await;
    drop(tx);
    let mut events = Vec::new();
    while let Some(e) = rx.recv().await {
        events.push(e);
    }
    (res, events)
}

#[tokio::test]
async fn pulls_multi_arch_image_with_token_auth() {
    let fx = support::serve(Mode::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();

    let (res, events) = pull_collect(&puller(store.clone(), amd64()), &reference).await;
    let rec = res.unwrap();

    assert_eq!(rec.config_digest, fx.config_digest);
    assert_eq!(rec.chain_ids, fx.chain_ids);
    assert_eq!(
        std::fs::read_to_string(store.layer_dir(&rec.chain_ids[0]).join("etc/os-release")).unwrap(),
        "ID=test\n"
    );
    assert_eq!(std::fs::read_to_string(store.layer_dir(&rec.chain_ids[1]).join("app/hello.txt")).unwrap(), "hello\n");
    let img = store.get_image(&fx.reference("v1")).unwrap();
    assert_eq!(img.id, rec.config_digest);
    assert_eq!(img.repo_tags, vec![rec.reference.clone()]);
    assert_eq!(img.manifest_digest, Some(rec.manifest_digest.clone()));
    assert_eq!(img.chain_ids, rec.chain_ids);
    assert_eq!(img.size, rec.size);
    assert!(matches!(events.first(), Some(PullProgress::Resolved { layers: 2, .. })));
    assert!(matches!(events.last(), Some(PullProgress::Done { .. })));
    assert_eq!(events.iter().filter(|e| matches!(e, PullProgress::LayerDone { .. })).count(), 2);

    // Every downloaded layer reports progress, and its last event reaches the full size.
    let mut last: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for e in &events {
        if let PullProgress::LayerDownloading { digest, current, total } = e {
            last.insert(digest.clone(), (*current, *total));
        }
    }
    assert_eq!(last.len(), 2, "one LayerDownloading stream per layer: {events:?}");
    for (digest, (current, total)) in last {
        assert!(total > 0);
        assert_eq!(current, total, "last progress for {digest} must reach the full size");
    }
}

#[tokio::test]
async fn second_pull_skips_existing_layers() {
    let fx = support::serve(Mode::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();
    let p = puller(store, amd64());

    pull_collect(&p, &reference).await.0.unwrap();
    assert_eq!(fx.blob_gets.load(Ordering::SeqCst), 3); // config + 2 layers
    let (res, events) = pull_collect(&p, &reference).await;
    res.unwrap();
    assert_eq!(fx.blob_gets.load(Ordering::SeqCst), 4); // config only
    assert_eq!(events.iter().filter(|e| matches!(e, PullProgress::LayerExists { .. })).count(), 2);
}

#[tokio::test]
async fn concurrent_pulls_of_same_image_download_each_layer_once() {
    let fx = support::serve(Mode::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();
    let p = puller(store.clone(), amd64());

    let ((a, a_events), (b, b_events)) = tokio::join!(pull_collect(&p, &reference), pull_collect(&p, &reference));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a, b);
    // Two configs, but each of the two layers only once.
    assert_eq!(fx.blob_gets.load(Ordering::SeqCst), 4);
    let count = |evs: &[PullProgress], f: fn(&PullProgress) -> bool| evs.iter().filter(|e| f(e)).count();
    let done = count(&a_events, |e| matches!(e, PullProgress::LayerDone { .. }))
        + count(&b_events, |e| matches!(e, PullProgress::LayerDone { .. }));
    let exists = count(&a_events, |e| matches!(e, PullProgress::LayerExists { .. }))
        + count(&b_events, |e| matches!(e, PullProgress::LayerExists { .. }));
    assert_eq!((done, exists), (2, 2), "a: {a_events:?}\nb: {b_events:?}");
    assert_eq!(store.list_images().unwrap().len(), 1);
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
}

#[tokio::test]
async fn corrupted_layer_fails_and_is_not_committed() {
    let fx = support::serve(Mode::CorruptStream).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();

    let (res, _) = pull_collect(&puller(store.clone(), amd64()), &reference).await;
    // The compressed digest is checked before the decode error is surfaced.
    assert!(matches!(res, Err(ImageError::DigestMismatch { .. })), "{res:?}");
    assert_failed_cleanly(&store, &dir, &fx);
}

fn assert_failed_cleanly(store: &Store, dir: &tempfile::TempDir, fx: &support::Fixture) {
    assert!(!store.has_layer(&fx.chain_ids[1]), "bad layer must not be committed");
    assert!(store.list_images().unwrap().is_empty(), "no image recorded");
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0, "staging cleaned up");
}

type PullOutcome = (Result<tug_image::ImageRecord, ImageError>, Arc<Store>, tempfile::TempDir, support::Fixture);

async fn pull_with(mode: Mode) -> PullOutcome {
    let fx = support::serve(mode).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();
    let (res, _) = pull_collect(&puller(store.clone(), amd64()), &reference).await;
    (res, store, dir, fx)
}

#[tokio::test]
async fn layer_blob_digest_mismatch() {
    let (res, store, dir, fx) = pull_with(Mode::WrongBlobDigest).await;
    assert!(matches!(res, Err(ImageError::DigestMismatch { .. })), "{res:?}");
    assert_failed_cleanly(&store, &dir, &fx);
}

#[tokio::test]
async fn diff_id_mismatch() {
    let (res, store, dir, fx) = pull_with(Mode::WrongDiffId).await;
    assert!(matches!(res, Err(ImageError::DigestMismatch { .. })), "{res:?}");
    assert_failed_cleanly(&store, &dir, &fx);
}

#[tokio::test]
async fn blob_larger_than_declared_size_is_rejected() {
    let (res, store, dir, fx) = pull_with(Mode::Oversized).await;
    match &res {
        Err(ImageError::Registry(msg)) => assert!(msg.contains("exceeds declared size"), "{msg}"),
        other => panic!("expected size-cap Registry error, got {other:?}"),
    }
    assert_failed_cleanly(&store, &dir, &fx);
}

#[tokio::test]
async fn huge_manifest_is_rejected_at_cap() {
    let (res, store, dir, fx) = pull_with(Mode::HugeManifest).await;
    match &res {
        Err(ImageError::Registry(msg)) => assert!(msg.contains("exceeds 4194304 bytes"), "{msg}"),
        other => panic!("expected body-cap Registry error, got {other:?}"),
    }
    assert_failed_cleanly(&store, &dir, &fx);
}

#[tokio::test]
async fn missing_blob_is_registry_error_not_image_not_found() {
    let (res, store, dir, fx) = pull_with(Mode::MissingBlob).await;
    match &res {
        Err(ImageError::Registry(msg)) => assert!(msg.contains("not found in test/app"), "{msg}"),
        other => panic!("expected blob-404 Registry error, got {other:?}"),
    }
    assert_failed_cleanly(&store, &dir, &fx);
}

#[tokio::test]
async fn no_manifest_for_platform() {
    let fx = support::serve(Mode::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();
    let (res, _) = pull_collect(&puller(store, Platform::new("linux", "s390x", None)), &reference).await;
    assert!(matches!(res, Err(ImageError::NoMatchingPlatform(_))));
}

#[tokio::test]
async fn unknown_tag_is_not_found() {
    let fx = support::serve(Mode::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("nope")).unwrap();
    let (res, _) = pull_collect(&puller(store, amd64()), &reference).await;
    assert!(matches!(res, Err(ImageError::NotFound(_))));
}

#[tokio::test]
#[ignore = "pulls from Docker Hub over the internet"]
async fn pulls_alpine_from_docker_hub() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse("alpine:3.20").unwrap();
    let (res, _) = pull_collect(&puller(store.clone(), Platform::host()), &reference).await;
    let rec = res.unwrap();
    let top = store.layer_dir(rec.chain_ids.last().unwrap());
    assert!(std::fs::symlink_metadata(top.join("bin/busybox")).is_ok());
}
