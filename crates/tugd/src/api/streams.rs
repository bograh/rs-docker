//! Streaming container endpoints: logs, stats, attach and exec (HTTP upgrade), resize.
use std::convert::Infallible;
use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{FromRequest, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::stream;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tug_api::container::{ContainerStatus, ExecCreate, ExecStarted, NetworkSetting, StatsSample};
use tug_api::stream::{CONTENT_TYPE, STDERR, STDOUT, UPGRADE_PROTO, encode_exit, encode_frame};
use tug_api::system::DiskUsage;
use tug_api::{ApiError, ErrorCode};
use tug_runtime::cgroup::{Cgroup, CgroupStats};
use tug_runtime::logfmt::{self, Record, Stream};
use tug_runtime::proto::{self, ShimClient};
use tug_runtime::spec::{self, ExecSpec};
use tug_runtime::{RuntimeError, SetupError};

use crate::api::{JsonBody, blocking, ndjson_line, ndjson_response};
use crate::container::Container;
use crate::container::lifecycle::log_resume_offset;
use crate::daemon::{AppState, Daemon};
use crate::error::{ApiErr, runtime_error};
use crate::logs::{self, Chunk, LineStamper, LogFollower, LogOptions, SnapshotReader};

/// The overlay upper dir inside a container dir (the container's writable layer).
const UPPER_DIR: &str = "upper";

fn query<T>(q: Result<Query<T>, QueryRejection>) -> Result<T, ApiErr> {
    q.map(|Query(t)| t).map_err(|e| ApiErr(ApiError::invalid(e.body_text())))
}

#[derive(Debug, Default, Deserialize)]
pub struct LogsParams {
    #[serde(default)]
    follow: bool,
    #[serde(default)]
    tail: Option<String>,
    #[serde(default)]
    timestamps: bool,
    #[serde(default)]
    stdout: Option<bool>,
    #[serde(default)]
    stderr: Option<bool>,
}

impl LogsParams {
    fn options(&self) -> Result<LogOptions, ApiError> {
        let tail = match self.tail.as_deref().map(str::trim) {
            None | Some("") | Some("all") => None,
            Some(n) => Some(
                n.parse().map_err(|_| ApiError::invalid(format!("invalid tail {n:?}: want a number or \"all\"")))?,
            ),
        };
        Ok(LogOptions {
            follow: self.follow,
            tail,
            timestamps: self.timestamps,
            stdout: self.stdout.unwrap_or(true),
            stderr: self.stderr.unwrap_or(true),
            from_offset: None,
        })
    }
}

/// Frames the wanted records (stdout/stderr only), stamping lines when asked.
struct LogEncoder {
    opts: LogOptions,
    stamper: Option<LineStamper>,
    /// The container has a terminal.
    tty: bool,
    /// The last record encoded did not end its line.
    mid_line: bool,
}

impl LogEncoder {
    fn new(opts: LogOptions) -> Self {
        let stamper = opts.timestamps.then(LineStamper::new);
        Self { opts, stamper, tty: false, mid_line: false }
    }

    /// Say that output is missing here. Sent even with stderr filtered out: losing data
    /// matters more than the filter.
    fn encode_lost(&mut self, bytes: u64) -> Vec<u8> {
        let out = self.encode_notice(&logs::lost_notice(bytes, self.tty));
        // What follows the gap starts afresh.
        if let Some(stamper) = self.stamper.as_mut() {
            *stamper = LineStamper::new();
        }
        out
    }

    /// Frame a [`logs::notice`] on a line of its own.
    fn encode_notice(&mut self, notice: &Record) -> Vec<u8> {
        // Ending the unfinished line is not a line of output, so it gets no timestamp.
        let mut data = match (self.mid_line, self.tty) {
            (false, _) => Vec::new(),
            (true, false) => b"\n".to_vec(),
            (true, true) => b"\r\n".to_vec(),
        };
        self.mid_line = false;
        match self.stamper {
            Some(_) => LineStamper::new().stamp(notice, &mut data),
            None => data.extend_from_slice(&notice.data),
        }
        let mut out = Vec::new();
        encode_frame(STDERR, &data, &mut out);
        out
    }

    fn encode(&mut self, records: &[Record]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stamped = Vec::new();
        for rec in records.iter().filter(|r| self.opts.wants(r.stream)) {
            let id = if rec.stream == Stream::Stdout { STDOUT } else { STDERR };
            if let Some(&last) = rec.data.last() {
                self.mid_line = last != b'\n';
            }
            match self.stamper.as_mut() {
                Some(s) => {
                    stamped.clear();
                    s.stamp(rec, &mut stamped);
                    encode_frame(id, &stamped, &mut out);
                }
                None => encode_frame(id, &rec.data, &mut out),
            }
        }
        out
    }
}

/// The body of one logs response: the records already on disk, then (with `follow`) new ones.
struct LogStream {
    enc: LogEncoder,
    /// Records read but not yet sent.
    batch: Option<Vec<Record>>,
    /// The rest of a whole-log snapshot; `None` for `tail`, whose records are all in `batch`.
    snapshot: Option<SnapshotReader>,
    follow: Option<(LogFollower, watch::Receiver<u64>, Arc<Container>)>,
}

impl LogStream {
    /// The next non-empty body chunk. Reads only as far as this one needs, so a slow
    /// client holds the reading back.
    async fn next(mut self) -> Option<(io::Result<Bytes>, Option<Self>)> {
        loop {
            if let Some(records) = self.batch.take() {
                let bytes = self.enc.encode(&records);
                if !bytes.is_empty() {
                    return Some((Ok(Bytes::from(bytes)), Some(self)));
                }
            } else if let Some(mut snapshot) = self.snapshot.take() {
                let lost = snapshot.take_lost();
                if lost > 0 {
                    let bytes = self.enc.encode_lost(lost);
                    self.snapshot = Some(snapshot);
                    return Some((Ok(Bytes::from(bytes)), Some(self)));
                }
                let read = tokio::task::spawn_blocking(move || snapshot.next_batch().map(|b| (snapshot, b)))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|r| r);
                let positioned = read.and_then(|(snapshot, batch)| {
                    if batch.is_some() {
                        self.batch = batch;
                        self.snapshot = Some(snapshot);
                    } else if let Some((follower, ..)) = self.follow.as_mut() {
                        follower.seek_to(snapshot.end())?;
                    }
                    Ok(())
                });
                // Abort the body: a cleanly ended one would pass for the whole log.
                if let Err(e) = positioned {
                    tracing::warn!("reading log: {e}");
                    return Some((Err(e), None));
                }
            } else {
                let (follower, exited, c) = self.follow.as_mut()?;
                let done = || !c.is_running();
                match follower.next_chunk(exited, done).await {
                    Ok(Some(Chunk::Records(records))) => self.batch = Some(records),
                    Ok(Some(Chunk::Lost(n))) => {
                        let bytes = self.enc.encode_lost(n);
                        return Some((Ok(Bytes::from(bytes)), Some(self)));
                    }
                    Ok(None) => return None,
                    // As for the snapshot: a cleanly ended body would pass for a finished container.
                    Err(e) => {
                        tracing::warn!("{}: following log: {e}", c.short_id());
                        return Some((Err(e), None));
                    }
                }
            }
        }
    }
}

