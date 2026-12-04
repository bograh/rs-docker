//! Image endpoints: pull (NDJSON progress), list, inspect, delete, prune.
use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use futures::{Stream, StreamExt, stream};
use rsd_api::ApiError;
use rsd_api::container::{EventType, ImageDeleteResponse, PruneResponse};
use rsd_api::image::{ImageSummary, PullProgress, PullRequest};
use rsd_image::{Digest, Image, ImageRecord, Reference};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{JsonBody, blocking, ndjson_line, ndjson_response};
use crate::daemon::AppState;
use crate::error::ApiErr;

/// Tag shown for an image without tags, as Docker prints it.
pub const NONE_TAG: &str = "<none>:<none>";

/// Canonical reference → familiar form (`docker.io/library/alpine:3.20` → `alpine:3.20`).
fn familiar(canonical: &str) -> String {
    Reference::parse(canonical).map(|r| r.familiar()).unwrap_or_else(|_| canonical.to_string())
}

fn summary(image: Image) -> ImageSummary {
    let repo_tags = if image.repo_tags.is_empty() {
        vec![NONE_TAG.to_string()]
    } else {
        image.repo_tags.iter().map(|t| familiar(t)).collect()
    };
    ImageSummary { id: image.id.to_string(), repo_tags, created: image.created, size: image.size }
}

pub async fn list(State(d): State<AppState>) -> Result<Json<Vec<ImageSummary>>, ApiErr> {
    let store = d.store.clone();
    let images = blocking(move || store.list_images()).await?;
    Ok(Json(images.into_iter().map(summary).collect()))
}

pub async fn inspect(State(d): State<AppState>, Path(reference): Path<String>) -> Result<Json<Image>, ApiErr> {
    let store = d.store.clone();
    Ok(Json(blocking(move || store.get_image(&reference)).await?))
}

/// `POST /v1/images/pull`: an invalid reference is a plain 400. Otherwise the response is
/// 200 with one `PullProgress` per line; a failure is reported as a final `error` line.
/// The pull keeps going if the client disconnects.
pub async fn pull(State(d): State<AppState>, JsonBody(req): JsonBody<PullRequest>) -> Result<Response, ApiErr> {
    let reference = Reference::parse(&req.reference)?;
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let _gate = d.image_gate.read().await;
        let result = d.puller.pull(&reference, &tx).await;
        match &result {
            Ok(rec) => d.events.emit(
                EventType::Image,
                "pull",
                &rec.config_digest.to_string(),
                BTreeMap::from([("name".to_string(), reference.familiar())]),
            ),
            Err(e) => tracing::warn!("pull {reference}: {e}"),
        }
        result
    });
    let lines = progress_stream(rx, handle).map(|p| Ok::<_, Infallible>(ndjson_line(&p)));
    Ok(ndjson_response(Body::from_stream(lines)))
}

