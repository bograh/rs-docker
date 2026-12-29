//! Volume endpoints: list, create, inspect, remove and prune.
use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use tug_api::ApiError;
use tug_api::volume::{Volume, VolumeCreate, VolumePrune, VolumePruneResponse};

use super::streams::tree_size;
use super::{JsonBody, blocking};
use crate::daemon::AppState;
use crate::error::ApiErr;
use crate::volumes::{self, VolumeMeta};

fn with_users(d: &AppState, meta: VolumeMeta) -> Volume {
    let users = d.containers_using_volume(&meta.name);
    d.volumes.volume(meta, users)
}

/// `GET /v1/volumes`, sorted by name.
pub async fn list(State(d): State<AppState>) -> Result<Json<Vec<Volume>>, ApiErr> {
    let list =
        blocking(move || Ok::<_, ApiError>(d.volumes.list()?.into_iter().map(|m| with_users(&d, m)).collect())).await?;
    Ok(Json(list))
}

/// `POST /v1/volumes`. An existing name returns that volume, as Docker does.
pub async fn create(State(d): State<AppState>, JsonBody(req): JsonBody<VolumeCreate>) -> Result<Json<Volume>, ApiErr> {
    let volume = blocking(move || {
        let name = req.name.as_deref().filter(|n| !n.is_empty());
        let (meta, new) = d.volumes.create(name, name.is_none())?;
        if new {
            volumes::emit(&d, "create", &meta.name);
        }
        Ok::<_, ApiError>(with_users(&d, meta))
    })
    .await?;
    Ok(Json(volume))
}

pub async fn inspect(State(d): State<AppState>, Path(name): Path<String>) -> Result<Json<Volume>, ApiErr> {
    let volume = blocking(move || d.volumes.get(&name).map(|m| with_users(&d, m))).await?;
    Ok(Json(volume))
}

