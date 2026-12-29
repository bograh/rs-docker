//! Container endpoints: create, list, inspect, remove, prune, and the lifecycle
//! (start, stop, kill, restart, wait).
use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde::Deserialize;
use std::time::Duration;
use tug_api::ApiError;
use tug_api::container::{
    ContainerCreate, ContainerInspect, ContainerStatus, ContainerSummary, CreateResponse, EventType, NetworkSetting,
    PruneResponse, WaitResponse,
};
use tug_image::ImageError;
use tug_image::oci::ImageConfigFile;

use super::{JsonBody, blocking};
use crate::container::{self, config, event_attrs, lifecycle, name_conflict, remove_container, validate_name};
use crate::daemon::AppState;
use crate::error::ApiErr;
use crate::sys;

fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiErr> {
    q.map(|Query(t)| t).map_err(|e| ApiErr(ApiError::invalid(e.body_text())))
}

/// `POST /v1/containers` → 201 `CreateResponse`.
pub async fn create(
    State(d): State<AppState>,
    JsonBody(req): JsonBody<ContainerCreate>,
) -> Result<(StatusCode, Json<CreateResponse>), ApiErr> {
    // Image removal and prune wait for this, so the image cannot vanish under the create.
    let _gate = d.image_gate.read().await;

    let store = d.store.clone();
    let reference = req.image.clone();
    let (image, cfg) = blocking(move || {
        let image = store.get_image(&reference).map_err(|e| match e {
            ImageError::NotFound(_) => ApiError::not_found(format!("no such image: {reference}")),
            e => e.into(),
        })?;
        let blob = store.get_blob(&image.id).map_err(ApiError::from)?;
        let cfg: ImageConfigFile = serde_json::from_slice(&blob)
            .map_err(|e| ApiError::internal(format!("image {} has an invalid config: {e}", image.id)))?;
        Ok::<_, ApiError>((image, cfg))
    })
    .await?;

    let id = loop {
        let id = sys::random_hex_id().map_err(|e| ApiError::internal(format!("generating container id: {e}")))?;
        if !d.containers.contains(&id) {
            break id;
        }
    };
    let name = match req.name.as_deref() {
        Some(n) => {
            let n = n.strip_prefix('/').unwrap_or(n);
            validate_name(n)?;
            if let Some(other) = d.containers.by_name(n) {
                return Err(ApiErr(name_conflict(n, other.short_id())));
            }
            n.to_string()
        }
        None => container::random_name(|n| d.containers.name_taken(n)),
    };

    let daemon = d.clone();
    let c = blocking(move || {
        let default_network = daemon.network.default_setting();
        // Fail now rather than at the first start.
        if req.network == Some(NetworkSetting::Bridge) && default_network != NetworkSetting::Bridge {
            return Err(ApiError::invalid(
                "bridge networking is unavailable (needs nft and CAP_NET_ADMIN); use --network none or host",
            ));
        }
        let stored = config::merge(&id, &name, &req, &image, &cfg, default_network, daemon.config.log_defaults)?;
        let dir = daemon.containers.dir_of(&stored.id);
        let result = sys::private_dir(&dir)
            .and_then(|()| sys::private_dir(&dir.join(container::LOGS_DIR)))
            .map_err(|e| ApiError::internal(format!("creating {}: {e}", dir.display())))
            .and_then(|()| daemon.containers.insert(stored));
        if result.is_err()
            && let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cleaning up {}: {e}", dir.display());
        }
        result
    })
    .await?;

    d.events.emit(EventType::Container, "create", c.id(), event_attrs(&c));
    Ok((StatusCode::CREATED, Json(CreateResponse { id: c.id().to_string(), name: c.config.name.clone() })))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListParams {
    #[serde(default)]
    all: bool,
}

/// `GET /v1/containers?all=` → running and restarting containers (or all), newest first.
pub async fn list(
    State(d): State<AppState>,
    params: Result<Query<ListParams>, QueryRejection>,
) -> Result<Json<Vec<ContainerSummary>>, ApiErr> {
    let params = query(params)?;
    let mut rows: Vec<ContainerSummary> = d
        .containers
        .list()
        .iter()
        .map(|c| c.summary())
        .filter(|s| params.all || matches!(s.state.status, ContainerStatus::Running | ContainerStatus::Restarting))
        .collect();
    rows.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
    Ok(Json(rows))
}

