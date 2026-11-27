#![allow(dead_code)]
//! In-process fake registry: serves `test/app:v1` as a multi-arch OCI index
//! (amd64 real, arm64 bogus) with two gzip layers, behind bearer-token auth.
use std::collections::HashMap;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use flate2::Compression;
use flate2::write::GzEncoder;
use rsd_image::{Digest, chain_ids};

pub const TOKEN: &str = "t0k3n";

pub struct Fixture {
    pub addr: SocketAddr,
    pub config_digest: Digest,
    pub chain_ids: Vec<Digest>,
    /// Number of authorized GET /blobs/ requests served (config + layers).
    pub blob_gets: Arc<AtomicUsize>,
}

impl Fixture {
    pub fn reference(&self, tag: &str) -> String {
        format!("{}/test/app:{tag}", self.addr)
    }
}

#[derive(Clone)]
struct Served {
    objects: Arc<HashMap<String, (String, Vec<u8>)>>,
    blob_gets: Arc<AtomicUsize>,
    realm: String,
}

pub fn layer_tar(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, data) in files {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(data.len() as u64);
        h.set_mode(0o644);
        b.append_data(&mut h, path, *data).unwrap();
    }
    b.into_inner().unwrap()
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    gzip_with(data, Compression::fast())
}

pub fn gzip_best(data: &[u8]) -> Vec<u8> {
    gzip_with(data, Compression::best())
}

fn gzip_with(data: &[u8], level: Compression) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), level);
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

/// How the fixture misbehaves for the second layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Everything is consistent.
    Ok,
    /// Serve the second layer blob with its first byte after the gzip header flipped.
    CorruptStream,
    /// Serve a valid gzip of the same tar (`gzip_best`) whose bytes differ from the blob
    /// the manifest digest describes (`gzip`, i.e. fast): decodes fine, compressed digest
    /// mismatches.
    WrongBlobDigest,
    /// The config lists a wrong diff_id for the second layer; blobs are correct.
    WrongDiffId,
    /// The manifest declares the second layer one byte smaller than the served blob.
    Oversized,
    /// Tag `v1` serves a manifest body larger than the client's 4 MiB cap.
    HugeManifest,
    /// The second layer blob is listed in the manifest but the registry returns 404 for it.
    MissingBlob,
}

/// Larger than the client's manifest cap (4 MiB).
pub const HUGE_MANIFEST_BYTES: usize = 4 * 1024 * 1024 + 1;

pub async fn serve(mode: Mode) -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let tars = [
        layer_tar(&[("etc/os-release", b"ID=test\n")]),
        layer_tar(&[("app/hello.txt", b"hello\n")]),
    ];
    let blobs: Vec<Vec<u8>> = tars.iter().map(|t| gzip(t)).collect();
    let mut diff_ids: Vec<Digest> = tars.iter().map(|t| Digest::of(t)).collect();
    if mode == Mode::WrongDiffId {
        diff_ids[1] = Digest::of(b"wrong");
    }
    let layer_digests: Vec<Digest> = blobs.iter().map(|b| Digest::of(b)).collect();
    // What is actually served for each layer.
    let mut served: Vec<Vec<u8>> = blobs.clone();
    match mode {
        Mode::CorruptStream => served[1][12] ^= 0xff, // inside the deflate stream, past the 10-byte gzip header
        Mode::WrongBlobDigest => {
            served[1] = gzip_best(&tars[1]);
            assert_ne!(served[1], blobs[1]);
        }
        _ => {}
    }
    // Declared sizes match what is served, except in `Oversized`.
    let mut sizes: Vec<usize> = served.iter().map(Vec::len).collect();
    if mode == Mode::Oversized {
        sizes[1] -= 1;
    }

    let config = serde_json::json!({
        "architecture": "amd64", "os": "linux", "created": "2026-01-01T00:00:00Z",
        "config": { "Env": ["PATH=/usr/bin:/bin"], "Cmd": ["/bin/sh"] },
        "rootfs": { "type": "layers", "diff_ids": diff_ids.iter().map(|d| d.to_string()).collect::<Vec<_>>() }
    });
    let config_bytes = serde_json::to_vec(&config).unwrap();
    let config_digest = Digest::of(&config_bytes);

    let manifest = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": { "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": config_digest.to_string(), "size": config_bytes.len() },
        "layers": sizes.iter().zip(&layer_digests).map(|(n, d)| serde_json::json!({
            "mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
            "digest": d.to_string(), "size": n })).collect::<Vec<_>>()
    });
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let manifest_digest = Digest::of(&manifest_bytes);

    let index = serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [
            { "mediaType": "application/vnd.oci.image.manifest.v1+json",
              "digest": Digest::of(b"other-arch").to_string(), "size": 1,
              "platform": { "os": "linux", "architecture": "arm64", "variant": "v8" } },
            { "mediaType": "application/vnd.oci.image.manifest.v1+json",
              "digest": manifest_digest.to_string(), "size": manifest_bytes.len(),
              "platform": { "os": "linux", "architecture": "amd64" } }
        ]
    });

    let mut objects = HashMap::new();
    let tag_body = if mode == Mode::HugeManifest {
        // Valid JSON prefix padded with whitespace; never parsed if the cap works.
        let mut b = serde_json::to_vec(&index).unwrap();
        b.resize(HUGE_MANIFEST_BYTES, b' ');
        b
    } else {
        serde_json::to_vec(&index).unwrap()
    };
    objects.insert(
        "test/app/manifests/v1".to_string(),
        ("application/vnd.oci.image.index.v1+json".to_string(), tag_body),
    );
    objects.insert(
        format!("test/app/manifests/{manifest_digest}"),
        ("application/vnd.oci.image.manifest.v1+json".to_string(), manifest_bytes),
    );
    objects.insert(format!("test/app/blobs/{config_digest}"), ("application/octet-stream".to_string(), config_bytes));
    for (i, (body, d)) in served.into_iter().zip(&layer_digests).enumerate() {
        if mode == Mode::MissingBlob && i == 1 {
            continue;
        }
        objects.insert(format!("test/app/blobs/{d}"), ("application/octet-stream".to_string(), body));
    }

    let blob_gets = Arc::new(AtomicUsize::new(0));
    let state = Served { objects: Arc::new(objects), blob_gets: blob_gets.clone(), realm: format!("http://{addr}/token") };
    let app = Router::new()
        .route("/token", get(|| async { axum::Json(serde_json::json!({ "token": TOKEN })) }))
        .route("/v2/{*path}", get(registry))
        .with_state(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    Fixture { addr, config_digest, chain_ids: chain_ids(&diff_ids), blob_gets }
}

async fn registry(State(s): State<Served>, Path(path): Path<String>, headers: HeaderMap) -> Response {
    let authed = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {TOKEN}"));
    if !authed {
        let challenge =
            format!(r#"Bearer realm="{}",service="test-registry",scope="repository:test/app:pull""#, s.realm);
        return (StatusCode::UNAUTHORIZED, [(header::WWW_AUTHENTICATE, challenge)]).into_response();
    }
    match s.objects.get(&path) {
        Some((content_type, body)) => {
            if path.contains("/blobs/") {
                s.blob_gets.fetch_add(1, Ordering::SeqCst);
            }
            ([(header::CONTENT_TYPE, content_type.clone())], body.clone()).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