/// `DELETE /v1/volumes/{name}` → 204. In use is a 409, which nothing overrides.
pub async fn remove(State(d): State<AppState>, Path(name): Path<String>) -> Result<StatusCode, ApiErr> {
    volumes::remove_volume(&d, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/volumes/prune`: remove unused anonymous volumes, or with `all` every unused one.
pub async fn prune(
    State(d): State<AppState>,
    JsonBody(req): JsonBody<VolumePrune>,
) -> Result<Json<VolumePruneResponse>, ApiErr> {
    let gate = d.volume_gate.clone().write_owned().await;
    let done = blocking(move || {
        let _gate = gate;
        let used: HashSet<String> =
            d.containers.list().iter().flat_map(|c| c.config.mounts.iter().map(|m| m.source.clone())).collect();
        let mut done = VolumePruneResponse::default();
        for meta in d.volumes.list()? {
            if !(req.all || meta.anonymous) || used.contains(&meta.name) {
                continue;
            }
            let size = tree_size(&d.volumes.data_path(&meta.name)).unwrap_or_else(|e| {
                tracing::warn!("sizing volume {}: {e}", meta.name);
                0
            });
            match d.volumes.remove(&meta.name) {
                Ok(()) => {
                    volumes::emit(&d, "destroy", &meta.name);
                    done.space_reclaimed += size;
                    done.removed.push(meta.name);
                }
                Err(e) => tracing::warn!("prune: skipping volume {}: {e}", meta.name),
            }
        }
        Ok::<_, ApiError>(done)
    })
    .await?;
    Ok(Json(done))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::containers::tests::{create as create_container, put_image};
    use crate::api::tests::call;
    use crate::daemon::Daemon;
    use axum::http::Method;
    use std::fs;
    use tug_api::ErrorCode;
    use tug_api::container::{CreateResponse, EventType};
    use tug_api::system::DiskUsage;

    async fn post(state: &AppState, uri: &str, body: &str) -> (StatusCode, axum::body::Bytes) {
        call(state.clone(), Method::POST, uri, Some(body)).await
    }

    async fn volume(state: &AppState, body: &str) -> Volume {
        let (status, body) = post(state, "/v1/volumes", body).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        serde_json::from_slice(&body).unwrap()
    }

    fn error(body: &[u8]) -> ApiError {
        serde_json::from_slice(body).unwrap()
    }

    /// A container whose stored config names `volume`, without going through the create
    /// path's mount handling.
    async fn user_of(state: &AppState, volume: &str) -> String {
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, body) = create_container(state, r#"{"image":"alpine:3.20"}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        let id = serde_json::from_slice::<CreateResponse>(&body).unwrap().id;
        let c = state.containers.resolve(&id).unwrap();
        let mut config = c.config.clone();
        config.mounts.push(tug_api::container::MountSpec {
            source: volume.into(),
            destination: "/data".into(),
            readonly: false,
        });
        state.containers.remove(&id);
        state.containers.insert(config).unwrap();
        id
    }

    #[tokio::test]
    async fn create_inspect_list_remove() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let mut events = state.events.subscribe();

        let data = volume(&state, r#"{"name":"data"}"#).await;
        assert!(!data.anonymous && data.in_use_by.is_empty());
        assert_eq!(data.mountpoint, dir.path().join("volumes/data/_data").display().to_string());
        assert_eq!(volume(&state, r#"{"name":"data"}"#).await, data);
        let anon = volume(&state, "{}").await;
        assert!(anon.anonymous);

        let (status, body) = call(state.clone(), Method::GET, "/v1/volumes/data", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(serde_json::from_slice::<Volume>(&body).unwrap(), data);
        let (status, body) = call(state.clone(), Method::GET, "/v1/volumes", None).await;
        assert_eq!(status, StatusCode::OK);
        let rows: Vec<Volume> = serde_json::from_slice(&body).unwrap();
        // Sorted by name; the anonymous name is random hex, so it can land either side of "data".
        let mut want = vec![anon.clone(), data.clone()];
        want.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(rows, want);

        let (status, body) = call(state.clone(), Method::DELETE, "/v1/volumes/data?force=true", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        for action in [("create", "data"), ("create", &anon.name), ("destroy", "data")] {
            let ev = events.try_recv().unwrap();
            assert_eq!((ev.r#type, ev.action.as_str(), ev.id.as_str()), (EventType::Volume, action.0, action.1));
        }
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn bad_names_and_missing_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let (status, body) = post(&state, "/v1/volumes", r#"{"name":"../x"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error(&body).code, ErrorCode::Invalid);
        for (method, uri) in [
            (Method::GET, "/v1/volumes/nope"),
            (Method::DELETE, "/v1/volumes/nope"),
            (Method::GET, "/v1/volumes/..%2F.."),
        ] {
            let (status, body) = call(state.clone(), method, uri, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
            assert!(error(&body).message.starts_with("no such volume: "), "{uri}");
        }
        // The route name is also a valid volume name.
        volume(&state, r#"{"name":"prune"}"#).await;
        let (status, _) = call(state.clone(), Method::GET, "/v1/volumes/prune", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = call(state, Method::DELETE, "/v1/volumes/prune", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn remove_while_in_use_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        volume(&state, r#"{"name":"data"}"#).await;
        let id = user_of(&state, "data").await;

        assert_eq!(volume(&state, r#"{"name":"data"}"#).await.in_use_by, std::slice::from_ref(&id));
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/volumes/data?force=true", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(error(&body).message, format!("volume data is in use by container {}", &id[..12]));
        assert!(state.volumes.get("data").is_ok());
    }

    #[tokio::test]
    async fn prune_removes_unused_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        volume(&state, r#"{"name":"named"}"#).await;
        volume(&state, r#"{"name":"mine"}"#).await;
        let unused = volume(&state, "{}").await;
        let used = volume(&state, "{}").await;
        user_of(&state, &used.name).await;
        user_of(&state, "mine").await;
        fs::write(state.volumes.data_path(&unused.name).join("f"), b"12345").unwrap();
        fs::write(state.volumes.data_path("named").join("f"), b"678").unwrap();

        let (status, body) = call(state.clone(), Method::GET, "/v1/system/df", None).await;
        assert_eq!(status, StatusCode::OK);
        let df: DiskUsage = serde_json::from_slice(&body).unwrap();
        assert_eq!((df.volumes, df.volumes_size), (4, 8));

        let prune = |body: &'static str| {
            let state = state.clone();
            async move {
                let (status, body) = post(&state, "/v1/volumes/prune", body).await;
                assert_eq!(status, StatusCode::OK, "{body:?}");
                serde_json::from_slice::<VolumePruneResponse>(&body).unwrap()
            }
        };
        let done = prune("{}").await;
        assert_eq!((done.removed, done.space_reclaimed), (vec![unused.name], 5));
        let done = prune(r#"{"all":true}"#).await;
        assert_eq!((done.removed, done.space_reclaimed), (vec!["named".to_string()], 3));
        let left: Vec<String> = state.volumes.list().unwrap().into_iter().map(|v| v.name).collect();
        assert_eq!(left, [used.name, "mine".to_string()]);
    }
}