pub async fn inspect(State(d): State<AppState>, Path(key): Path<String>) -> Result<Json<ContainerInspect>, ApiErr> {
    Ok(Json(d.containers.resolve(&key)?.inspect()))
}

#[derive(Debug, Default, Deserialize)]
pub struct RemoveParams {
    #[serde(default)]
    force: bool,
}

/// `DELETE /v1/containers/{id}?force=` → 204.
pub async fn remove(
    State(d): State<AppState>,
    Path(key): Path<String>,
    params: Result<Query<RemoveParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let params = query(params)?;
    let c = d.containers.resolve(&key)?;
    // Its own task: a client hanging up must not cancel a kill-and-remove half way.
    let force = params.force;
    tokio::spawn(async move { remove_container(&d, &c, force).await })
        .await
        .map_err(|e| ApiError::internal(format!("remove task failed: {e}")))??;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/containers/prune`: remove every container that is neither running nor
/// restarting.
pub async fn prune(State(d): State<AppState>) -> Json<PruneResponse> {
    let mut deleted = Vec::new();
    for c in d.containers.list() {
        if matches!(c.state().state.status, ContainerStatus::Running | ContainerStatus::Restarting) {
            continue;
        }
        match remove_container(&d, &c, false).await {
            Ok(()) => deleted.push(c.id().to_string()),
            // Started or removed meanwhile: not ours to prune any more.
            Err(e) => tracing::warn!("prune: skipping {}: {e}", c.short_id()),
        }
    }
    Json(PruneResponse { deleted, space_reclaimed: 0 })
}

/// Default `t` of stop and restart, in seconds.
const DEFAULT_STOP_TIMEOUT: u64 = 10;

#[derive(Debug, Default, Deserialize)]
pub struct StopParams {
    /// Seconds to wait after the stop signal before SIGKILL.
    t: Option<u64>,
}

impl StopParams {
    fn timeout(&self) -> Duration {
        Duration::from_secs(self.t.unwrap_or(DEFAULT_STOP_TIMEOUT))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct KillParams {
    signal: Option<String>,
}

/// `POST /v1/containers/{id}/start` → 204.
pub async fn start(State(d): State<AppState>, Path(key): Path<String>) -> Result<StatusCode, ApiErr> {
    let c = d.containers.resolve(&key)?;
    lifecycle::start(&d, &c).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/containers/{id}/stop?t=` → 204 (also when it was not running).
pub async fn stop(
    State(d): State<AppState>,
    Path(key): Path<String>,
    params: Result<Query<StopParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let params = query(params)?;
    let c = d.containers.resolve(&key)?;
    lifecycle::stop(&d, &c, params.timeout()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/containers/{id}/kill?signal=` (default `KILL`) → 204.
pub async fn kill(
    State(d): State<AppState>,
    Path(key): Path<String>,
    params: Result<Query<KillParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let params = query(params)?;
    let signal = lifecycle::parse_signal(params.signal.as_deref().unwrap_or("KILL"))?;
    let c = d.containers.resolve(&key)?;
    lifecycle::kill(&d, &c, signal).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/containers/{id}/restart?t=` → 204.
pub async fn restart(
    State(d): State<AppState>,
    Path(key): Path<String>,
    params: Result<Query<StopParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let params = query(params)?;
    let c = d.containers.resolve(&key)?;
    lifecycle::restart(&d, &c, params.timeout()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/containers/{id}/wait` → the next (or last) exit.
pub async fn wait(State(d): State<AppState>, Path(key): Path<String>) -> Result<Json<WaitResponse>, ApiErr> {
    let c = d.containers.resolve(&key)?;
    let w = lifecycle::wait_exit(&c).await;
    // Removed while waiting: it never exited.
    if !d.containers.contains(c.id())
        && !matches!(c.state().state.status, ContainerStatus::Exited | ContainerStatus::Dead)
    {
        return Err(ApiError::not_found(format!("no such container: {key}")).into());
    }
    Ok(Json(w))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::tests::call;
    use crate::daemon::Daemon;
    use crate::network::{Network, PreparedNetwork};
    use axum::http::Method;
    use std::sync::Arc;
    use tug_api::ErrorCode;
    use tug_api::container::PortMapping;
    use tug_image::{Digest, ImageRecord, Store};

    /// Store an image whose config has `Cmd: ["sh"]`; returns its ID.
    pub(crate) fn put_image(store: &Store, reference: &str) -> Digest {
        let config = format!(
            r#"{{"architecture":"amd64","os":"linux","config":{{"Cmd":["sh"],"Env":["PATH=/bin"]}},"rootfs":{{"type":"layers","diff_ids":[]}},"created":"{reference}"}}"#
        );
        let config_digest = store.put_blob(config.as_bytes()).unwrap();
        let manifest_digest = store.put_blob(format!("manifest {reference}").as_bytes()).unwrap();
        store
            .put_image(ImageRecord {
                reference: reference.to_string(),
                manifest_digest,
                config_digest: config_digest.clone(),
                chain_ids: vec![Digest::of(b"layer")],
                size: 1,
                created: None,
            })
            .unwrap();
        config_digest
    }

    pub(crate) async fn create(state: &AppState, body: &str) -> (StatusCode, axum::body::Bytes) {
        call(state.clone(), Method::POST, "/v1/containers", Some(body)).await
    }

    #[tokio::test]
    async fn create_then_list_all_and_inspect() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let image_id = put_image(&state.store, "docker.io/library/alpine:3.20");
        let mut events = state.events.subscribe();

        let (status, body) = create(&state, r#"{"image":"alpine:3.20","name":"web","env":["A=1"]}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        let created: CreateResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(created.name, "web");
        assert_eq!(created.id.len(), 64);
        let ev = events.try_recv().unwrap();
        assert_eq!((ev.r#type, ev.action.as_str(), ev.id.as_str()), (EventType::Container, "create", &*created.id));

        let cdir = state.config.containers_dir().join(&created.id);
        assert!(cdir.join("config.json").is_file());
        assert!(cdir.join("state.json").is_file());
        assert!(cdir.join("logs").is_dir());

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(serde_json::from_slice::<Vec<ContainerSummary>>(&body).unwrap().is_empty());

        // A second, unnamed container gets a generated name and lists first (newest).
        let (status, body) = create(&state, r#"{"image":"alpine:3.20","cmd":["echo","hi"]}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        let second: CreateResponse = serde_json::from_slice(&body).unwrap();
        assert!(second.name.contains('_'), "{}", second.name);

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers?all=true", None).await;
        assert_eq!(status, StatusCode::OK);
        let rows: Vec<ContainerSummary> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, second.id);
        assert_eq!(rows[0].command, "echo hi");
        assert_eq!(rows[1].id, created.id);
        assert_eq!(rows[1].image, "alpine:3.20");
        assert_eq!(rows[1].image_id, image_id.to_string());
        assert_eq!(rows[1].state.status, ContainerStatus::Created);

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let ins: ContainerInspect = serde_json::from_slice(&body).unwrap();
        assert_eq!(ins.id, created.id);
        assert_eq!(ins.args, vec!["sh".to_string()]);
        assert_eq!(ins.env, vec!["PATH=/bin".to_string(), "A=1".into()]);
        assert_eq!(ins.config.env, vec!["A=1".to_string()]);
        assert_eq!(ins.state_dir, cdir.display().to_string());
        assert_eq!(ins.rootfs, cdir.join("merged").display().to_string());

        let prefix = &created.id[..8];
        let (status, _) = call(state.clone(), Method::GET, &format!("/v1/containers/{prefix}"), None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call(state, Method::GET, "/v1/containers/nosuch", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(serde_json::from_slice::<ApiError>(&body).unwrap().code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn create_with_duplicate_name_is_409() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, _) = create(&state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = create(&state, r#"{"image":"alpine:3.20","name":"/web"}"#).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("already in use"), "{}", e.message);

        let (status, _) = create(&state, r#"{"image":"alpine:3.20","name":"bad name"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(state.containers.list().len(), 1);
        // Only the one container dir exists: failed creates leave nothing behind.
        assert_eq!(std::fs::read_dir(state.config.containers_dir()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn create_unknown_image_is_404() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let (status, body) = create(&state, r#"{"image":"nosuch:1"}"#).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert_eq!(e.message, "no such image: nosuch:1");
        assert!(state.containers.list().is_empty());
    }

    #[tokio::test]
    async fn stop_on_created_is_noop_and_kill_is_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, _) = create(&state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/stop?t=1", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/stop", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");

        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/kill", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("not running"), "{}", e.message);

        let (status, _) = call(state.clone(), Method::POST, "/v1/containers/web/kill?signal=BOGUS", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = call(state.clone(), Method::POST, "/v1/containers/nosuch/stop", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // An exited container's wait answers at once with its exit.
        let c = state.containers.resolve("web").unwrap();
        c.update_state(|s| {
            s.state.status = ContainerStatus::Exited;
            s.state.exit_code = Some(3);
        })
        .unwrap();
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/wait", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let w: WaitResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!((w.status_code, w.oom_killed, w.signal), (3, false, None));
    }

    #[tokio::test]
    async fn wait_on_created_returns_after_next_exit() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        create(&state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        let c = state.containers.resolve("web").unwrap();
        let waiter = tokio::spawn({
            let c = c.clone();
            async move { lifecycle::wait_exit(&c).await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        c.update_state(|s| {
            s.state.status = ContainerStatus::Exited;
            s.state.exit_code = Some(137);
            s.state.signal = Some(9);
        })
        .unwrap();
        c.notify_exit();
        let w = waiter.await.unwrap();
        assert_eq!((w.status_code, w.signal), (137, Some(9)));
    }

    #[tokio::test]
    async fn rm_created_container_deletes_dir() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (_, body) = create(&state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        let created: CreateResponse = serde_json::from_slice(&body).unwrap();
        let cdir = state.config.containers_dir().join(&created.id);
        assert!(cdir.is_dir());
        let mut events = state.events.subscribe();

        let (status, body) = call(state.clone(), Method::DELETE, "/v1/containers/web", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        assert!(!cdir.exists());
        assert!(state.containers.list().is_empty());
        let ev = events.try_recv().unwrap();
        assert_eq!((ev.action.as_str(), ev.id.as_str()), ("destroy", &*created.id));

        let (status, _) = call(state.clone(), Method::DELETE, "/v1/containers/web", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // A container whose state says running is refused without force.
        let (_, body) = create(&state, r#"{"image":"alpine:3.20","name":"live"}"#).await;
        let live: CreateResponse = serde_json::from_slice(&body).unwrap();
        let c = state.containers.resolve(&live.id).unwrap();
        c.update_state(|s| s.state.status = ContainerStatus::Running).unwrap();
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/containers/live", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert!(e.message.contains("cannot remove running container"), "{}", e.message);

        // Prune skips it and removes the rest.
        let (_, body) = create(&state, r#"{"image":"alpine:3.20","name":"done"}"#).await;
        let done: CreateResponse = serde_json::from_slice(&body).unwrap();
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/prune", None).await;
        assert_eq!(status, StatusCode::OK);
        let resp: PruneResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp.deleted, vec![done.id]);
        assert_eq!(state.containers.list().len(), 1);
    }

    #[tokio::test]
    async fn restarting_is_stopped_killed_refused_by_rm_and_kept_by_prune() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        for name in ["a", "b", "c"] {
            let body = format!(r#"{{"image":"alpine:3.20","name":"{name}","restart_policy":{{"name":"always"}}}}"#);
            let (status, body) = create(&state, &body).await;
            assert_eq!(status, StatusCode::CREATED, "{body:?}");
            state
                .containers
                .resolve(name)
                .unwrap()
                .update_state(|s| {
                    s.state.status = ContainerStatus::Restarting;
                    s.state.exit_code = Some(3);
                })
                .unwrap();
        }

        // rm without force is refused, as for a running container; prune leaves it alone.
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/containers/a", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert!(e.message.contains("cannot remove running container"), "{}", e.message);
        let (_, body) = call(state.clone(), Method::POST, "/v1/containers/prune", None).await;
        assert!(serde_json::from_slice::<PruneResponse>(&body).unwrap().deleted.is_empty());

        // stop: Exited with the last exit, manually stopped; a waiter for the next exit wakes.
        let mut events = state.events.subscribe();
        let a = state.containers.resolve("a").unwrap();
        let waiter = tokio::spawn({
            let a = a.clone();
            async move { lifecycle::wait_exit(&a).await }
        });
        tokio::task::yield_now().await;
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/a/stop", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        let st = a.state().state;
        assert_eq!((st.status, st.exit_code, st.manually_stopped), (ContainerStatus::Exited, Some(3), true));
        assert_eq!(waiter.await.unwrap().status_code, 3);
        let ev = events.try_recv().unwrap();
        assert_eq!(ev.action, "stop");
        assert!(events.try_recv().is_err(), "no die without a process");

        // kill: the same, with a kill event.
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/b/kill", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        let st = state.containers.resolve("b").unwrap().state().state;
        assert_eq!((st.status, st.manually_stopped), (ContainerStatus::Exited, true));
        assert_eq!(events.try_recv().unwrap().action, "kill");
        // A second kill finds it not running.
        let (status, _) = call(state.clone(), Method::POST, "/v1/containers/b/kill", None).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // rm -f removes it.
        let (status, body) = call(state.clone(), Method::DELETE, "/v1/containers/c?force=true", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        assert!(state.containers.resolve("c").is_err());
    }

    /// Bridge as the default, without touching the host.
    pub(crate) struct FakeBridge;

    impl Network for FakeBridge {
        fn prepare(&self, id: &str, _: &NetworkSetting, ports: &[PortMapping]) -> Result<PreparedNetwork, ApiError> {
            crate::network::BasicNetwork.prepare(id, &NetworkSetting::None, ports)
        }
        fn teardown(&self, _: &str) {}
        fn reconcile(&self, _: &std::collections::HashSet<String>) {}
        fn default_setting(&self) -> NetworkSetting {
            NetworkSetting::Bridge
        }
        fn stats(&self, _: &str) -> Option<(u64, u64)> {
            Some((5, 7))
        }
    }

    #[tokio::test]
    async fn summary_shows_ports_only_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests_with(dir.path(), Arc::new(FakeBridge));
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let body = r#"{"image":"alpine:3.20","name":"web","ports":[{"host_port":8080,"container_port":80}]}"#;
        let (status, body) = create(&state, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");

        let c = state.containers.resolve("web").unwrap();
        assert_eq!(c.inspect().network, NetworkSetting::Bridge);
        assert_eq!(c.inspect().ports.len(), 1);
        assert!(c.summary().ports.is_empty());
        c.update_state(|s| s.state.status = ContainerStatus::Running).unwrap();
        assert_eq!(c.summary().ports, c.inspect().ports);
        c.update_state(|s| s.state.status = ContainerStatus::Exited).unwrap();
        assert!(c.summary().ports.is_empty());
        assert_eq!(c.inspect().ports.len(), 1);
    }

    #[tokio::test]
    async fn list_without_all_includes_running_and_restarting() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        for (name, status) in [
            ("created", ContainerStatus::Created),
            ("running", ContainerStatus::Running),
            ("restarting", ContainerStatus::Restarting),
            ("exited", ContainerStatus::Exited),
            ("dead", ContainerStatus::Dead),
        ] {
            create(&state, &format!(r#"{{"image":"alpine:3.20","name":"{name}"}}"#)).await;
            state.containers.resolve(name).unwrap().update_state(|s| s.state.status = status).unwrap();
        }
        let names = async |uri| {
            let (_, body) = call(state.clone(), Method::GET, uri, None).await;
            let rows: Vec<ContainerSummary> = serde_json::from_slice(&body).unwrap();
            let mut names: Vec<String> = rows.into_iter().map(|r| r.name).collect();
            names.sort();
            names
        };
        assert_eq!(names("/v1/containers").await, ["restarting", "running"]);
        assert_eq!(names("/v1/containers?all=true").await.len(), 5);
    }

    #[tokio::test]
    async fn create_rejects_bridge_without_support_and_bad_ports() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        put_image(&state.store, "docker.io/library/alpine:3.20");
        for body in [
            r#"{"image":"alpine:3.20","network":"bridge"}"#,
            r#"{"image":"alpine:3.20","ports":[{"host_port":8080,"container_port":80}]}"#,
        ] {
            let (status, body) = create(&state, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        }
        assert!(state.containers.list().is_empty());
    }
}
