//! Pull = resolve manifest → fetch config → fetch layers in parallel, each streamed
//! HTTP → sha256 → decompress → untar into staging → atomic commit.
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bytes::{Buf, Bytes};
use futures::{StreamExt, TryStreamExt, stream};
use rsd_api::image::PullProgress;
use tempfile::TempDir;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, mpsc};

use crate::chain::chain_ids;
use crate::digest::{Digest, Hasher, HashingReader};
use crate::error::{ImageError, Result};
use crate::oci::{self, Descriptor, ImageConfigFile, ImageManifest, Manifest};
use crate::platform::Platform;
use crate::reference::Reference;
use crate::registry::{RegistryClient, read_capped};
use crate::store::{ImageRecord, LayerMeta, Store};
use crate::unpack::{self, UnpackOptions, WhiteoutKind};

/// Emit a `LayerDownloading` event at most every this many bytes.
const PROGRESS_STEP: u64 = 512 * 1024;
/// Chunks buffered between the downloader and the unpack thread.
const PIPE_DEPTH: usize = 8;
/// Largest image config blob accepted.
const MAX_CONFIG_BYTES: u64 = 16 * 1024 * 1024;
/// A layer download fails if the registry sends nothing for this long.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub type ProgressTx = mpsc::UnboundedSender<PullProgress>;

#[derive(Debug, Clone)]
pub struct PullOptions {
    pub platform: Platform,
    pub concurrency: usize,
    pub unpack: UnpackOptions,
}

impl PullOptions {
    pub fn for_host() -> Self {
        Self { platform: Platform::host(), concurrency: 4, unpack: UnpackOptions::root() }
    }
}

/// Chain ID → lock held by the one pull currently fetching that layer.
type Inflight = Arc<StdMutex<HashMap<Digest, Arc<AsyncMutex<()>>>>>;

pub struct Puller {
    store: Arc<Store>,
    client: Arc<RegistryClient>,
    opts: PullOptions,
    inflight: Inflight,
}

/// Exclusive right to fetch and commit one chain ID within this `Puller`. On drop it
/// removes the map entry if no other pull is waiting for the same layer.
struct Flight {
    inflight: Inflight,
    chain_id: Digest,
    guard: Option<OwnedMutexGuard<()>>,
}

impl Flight {
    async fn acquire(inflight: &Inflight, chain_id: &Digest) -> Self {
        let lock = lock_map(inflight).entry(chain_id.clone()).or_default().clone();
        let guard = lock.lock_owned().await;
        Self { inflight: inflight.clone(), chain_id: chain_id.clone(), guard: Some(guard) }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut map = lock_map(&self.inflight);
        if let Some(guard) = self.guard.take() {
            // The map and this guard are the only holders: nobody else is waiting.
            if Arc::strong_count(OwnedMutexGuard::mutex(&guard)) == 2 {
                map.remove(&self.chain_id);
            }
            drop(guard);
        }
    }
}

fn lock_map(inflight: &Inflight) -> std::sync::MutexGuard<'_, HashMap<Digest, Arc<AsyncMutex<()>>>> {
    // The map is valid after any panic (inserts and removes are atomic), so ignore poisoning.
    inflight.lock().unwrap_or_else(|p| p.into_inner())
}

/// Run blocking filesystem work off the async runtime.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await.map_err(|e| ImageError::Io(io::Error::other(e)))?
}

struct LayerJob {
    desc: Descriptor,
    diff_id: Digest,
    chain_id: Digest,
    parent: Option<Digest>,
}

impl Puller {
    pub fn new(store: Arc<Store>, client: Arc<RegistryClient>, opts: PullOptions) -> Self {
        Self { store, client, opts, inflight: Inflight::default() }
    }

