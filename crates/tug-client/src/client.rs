//! HTTP/1.1 client for the tugd API over its unix socket.
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt, TryStreamExt, stream};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{CONNECTION, CONTENT_TYPE, HOST, HeaderMap, UPGRADE};
use hyper::upgrade::Upgraded;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::UnixStream;
use tug_api::ApiError;

/// Socket used when `TUG_HOST` is not set.
pub const DEFAULT_SOCKET: &str = "/run/tug/tug.sock";

/// The daemon socket: `TUG_HOST` (a path, or `unix://<path>`), else `/run/tug/tug.sock`.
pub fn socket_path() -> PathBuf {
    socket_path_from(std::env::var_os("TUG_HOST"))
}

fn socket_path_from(host: Option<OsString>) -> PathBuf {
    match host {
        Some(h) if !h.is_empty() => match h.to_str().and_then(|s| s.strip_prefix("unix://")) {
            Some(rest) => PathBuf::from(rest),
            None => PathBuf::from(h),
        },
        _ => PathBuf::from(DEFAULT_SOCKET),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot connect to the tug daemon at {}: is tugd running? ({})", .0.display(), .1)]
    Connect(PathBuf, #[source] io::Error),
    #[error("{0}")]
    Api(ApiError),
    #[error("{0}")]
    Http(String),
    #[error("invalid response from the daemon: {0}")]
    Decode(String),
}

impl ClientError {
    /// Process exit code for this error: the daemon's `exit_code` when it sent one (126/127),
    /// otherwise 125 for engine commands (`run`/`create`/`exec`) and 1 for the rest.
    pub fn exit_code(&self, engine: bool) -> i32 {
        match self {
            ClientError::Api(ApiError { exit_code: Some(code), .. }) => *code,
            _ if engine => 125,
            _ => 1,
        }
    }

    /// The API error, if the daemon sent one.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            ClientError::Api(e) => Some(e),
            _ => None,
        }
    }
}

/// A client for one daemon socket. Every request uses its own connection.
#[derive(Debug, Clone)]
pub struct Client {
    path: PathBuf,
}

impl Client {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `GET /v1<path_q>`, decoding the JSON reply.
    pub async fn get<T: DeserializeOwned>(&self, path_q: &str) -> Result<T, ClientError> {
        let resp = self.send(Method::GET, path_q, None, false).await?;
        json_body(resp).await
    }

