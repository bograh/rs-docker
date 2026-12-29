//! Helpers for tests that drive the TUI: a daemon that serves from memory.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::stream;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use serde::Serialize;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tug_api::ApiError;
use tug_api::container::{ContainerInspect, ContainerSummary, Event, EventType};
use tug_api::image::ImageSummary;
use tug_client::client::Client;

/// A response the daemon keeps open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Feed {
    Events,
    /// The stats of a container, by ID.
    Stats(String),
    /// The log of a container, by ID.
    Logs(String),
    Pull,
}

#[derive(Default)]
struct Inner {
    containers: Vec<ContainerSummary>,
    images: Vec<ImageSummary>,
    inspects: HashMap<String, ContainerInspect>,
    requests: Vec<String>,
    errors: HashMap<String, ApiError>,
    stall_lists: bool,
    next_feed: u64,
    feeds: BTreeMap<u64, (Feed, mpsc::UnboundedSender<Bytes>)>,
}

type Shared = Arc<Mutex<Inner>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A stand-in for `tugd` on a temporary socket. It must live on a tokio runtime.
pub struct FakeDaemon {
    dir: tempfile::TempDir,
    shared: Shared,
    server: Option<JoinHandle<()>>,
}

impl FakeDaemon {
    /// A daemon with nothing in it, already listening.
    pub fn new() -> io::Result<Self> {
        let mut daemon = FakeDaemon { dir: tempfile::tempdir()?, shared: Shared::default(), server: None };
        daemon.start()?;
        Ok(daemon)
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("tug.sock")
    }

    pub fn client(&self) -> Client {
        Client::new(self.socket())
    }

    /// Listens again after [`stop`](Self::stop).
    pub fn start(&mut self) -> io::Result<()> {
        if self.server.is_some() {
            return Ok(());
        }
        let _ = std::fs::remove_file(self.socket());
        let listener = UnixListener::bind(self.socket())?;
        self.server = Some(tokio::spawn(serve(listener, self.shared.clone())));
        Ok(())
    }

    /// Stops listening and drops every connection.
    pub async fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            server.abort();
            let _ = server.await;
        }
        lock(&self.shared).feeds.clear();
    }

    pub fn set_containers(&self, containers: Vec<ContainerSummary>) {
        lock(&self.shared).containers = containers;
    }

    pub fn set_images(&self, images: Vec<ImageSummary>) {
        lock(&self.shared).images = images;
    }

    pub fn set_inspect(&self, inspect: ContainerInspect) {
        lock(&self.shared).inspects.insert(inspect.id.clone(), inspect);
    }

    /// Makes one request fail, for example `DELETE /containers/abc?force=true`.
    pub fn fail(&self, request: &str, error: ApiError) {
        lock(&self.shared).errors.insert(request.to_string(), error);
    }

    /// While set, list requests are never answered.
    pub fn stall_lists(&self, stall: bool) {
        lock(&self.shared).stall_lists = stall;
    }

    /// Sends bytes to every open stream of `feed`.
    pub fn send(&self, feed: &Feed, bytes: impl Into<Bytes>) {
        let bytes = bytes.into();
        for (open, tx) in lock(&self.shared).feeds.values() {
            if open == feed {
                let _ = tx.send(bytes.clone());
            }
        }
    }

    /// Sends one NDJSON line.
    pub fn send_json(&self, feed: &Feed, value: &impl Serialize) {
        if let Ok(mut line) = serde_json::to_vec(value) {
            line.push(b'\n');
            self.send(feed, line);
        }
    }

    pub fn emit(&self, r#type: EventType, action: &str, id: &str) {
        let event = Event { r#type, action: action.into(), id: id.into(), time: 0, attrs: BTreeMap::new() };
        self.send_json(&Feed::Events, &event);
    }

    /// Ends the open streams of `feed`, cleanly.
    pub fn end(&self, feed: &Feed) {
        lock(&self.shared).feeds.retain(|_, (open, _)| open != feed);
    }

    /// Every request so far, as `METHOD /path?query`, followed by the body if there was one.
    pub fn requests(&self) -> Vec<String> {
        lock(&self.shared).requests.clone()
    }

    /// How often this exact request arrived.
    pub fn count(&self, request: &str) -> usize {
        lock(&self.shared).requests.iter().filter(|seen| *seen == request).count()
    }

    /// The streams open now, in order.
    pub fn open(&self) -> Vec<Feed> {
        let mut feeds: Vec<Feed> = lock(&self.shared).feeds.values().map(|(feed, _)| feed.clone()).collect();
        feeds.sort();
        feeds
    }

    /// Waits for something to become true; panics if it doesn't within 30 seconds.
    pub async fn until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        for _ in 0..6000 {
            if done(self) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}; requests: {:?}, open: {:?}", self.requests(), self.open());
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

/// Accepts connections; aborting this drops them all.
async fn serve(listener: UnixListener, shared: Shared) {
    let router = Router::new().fallback(move |request: Request| handle(shared.clone(), request));
    let mut connections = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        let service = TowerToHyperService::new(router.clone());
        connections.spawn(async move {
            let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
        });
    }
}