    pub async fn pull(&self, reference: &Reference, progress: &ProgressTx) -> Result<ImageRecord> {
        let (manifest_bytes, manifest_digest, manifest) = self.resolve_manifest(reference).await?;

        let cfg_size = manifest.config.size;
        if cfg_size > MAX_CONFIG_BYTES {
            return Err(ImageError::Registry(format!(
                "config blob declares {cfg_size} bytes, more than the {MAX_CONFIG_BYTES} byte limit"
            )));
        }
        let cfg_resp = self.client.fetch_blob(reference, &manifest.config.digest).await?;
        let cfg_bytes = read_capped(cfg_resp, cfg_size).await?;
        verify(&manifest.config.digest, &Digest::of(&cfg_bytes))?;
        let config: ImageConfigFile = serde_json::from_slice(&cfg_bytes)?;
        let diff_ids = &config.rootfs.diff_ids;
        if diff_ids.len() != manifest.layers.len() {
            return Err(ImageError::Registry(format!(
                "manifest lists {} layers but config lists {} diff_ids",
                manifest.layers.len(),
                diff_ids.len()
            )));
        }
        let chains = chain_ids(diff_ids);
        let _ = progress.send(PullProgress::Resolved {
            reference: reference.to_string(),
            manifest_digest: manifest_digest.to_string(),
            layers: manifest.layers.len(),
        });

        // Collected eagerly: a lazy iterator with a borrowing closure held across the await
        // below makes the `pull` future fail rustc's `Send` check, so it could not be spawned.
        let jobs: Vec<LayerJob> = manifest
            .layers
            .iter()
            .enumerate()
            .map(|(i, desc)| LayerJob {
                desc: desc.clone(),
                diff_id: diff_ids[i].clone(),
                chain_id: chains[i].clone(),
                parent: i.checked_sub(1).map(|p| chains[p].clone()),
            })
            .collect();
        let metas: Vec<LayerMeta> = stream::iter(jobs)
            .map(|job| self.fetch_layer(reference, job, progress))
            .buffered(self.opts.concurrency.max(1))
            .try_collect()
            .await?;

        let record = ImageRecord {
            reference: reference.to_string(),
            manifest_digest,
            config_digest: manifest.config.digest.clone(),
            chain_ids: chains,
            size: metas.iter().map(|m| m.size).sum(),
            created: config.created.clone(),
        };
        let store = self.store.clone();
        let rec = record.clone();
        blocking(move || {
            store.put_blob(&cfg_bytes)?;
            store.put_blob(&manifest_bytes)?;
            store.put_image(rec)
        })
        .await?;
        let _ = progress.send(PullProgress::Done { image_id: record.config_digest.to_string() });
        Ok(record)
    }

    async fn resolve_manifest(&self, r: &Reference) -> Result<(Bytes, Digest, ImageManifest)> {
        let (mt, body, digest) = self.client.fetch_manifest(r, &r.object()).await?;
        let index = match oci::parse_manifest(&mt, &body)? {
            Manifest::Image(m) => return Ok((body, digest, m)),
            Manifest::Index(index) => index,
        };
        let desc = index
            .manifests
            .iter()
            .find(|d| d.platform.as_ref().is_some_and(|p| self.opts.platform.matches(p)))
            .ok_or_else(|| ImageError::NoMatchingPlatform(self.opts.platform.to_string()))?;
        let (mt, body, digest) = self.client.fetch_manifest(r, &desc.digest.to_string()).await?;
        match oci::parse_manifest(&mt, &body)? {
            Manifest::Image(m) => Ok((body, digest, m)),
            Manifest::Index(_) => Err(ImageError::UnsupportedMediaType("nested image index".into())),
        }
    }