    /// `POST /v1<path_q>` with an optional JSON body. An empty reply (204) decodes as JSON
    /// `null`, so `T = ()` works for it.
    pub async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        path_q: &str,
        body: Option<&B>,
    ) -> Result<T, ClientError> {
        let body = body.map(to_json).transpose()?;
        let resp = self.send(Method::POST, path_q, body, false).await?;
        json_body(resp).await
    }

    /// `DELETE /v1<path_q>`.
    pub async fn delete<T: DeserializeOwned>(&self, path_q: &str) -> Result<T, ClientError> {
        let resp = self.send(Method::DELETE, path_q, None, false).await?;
        json_body(resp).await
    }

    /// The raw body of a successful response, chunk by chunk (NDJSON or framed streams).
    /// Boxed so the stream does not borrow the client.
    pub async fn stream_lines(
        &self,
        method: Method,
        path_q: &str,
        body: Option<Vec<u8>>,
    ) -> Result<BoxStream<'static, Result<Bytes, ClientError>>, ClientError> {
        let resp = self.send(method, path_q, body, false).await?;
        Ok(chunks(resp))
    }

    /// `POST /v1<path_q>` with a streamed body; the response body chunk by chunk, as `stream_lines`.
    /// If `body` fails, its error is the one reported.
    pub async fn post_stream(
        &self,
        path_q: &str,
        content_type: &str,
        body: BoxStream<'static, Result<Bytes, io::Error>>,
    ) -> Result<BoxStream<'static, Result<Bytes, ClientError>>, ClientError> {
        // hyper reports a failed body as a broken request, without the cause, so it is kept here.
        let failure = Arc::new(OnceLock::new());
        let seen = failure.clone();
        let frames = body.map_ok(Frame::data).inspect_err(move |e| {
            let _ = seen.set(e.to_string());
        });
        let body = StreamBody::new(frames).boxed_unsync();
        match self.send_body(Method::POST, path_q, Some(content_type), body, false).await {
            Ok(resp) => Ok(chunks(resp)),
            Err(e) => Err(match failure.get() {
                Some(cause) => ClientError::Http(cause.clone()),
                None => e,
            }),
        }
    }

    /// `POST /v1<path_q>` asking to upgrade to the `tug-stream` protocol; returns the
    /// response headers (exec sets `X-Tug-Exec-Id`) and the upgraded connection.
    pub async fn upgrade(
        &self,
        path_q: &str,
        body: Option<Vec<u8>>,
    ) -> Result<(HeaderMap, TokioIo<Upgraded>), ClientError> {
        let resp = self.send(Method::POST, path_q, body, true).await?;
        if resp.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(ClientError::Http(format!("expected 101 Switching Protocols, got {}", resp.status())));
        }
        let headers = resp.headers().clone();
        let upgraded = hyper::upgrade::on(resp).await.map_err(|e| ClientError::Http(format!("upgrade failed: {e}")))?;
        Ok((headers, TokioIo::new(upgraded)))
    }

    /// `send_body` with an optional JSON body.
    async fn send(
        &self,
        method: Method,
        path_q: &str,
        body: Option<Vec<u8>>,
        upgrade: bool,
    ) -> Result<Response<Incoming>, ClientError> {
        let content_type = body.is_some().then_some("application/json");
        let body = Full::new(Bytes::from(body.unwrap_or_default())).map_err(|never| match never {}).boxed_unsync();
        self.send_body(method, path_q, content_type, body, upgrade).await
    }

    /// Send one request on a fresh connection. A non-2xx (and, for upgrades, non-101)
    /// status becomes an error.
    async fn send_body(
        &self,
        method: Method,
        path_q: &str,
        content_type: Option<&str>,
        body: UnsyncBoxBody<Bytes, io::Error>,
        upgrade: bool,
    ) -> Result<Response<Incoming>, ClientError> {
        let stream = UnixStream::connect(&self.path).await.map_err(|e| ClientError::Connect(self.path.clone(), e))?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| ClientError::Http(format!("handshake with the daemon failed: {e}")))?;
        if upgrade {
            tokio::spawn(async move {
                let _ = conn.with_upgrades().await;
            });
        } else {
            tokio::spawn(async move {
                let _ = conn.await;
            });
        }

        let mut req =
            Request::builder().method(method).uri(format!("/{}{path_q}", tug_api::API_VERSION)).header(HOST, "tug");
        if let Some(content_type) = content_type {
            req = req.header(CONTENT_TYPE, content_type);
        }
        if upgrade {
            req = req.header(CONNECTION, "Upgrade").header(UPGRADE, tug_api::stream::UPGRADE_PROTO);
        }
        let req = req.body(body).map_err(|e| ClientError::Http(format!("building request: {e}")))?;
        let resp = sender.send_request(req).await.map_err(|e| ClientError::Http(format!("request failed: {e}")))?;

        let status = resp.status();
        if status.is_success() || (upgrade && status == StatusCode::SWITCHING_PROTOCOLS) {
            return Ok(resp);
        }
        let bytes = resp.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
        Err(match serde_json::from_slice::<ApiError>(&bytes) {
            Ok(e) => ClientError::Api(e),
            Err(_) => ClientError::Http(format!("{status}: {}", String::from_utf8_lossy(&bytes).trim())),
        })
    }
}

fn chunks(resp: Response<Incoming>) -> BoxStream<'static, Result<Bytes, ClientError>> {
    resp.into_body().into_data_stream().map_err(|e| ClientError::Http(format!("reading response: {e}"))).boxed()
}

fn to_json<B: Serialize>(body: &B) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(body).map_err(|e| ClientError::Decode(format!("encoding request: {e}")))
}