fn framed_response(body: Body) -> Response {
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], body).into_response()
}

/// `GET /v1/containers/{id}/logs`.
pub async fn logs(
    State(d): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<LogsParams>, QueryRejection>,
) -> Result<Response, ApiErr> {
    let opts = query(params)?.options()?;
    let c = d.containers.resolve(&id)?;
    let log = spec::log_path(&c.dir);
    let start = opts.from_offset.unwrap_or(0);
    let (batch, snapshot, end) = {
        let (log, opts) = (log.clone(), opts.clone());
        blocking(move || -> io::Result<_> {
            Ok(match opts.tail {
                Some(n) => {
                    let (records, end) = logs::read_tail(&log, n, |s| opts.wants(s))?;
                    (Some(records), None, end)
                }
                // The first batch is read here so that a read error still gets a status.
                None => {
                    let mut snapshot = SnapshotReader::open(&log, start)?;
                    let batch = snapshot.next_batch()?;
                    (batch, Some(snapshot), start)
                }
            })
        })
        .await?
    };
    let tty = c.config.tty;
    let follow = if opts.follow {
        let dir = log.parent().map(FsPath::to_path_buf).unwrap_or_else(|| c.dir.clone());
        // Opened before any body is sent: ending with just the snapshot would look like a
        // container that finished. A snapshot's end is not known yet, so `LogStream` moves
        // the follower there once it has read it all.
        let follower =
            LogFollower::open(&dir, &log, end).map_err(|e| ApiError::internal(format!("following log: {e}")))?;
        Some((follower, c.subscribe_exit(), c))
    } else {
        None
    };
    let mut enc = LogEncoder::new(opts);
    enc.tty = tty;
    let body = LogStream { enc, batch, snapshot, follow };
    let chunks = stream::unfold(Some(body), |state| async move { state?.next().await });
    Ok(framed_response(Body::from_stream(chunks)))
}

#[derive(Debug, Default, Deserialize)]
pub struct StatsParams {
    #[serde(default)]
    stream: Option<bool>,
}

fn cgroup_of(d: &Daemon, c: &Container) -> PathBuf {
    d.config.cgroup_parent.join(c.id())
}

async fn read_stats(path: PathBuf) -> Result<CgroupStats, ApiErr> {
    blocking(move || {
        if !path.is_dir() {
            return Err(ApiError::conflict("container is not running"));
        }
        Cgroup::open(path).stats().map_err(|e| ApiError::internal(format!("reading cgroup stats: {e}")))
    })
    .await
}

/// The container's `(rx, tx)` bytes; zero unless it is on the bridge.
async fn read_net(d: &AppState, c: &Container) -> Result<(u64, u64), ApiErr> {
    if c.config.network != NetworkSetting::Bridge {
        return Ok((0, 0));
    }
    let (network, id) = (d.network.clone(), c.id().to_string());
    blocking(move || Ok::<_, ApiError>(network.stats(&id).unwrap_or_default())).await
}

/// A sample from `cur`; `prev` (cpu usage µs, when) gives the CPU percentage.
fn sample(cur: &CgroupStats, net: (u64, u64), at: Instant, prev: Option<(u64, Instant)>) -> StatsSample {
    let cpu_percent = match prev {
        Some((cpu, when)) => {
            let wall = at.saturating_duration_since(when).as_micros() as f64;
            if wall > 0.0 { cur.cpu_usage_usec.saturating_sub(cpu) as f64 / wall * 100.0 } else { 0.0 }
        }
        None => 0.0,
    };
    StatsSample {
        read_at: logfmt::now_nanos(),
        cpu_percent,
        cpu_usage_usec: cur.cpu_usage_usec,
        memory_usage: cur.memory_current.saturating_sub(cur.memory_inactive_file),
        memory_limit: cur.memory_max,
        pids: cur.pids_current,
        io_read_bytes: cur.io_read_bytes,
        io_write_bytes: cur.io_write_bytes,
        net_rx_bytes: net.0,
        net_tx_bytes: net.1,
    }
}

const STATS_INTERVAL: Duration = Duration::from_secs(1);
const ONE_SHOT_GAP: Duration = Duration::from_millis(100);

/// `GET /v1/containers/{id}/stats?stream=`.
pub async fn stats(
    State(d): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<StatsParams>, QueryRejection>,
) -> Result<Response, ApiErr> {
    let streaming = query(params)?.stream.unwrap_or(true);
    let c = d.containers.resolve(&id)?;
    if !c.is_running() {
        return Err(ApiErr(ApiError::conflict(format!("container {} is not running", c.short_id()))));
    }
    let path = cgroup_of(&d, &c);
    if !streaming {
        let first = read_stats(path.clone()).await?;
        let t0 = Instant::now();
        tokio::time::sleep(ONE_SHOT_GAP).await;
        let second = read_stats(path).await?;
        let at = Instant::now();
        let net = read_net(&d, &c).await?;
        return Ok(Json(sample(&second, net, at, Some((first.cpu_usage_usec, t0)))).into_response());
    }
    let lines = stream::unfold(Some((d, c, path, None::<(u64, Instant)>)), |state| async move {
        let (d, c, path, prev) = state?;
        if prev.is_some() {
            tokio::time::sleep(STATS_INTERVAL).await;
        }
        if !c.is_running() {
            return None;
        }
        let cur = match read_stats(path.clone()).await {
            Ok(s) => s,
            Err(ApiErr(e)) => {
                tracing::debug!("{}: stats stream ended: {}", c.short_id(), e.message);
                return None;
            }
        };
        let now = Instant::now();
        let net = read_net(&d, &c).await.ok()?;
        let s = sample(&cur, net, now, prev);
        Some((Ok::<_, Infallible>(ndjson_line(&s)), Some((d, c, path, Some((cur.cpu_usage_usec, now))))))
    });
    Ok(ndjson_response(Body::from_stream(lines)))
}