async fn handle(shared: Shared, request: Request) -> Response {
    let method = request.method().clone();
    let uri = request.uri().to_string();
    let uri = uri.strip_prefix("/v1").unwrap_or(&uri);
    let path = uri.split('?').next().unwrap_or(uri).to_string();
    let line = format!("{method} {uri}");
    let body = to_bytes(request.into_body(), 1 << 20).await.unwrap_or_default();

    let (error, stalled) = {
        let mut inner = lock(&shared);
        let seen = if body.is_empty() { line.clone() } else { format!("{line} {}", String::from_utf8_lossy(&body)) };
        inner.requests.push(seen);
        let list = method == Method::GET && (path == "/containers" || path == "/images");
        (inner.errors.get(&line).cloned(), list && inner.stall_lists)
    };
    if let Some(error) = error {
        return failure(error);
    }
    if stalled {
        return std::future::pending().await;
    }

    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (method.as_str(), segments.as_slice()) {
        ("GET", ["events"]) => open(&shared, Feed::Events),
        ("GET", ["containers"]) => json(&lock(&shared).containers),
        ("GET", ["images"]) => json(&lock(&shared).images),
        ("GET", ["containers", id]) => match lock(&shared).inspects.get(*id) {
            Some(inspect) => json(inspect),
            None => failure(ApiError::not_found(format!("no such container: {id}"))),
        },
        ("GET", ["containers", id, "stats"]) => open(&shared, Feed::Stats(id.to_string())),
        ("GET", ["containers", id, "logs"]) => open(&shared, Feed::Logs(id.to_string())),
        ("POST", ["containers", _, "start" | "stop" | "restart"]) | ("DELETE", ["containers", _]) => {
            StatusCode::NO_CONTENT.into_response()
        }
        ("POST", ["images", "pull"]) => open(&shared, Feed::Pull),
        ("DELETE", ["images", ..]) => json(&serde_json::json!({ "untagged": [], "deleted": [] })),
        _ => failure(ApiError::not_found(format!("no route for {line}"))),
    }
}

fn json(value: &impl Serialize) -> Response {
    match serde_json::to_vec(value) {
        Ok(body) => ([(header::CONTENT_TYPE, "application/json")], body).into_response(),
        Err(error) => failure(ApiError::internal(error.to_string())),
    }
}

fn failure(error: ApiError) -> Response {
    let status = StatusCode::from_u16(error.code.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, json(&error)).into_response()
}

/// Takes a stream off the list when its response is dropped, which is when the client goes.
struct Listed {
    shared: Shared,
    key: u64,
}

impl Drop for Listed {
    fn drop(&mut self) {
        lock(&self.shared).feeds.remove(&self.key);
    }
}

fn open(shared: &Shared, feed: Feed) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    let key = {
        let mut inner = lock(shared);
        inner.next_feed += 1;
        let key = inner.next_feed;
        inner.feeds.insert(key, (feed, tx));
        key
    };
    let listed = Listed { shared: shared.clone(), key };
    let chunks = stream::unfold((rx, listed), |(mut rx, listed)| async move {
        let chunk = rx.recv().await?;
        Some((Ok::<_, Infallible>(chunk), (rx, listed)))
    });
    Body::from_stream(chunks).into_response()
}