async fn json_body<T: DeserializeOwned>(resp: Response<Incoming>) -> Result<T, ClientError> {
    let bytes =
        resp.into_body().collect().await.map_err(|e| ClientError::Http(format!("reading response: {e}")))?.to_bytes();
    let bytes: &[u8] = if bytes.iter().all(u8::is_ascii_whitespace) { b"null" } else { &bytes };
    serde_json::from_slice(bytes).map_err(|e| ClientError::Decode(e.to_string()))
}

/// Split a byte stream into NDJSON lines and decode each one. Blank lines are skipped and
/// a final line without `\n` is still decoded.
pub fn ndjson<T, S>(body: S) -> impl Stream<Item = Result<T, ClientError>>
where
    T: DeserializeOwned,
    S: Stream<Item = Result<Bytes, ClientError>>,
{
    let decode = |line: &[u8]| serde_json::from_slice::<T>(line).map_err(|e| ClientError::Decode(e.to_string()));
    stream::unfold((Box::pin(body), Vec::<u8>::new(), false), move |(mut body, mut buf, mut done)| async move {
        loop {
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return Some((decode(&line), (body, buf, done)));
            }
            if done {
                if buf.iter().all(u8::is_ascii_whitespace) {
                    return None;
                }
                let line = std::mem::take(&mut buf);
                return Some((decode(&line), (body, buf, done)));
            }
            match body.next().await {
                Some(Ok(chunk)) => buf.extend_from_slice(&chunk),
                Some(Err(e)) => {
                    buf.clear();
                    return Some((Err(e), (body, buf, true)));
                }
                None => done = true,
            }
        }
    })
}