/// Every progress event the pull sends, then (once the pull task has finished) a final
/// `Error` line if it failed.
pub fn progress_stream(
    rx: mpsc::UnboundedReceiver<PullProgress>,
    handle: JoinHandle<rsd_image::Result<ImageRecord>>,
) -> impl Stream<Item = PullProgress> {
    stream::unfold(Some((rx, handle)), |state| async move {
        let (mut rx, handle) = state?;
        match rx.recv().await {
            Some(p) => Some((p, Some((rx, handle)))),
            // The sender lives in the pull task, so the channel closes when it ends.
            None => match handle.await {
                Ok(Ok(_)) => None,
                Ok(Err(e)) => Some((PullProgress::Error { message: e.to_string() }, None)),
                Err(e) => Some((PullProgress::Error { message: format!("pull task failed: {e}") }, None)),
            },
        }
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct RemoveParams {
    #[serde(default)]
    force: bool,
}

pub async fn remove(
    State(d): State<AppState>,
    Path(name): Path<String>,
    params: Result<Query<RemoveParams>, axum::extract::rejection::QueryRejection>,
) -> Result<Json<ImageDeleteResponse>, ApiErr> {
    let Query(params) = params.map_err(|e| ApiErr(ApiError::invalid(e.body_text())))?;
    let _gate = d.image_gate.write().await;

    let store = d.store.clone();
    let lookup = name.clone();
    let image = blocking(move || store.get_image(&lookup)).await?;

    // Removing one of several tags only untags; anything else deletes the image.
    let canonical = Reference::parse(&name).map(|r| r.to_string()).ok();
    let by_tag = image.repo_tags.iter().any(|t| *t == name || Some(t) == canonical.as_ref());
    let deletes_image = !by_tag || image.repo_tags.len() <= 1;
    if deletes_image {
        let usage = d.containers_using(&image.id);
        if let Some(container) = usage.container {
            if usage.running {
                return Err(ApiErr(ApiError::conflict(format!(
                    "image is being used by running container {container}"
                ))));
            }
            if !params.force {
                return Err(ApiErr(ApiError::conflict(format!("image is being used by container {container}"))));
            }
        }
    }

    let store = d.store.clone();
    let in_use = d.in_use_chains();
    let (outcome, _gc) = blocking(move || {
        let outcome = store.remove_image(&name)?;
        let gc = store.gc(&in_use)?;
        Ok::<_, rsd_image::ImageError>((outcome, gc))
    })
    .await?;

    let untagged: Vec<String> = outcome.untagged.iter().map(|t| familiar(t)).collect();
    let deleted: Vec<String> = outcome.deleted.iter().map(ToString::to_string).collect();
    let attrs = untagged.first().map(|t| BTreeMap::from([("name".to_string(), t.clone())])).unwrap_or_default();
    d.events.emit(EventType::Image, if deleted.is_empty() { "untag" } else { "delete" }, &image.id.to_string(), attrs);
    Ok(Json(ImageDeleteResponse { untagged, deleted }))
}

pub async fn prune(State(d): State<AppState>) -> Result<Json<PruneResponse>, ApiErr> {
    let _gate = d.image_gate.write().await;
    let store = d.store.clone();
    let in_use = d.in_use_chains();
    // Images used by containers stay, even untagged. Holding the gate exclusively keeps
    // pulls (which could tag an image) and creates (which could start using one) out.
    let used: HashSet<Digest> = d.containers.list().iter().map(|c| c.config.image_id.clone()).collect();
    let removed = blocking(move || {
        let mut removed = Vec::new();
        let mut first_err = None;
        for image in store.list_images()? {
            if image.repo_tags.is_empty() && !used.contains(&image.id) {
                match store.remove_image(&image.id.to_string()) {
                    Ok(r) => removed.extend(r.deleted),
                    Err(e) => {
                        tracing::warn!("image prune: removing {}: {e}", image.id);
                        first_err.get_or_insert(e);
                    }
                }
            }
        }
        // Collect what was freed even after a failure; report the failure afterwards.
        let gc = store.gc(&in_use);
        Ok::<_, rsd_image::ImageError>((removed, gc, first_err))
    })
    .await?;
    let (removed, gc, first_err) = removed;
    let deleted: Vec<String> = removed.iter().map(ToString::to_string).collect();
    for id in &deleted {
        d.events.emit(EventType::Image, "delete", id, BTreeMap::new());
    }
    if let Some(e) = first_err {
        return Err(ApiError::from(e).into());
    }
    Ok(Json(PruneResponse { deleted, space_reclaimed: gc.map_err(ApiError::from)?.bytes_freed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::call;
    use crate::daemon::Daemon;
    use axum::http::{Method, StatusCode};
    use rsd_api::ErrorCode;
    use rsd_image::ImageError;

    fn record(store: &rsd_image::Store, reference: &str, config: &[u8]) -> ImageRecord {
        let config_digest = store.put_blob(config).unwrap();
        let manifest_digest = store.put_blob(format!("manifest for {reference}").as_bytes()).unwrap();
        ImageRecord {
            reference: reference.to_string(),
            manifest_digest,
            config_digest,
            chain_ids: vec![],
            size: 42,
            created: None,
        }
    }

    #[tokio::test]
    async fn list_shows_none_tag_for_dangling() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let old = record(&state.store, "docker.io/library/alpine:3.20", b"{\"old\":1}");
        let new = record(&state.store, "docker.io/library/alpine:3.20", b"{\"new\":1}");
        let (old_id, new_id) = (old.config_digest.clone(), new.config_digest.clone());
        state.store.put_image(old).unwrap();
        state.store.put_image(new).unwrap(); // retags: `old` becomes dangling

        let (status, body) = call(state, Method::GET, "/v1/images", None).await;
        assert_eq!(status, StatusCode::OK);
        let list: Vec<ImageSummary> = serde_json::from_slice(&body).unwrap();
        assert_eq!(list.len(), 2, "{list:?}");
        let find = |id: &Digest| list.iter().find(|s| s.id == id.to_string()).unwrap();
        assert_eq!(find(&old_id).repo_tags, vec![NONE_TAG.to_string()]);
        assert_eq!(find(&new_id).repo_tags, vec!["alpine:3.20".to_string()]);
        assert!(find(&new_id).id.starts_with("sha256:"));
    }

    #[tokio::test]
    async fn inspect_missing_is_404_json() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let (status, body) = call(state, Method::GET, "/v1/images/docker.io/library/nosuch:1.0", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn inspect_and_delete_by_reference_with_slashes() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let rec = record(&state.store, "ghcr.io/org/app:1.0", b"{\"app\":1}");
        let id = rec.config_digest.clone();
        state.store.put_image(rec).unwrap();

        let (status, body) = call(state.clone(), Method::GET, "/v1/images/ghcr.io/org/app:1.0", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let image: Image = serde_json::from_slice(&body).unwrap();
        assert_eq!(image.id, id);

        let (status, body) = call(state.clone(), Method::DELETE, "/v1/images/ghcr.io/org/app:1.0", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let resp: ImageDeleteResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp.untagged, vec!["ghcr.io/org/app:1.0".to_string()]);
        assert_eq!(resp.deleted, vec![id.to_string()]);
        assert!(state.store.list_images().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_removes_dangling_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let old = record(&state.store, "docker.io/library/alpine:3.20", b"{\"old\":1}");
        let new = record(&state.store, "docker.io/library/alpine:3.20", b"{\"new\":1}");
        let old_id = old.config_digest.clone();
        state.store.put_image(old).unwrap();
        state.store.put_image(new).unwrap();

        let (status, body) = call(state.clone(), Method::POST, "/v1/images/prune", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let resp: PruneResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp.deleted, vec![old_id.to_string()]);
        assert!(resp.space_reclaimed > 0, "old config blob is freed");
        assert_eq!(state.store.list_images().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rmi_in_use_is_conflict_without_force() {
        use crate::api::containers::tests::{create, put_image};
        use rsd_api::container::CreateResponse;

        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let id = put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, body) = create(&state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        let created: CreateResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(state.containers_using(&id).container.as_deref(), Some(&created.id[..12]));
        assert!(state.in_use_chains().contains(&Digest::of(b"layer")));

        let (status, body) = call(state.clone(), Method::DELETE, "/v1/images/alpine:3.20", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.message, format!("image is being used by container {}", &created.id[..12]));

        // Running containers block even a forced removal.
        let c = state.containers.resolve("web").unwrap();
        c.update_state(|s| s.state.status = rsd_api::container::ContainerStatus::Running).unwrap();
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/images/alpine:3.20?force=true", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert!(e.message.contains("running container"), "{}", e.message);

        c.update_state(|s| s.state.status = rsd_api::container::ContainerStatus::Exited).unwrap();
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/images/alpine:3.20?force=true", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert!(state.store.list_images().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_skips_untagged_images_used_by_containers() {
        use crate::api::containers::tests::{create, put_image};

        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let used = put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, _) = create(&state, r#"{"image":"alpine:3.20"}"#).await;
        assert_eq!(status, StatusCode::CREATED);
        // Retag to a new image: `used` becomes dangling but a container still uses it.
        let newer = record(&state.store, "docker.io/library/alpine:3.20", b"{\"newer\":1}");
        state.store.put_image(newer).unwrap();
        let unused = record(&state.store, "docker.io/library/tmp:1", b"{\"unused\":1}");
        let unused_id = unused.config_digest.clone();
        state.store.put_image(unused).unwrap();
        let tmp2 = record(&state.store, "docker.io/library/tmp:1", b"{\"tmp2\":1}");
        state.store.put_image(tmp2).unwrap(); // `unused` is now dangling and unused

        let (status, body) = call(state.clone(), Method::POST, "/v1/images/prune", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let resp: PruneResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp.deleted, vec![unused_id.to_string()]);
        let ids: Vec<Digest> = state.store.list_images().unwrap().into_iter().map(|i| i.id).collect();
        assert!(ids.contains(&used), "{ids:?}");
        assert!(!ids.contains(&unused_id));
    }

    #[tokio::test]
    async fn pull_invalid_reference_is_400() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let (status, body) =
            call(state.clone(), Method::POST, "/v1/images/pull", Some(r#"{"reference":"Bad/UPPER"}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::Invalid);

        let (status, body) = call(state, Method::POST, "/v1/images/pull", Some("{not json")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(serde_json::from_slice::<ApiError>(&body).unwrap().code, ErrorCode::Invalid);
    }

    #[tokio::test]
    async fn progress_stream_ends_with_error_line_on_failure() {
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            let _ = tx.send(PullProgress::LayerExists { digest: "sha256:aa".into() });
            Err::<ImageRecord, _>(ImageError::Registry("boom".into()))
        });
        let lines: Vec<PullProgress> = progress_stream(rx, handle).collect().await;
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], PullProgress::LayerExists { digest: "sha256:aa".into() });
        match &lines[1] {
            PullProgress::Error { message } => assert!(message.contains("boom"), "{message}"),
            other => panic!("expected error line, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn progress_stream_has_no_error_line_on_success() {
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            let _ = tx.send(PullProgress::Done { image_id: "sha256:bb".into() });
            Ok(ImageRecord {
                reference: "docker.io/library/x:1".into(),
                manifest_digest: Digest::of(b"m"),
                config_digest: Digest::of(b"c"),
                chain_ids: vec![],
                size: 0,
                created: None,
            })
        });
        let lines: Vec<PullProgress> = progress_stream(rx, handle).collect().await;
        assert_eq!(lines, vec![PullProgress::Done { image_id: "sha256:bb".into() }]);
    }
}
