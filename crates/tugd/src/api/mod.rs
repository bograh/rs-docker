//! The v1 HTTP API.
pub mod build;
pub mod containers;
pub mod images;
pub mod streams;
pub mod volumes;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tug_api::ApiError;
use tug_api::system::{SystemInfo, VersionInfo};

use crate::daemon::AppState;
use crate::error::ApiErr;
use crate::events;
use crate::sys;

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/version", get(version))
        .route("/v1/info", get(info))
        .route("/v1/events", get(events::stream_events))
        .route("/v1/system/df", get(streams::disk_usage))
        .route("/v1/images", get(images::list))
        .route("/v1/volumes", get(volumes::list).post(volumes::create))
        // `prune` is also a valid volume name, hence the other methods.
        .route(
            "/v1/volumes/prune",
            post(volumes::prune)
                .get(|state| volumes::inspect(state, Path("prune".to_string())))
                .delete(|state| volumes::remove(state, Path("prune".to_string()))),
        )
        .route("/v1/volumes/{name}", get(volumes::inspect).delete(volumes::remove))
        // Static routes win over the wildcard below in axum's matcher.
        .route("/v1/build", post(build::build))
        .route("/v1/images/pull", post(images::pull))
        .route("/v1/images/prune", post(images::prune))
        .route("/v1/containers", get(containers::list).post(containers::create))
        .route("/v1/containers/prune", post(containers::prune))
        .route("/v1/containers/{id}", get(containers::inspect).delete(containers::remove))
        .route("/v1/containers/{id}/start", post(containers::start))
        .route("/v1/containers/{id}/stop", post(containers::stop))
        .route("/v1/containers/{id}/kill", post(containers::kill))
        .route("/v1/containers/{id}/restart", post(containers::restart))
        .route("/v1/containers/{id}/wait", post(containers::wait))
        .route("/v1/containers/{id}/logs", get(streams::logs))
        .route("/v1/containers/{id}/stats", get(streams::stats))
        .route("/v1/containers/{id}/attach", post(streams::attach))
        .route("/v1/containers/{id}/resize", post(streams::resize))
        .route("/v1/containers/{id}/exec", post(streams::exec))
        .route("/v1/containers/{id}/exec/{exec_id}/resize", post(streams::resize_exec))
        .route("/v1/images/{*reference}", get(images::inspect).delete(images::remove))
        .fallback(|| async { ApiErr(ApiError::not_found("no such endpoint")) })
        .with_state(state)
}

async fn version() -> Json<VersionInfo> {
    Json(VersionInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        api_version: tug_api::API_VERSION.to_string(),
        kernel: sys::kernel_release().unwrap_or_default(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    })
}

async fn info(State(d): State<AppState>) -> Result<Json<SystemInfo>, ApiErr> {
    let store = d.store.clone();
    let images = blocking(move || store.list_images()).await?.len();
    let all = d.containers.list();
    let (containers, running) = (all.len(), all.iter().filter(|c| c.is_running()).count());
    Ok(Json(SystemInfo {
        containers,
        running,
        images,
        root_dir: d.config.root.display().to_string(),
        cgroup_parent: d.config.cgroup_parent.display().to_string(),
    }))
}

/// Run blocking (filesystem) work off the async runtime.
pub async fn blocking<T, E>(f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T, ApiErr>
where
    T: Send + 'static,
    E: Into<ApiErr> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(r) => r.map_err(Into::into),
        Err(e) => Err(ApiErr(ApiError::internal(format!("blocking task failed: {e}")))),
    }
}

/// One NDJSON line: `value` as JSON plus `\n`.
pub fn ndjson_line<T: Serialize>(value: &T) -> Bytes {
    let mut buf = serde_json::to_vec(value).unwrap_or_else(|e| {
        tracing::error!("serializing stream line: {e}");
        Vec::new()
    });
    buf.push(b'\n');
    Bytes::from(buf)
}

/// A 200 response streaming `body` as `application/x-ndjson`.
pub fn ndjson_response(body: Body) -> Response {
    ([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response()
}

/// A JSON request body whose rejection is an `ApiError` (`invalid`) rather than axum's
/// plain-text error.
pub struct JsonBody<T>(pub T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiErr;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(|e| ApiErr(ApiError::invalid(format!("reading request body: {}", e.body_text()))))?;
        serde_json::from_slice(&bytes)
            .map(JsonBody)
            .map_err(|e| ApiErr(ApiError::invalid(format!("invalid request body: {e}"))))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::http::{Method, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    /// Send one request through a fresh router; returns status and body bytes.
    pub async fn call(state: AppState, method: Method, uri: &str, body: Option<&str>) -> (StatusCode, Bytes) {
        let mut req = Request::builder().method(method).uri(uri);
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req.body(Body::from(body.unwrap_or_default().to_string())).unwrap();
        let resp = router(state).oneshot(req).await.unwrap();
        let status = resp.status();
        (status, resp.into_body().collect().await.unwrap().to_bytes())
    }

    #[tokio::test]
    async fn version_reports_api_v1() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::daemon::Daemon::for_tests(dir.path());
        let (status, body) = call(state, Method::GET, "/v1/version", None).await;
        assert_eq!(status, StatusCode::OK);
        let v: VersionInfo = serde_json::from_slice(&body).unwrap();
        assert_eq!(v.api_version, "v1");
        assert_eq!(v.os, "linux");
        assert!(!v.version.is_empty());
    }

    #[tokio::test]
    async fn unknown_endpoint_is_404_json() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::daemon::Daemon::for_tests(dir.path());
        let (status, body) = call(state, Method::GET, "/v1/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, tug_api::ErrorCode::NotFound);
    }
}
