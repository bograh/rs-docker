//! Streaming container endpoints: logs and stats.
use std::convert::Infallible;
use std::fs;
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use futures::stream;
use rsd_api::ApiError;
use rsd_api::container::StatsSample;
use rsd_api::stream::{CONTENT_TYPE, STDERR, STDOUT, encode_frame};
use rsd_api::system::DiskUsage;
use rsd_runtime::cgroup::{Cgroup, CgroupStats};
use rsd_runtime::logfmt::{self, Record, Stream};
use rsd_runtime::spec;
use serde::Deserialize;

use crate::api::{blocking, ndjson_line, ndjson_response};
use crate::container::Container;
use crate::daemon::{AppState, Daemon};
use crate::error::ApiErr;
use crate::logs::{self, LineStamper, LogFollower, LogOptions};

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
}

impl LogEncoder {
    fn new(opts: LogOptions) -> Self {
        let stamper = opts.timestamps.then(LineStamper::new);
        Self { opts, stamper }
    }

    fn encode(&mut self, records: &[Record]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stamped = Vec::new();
        for rec in records.iter().filter(|r| self.opts.wants(r.stream)) {
            let id = if rec.stream == Stream::Stdout { STDOUT } else { STDERR };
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

/// The whole log from `offset`: (records, end offset of the last complete record).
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
    let from = opts.from_offset.unwrap_or(0);
    let (records, end) = {
        let log = log.clone();
        blocking(move || read_snapshot(&log, from)).await?
    };
    let records = match opts.tail {
        Some(n) => {
            let wanted: Vec<Record> = records.into_iter().filter(|r| opts.wants(r.stream)).collect();
            logs::tail_lines(&wanted, n)
        }
        None => records,
    };
    let follow = opts.follow;
    let mut enc = LogEncoder::new(opts);
    let first = Bytes::from(enc.encode(&records));
    let head = stream::once(async move { Ok::<_, Infallible>(first) });
    if !follow {
        return Ok(framed_response(Body::from_stream(head)));
    }
    let dir = log.parent().map(FsPath::to_path_buf).unwrap_or_else(|| c.dir.clone());
    let follower = match LogFollower::open(&dir, &log, end) {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!("{}: cannot follow {}: {e}", c.short_id(), log.display());
            return Ok(framed_response(Body::from_stream(head)));
        }
    };
    let exited = c.subscribe_exit();
    let rest = stream::unfold(Some((follower, exited, enc, c)), |state| async move {
        let (mut follower, mut exited, mut enc, c) = state?;
        loop {
            let done = || !c.is_running();
            match follower.next_chunk(&mut exited, done).await {
                Ok(Some(records)) => {
                    let bytes = enc.encode(&records);
                    if !bytes.is_empty() {
                        return Some((Ok::<_, Infallible>(Bytes::from(bytes)), Some((follower, exited, enc, c))));
                    }
                }
                Ok(None) => return None,
                Err(e) => {
                    tracing::warn!("{}: following log: {e}", c.short_id());
                    return None;
                }
            }
        }
    });
    Ok(framed_response(Body::from_stream(futures::StreamExt::chain(head, rest))))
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

/// A sample from `cur`; `prev` (cpu usage µs, when) gives the CPU percentage.
fn sample(cur: &CgroupStats, at: Instant, prev: Option<(u64, Instant)>) -> StatsSample {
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
        return Ok(Json(sample(&second, Instant::now(), Some((first.cpu_usage_usec, t0)))).into_response());
    }
    let lines = stream::unfold(Some((c, path, None::<(u64, Instant)>)), |state| async move {
        let (c, path, prev) = state?;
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
        let s = sample(&cur, now, prev);
        Some((Ok::<_, Infallible>(ndjson_line(&s)), Some((c, path, Some((cur.cpu_usage_usec, now))))))
    });
    Ok(ndjson_response(Body::from_stream(lines)))
}

/// Total size of the regular files and symlinks under `path` (symlinks not followed).
/// A missing path is 0.
fn tree_size(path: &FsPath) -> io::Result<u64> {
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
        total += tree_size(&entry?.path())?;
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
    let usage = blocking(move || -> Result<DiskUsage, ApiErr> {
        let images_size = store.list_images()?.iter().map(|i| i.size).sum();
        let layers = count_entries(&store.root().join("layers"))?;
        let mut containers_size = 0;
        for upper in &uppers {
            containers_size += tree_size(upper)?;
        }
        Ok(DiskUsage { images_size, containers_size, layers })
    })
    .await?;
    Ok(Json(usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::containers::tests::{create, put_image};
    use crate::api::tests::call;
    use axum::http::{Method, StatusCode};
    use rsd_api::ErrorCode;
    use rsd_api::container::CreateResponse;
    use rsd_api::stream::{Frame, FrameDecoder};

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
        let s = sample(&cur, t0 + Duration::from_secs(1), Some((1_000_000, t0)));
        assert!((s.cpu_percent - 50.0).abs() < 1e-9, "{}", s.cpu_percent);
        assert_eq!((s.memory_usage, s.pids, s.memory_limit), (700, 3, None));
        assert_eq!(sample(&cur, t0, None).cpu_percent, 0.0);
    }
}