    async fn fetch_layer(&self, r: &Reference, job: LayerJob, progress: &ProgressTx) -> Result<LayerMeta> {
        let label = job.desc.digest.to_string();
        // Concurrent pulls sharing a layer: the first downloads it, the others wait here and
        // then find it committed. The flight is held until the commit is on disk.
        let flight = Flight::acquire(&self.inflight, &job.chain_id).await;
        let (store, chain_id) = (self.store.clone(), job.chain_id.clone());
        let existing =
            blocking(move || Ok(store.has_layer(&chain_id).then(|| store.layer_meta(&chain_id)).transpose()?)).await?;
        if let Some(meta) = existing {
            let _ = progress.send(PullProgress::LayerExists { digest: label });
            return Ok(meta);
        }

        // The unpack thread cannot be cancelled, so it owns the staging dir for its whole
        // life: on error the dir is dropped inside the thread (after it stopped writing), on
        // success it is handed back and kept alive here until after the commit. If this
        // future is dropped mid-flight, the thread sees EOF, finishes and drops it itself.
        let store = self.store.clone();
        let tmp = blocking(move || store.temp_dir()).await?;
        let (tx, rx) = mpsc::channel::<Bytes>(PIPE_DEPTH);
        let opts = self.opts.unpack;
        let unpack_task = tokio::task::spawn_blocking(move || -> io::Result<(TempDir, Digest, u64)> {
            let staged = tmp.path().join("diff");
            std::fs::create_dir(&staged)?;
            let mut tar = HashingReader::new(unpack::decompressed(ChannelReader::new(rx))?);
            let mut on_whiteout = |p: &Path, k: WhiteoutKind| {
                if opts.overlay_whiteouts { unpack::overlay_whiteout(p, k) } else { Ok(()) }
            };
            let size = unpack::unpack_layer(&mut tar, &staged, &opts, &mut on_whiteout)?;
            // Hash the tar's trailing padding too, so the digest covers the whole stream.
            io::copy(&mut tar, &mut io::sink())?;
            Ok((tmp, tar.finish(), size))
        });

        let total = job.desc.size;
        let download = async {
            let mut body = self.client.fetch_blob(r, &job.desc.digest).await?.bytes_stream();
            let mut hasher = Hasher::new();
            let (mut current, mut reported) = (0u64, 0u64);
            let mut forwarding = true;
            loop {
                let next = tokio::time::timeout(IDLE_TIMEOUT, body.next()).await.map_err(|_| {
                    ImageError::Registry(format!("registry stalled: no data for {}s", IDLE_TIMEOUT.as_secs()))
                })?;
                let Some(chunk) = next else { break };
                let chunk = chunk?;
                hasher.update(&chunk);
                current += chunk.len() as u64;
                if current > total {
                    return Err(ImageError::Registry(format!(
                        "blob {} exceeds declared size {}",
                        job.desc.digest, total
                    )));
                }
                if current - reported >= PROGRESS_STEP {
                    reported = current;
                    let _ = progress.send(PullProgress::LayerDownloading { digest: label.clone(), current, total });
                }
                // If the unpack thread failed, keep hashing the rest of the body so a corrupt
                // blob is reported as a digest mismatch rather than as a decode error.
                if forwarding && tx.send(chunk).await.is_err() {
                    forwarding = false;
                }
            }
            if current != reported {
                let _ = progress.send(PullProgress::LayerDownloading { digest: label.clone(), current, total });
            }
            Ok::<Digest, ImageError>(hasher.finish())
        };
        let downloaded = download.await;
        drop(tx); // EOF for the unpack thread; must happen before awaiting it
        let (staging, unpacked) = match unpack_task.await.map_err(io::Error::other).and_then(|r| r) {
            Ok((tmp, diff_id, size)) => {
                let staged = tmp.path().join("diff");
                (Some(tmp), Ok((staged, diff_id, size)))
            }
            Err(e) => (None, Err(e)),
        };
        // Commit (rename + syncfs) off the async runtime. The staging dir is dropped there too:
        // after a failed verification it holds a whole unpacked layer. The flight moves in so
        // the layer stays locked until committed even if this future is dropped.
        let store = self.store.clone();
        let meta = blocking(move || {
            let committed = verify_and_commit(&store, job, downloaded, unpacked);
            drop(staging);
            drop(flight);
            committed
        })
        .await?;
        let _ = progress.send(PullProgress::LayerDone { digest: label });
        Ok(meta)
    }
}

fn verify_and_commit(
    store: &Store,
    job: LayerJob,
    downloaded: Result<Digest>,
    unpacked: io::Result<(PathBuf, Digest, u64)>,
) -> Result<LayerMeta> {
    // Precedence: download error, compressed digest, unpack error, diff_id.
    verify(&job.desc.digest, &downloaded?)?;
    let (staged, diff_id, size) = unpacked?;
    verify(&job.diff_id, &diff_id)?;
    let meta = LayerMeta { chain_id: job.chain_id, diff_id, parent: job.parent, size };
    store.commit_layer(&staged, &meta)?;
    Ok(meta)
}

fn verify(expected: &Digest, actual: &Digest) -> Result<()> {
    if expected == actual {
        Ok(())
    } else {
        Err(ImageError::DigestMismatch { expected: expected.to_string(), actual: actual.to_string() })
    }
}

/// Adapts an async chunk channel into a blocking `Read` for the unpack thread.
struct ChannelReader {
    rx: mpsc::Receiver<Bytes>,
    buf: Bytes,
}

impl ChannelReader {
    fn new(rx: mpsc::Receiver<Bytes>) -> Self {
        Self { rx, buf: Bytes::new() }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.buf.is_empty() {
            match self.rx.blocking_recv() {
                Some(b) => self.buf = b,
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len());
        out[..n].copy_from_slice(&self.buf[..n]);
        self.buf.advance(n);
        Ok(n)
    }
}