// ---------------------------------------------------------------------------------------
// attach / exec / resize (HTTP upgrade)

/// Bound on each blocking shim request; a timed-out client is discarded.
const SHIM_TIMEOUT: Duration = Duration::from_secs(5);
/// `Exec` waits for the shim's in-container setup, which is itself bounded at 10 s
/// (`tug_runtime` `EXEC_SETUP_TIMEOUT`); giving up sooner would orphan a started process.
const SHIM_EXEC_TIMEOUT: Duration = Duration::from_secs(15);
/// Bytes read from a socket at a time.
const IO_CHUNK: usize = 32 * 1024;
/// Set on the exec `101` response so the client can resize the exec's tty.
pub const EXEC_ID_HEADER: HeaderName = HeaderName::from_static("x-tug-exec-id");

/// The `101 Switching Protocols` response for an `tug-stream` upgrade.
pub fn upgrade_response() -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    resp.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    resp.headers_mut().insert(header::UPGRADE, HeaderValue::from_static(UPGRADE_PROTO));
    resp
}

/// The request must ask for an `tug-stream` upgrade.
fn require_upgrade(headers: &HeaderMap) -> Result<(), ApiError> {
    let connection = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
    let proto_ok = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(UPGRADE_PROTO));
    if connection && proto_ok {
        Ok(())
    } else {
        Err(ApiError::invalid(format!("this endpoint needs `Connection: Upgrade` and `Upgrade: {UPGRADE_PROTO}`")))
    }
}

/// One request to a shim on a fresh blocking connection. A shim that is gone means the
/// container is not running.
pub(crate) async fn shim_call(sock: PathBuf, req: proto::Request) -> Result<(proto::Response, Vec<OwnedFd>), ApiError> {
    let res = tokio::task::spawn_blocking(move || {
        let mut client = ShimClient::connect(&sock)?;
        let timeout = if matches!(req, proto::Request::Exec { .. }) { SHIM_EXEC_TIMEOUT } else { SHIM_TIMEOUT };
        client.set_timeout(Some(timeout))?;
        client.request(&req)
    })
    .await
    .map_err(|e| ApiError::internal(format!("shim task failed: {e}")))?;
    res.map_err(|e| match &e {
        RuntimeError::Io { source, .. }
            if matches!(source.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
        {
            ApiError::conflict("container is not running")
        }
        _ => runtime_error(&e),
    })
}

/// An error answer from the shim as an `ApiError`.
pub(crate) fn shim_error(what: &str, message: String, setup: Option<SetupError>) -> ApiError {
    if let Some(s) = setup {
        return runtime_error(&RuntimeError::Setup(s));
    }
    if message == RuntimeError::NotRunning.to_string() {
        return ApiError::conflict("container is not running");
    }
    ApiError::internal(format!("{what}: {message}"))
}

/// The single descriptor a shim reply carries, as a tokio socket.
pub(crate) fn fd_stream(fds: Vec<OwnedFd>) -> Result<tokio::net::UnixStream, ApiError> {
    let fd = fds.into_iter().next().ok_or_else(|| ApiError::internal("shim did not pass a descriptor"))?;
    let sock = std::os::unix::net::UnixStream::from(fd);
    sock.set_nonblocking(true).map_err(|e| ApiError::internal(format!("shim socket: {e}")))?;
    tokio::net::UnixStream::from_std(sock).map_err(|e| ApiError::internal(format!("shim socket: {e}")))
}

/// Copy `r` into `w` until `r` ends, then half-close `w` (stdin EOF).
async fn pump_in<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(r: &mut R, w: &mut W) {
    let mut chunk = vec![0u8; IO_CHUNK];
    loop {
        match r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if w.write_all(&chunk[..n]).await.is_err() {
                    return;
                }
            }
        }
    }
    let _ = w.shutdown().await;
}

/// Read and throw away everything `r` produces.
async fn discard<R: AsyncRead + Unpin>(r: &mut R) {
    let mut chunk = vec![0u8; IO_CHUNK];
    while matches!(r.read(&mut chunk).await, Ok(n) if n > 0) {}
}

#[derive(Debug, Default, Deserialize)]
pub struct AttachParams {
    #[serde(default)]
    stdin: bool,
    #[serde(default)]
    logs: bool,
}

/// `POST /v1/containers/{id}/attach?stdin=&logs=` (upgrade).
pub async fn attach(
    State(d): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<AttachParams>, QueryRejection>,
    mut req: Request,
) -> Result<Response, ApiErr> {
    let p = query(params)?;
    require_upgrade(req.headers())?;
    let c = d.containers.resolve(&id)?;
    let exited = c.subscribe_exit();
    let st = c.state();
    if st.state.status == ContainerStatus::Created {
        return Err(ApiErr(ApiError::conflict(format!("container {} not started", c.short_id()))));
    }
    // Everything fallible goes before the shim attach: dropping an acquired attach socket
    // makes the shim close the container's stdin for good.
    let log = spec::log_path(&c.dir);
    let from = if p.logs {
        st.log_offset
    } else {
        let (path, offset) = (log.clone(), st.log_offset);
        blocking(move || log_resume_offset(&path, offset)).await?
    };
    let dir = log.parent().map(FsPath::to_path_buf).unwrap_or_else(|| c.dir.clone());
    let follower =
        LogFollower::open(&dir, &log, from).map_err(|e| ApiError::internal(format!("following log: {e}")))?;
    let stdin = if p.stdin && c.config.stdin && st.state.status == ContainerStatus::Running {
        match shim_call(spec::socket_path(&c.dir), proto::Request::Attach).await {
            Ok((proto::Response::Attached, fds)) => Some(fd_stream(fds)?),
            // The container exited meanwhile (shim still up, or already gone): still
            // replay its output, just without stdin.
            Ok((proto::Response::Error { message, setup: None }, _))
                if message == RuntimeError::NotRunning.to_string() =>
            {
                None
            }
            Ok((proto::Response::Error { message, setup }, _)) => {
                return Err(shim_error("attach", message, setup).into());
            }
            Ok((other, _)) => {
                return Err(ApiErr(ApiError::internal(format!("attach: unexpected shim reply {other:?}"))));
            }
            Err(e) if e.code == ErrorCode::Conflict => None,
            Err(e) => return Err(e.into()),
        }
    } else {
        None
    };
    let on_upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => run_attach(TokioIo::new(upgraded), follower, exited, c, stdin).await,
            Err(e) => tracing::debug!("attach upgrade failed: {e}"),
        }
    });
    Ok(upgrade_response())
}