/// Percent-encode one path segment (a container ID or name, an exec ID, a query value).
pub fn encode_segment(s: &str) -> String {
    encode(s, |b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// The path of an image reference under `/images/`. `/`, `:` and `@` are kept (the
/// daemon's route is a wildcard). The bare names `pull` and `prune` would hit the static
/// `/images/pull` and `/images/prune` routes, so they are sent in canonical form.
pub fn image_path(reference: &str) -> String {
    let reference = match reference {
        "pull" | "prune" => format!("docker.io/library/{reference}:latest"),
        r => r.to_string(),
    };
    format!(
        "/images/{}",
        encode(&reference, |b| b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/' | b':' | b'@'))
    )
}

fn encode(s: &str, keep: impl Fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if keep(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use axum::Router;
    use axum::http::StatusCode as AxStatus;
    use axum::routing::{get, post};
    use tug_api::ErrorCode;
    use tug_api::system::VersionInfo;

    #[test]
    fn socket_path_honours_tug_host_unix_prefix() {
        assert_eq!(socket_path_from(None), PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(socket_path_from(Some("".into())), PathBuf::from(DEFAULT_SOCKET));
        assert_eq!(socket_path_from(Some("unix:///tmp/x.sock".into())), PathBuf::from("/tmp/x.sock"));
        assert_eq!(socket_path_from(Some("/run/other.sock".into())), PathBuf::from("/run/other.sock"));
    }

    #[test]
    fn api_error_exit_code_mapping() {
        let with_code = ClientError::Api(ApiError::invalid("not found in PATH").with_exit_code(127));
        assert_eq!(with_code.exit_code(true), 127);
        assert_eq!(with_code.exit_code(false), 127);
        let plain = ClientError::Api(ApiError::conflict("busy"));
        assert_eq!(plain.exit_code(true), 125);
        assert_eq!(plain.exit_code(false), 1);
        let connect = ClientError::Connect(PathBuf::from("/x"), io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(connect.exit_code(true), 125);
        assert_eq!(connect.exit_code(false), 1);
        assert!(connect.to_string().starts_with("cannot connect to the tug daemon at /x: is tugd running?"));
    }

    #[test]
    fn image_paths_avoid_static_routes() {
        assert_eq!(image_path("alpine:3.20"), "/images/alpine:3.20");
        assert_eq!(image_path("ghcr.io/a/b@sha256:ab"), "/images/ghcr.io/a/b@sha256:ab");
        assert_eq!(image_path("prune"), "/images/docker.io/library/prune:latest");
        assert_eq!(image_path("pull"), "/images/docker.io/library/pull:latest");
        assert_eq!(image_path("pull:1"), "/images/pull:1");
        assert_eq!(encode_segment("a b/c?"), "a%20b%2Fc%3F");
    }

    fn version() -> VersionInfo {
        VersionInfo {
            version: "0.1.0".into(),
            api_version: "v1".into(),
            kernel: "6.1".into(),
            os: "linux".into(),
            arch: "x86_64".into(),
        }
    }

    async fn serve(router: Router) -> (tempfile::TempDir, Client) {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("tug.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (dir, Client::new(sock))
    }

    #[tokio::test]
    async fn get_against_fake_server() {
        let router = Router::new()
            .route("/v1/version", get(|| async { Json(version()) }))
            .route(
                "/v1/containers/{id}",
                get(|| async { (AxStatus::NOT_FOUND, Json(ApiError::not_found("no such container: x"))) }),
            )
            .route("/v1/containers/{id}/start", post(|| async { AxStatus::NO_CONTENT }))
            .route("/v1/plain", get(|| async { (AxStatus::BAD_GATEWAY, "oops") }))
            .route("/v1/lines", get(|| async { "{\"a\":1}\n\n{\"a\":2}\n{\"a\":3}" }));
        let (_dir, client) = serve(router).await;

        let v: VersionInfo = client.get("/version").await.unwrap();
        assert_eq!(v, version());

        let err = client.get::<serde_json::Value>("/containers/x").await.unwrap_err();
        let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
        assert_eq!(api.code, ErrorCode::NotFound);
        assert_eq!(api.message, "no such container: x");

        client.post::<(), ()>("/containers/x/start", None).await.unwrap();

        let err = client.get::<serde_json::Value>("/plain").await.unwrap_err();
        assert!(matches!(&err, ClientError::Http(m) if m.contains("502") && m.contains("oops")), "{err:?}");

        let body = client.stream_lines(Method::GET, "/lines", None).await.unwrap();
        let values: Vec<serde_json::Value> = ndjson(body).map(Result::unwrap).collect().await;
        assert_eq!(values, vec![serde_json::json!({"a":1}), serde_json::json!({"a":2}), serde_json::json!({"a":3})]);
    }

    #[tokio::test]
    async fn post_stream_sends_the_whole_body() {
        let router = Router::new().route(
            "/v1/echo",
            post(|req: axum::extract::Request| async move {
                let content_type = req.headers()["content-type"].to_str().unwrap().to_string();
                let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
                let sum: u64 = body.iter().map(|&b| u64::from(b)).sum();
                format!("\n{{\"type\":\"{content_type}\",\"len\":{},\"sum\":{sum}}}\n\n", body.len())
            }),
        );
        let (_dir, client) = serve(router).await;

        let body = stream::iter((0..64).map(|_| Ok(Bytes::from(vec![1u8; 100_000])))).boxed();
        let reply = client.post_stream("/echo", "application/x-test", body).await.unwrap();
        let raw: Vec<u8> = reply.map(Result::unwrap).collect::<Vec<_>>().await.concat();
        assert_eq!(raw, b"\n{\"type\":\"application/x-test\",\"len\":6400000,\"sum\":6400000}\n\n");

        let body = stream::iter([Ok(Bytes::from_static(b"a")), Err(io::Error::other("disk on fire"))]).boxed();
        let err = client.post_stream("/echo", "application/x-test", body).await.err().unwrap();
        assert_eq!(err.to_string(), "disk on fire");
    }

    #[tokio::test]
    async fn connect_failure_names_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let client = Client::new(dir.path().join("missing.sock"));
        let err = client.get::<VersionInfo>("/version").await.unwrap_err();
        assert!(matches!(err, ClientError::Connect(..)), "{err:?}");
    }
}
