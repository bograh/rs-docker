mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rsd_api::image::PullProgress;
use rsd_image::{ImageError, Platform, PullOptions, Puller, Reference, RegistryClient, Store, UnpackOptions};
use tokio::sync::mpsc;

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

async fn pull_collect(p: &Puller, r: &Reference) -> (Result<rsd_image::ImageRecord, ImageError>, Vec<PullProgress>) {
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
    let fx = support::serve(false).await;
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
    assert_eq!(
        std::fs::read_to_string(store.layer_dir(&rec.chain_ids[1]).join("app/hello.txt")).unwrap(),
        "hello\n"
    );
    assert_eq!(store.get_image(&fx.reference("v1")).unwrap(), rec);
    assert!(matches!(events.first(), Some(PullProgress::Resolved { layers: 2, .. })));
    assert!(matches!(events.last(), Some(PullProgress::Done { .. })));
    assert_eq!(events.iter().filter(|e| matches!(e, PullProgress::LayerDone { .. })).count(), 2);
}

#[tokio::test]
async fn second_pull_skips_existing_layers() {
    let fx = support::serve(false).await;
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
async fn corrupted_layer_fails_and_is_not_committed() {
    let fx = support::serve(true).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();

    let (res, _) = pull_collect(&puller(store.clone(), amd64()), &reference).await;
    assert!(res.is_err());
    assert!(!store.has_layer(&fx.chain_ids[1]));
    assert!(store.list_images().unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0, "staging cleaned up");
}

#[tokio::test]
async fn no_manifest_for_platform() {
    let fx = support::serve(false).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(dir.path()).unwrap());
    let reference = Reference::parse(&fx.reference("v1")).unwrap();
    let (res, _) = pull_collect(&puller(store, Platform::new("linux", "s390x", None)), &reference).await;
    assert!(matches!(res, Err(ImageError::NoMatchingPlatform(_))));
}

#[tokio::test]
async fn unknown_tag_is_not_found() {
    let fx = support::serve(false).await;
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