/// Bridge an attached client: log output (then the exit frame) out, stdin in.
async fn run_attach<I>(
    io: I,
    mut follower: LogFollower,
    mut exited: watch::Receiver<u64>,
    c: Arc<Container>,
    shim: Option<tokio::net::UnixStream>,
) where
    I: AsyncRead + AsyncWrite + Unpin,
{
    let (mut r, mut w) = tokio::io::split(io);
    let (shim_r, shim_w) = match shim {
        Some(s) => {
            let (r, w) = s.into_split();
            (Some(r), Some(w))
        }
        None => (None, None),
    };
    let output = async {
        let mut enc = LogEncoder::new(LogOptions::default());
        enc.tty = c.config.tty;
        loop {
            let out = match follower.next_chunk(&mut exited, || !c.is_running()).await {
                Ok(Some(Chunk::Records(records))) => enc.encode(&records),
                Ok(Some(Chunk::Lost(n))) => enc.encode_lost(n),
                Ok(None) => break,
                // Say so: a client takes a close without an exit frame for the end of the
                // output and goes on to ask for the exit code.
                Err(e) => {
                    tracing::warn!("{}: following log: {e}", c.short_id());
                    let message = format!("reading the container's output failed: {e}");
                    w.write_all(&enc.encode_notice(&logs::notice(&message, enc.tty))).await?;
                    return w.shutdown().await;
                }
            };
            if !out.is_empty() {
                w.write_all(&out).await?;
            }
        }
        let mut out = Vec::new();
        encode_exit(c.state().state.exit_code.unwrap_or(-1), &mut out);
        w.write_all(&out).await?;
        w.shutdown().await
    };
    let input = async {
        if let Some(mut sw) = shim_w {
            pump_in(&mut r, &mut sw).await;
        }
    };
    let drain = async {
        if let Some(mut sr) = shim_r {
            discard(&mut sr).await;
        }
    };
    // Only the output decides when the attach is over.
    let aux = async {
        tokio::join!(input, drain);
        std::future::pending::<()>().await;
    };
    tokio::select! {
        res = output => {
            if let Err(e) = res {
                tracing::debug!("{}: attach ended: {e}", c.short_id());
            }
        }
        () = aux => {}
    }
}

#[derive(Debug, Deserialize)]
pub struct ResizeParams {
    h: u32,
    w: u32,
}

impl ResizeParams {
    fn dims(&self) -> Result<(u16, u16), ApiError> {
        let dim = |v: u32, what: &str| {
            u16::try_from(v)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| ApiError::invalid(format!("{what} must be between 1 and {}", u16::MAX)))
        };
        Ok((dim(self.h, "h")?, dim(self.w, "w")?))
    }
}

/// `POST /v1/containers/{id}/resize?h=&w=`.
pub async fn resize(
    State(d): State<AppState>,
    Path(id): Path<String>,
    params: Result<Query<ResizeParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let (rows, cols) = query(params)?.dims()?;
    let c = d.containers.resolve(&id)?;
    if !c.is_running() {
        return Err(ApiErr(ApiError::conflict(format!("container {} is not running", c.short_id()))));
    }
    if !c.config.tty {
        return Err(ApiErr(ApiError::invalid("container has no tty")));
    }
    match shim_call(spec::socket_path(&c.dir), proto::Request::Resize { rows, cols }).await? {
        (proto::Response::Ok, _) => Ok(StatusCode::NO_CONTENT),
        (proto::Response::Error { message, setup }, _) => Err(shim_error("resize", message, setup).into()),
        (other, _) => Err(ApiErr(ApiError::internal(format!("resize: unexpected shim reply {other:?}")))),
    }
}

/// `POST /v1/containers/{id}/exec/{exec_id}/resize?h=&w=`.
pub async fn resize_exec(
    State(d): State<AppState>,
    Path((id, exec_id)): Path<(String, u32)>,
    params: Result<Query<ResizeParams>, QueryRejection>,
) -> Result<StatusCode, ApiErr> {
    let (rows, cols) = query(params)?.dims()?;
    let c = d.containers.resolve(&id)?;
    if !c.is_running() {
        return Err(ApiErr(ApiError::conflict(format!("container {} is not running", c.short_id()))));
    }
    match shim_call(spec::socket_path(&c.dir), proto::Request::ResizeExec { exec_id, rows, cols }).await? {
        (proto::Response::Ok, _) => Ok(StatusCode::NO_CONTENT),
        (proto::Response::Error { .. }, _) => Err(ApiErr(ApiError::not_found("no such exec"))),
        (other, _) => Err(ApiErr(ApiError::internal(format!("resize exec: unexpected shim reply {other:?}")))),
    }
}

/// `POST /v1/containers/{id}/exec`: upgrade to a stream, or `201` + `ExecStarted` when
/// `detach`.
pub async fn exec(State(d): State<AppState>, Path(id): Path<String>, mut req: Request) -> Result<Response, ApiErr> {
    let headers = req.headers().clone();
    let on_upgrade = hyper::upgrade::on(&mut req);
    let JsonBody(create): JsonBody<ExecCreate> = JsonBody::from_request(req, &()).await?;
    if !create.detach {
        require_upgrade(&headers)?;
    }
    let c = d.containers.resolve(&id)?;
    if !c.is_running() {
        return Err(ApiErr(ApiError::conflict(format!("container {} is not running", c.short_id()))));
    }
    let exec_spec = ExecSpec {
        args: create.cmd,
        env: create.env,
        cwd: create.working_dir,
        user: create.user,
        tty: create.tty,
        stdin: create.stdin,
    };
    exec_spec.validate().map_err(|e| runtime_error(&e))?;
    let (resp, fds) = shim_call(spec::socket_path(&c.dir), proto::Request::Exec { spec: exec_spec }).await?;
    let (exec_id, pid) = match resp {
        proto::Response::ExecStarted { exec_id, pid } => (exec_id, pid),
        proto::Response::Error { message, setup } => return Err(shim_error("exec", message, setup).into()),
        other => return Err(ApiErr(ApiError::internal(format!("exec: unexpected shim reply {other:?}")))),
    };
    if create.detach {
        // The shim closes non-tty stdin and discards output; the process keeps running.
        drop(fds);
        return Ok((StatusCode::CREATED, Json(ExecStarted { exec_id, pid })).into_response());
    }
    let sock = fd_stream(fds)?;
    tokio::spawn(async move {
        match on_upgrade.await {
            Ok(upgraded) => run_exec(TokioIo::new(upgraded), sock).await,
            Err(e) => tracing::debug!("exec upgrade failed: {e}"),
        }
    });
    let mut resp = upgrade_response();
    resp.headers_mut().insert(EXEC_ID_HEADER, HeaderValue::from(exec_id));
    Ok(resp)
}

/// Bridge an exec: the shim's records out as frames, client bytes in as stdin.
async fn run_exec<I>(io: I, sock: tokio::net::UnixStream)
where
    I: AsyncRead + AsyncWrite + Unpin,
{
    let (mut r, mut w) = tokio::io::split(io);
    let (mut sr, mut sw) = sock.into_split();
    let input = async {
        pump_in(&mut r, &mut sw).await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        res = exec_output(&mut sr, &mut w) => {
            if let Err(e) = res {
                tracing::debug!("exec stream ended: {e}");
            }
        }
        () = input => {}
    }
}

/// Frame the exec socket's log records onto `w`. An exit record ends the stream with an
/// exit frame; EOF without one closes without an exit frame (unknown status).
async fn exec_output<R, W>(sock: &mut R, w: &mut W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; IO_CHUNK];
    let mut out = Vec::new();
    loop {
        while let Some((rec, used)) = logfmt::decode(&buf)? {
            buf.drain(..used);
            out.clear();
            if let Some(code) = rec.exit_code() {
                encode_exit(code, &mut out);
                w.write_all(&out).await?;
                return w.shutdown().await;
            }
            let id = if rec.stream == Stream::Stderr { STDERR } else { STDOUT };
            encode_frame(id, &rec.data, &mut out);
            w.write_all(&out).await?;
        }
        let n = sock.read(&mut chunk).await?;
        if n == 0 {
            return w.shutdown().await;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Total size of the regular files and symlinks under `path` (symlinks not followed).
/// A missing path is 0.
pub(crate) fn tree_size(path: &FsPath) -> io::Result<u64> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0;
    let entries = match fs::read_dir(path) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    for entry in entries {
        // Entries can vanish mid-walk (a concurrent rm, a container deleting files).
        let entry = match entry {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        total += tree_size(&entry.path())?;
    }
    Ok(total)
}

fn count_entries(path: &FsPath) -> io::Result<usize> {
    match fs::read_dir(path) {
        Ok(entries) => entries.map(|e| e.map(|_| 1)).sum(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// `GET /v1/system/df`.
pub async fn disk_usage(State(d): State<AppState>) -> Result<Json<DiskUsage>, ApiErr> {
    let store = d.store.clone();
    let uppers: Vec<PathBuf> = d.containers.list().iter().map(|c: &Arc<Container>| c.dir.join(UPPER_DIR)).collect();
    let daemon = d.clone();
    let usage = blocking(move || -> Result<DiskUsage, ApiErr> {
        let images_size = store.list_images()?.iter().map(|i| i.size).sum();
        let layers = count_entries(&store.root().join("layers"))?;
        let mut containers_size = 0;
        for upper in &uppers {
            containers_size += tree_size(upper)?;
        }
        let all = daemon.volumes.list()?;
        let volumes = all.len();
        let mut volumes_size = 0;
        for v in &all {
            volumes_size += tree_size(&daemon.volumes.data_path(&v.name))?;
        }
        Ok(DiskUsage { images_size, containers_size, layers, volumes_size, volumes })
    })
    .await?;
    Ok(Json(usage))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::containers::tests::{FakeBridge, create, put_image};
    use crate::api::tests::call;
    use axum::http::{Method, StatusCode};
    use tug_api::ErrorCode;
    use tug_api::container::CreateResponse;
    use tug_api::stream::{Frame, FrameDecoder};

    fn frames(body: &[u8]) -> Vec<Frame> {
        let mut dec = FrameDecoder::new();
        dec.push(body);
        let mut out = Vec::new();
        while let Some(f) = dec.next().unwrap() {
            out.push(f);
        }
        assert_eq!(dec.pending(), 0);
        out
    }

    async fn created(state: &AppState) -> CreateResponse {
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, body) = create(state, r#"{"image":"alpine:3.20","name":"web"}"#).await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn logs_endpoint_frames_and_filters_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"out1\n", &mut log);
        logfmt::encode(Stream::Stderr, 2, b"err1\n", &mut log);
        logfmt::encode(Stream::Stdout, 3, b"out2\n", &mut log);
        logfmt::encode(Stream::Stderr, 4, b"err2\n", &mut log);
        logfmt::encode_exit(0, &mut log);
        let cdir = state.config.containers_dir().join(&c.id);
        fs::write(spec::log_path(&cdir), &log).unwrap();

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web/logs?stdout=false", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        assert_eq!(frames(&body), vec![Frame::Stderr(b"err1\n".to_vec()), Frame::Stderr(b"err2\n".to_vec())]);

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web/logs", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(frames(&body).len(), 4);

        // Follow on a stopped container ends after the snapshot; tail counts both streams.
        let uri = "/v1/containers/web/logs?follow=true&tail=1&timestamps=true";
        let (status, body) = call(state.clone(), Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(frames(&body), vec![Frame::Stderr(b"1970-01-01T00:00:00.000000004Z err2\n".to_vec())]);

        let (status, _) = call(state.clone(), Method::GET, "/v1/containers/web/logs?tail=x", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// The whole-file read the chunked snapshot replaced, kept as the reference.
    fn read_snapshot(path: &FsPath, offset: u64) -> io::Result<(Vec<Record>, u64)> {
        let data = match fs::read(path) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), offset)),
            Err(e) => return Err(e),
        };
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
        let (records, used) = logs::read_records(&data[start..]);
        Ok((records, (start + used) as u64))
    }

    /// Several hundred KiB of mixed streams, with lines split across records, one record
    /// larger than a read chunk and a partial tail.
    fn big_log() -> Vec<u8> {
        let mut log = Vec::new();
        for i in 0..6000u64 {
            let stream = if i % 3 == 0 { Stream::Stderr } else { Stream::Stdout };
            let end = if i % 5 == 0 { "" } else { "\n" };
            logfmt::encode(stream, i, format!("line {i} {}{end}", "x".repeat(60)).as_bytes(), &mut log);
        }
        logfmt::encode(Stream::Stdout, 7, &vec![b'y'; 200 * 1024], &mut log);
        logfmt::encode(Stream::Stderr, 8, b"last\n", &mut log);
        log.extend_from_slice(&[1, 0, 0]);
        log
    }

    async fn logs_body(state: &AppState, uri: &str) -> Body {
        use tower::ServiceExt;
        let req = axum::http::Request::get(uri).body(Body::empty()).unwrap();
        let resp = crate::api::router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        resp.into_body()
    }

    async fn chunks(body: Body) -> Vec<Bytes> {
        use futures::StreamExt;
        body.into_data_stream().map(|c| c.unwrap()).collect().await
    }

    #[tokio::test]
    async fn snapshot_streams_in_chunks_and_matches_whole_read() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let path = spec::log_path(&state.config.containers_dir().join(&c.id));
        fs::write(&path, big_log()).unwrap();
        let (records, _) = read_snapshot(&path, 0).unwrap();

        for query in ["", "?timestamps=true", "?stdout=false&timestamps=true", "?follow=true&stderr=false"] {
            let params = LogsParams {
                timestamps: query.contains("timestamps"),
                stdout: Some(!query.contains("stdout=false")),
                stderr: Some(!query.contains("stderr=false")),
                ..LogsParams::default()
            };
            let want = LogEncoder::new(params.options().unwrap()).encode(&records);
            let got = chunks(logs_body(&state, &format!("/v1/containers/web/logs{query}")).await).await;
            assert!(got.len() > 1, "{query}: {} chunks", got.len());
            assert!(got.concat() == want, "{query}");
        }
    }

    #[tokio::test]
    async fn snapshot_stops_at_length_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let path = spec::log_path(&state.config.containers_dir().join(&c.id));
        let mut log = big_log();
        log.truncate(log.len() - 3);
        fs::write(&path, &log).unwrap();
        let want = LogEncoder::new(LogOptions::default()).encode(&read_snapshot(&path, 0).unwrap().0);

        let body = logs_body(&state, "/v1/containers/web/logs").await;
        let mut late = Vec::new();
        logfmt::encode(Stream::Stdout, 9, b"late\n", &mut late);
        io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&path).unwrap(), &late).unwrap();
        assert!(chunks(body).await.concat() == want);
    }

    #[tokio::test]
    async fn end_offset_scan_matches_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.log");
        let check = |what: &str, len: u64| {
            for offset in [0, 1, 18, 36, len.saturating_sub(1), len, len + 100] {
                let want = read_snapshot(&path, offset).unwrap().1;
                assert_eq!(log_resume_offset(&path, offset).unwrap(), want, "{what} from {offset}");
                let mut snapshot = SnapshotReader::open(&path, offset).unwrap();
                while snapshot.next_batch().unwrap().is_some() {}
                assert_eq!(snapshot.end(), want, "{what} from {offset}");
            }
        };
        check("missing", 0);

        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"one!\n", &mut log);
        logfmt::encode(Stream::Stderr, 2, b"two!\n", &mut log);
        logfmt::encode(Stream::Stdout, 3, b"three\n", &mut log);
        let mut corrupt = log.clone();
        corrupt.extend_from_slice(&[9; 20]);
        logfmt::encode(Stream::Stdout, 4, b"after\n", &mut corrupt);
        let partial = log[..log.len() - 2].to_vec();
        for (what, data) in [("complete", log), ("partial", partial), ("corrupt", corrupt), ("big", big_log())] {
            fs::write(&path, &data).unwrap();
            check(what, data.len() as u64);
        }
    }

    #[tokio::test]
    async fn logs_without_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        created(&state).await;
        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web/logs?follow=true", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn follow_error_aborts_the_body() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"one\n", &mut log);
        log.extend_from_slice(&[9; 20]);
        fs::write(spec::log_path(&state.config.containers_dir().join(&c.id)), &log).unwrap();

        let body = logs_body(&state, "/v1/containers/web/logs?follow=true").await;
        let chunks: Vec<_> = StreamExt::collect(body.into_data_stream()).await;
        assert!(chunks.first().is_some_and(Result::is_ok), "{chunks:?}");
        assert!(chunks.last().is_some_and(Result::is_err), "{chunks:?}");
    }

    #[tokio::test]
    async fn attach_reports_a_follower_error() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"half", &mut log);
        log.extend_from_slice(&[9; 20]);
        fs::write(spec::log_path(&c.dir), &log).unwrap();
        c.update_state(|s| s.state.status = ContainerStatus::Exited).unwrap();

        let req = upgrade_request(Method::POST, "/v1/containers/web/attach?logs=true", "");
        let (_, _, body) = upgrade_call(&state, req).await;
        let got = frames(&body);
        let [Frame::Stdout(out), Frame::Stderr(err)] = &got[..] else { panic!("{got:?}") };
        assert_eq!(out, b"half");
        let text = String::from_utf8_lossy(err);
        assert!(text.starts_with("\ntug: reading the container's output failed: "), "{text:?}");
    }

    #[tokio::test]
    async fn follow_of_a_pruned_log_has_no_loss_notice() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"kept\n", &mut log);
        let cdir = state.config.containers_dir().join(&c.id);
        // The first 100 bytes of the log were pruned.
        fs::write(spec::log_path(&cdir).with_file_name(tug_runtime::logseg::segment_name(100)), &log).unwrap();
        fs::write(spec::log_path(&cdir), b"").unwrap();

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web/logs?follow=true", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(frames(&body), vec![Frame::Stdout(b"kept\n".to_vec())]);
    }

    #[test]
    fn lost_notice_passes_filters_and_takes_its_own_line() {
        let opts = LogOptions { stderr: false, timestamps: true, ..LogOptions::default() };
        let mut enc = LogEncoder::new(opts);
        enc.encode(&[Record { stream: Stream::Stdout, ts_nanos: 0, data: b"half".to_vec() }]);
        let got = frames(&enc.encode_lost(5));
        let [Frame::Stderr(data)] = &got[..] else { panic!("{got:?}") };
        let text = String::from_utf8_lossy(data);
        // A bare newline ends the unfinished line; only the notice is stamped.
        let line = text.strip_prefix('\n').unwrap_or_else(|| panic!("{text:?}"));
        assert!(line.contains("Z tug: 5 bytes of output were lost") && line.ends_with("read\n"), "{text:?}");
        assert_eq!((line.matches('Z').count(), line.matches('\n').count()), (1, 1), "{text:?}");
        // The next record is stamped, though the one before the gap ended mid-line.
        let next = frames(&enc.encode(&[Record { stream: Stream::Stdout, ts_nanos: 0, data: b"x\n".to_vec() }]));
        assert_eq!(next, vec![Frame::Stdout(b"1970-01-01T00:00:00.000000000Z x\n".to_vec())]);
    }

    #[tokio::test]
    async fn stats_on_created_is_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        created(&state).await;
        for uri in ["/v1/containers/web/stats", "/v1/containers/web/stats?stream=false"] {
            let (status, body) = call(state.clone(), Method::GET, uri, None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
            let e: ApiError = serde_json::from_slice(&body).unwrap();
            assert_eq!(e.code, ErrorCode::Conflict);
        }
    }

    #[tokio::test]
    async fn df_sums_images_and_upper_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = created(&state).await;
        let upper = state.config.containers_dir().join(&c.id).join(UPPER_DIR);
        fs::create_dir_all(upper.join("etc")).unwrap();
        fs::write(upper.join("etc/a"), b"12345").unwrap();
        fs::write(upper.join("b"), b"678").unwrap();
        std::os::unix::fs::symlink("/nonexistent/target", upper.join("link")).unwrap();
        let link_len = fs::symlink_metadata(upper.join("link")).unwrap().len();

        let (status, body) = call(state.clone(), Method::GET, "/v1/system/df", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let df: DiskUsage = serde_json::from_slice(&body).unwrap();
        assert_eq!(df.images_size, 1);
        assert_eq!(df.layers, 0);
        assert_eq!(df.containers_size, 8 + link_len);
    }

    #[test]
    fn sample_computes_cpu_and_memory() {
        let t0 = Instant::now();
        let cur = CgroupStats {
            memory_current: 1000,
            memory_inactive_file: 300,
            cpu_usage_usec: 1_500_000,
            pids_current: 3,
            ..CgroupStats::default()
        };
        let s = sample(&cur, (0, 0), t0 + Duration::from_secs(1), Some((1_000_000, t0)));
        assert!((s.cpu_percent - 50.0).abs() < 1e-9, "{}", s.cpu_percent);
        assert_eq!((s.memory_usage, s.pids, s.memory_limit), (700, 3, None));
        assert_eq!(sample(&cur, (0, 0), t0, None).cpu_percent, 0.0);
    }

    #[tokio::test]
    async fn stats_sample_includes_net_counters_from_hook() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests_with(dir.path(), Arc::new(FakeBridge));
        let c = created(&state).await;
        state.containers.resolve("web").unwrap().update_state(|s| s.state.status = ContainerStatus::Running).unwrap();
        fs::create_dir_all(state.config.cgroup_parent.join(&c.id)).unwrap();

        let (status, body) = call(state.clone(), Method::GET, "/v1/containers/web/stats?stream=false", None).await;
        assert_eq!(status, StatusCode::OK, "{body:?}");
        let s: StatsSample = serde_json::from_slice(&body).unwrap();
        assert_eq!((s.net_rx_bytes, s.net_tx_bytes), (5, 7));
    }

    // -- attach / exec / resize -------------------------------------------------------

    use std::io::{Read, Write};
    use std::os::fd::{AsFd, OwnedFd};
    use std::os::unix::net::{UnixListener, UnixStream as StdUnixStream};

    use axum::http::{HeaderMap, Request as HttpRequest};
    use http_body_util::{BodyExt, Full};
    use tower::ServiceExt;
    use tug_runtime::SetupError;
    use tug_runtime::proto;

    /// A shim stand-in: answers each framed request with `reply`'s response and descriptors.
    pub(crate) fn fake_shim(
        sock: &FsPath,
        reply: impl Fn(&proto::Request) -> (proto::Response, Vec<OwnedFd>) + Send + 'static,
    ) {
        let listener = UnixListener::bind(sock).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                'conn: loop {
                    while let Some((req, used)) = proto::decode_frame::<proto::Request>(&buf).unwrap() {
                        buf.drain(..used);
                        let (resp, fds) = reply(&req);
                        let frame = proto::encode_frame(&resp).unwrap();
                        let borrowed: Vec<_> = fds.iter().map(|f| f.as_fd()).collect();
                        proto::send_frame(conn.as_fd(), &frame, &borrowed).unwrap();
                    }
                    match conn.read(&mut chunk) {
                        Ok(0) | Err(_) => break 'conn,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
            }
        });
    }

    /// An exec socket that already holds `bytes` and then reaches EOF.
    fn exec_socket(bytes: &[u8]) -> Vec<OwnedFd> {
        let (mut a, b) = StdUnixStream::pair().unwrap();
        a.write_all(bytes).unwrap();
        vec![b.into()]
    }

    fn exec_started(bytes: Vec<u8>) -> impl Fn(&proto::Request) -> (proto::Response, Vec<OwnedFd>) + Send + 'static {
        move |req| match req {
            proto::Request::Exec { .. } => (proto::Response::ExecStarted { exec_id: 7, pid: 42 }, exec_socket(&bytes)),
            other => (proto::Response::Error { message: format!("unexpected {other:?}"), setup: None }, vec![]),
        }
    }

    /// A created container named `web`, marked running with its shim at `shim.sock`.
    async fn running(state: &AppState, tty: bool) -> Arc<Container> {
        let body = format!(r#"{{"image":"alpine:3.20","name":"web","tty":{tty},"stdin":true}}"#);
        put_image(&state.store, "docker.io/library/alpine:3.20");
        let (status, _) = create(state, &body).await;
        assert_eq!(status, StatusCode::CREATED);
        let c = state.containers.resolve("web").unwrap();
        c.update_state(|s| s.state.status = ContainerStatus::Running).unwrap();
        c
    }

    fn upgrade_request(method: Method, uri: &str, body: &str) -> HttpRequest<Full<Bytes>> {
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "tug")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, UPGRADE_PROTO)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    }

    /// Drive `req` through the router over a real HTTP/1 connection. For a `101` the bytes
    /// are everything the server streams until it closes; otherwise the response body.
    async fn upgrade_call(state: &AppState, req: HttpRequest<Full<Bytes>>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let router = crate::api::router(state.clone());
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| router.clone().oneshot(req));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server_io), svc)
                .with_upgrades()
                .await;
        });
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(client_io)).await.unwrap();
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        let resp = sender.send_request(req).await.unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        if status == StatusCode::SWITCHING_PROTOCOLS {
            let upgraded = hyper::upgrade::on(resp).await.unwrap();
            let mut io = TokioIo::new(upgraded);
            let mut data = Vec::new();
            io.read_to_end(&mut data).await.unwrap();
            (status, headers, data)
        } else {
            (status, headers, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
        }
    }

    const EXEC_BODY: &str = r#"{"cmd":["echo","hi"]}"#;

    #[tokio::test]
    async fn exec_bridges_output_and_exit_frame() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        let mut bytes = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"hi", &mut bytes);
        logfmt::encode_exit(3, &mut bytes);
        fake_shim(&spec::socket_path(&c.dir), exec_started(bytes));

        let req = upgrade_request(Method::POST, "/v1/containers/web/exec", EXEC_BODY);
        let (status, headers, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(headers.get(header::UPGRADE).unwrap(), UPGRADE_PROTO);
        assert_eq!(headers.get("X-Tug-Exec-Id").unwrap(), "7");
        assert_eq!(frames(&body), vec![Frame::Stdout(b"hi".to_vec()), Frame::Exit(3)]);
    }

    #[tokio::test]
    async fn exec_eof_without_exit_record_closes_without_exit_frame() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        let mut bytes = Vec::new();
        logfmt::encode(Stream::Stderr, 1, b"oops", &mut bytes);
        fake_shim(&spec::socket_path(&c.dir), exec_started(bytes));

        let req = upgrade_request(Method::POST, "/v1/containers/web/exec", EXEC_BODY);
        let (status, _, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(frames(&body), vec![Frame::Stderr(b"oops".to_vec())]);
    }

    #[tokio::test]
    async fn exec_detach_returns_json_and_setup_error_maps_to_exit_code_127() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        fake_shim(&spec::socket_path(&c.dir), |req| match req {
            proto::Request::Exec { spec } if spec.args[0] == "nope" => (
                proto::Response::Error { message: "exec: nope".into(), setup: Some(SetupError::not_found("nope")) },
                vec![],
            ),
            _ => (proto::Response::ExecStarted { exec_id: 9, pid: 5 }, exec_socket(b"")),
        });

        let req = upgrade_request(Method::POST, "/v1/containers/web/exec", r#"{"cmd":["nope"]}"#);
        let (status, _, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!((e.code, e.exit_code), (ErrorCode::Invalid, Some(127)));

        // Detach needs no upgrade headers.
        let (status, body) =
            call(state.clone(), Method::POST, "/v1/containers/web/exec", Some(r#"{"cmd":["sleep"],"detach":true}"#))
                .await;
        assert_eq!(status, StatusCode::CREATED, "{body:?}");
        let started: ExecStarted = serde_json::from_slice(&body).unwrap();
        assert_eq!((started.exec_id, started.pid), (9, 5));
    }

    #[tokio::test]
    async fn exec_requires_upgrade_headers() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        running(&state, false).await;
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/exec", Some(EXEC_BODY)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::Invalid);
    }

    #[tokio::test]
    async fn attach_created_container_is_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        created(&state).await;
        let req = upgrade_request(Method::POST, "/v1/containers/web/attach?logs=true", "");
        let (status, _, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body:?}");
        let e: ApiError = serde_json::from_slice(&body).unwrap();
        assert_eq!(e.code, ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn attach_exited_container_replays_log_and_exit_frame() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"old\n", &mut log);
        let offset = log.len() as u64;
        logfmt::encode(Stream::Stdout, 2, b"new\n", &mut log);
        logfmt::encode_exit(4, &mut log);
        fs::write(spec::log_path(&c.dir), &log).unwrap();
        c.update_state(|s| {
            s.state.status = ContainerStatus::Exited;
            s.state.exit_code = Some(4);
            s.log_offset = offset;
        })
        .unwrap();

        let req = upgrade_request(Method::POST, "/v1/containers/web/attach?logs=true", "");
        let (status, _, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(frames(&body), vec![Frame::Stdout(b"new\n".to_vec()), Frame::Exit(4)]);

        let req = upgrade_request(Method::POST, "/v1/containers/web/attach", "");
        let (_, _, body) = upgrade_call(&state, req).await;
        assert_eq!(frames(&body), vec![Frame::Exit(4)]);
    }

    #[tokio::test]
    async fn attach_stdin_to_just_exited_container_still_replays() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, false).await;
        let mut log = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"hi\n", &mut log);
        logfmt::encode_exit(0, &mut log);
        fs::write(spec::log_path(&c.dir), &log).unwrap();
        // The shim already recorded the exit; the daemon's monitor has not caught up yet.
        fake_shim(&spec::socket_path(&c.dir), |_| {
            (proto::Response::Error { message: RuntimeError::NotRunning.to_string(), setup: None }, vec![])
        });
        let c2 = c.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            c2.update_state(|s| {
                s.state.status = ContainerStatus::Exited;
                s.state.exit_code = Some(0);
            })
            .unwrap();
            c2.notify_exit();
        });

        let req = upgrade_request(Method::POST, "/v1/containers/web/attach?logs=true&stdin=true", "");
        let (status, _, body) = upgrade_call(&state, req).await;
        assert_eq!(status, StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(frames(&body), vec![Frame::Stdout(b"hi\n".to_vec()), Frame::Exit(0)]);
    }

    #[tokio::test]
    async fn resize_non_tty_is_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        running(&state, false).await;
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/resize?h=24&w=80", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}");
    }

    #[tokio::test]
    async fn resize_validates_dimensions_and_reaches_the_shim() {
        let dir = tempfile::tempdir().unwrap();
        let state = Daemon::for_tests(dir.path());
        let c = running(&state, true).await;
        fake_shim(&spec::socket_path(&c.dir), |req| match req {
            proto::Request::Resize { rows: 24, cols: 80 } => (proto::Response::Ok, vec![]),
            proto::Request::ResizeExec { exec_id: 1, .. } => (proto::Response::Ok, vec![]),
            _ => (proto::Response::Error { message: "no such exec".into(), setup: None }, vec![]),
        });
        for uri in ["/v1/containers/web/resize?h=0&w=80", "/v1/containers/web/resize?h=24&w=70000"] {
            let (status, _) = call(state.clone(), Method::POST, uri, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        }
        let (status, body) = call(state.clone(), Method::POST, "/v1/containers/web/resize?h=24&w=80", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body:?}");
        let (status, _) = call(state.clone(), Method::POST, "/v1/containers/web/exec/1/resize?h=5&w=5", None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(state.clone(), Method::POST, "/v1/containers/web/exec/2/resize?h=5&w=5", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
