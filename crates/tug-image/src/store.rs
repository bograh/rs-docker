//! On-disk content store. Layout under `root`:
//! `blobs/sha256/<hex>`, `layers/<chain-hex>/{diff/,meta.json}`, `images/index.json`, `tmp/`,
//! `lock`.
//!
//! One process owns a store at a time: `open` takes an exclusive `flock` on `<root>/lock`.
//! Within that process the image index is guarded by a mutex held across every
//! load→modify→save, and layer commits by another, so pulls and builds may commit the same
//! chain ID at the same time (the second is a no-op). Callers must keep `gc` from racing
//! pulls and builds whose layers are committed but whose image is not recorded yet.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::digest::Digest;
use crate::error::{ImageError, Result};
use crate::reference::Reference;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerMeta {
    pub chain_id: Digest,
    pub diff_id: Digest,
    pub parent: Option<Digest>,
    pub size: u64,
}

/// What a pull produces: one image under one reference. Input to `Store::put_image`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRecord {
    /// Canonical reference, e.g. `docker.io/library/alpine:3.20`.
    pub reference: String,
    pub manifest_digest: Digest,
    /// The image ID.
    pub config_digest: Digest,
    /// Layer chain IDs, bottom to top.
    pub chain_ids: Vec<Digest>,
    pub size: u64,
    pub created: Option<String>,
}

/// What a build produces: an image with no manifest. Input to `Store::put_built_image`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltImage {
    /// The image ID.
    pub config_digest: Digest,
    /// Layer chain IDs, bottom to top.
    pub chain_ids: Vec<Digest>,
    pub size: u64,
    pub created: Option<String>,
}

/// An image in the store, keyed by its ID (the config digest).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub id: Digest,
    /// Canonical references pointing at this image, sorted. Empty means dangling.
    pub repo_tags: Vec<String>,
    /// The pulled manifest; `None` for a built image (it has none until a push).
    #[serde(default)]
    pub manifest_digest: Option<Digest>,
    /// Layer chain IDs, bottom to top.
    pub chain_ids: Vec<Digest>,
    pub size: u64,
    pub created: Option<String>,
}

/// Result of `Store::remove_image`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// Tags removed, sorted.
    pub untagged: Vec<String>,
    /// The image ID, if the image itself was deleted (its layers stay until `gc`).
    pub deleted: Option<Digest>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub layers_removed: Vec<Digest>,
    pub blobs_removed: Vec<Digest>,
    pub bytes_freed: u64,
}

pub struct Store {
    root: PathBuf,
    /// Held across every index load→modify→save.
    index_lock: Mutex<()>,
    /// Held across a layer's has_layer check, rename and meta write.
    commit_lock: Mutex<()>,
    /// Holds the exclusive `flock` on `<root>/lock` for the store's lifetime.
    _lock_file: fs::File,
}

const INDEX_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexEntry {
    /// `None` for a built image. Indexes written before built images always have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_digest: Option<Digest>,
    config_digest: Digest,
    chain_ids: Vec<Digest>,
    size: u64,
    created: Option<String>,
}

/// `images/index.json`, version 2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Index {
    version: u32,
    /// Config digest hex → image.
    images: BTreeMap<String, IndexEntry>,
    /// Canonical reference → config digest hex.
    tags: BTreeMap<String, String>,
}

impl Default for Index {
    fn default() -> Self {
        Self { version: INDEX_VERSION, images: BTreeMap::new(), tags: BTreeMap::new() }
    }
}

impl Index {
    fn insert(&mut self, rec: ImageRecord) {
        let key = rec.config_digest.hex().to_string();
        self.tags.insert(rec.reference, key.clone());
        self.images.insert(
            key,
            IndexEntry {
                manifest_digest: Some(rec.manifest_digest),
                config_digest: rec.config_digest,
                chain_ids: rec.chain_ids,
                size: rec.size,
                created: rec.created,
            },
        );
    }

    fn tags_of(&self, key: &str) -> Vec<String> {
        self.tags.iter().filter(|(_, v)| v.as_str() == key).map(|(t, _)| t.clone()).collect()
    }

    fn image(&self, key: &str, e: &IndexEntry) -> Image {
        Image {
            id: e.config_digest.clone(),
            repo_tags: self.tags_of(key),
            manifest_digest: e.manifest_digest.clone(),
            chain_ids: e.chain_ids.clone(),
            size: e.size,
            created: e.created.clone(),
        }
    }

    /// Parse either the v2 shape or the v1 shape (reference → `ImageRecord`), migrating v1.
    fn parse(bytes: &[u8]) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        if value.get("version").is_some() {
            let idx: Index = serde_json::from_value(value)?;
            if idx.version != INDEX_VERSION {
                return Err(ImageError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsupported image index version {}", idx.version),
                )));
            }
            return Ok(idx);
        }
        let v1: BTreeMap<String, ImageRecord> = serde_json::from_value(value)?;
        let mut idx = Index::default();
        for rec in v1.into_values() {
            idx.insert(rec);
        }
        Ok(idx)
    }
}

/// How `lookup` matched a name.
enum Match {
    Tag(String),
    Id,
}

impl Store {
    /// Open (creating if needed) the store at `root`, take the exclusive store lock, delete
    /// everything left in `tmp/` by crashed or cancelled pulls, and remove stray `.tmp*`
    /// files left by interrupted atomic writes in `images/` and `blobs/sha256/`.
    ///
    /// Fails with `StoreLocked` if another `Store` (in this or another process) holds the
    /// root.
    ///
    /// The root, `layers/` and `tmp/` are forced to mode 0700: unpacked layers hold setuid
    /// binaries and private files that must not be reachable by other local users.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)?;
        }
        private_dir(&root)?;
        let lock_file = lock_store(&root.join("lock"))?;
        private_dir(&root.join("layers"))?;
        private_dir(&root.join("tmp"))?;
        for d in ["blobs/sha256", "images"] {
            fs::create_dir_all(root.join(d))?;
        }
        for entry in fs::read_dir(root.join("tmp"))? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        for d in ["images", "blobs/sha256"] {
            for entry in fs::read_dir(root.join(d))? {
                let entry = entry?;
                if entry.file_name().to_string_lossy().starts_with(".tmp") && entry.file_type()?.is_file() {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(Self { root, index_lock: Mutex::new(()), commit_lock: Mutex::new(()), _lock_file: lock_file })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn blob_path(&self, d: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(d.hex())
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("images/index.json")
    }

    fn layer_root(&self, chain_id: &Digest) -> PathBuf {
        self.root.join("layers").join(chain_id.hex())
    }

    pub fn layer_dir(&self, chain_id: &Digest) -> PathBuf {
        self.layer_root(chain_id).join("diff")
    }

    fn layer_meta_path(&self, chain_id: &Digest) -> PathBuf {
        self.layer_root(chain_id).join("meta.json")
    }

    pub fn put_blob(&self, data: &[u8]) -> Result<Digest> {
        let d = Digest::of(data);
        let p = self.blob_path(&d);
        if !p.exists() {
            write_atomic(&p, data)?;
        }
        Ok(d)
    }

    pub fn get_blob(&self, d: &Digest) -> Result<Vec<u8>> {
        fs::read(self.blob_path(d)).map_err(|e| not_found_or(e, d.to_string()))
    }

    /// A scratch directory on the same filesystem as `layers/`, so commits are a rename.
    pub fn temp_dir(&self) -> Result<tempfile::TempDir> {
        Ok(tempfile::Builder::new().prefix("pull-").tempdir_in(self.root.join("tmp"))?)
    }

    /// A layer exists once its meta.json is written (written last by `commit_layer`).
    pub fn has_layer(&self, chain_id: &Digest) -> bool {
        self.layer_meta_path(chain_id).exists()
    }

    pub fn layer_meta(&self, chain_id: &Digest) -> Result<LayerMeta> {
        let bytes = fs::read(self.layer_meta_path(chain_id)).map_err(|e| not_found_or(e, chain_id.to_string()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Move a fully unpacked directory into the store under `meta.chain_id`.
    ///
    /// Safe to call concurrently for the same chain ID: the first commit wins and the others
    /// return `Ok` without touching the store, leaving their `staged` dir to the caller.
    pub fn commit_layer(&self, staged: &Path, meta: &LayerMeta) -> Result<()> {
        self.commit_layer_inner(staged, meta, true)
    }

    /// `commit_layer` for a caller that has already flushed `staged`'s filesystem (`syncfs`)
    /// after its last write, so the commit doesn't flush it again.
    pub fn commit_layer_synced(&self, staged: &Path, meta: &LayerMeta) -> Result<()> {
        self.commit_layer_inner(staged, meta, false)
    }

    fn commit_layer_inner(&self, staged: &Path, meta: &LayerMeta, sync: bool) -> Result<()> {
        if self.has_layer(&meta.chain_id) {
            return Ok(());
        }
        // meta.json marks the layer as complete, so the unpacked contents must be on disk
        // before it is. syncfs flushes the whole filesystem in one call; it runs outside the
        // lock because it can be slow.
        if sync {
            nix::unistd::syncfs(fs::File::open(staged)?).map_err(io::Error::from)?;
        }

        let _g = self.commit_lock.lock().unwrap_or_else(|p| p.into_inner());
        if self.has_layer(&meta.chain_id) {
            return Ok(());
        }
        let layer_root = self.layer_root(&meta.chain_id);
        if layer_root.exists() {
            // Left over from a crash between rename and meta write.
            fs::remove_dir_all(&layer_root)?;
        }
        fs::create_dir_all(&layer_root)?;
        fs::File::open(self.root.join("layers"))?.sync_all()?;
        fs::rename(staged, layer_root.join("diff"))?;
        // Make the rename durable before meta.json names the layer complete.
        fs::File::open(&layer_root)?.sync_all()?;
        write_atomic(&self.layer_meta_path(&meta.chain_id), &serde_json::to_vec_pretty(meta)?)?;
        Ok(())
    }

    fn lock_index(&self) -> MutexGuard<'_, ()> {
        // The guarded value is `()`, so a poisoned lock carries no broken invariant.
        self.index_lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Callers hold `lock_index` when they go on to modify and save.
    fn load_index(&self) -> Result<Index> {
        match fs::read(self.index_path()) {
            Ok(b) => Index::parse(&b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Index::default()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_index(&self, idx: &Index) -> Result<()> {
        Ok(write_atomic(&self.index_path(), &serde_json::to_vec_pretty(idx)?)?)
    }

    /// Record `rec.config_digest` as an image and point `rec.reference` at it. An image that
    /// loses its last tag this way stays in the store as dangling.
    pub fn put_image(&self, rec: ImageRecord) -> Result<()> {
        let _g = self.lock_index();
        let mut idx = self.load_index()?;
        idx.insert(rec);
        self.save_index(&idx)
    }

    /// Record a built image and point each of `tags` (canonical references) at it. An
    /// existing entry for the same ID is left as it is, so its manifest digest is kept. With
    /// no tags the image is dangling from the start; an image that loses its last tag to
    /// this image becomes dangling.
    ///
    /// The caller must hold the daemon's image gate (shared) from storing the config blob
    /// through this call, or a concurrent `gc` may delete the blob or unleased layers.
    pub fn put_built_image(&self, img: BuiltImage, tags: &[String]) -> Result<()> {
        let _g = self.lock_index();
        let mut idx = self.load_index()?;
        let key = img.config_digest.hex().to_string();
        idx.images.entry(key.clone()).or_insert_with(|| IndexEntry {
            manifest_digest: None,
            config_digest: img.config_digest,
            chain_ids: img.chain_ids,
            size: img.size,
            created: img.created,
        });
        for t in tags {
            idx.tags.insert(t.clone(), key.clone());
        }
        self.save_index(&idx)
    }

    pub fn list_images(&self) -> Result<Vec<Image>> {
        let idx = {
            let _g = self.lock_index();
            self.load_index()?
        };
        Ok(idx.images.iter().map(|(k, e)| idx.image(k, e)).collect())
    }

    /// Look up by reference (`alpine`, `docker.io/library/alpine:latest`) or by image ID
    /// / unique ID prefix of at least 4 hex chars (`sha256:ab12…`, `ab12…`).
    pub fn get_image(&self, name: &str) -> Result<Image> {
        let idx = {
            let _g = self.lock_index();
            self.load_index()?
        };
        let (key, _) = lookup(&idx, name)?;
        let entry = idx.images.get(&key).ok_or_else(|| ImageError::NotFound(name.to_string()))?;
        Ok(idx.image(&key, entry))
    }

    /// By reference: removes that one tag, and deletes the image if it was its last tag.
    /// By ID: removes every tag and the image. Layers and blobs stay until `gc`.
    pub fn remove_image(&self, name: &str) -> Result<RemoveOutcome> {
        let _g = self.lock_index();
        let mut idx = self.load_index()?;
        let (key, how) = lookup(&idx, name)?;
        let untagged = match how {
            Match::Tag(tag) => {
                idx.tags.remove(&tag);
                vec![tag]
            }
            Match::Id => {
                let tags = idx.tags_of(&key);
                for t in &tags {
                    idx.tags.remove(t);
                }
                tags
            }
        };
        let deleted =
            if idx.tags.values().any(|v| *v == key) { None } else { idx.images.remove(&key).map(|e| e.config_digest) };
        self.save_index(&idx)?;
        Ok(RemoveOutcome { untagged, deleted })
    }

    /// Delete every untagged image from the index and return their IDs. Does not run `gc`.
    pub fn prune_dangling(&self) -> Result<Vec<Digest>> {
        let _g = self.lock_index();
        let mut idx = self.load_index()?;
        let tagged: HashSet<&String> = idx.tags.values().collect();
        let dangling: Vec<String> = idx.images.keys().filter(|k| !tagged.contains(k)).cloned().collect();
        let removed: Vec<Digest> =
            dangling.iter().filter_map(|k| idx.images.remove(k)).map(|e| e.config_digest).collect();
        if !removed.is_empty() {
            self.save_index(&idx)?;
        }
        Ok(removed)
    }

    /// Delete layers and blobs not referenced by any image nor listed in `in_use`.
    ///
    /// `in_use` must contain the *complete* chain (every chain ID from bottom to top) of each
    /// layer stack still needed by containers: overlayfs needs every lower layer, and `gc`
    /// does not follow `LayerMeta.parent`. Callers (the daemon) pass each container's full
    /// image `chain_ids`.
    pub fn gc(&self, in_use: &HashSet<Digest>) -> Result<GcReport> {
        // Held for the whole sweep so no image can be recorded against a layer being deleted.
        let _g = self.lock_index();
        let idx = self.load_index()?;
        let mut keep_layers = in_use.clone();
        let mut keep_blobs = HashSet::new();
        for r in idx.images.values() {
            keep_layers.extend(r.chain_ids.iter().cloned());
            keep_blobs.extend(r.manifest_digest.iter().cloned());
            keep_blobs.insert(r.config_digest.clone());
        }

        let mut report = GcReport::default();
        for entry in fs::read_dir(self.root.join("layers"))? {
            let entry = entry?;
            let Ok(id) = Digest::from_hex(&entry.file_name().to_string_lossy()) else { continue };
            if keep_layers.contains(&id) {
                continue;
            }
            let size = self.layer_meta(&id).map(|m| m.size).unwrap_or(0);
            fs::remove_dir_all(entry.path())?;
            report.bytes_freed += size;
            report.layers_removed.push(id);
        }
        for entry in fs::read_dir(self.root.join("blobs/sha256"))? {
            let entry = entry?;
            let Ok(id) = Digest::from_hex(&entry.file_name().to_string_lossy()) else { continue };
            if keep_blobs.contains(&id) {
                continue;
            }
            report.bytes_freed += entry.metadata()?.len();
            fs::remove_file(entry.path())?;
            report.blobs_removed.push(id);
        }
        report.layers_removed.sort();
        report.blobs_removed.sort();
        Ok(report)
    }
}

/// Resolve `name` to an image key: exact tag, normalized tag, then unique ID prefix.
fn lookup(idx: &Index, name: &str) -> Result<(String, Match)> {
    if let Some(k) = idx.tags.get(name) {
        return Ok((k.clone(), Match::Tag(name.to_string())));
    }
    if let Ok(parsed) = Reference::parse(name) {
        let canonical = parsed.to_string();
        if let Some(k) = idx.tags.get(&canonical) {
            return Ok((k.clone(), Match::Tag(canonical)));
        }
    }
    let prefix = name.strip_prefix("sha256:").unwrap_or(name).to_ascii_lowercase();
    if prefix.len() >= 4 && prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hits: BTreeSet<&String> = idx.images.keys().filter(|k| k.starts_with(&prefix)).collect();
        let mut it = hits.into_iter();
        match (it.next(), it.next()) {
            (None, _) => {}
            (Some(k), None) => return Ok((k.clone(), Match::Id)),
            (Some(_), Some(_)) => return Err(ImageError::Ambiguous(name.to_string())),
        }
    }
    Err(ImageError::NotFound(name.to_string()))
}

/// Open `path` (0600, close-on-exec) and take a non-blocking exclusive `flock` on it.
fn lock_store(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC)
        .open(path)?;
    // SAFETY: `file` owns a valid open descriptor for the duration of the call; flock does
    // not touch memory.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = io::Error::last_os_error();
        return Err(if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            ImageError::StoreLocked(path.to_path_buf())
        } else {
            err.into()
        });
    }
    Ok(file)
}

fn not_found_or(e: io::Error, what: String) -> ImageError {
    if e.kind() == io::ErrorKind::NotFound { ImageError::NotFound(what) } else { e.into() }
}

/// Create `path` (non-recursively) with mode 0700, or tighten it to 0700 if it exists.
fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("path has no parent"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    // Make the rename itself durable.
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path()).unwrap();
        (dir, s)
    }

    fn hexd(c: char) -> Digest {
        Digest::from_hex(&c.to_string().repeat(64)).unwrap()
    }

    fn record(reference: &str, config: Digest, chains: Vec<Digest>) -> ImageRecord {
        ImageRecord {
            reference: reference.into(),
            manifest_digest: Digest::of(reference.as_bytes()),
            config_digest: config,
            chain_ids: chains,
            size: 10,
            created: None,
        }
    }

    fn add_layer(s: &Store, chain: &Digest, size: u64) {
        let tmp = s.temp_dir().unwrap();
        let staged = tmp.path().join("diff");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("f"), b"x").unwrap();
        let meta = LayerMeta { chain_id: chain.clone(), diff_id: chain.clone(), parent: None, size };
        s.commit_layer(&staged, &meta).unwrap();
    }

    #[test]
    fn blob_roundtrip_and_missing() {
        let (_d, s) = store();
        let dg = s.put_blob(b"{}").unwrap();
        assert_eq!(dg, Digest::of(b"{}"));
        assert_eq!(s.get_blob(&dg).unwrap(), b"{}");
        assert!(matches!(s.get_blob(&hexd('f')), Err(ImageError::NotFound(_))));
    }

    #[test]
    fn commit_layer_moves_dir_and_is_idempotent() {
        let (_d, s) = store();
        let chain = hexd('a');
        assert!(!s.has_layer(&chain));
        add_layer(&s, &chain, 1);
        assert!(s.has_layer(&chain));
        assert_eq!(fs::read(s.layer_dir(&chain).join("f")).unwrap(), b"x");
        assert_eq!(s.layer_meta(&chain).unwrap().size, 1);
        add_layer(&s, &chain, 1); // second commit is a no-op
        assert_eq!(fs::read_dir(s.root().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn get_image_by_reference_short_name_and_id_prefix() {
        let (_d, s) = store();
        let cfg = Digest::of(b"cfg");
        s.put_image(record("docker.io/library/alpine:3.20", cfg.clone(), vec![])).unwrap();
        assert_eq!(s.get_image("docker.io/library/alpine:3.20").unwrap().id, cfg);
        assert_eq!(s.get_image("alpine:3.20").unwrap().id, cfg);
        assert_eq!(s.get_image(&cfg.hex()[..8]).unwrap().id, cfg);
        assert_eq!(s.get_image(&format!("sha256:{}", &cfg.hex()[..8])).unwrap().id, cfg);
        assert_eq!(s.get_image(&cfg.hex()[..8].to_uppercase()).unwrap().id, cfg);
        assert_eq!(s.get_image("alpine:3.20").unwrap().repo_tags, vec!["docker.io/library/alpine:3.20".to_string()]);
        assert!(matches!(s.get_image("alpine:latest"), Err(ImageError::NotFound(_))));
        assert_eq!(s.list_images().unwrap().len(), 1);
    }

    #[test]
    fn ambiguous_id_prefix() {
        let (_d, s) = store();
        let a = Digest::from_hex(&format!("{}1", "a".repeat(63))).unwrap();
        let b = Digest::from_hex(&format!("{}2", "a".repeat(63))).unwrap();
        s.put_image(record("docker.io/library/x:1", a.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/y:1", b, vec![])).unwrap();
        assert!(matches!(s.get_image("aaaa"), Err(ImageError::Ambiguous(_))));
        assert_eq!(s.get_image(&a.hex()[..64]).unwrap().id, a);
    }

    #[test]
    fn remove_by_tag_vs_by_id() {
        let (_d, s) = store();
        let cfg = Digest::of(b"cfg");
        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/a:2", cfg.clone(), vec![])).unwrap();
        let out = s.remove_image("a:1").unwrap();
        assert_eq!(out, RemoveOutcome { untagged: vec!["docker.io/library/a:1".into()], deleted: None });
        assert_eq!(s.list_images().unwrap().len(), 1);

        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        let out = s.remove_image(cfg.hex()).unwrap();
        assert_eq!(out.untagged.len(), 2);
        assert_eq!(out.deleted, Some(cfg));
        assert!(s.list_images().unwrap().is_empty());
    }

    #[test]
    fn index_v1_is_migrated_on_load() {
        let (d, s) = store();
        let cfg = Digest::of(b"cfg");
        let v1 = BTreeMap::from([
            ("docker.io/library/a:1".to_string(), record("docker.io/library/a:1", cfg.clone(), vec![hexd('1')])),
            ("docker.io/library/a:2".to_string(), record("docker.io/library/a:2", cfg.clone(), vec![hexd('1')])),
        ]);
        fs::write(d.path().join("images/index.json"), serde_json::to_vec(&v1).unwrap()).unwrap();

        let images = s.list_images().unwrap();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].id, cfg);
        assert_eq!(images[0].repo_tags, vec!["docker.io/library/a:1".to_string(), "docker.io/library/a:2".to_string()]);
        assert_eq!(images[0].chain_ids, vec![hexd('1')]);

        // The next save writes v2.
        s.put_image(record("docker.io/library/b:1", cfg, vec![hexd('1')])).unwrap();
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(d.path().join("images/index.json")).unwrap()).unwrap();
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["tags"].as_object().unwrap().len(), 3);
    }

    #[test]
    fn retag_leaves_dangling_image() {
        let (_d, s) = store();
        let (old, new) = (Digest::of(b"old"), Digest::of(b"new"));
        s.put_image(record("docker.io/library/a:1", old.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/a:1", new.clone(), vec![])).unwrap();

        let images = s.list_images().unwrap();
        assert_eq!(images.len(), 2);
        let old_img = images.iter().find(|i| i.id == old).unwrap();
        assert!(old_img.repo_tags.is_empty());
        assert_eq!(s.get_image("a:1").unwrap().id, new);

        assert_eq!(s.prune_dangling().unwrap(), vec![old]);
        assert_eq!(s.list_images().unwrap().len(), 1);
        assert!(s.prune_dangling().unwrap().is_empty());
    }

    #[test]
    fn remove_by_tag_keeps_other_tags_then_deletes_last() {
        let (_d, s) = store();
        let cfg = Digest::of(b"cfg");
        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/a:2", cfg.clone(), vec![])).unwrap();

        let out = s.remove_image("docker.io/library/a:1").unwrap();
        assert_eq!(out.deleted, None);
        assert_eq!(s.get_image(cfg.hex()).unwrap().repo_tags, vec!["docker.io/library/a:2".to_string()]);

        let out = s.remove_image("a:2").unwrap();
        assert_eq!(out, RemoveOutcome { untagged: vec!["docker.io/library/a:2".into()], deleted: Some(cfg.clone()) });
        assert!(matches!(s.get_image(cfg.hex()), Err(ImageError::NotFound(_))));
    }

    #[test]
    fn remove_by_id_removes_all_tags() {
        let (_d, s) = store();
        let (cfg, other) = (Digest::of(b"cfg"), Digest::of(b"other"));
        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/b:1", cfg.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/c:1", other.clone(), vec![])).unwrap();

        let out = s.remove_image(&format!("sha256:{}", &cfg.hex()[..12])).unwrap();
        assert_eq!(out.untagged, vec!["docker.io/library/a:1".to_string(), "docker.io/library/b:1".to_string()]);
        assert_eq!(out.deleted, Some(cfg));
        let left = s.list_images().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, other);
    }

    #[test]
    fn open_twice_is_store_locked() {
        let (d, s) = store();
        assert!(matches!(Store::open(d.path()), Err(ImageError::StoreLocked(_))));
        drop(s);
        Store::open(d.path()).unwrap();
    }

    #[test]
    fn open_sweeps_stray_tmp_files() {
        let (d, s) = store();
        drop(s);
        let strays = [d.path().join("images/.tmpAbC123"), d.path().join("blobs/sha256/.tmpXyZ789")];
        for p in &strays {
            fs::write(p, b"partial").unwrap();
        }
        let keep = d.path().join("images/index.json");
        fs::write(&keep, br#"{"version":2,"images":{},"tags":{}}"#).unwrap();

        let _s = Store::open(d.path()).unwrap();
        for p in &strays {
            assert!(!p.exists(), "{} should be swept", p.display());
        }
        assert!(keep.exists());
    }

    #[test]
    fn gc_removes_unreferenced_but_keeps_images_and_in_use() {
        let (_d, s) = store();
        let (kept, used, orphan) = (hexd('1'), hexd('2'), hexd('3'));
        for (c, size) in [(&kept, 1), (&used, 2), (&orphan, 3)] {
            add_layer(&s, c, size);
        }
        let cfg = s.put_blob(b"config").unwrap();
        let stray = s.put_blob(b"stray").unwrap();
        let mut rec = record("docker.io/library/a:1", cfg.clone(), vec![kept.clone()]);
        rec.manifest_digest = s.put_blob(b"manifest").unwrap();
        s.put_image(rec).unwrap();

        let report = s.gc(&HashSet::from([used.clone()])).unwrap();
        assert_eq!(report.layers_removed, vec![orphan.clone()]);
        assert_eq!(report.blobs_removed, vec![stray.clone()]);
        assert_eq!(report.bytes_freed, 3 + 5);
        assert!(s.has_layer(&kept) && s.has_layer(&used) && !s.has_layer(&orphan));
        assert!(s.get_blob(&cfg).is_ok());
    }

    #[test]
    fn open_clears_stale_tmp_entries() {
        let (d, s) = store();
        let stale = s.root().join("tmp/pull-stale");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("x"), b"partial").unwrap();
        fs::write(s.root().join("tmp/loose-file"), b"y").unwrap();
        drop(s);

        let s = Store::open(d.path()).unwrap();
        assert_eq!(fs::read_dir(s.root().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn open_restricts_root_layers_and_tmp_to_owner() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        // Pre-existing world-readable dirs must be tightened too.
        fs::create_dir_all(root.join("layers")).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(root.join("layers"), fs::Permissions::from_mode(0o755)).unwrap();
        let s = Store::open(&root).unwrap();
        for d in ["", "layers", "tmp"] {
            let mode = fs::metadata(s.root().join(d)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{d:?} has mode {mode:o}");
        }
    }

    fn built(config: Digest, chains: Vec<Digest>) -> BuiltImage {
        BuiltImage { config_digest: config, chain_ids: chains, size: 7, created: Some("2026-12-31T00:00:00Z".into()) }
    }

    #[test]
    fn index_from_before_built_images_loads_with_manifest_digests() {
        let (d, s) = store();
        let (cfg, man) = (hexd('c'), hexd('d'));
        let old = format!(
            r#"{{"version":2,
                "images":{{"{c}":{{"manifest_digest":"{man}","config_digest":"{cfg}",
                                   "chain_ids":["{l}"],"size":5,"created":null}}}},
                "tags":{{"docker.io/library/a:1":"{c}"}}}}"#,
            c = cfg.hex(),
            l = hexd('1'),
        );
        fs::write(d.path().join("images/index.json"), old).unwrap();
        let img = s.get_image("a:1").unwrap();
        assert_eq!(img.manifest_digest, Some(man.clone()));
        assert_eq!(img.chain_ids, vec![hexd('1')]);

        // A save keeps the digest on disk.
        s.put_built_image(built(hexd('e'), vec![]), &[]).unwrap();
        assert_eq!(s.get_image("a:1").unwrap().manifest_digest, Some(man));
    }

    #[test]
    fn built_image_without_tags_is_dangling_and_prunable() {
        let (_d, s) = store();
        let id = Digest::of(b"built");
        s.put_built_image(built(id.clone(), vec![hexd('1')]), &[]).unwrap();
        let img = s.get_image(id.hex()).unwrap();
        assert!(img.repo_tags.is_empty());
        assert_eq!(img.manifest_digest, None);
        assert_eq!((img.size, img.created.as_deref()), (7, Some("2026-12-31T00:00:00Z")));
        let inspect = serde_json::to_value(&img).unwrap();
        assert!(inspect["manifest_digest"].is_null());
        assert_eq!(s.prune_dangling().unwrap(), vec![id]);
        assert!(s.list_images().unwrap().is_empty());
    }

    #[test]
    fn built_image_takes_tags_from_previous_holder() {
        let (_d, s) = store();
        let old = Digest::of(b"old");
        s.put_image(record("docker.io/library/app:1", old.clone(), vec![])).unwrap();
        let id = Digest::of(b"built");
        let tags = ["docker.io/library/app:1".to_string(), "docker.io/library/app:2".to_string()];
        s.put_built_image(built(id.clone(), vec![]), &tags).unwrap();

        assert_eq!(s.get_image(id.hex()).unwrap().repo_tags, tags.to_vec());
        assert!(s.get_image(old.hex()).unwrap().repo_tags.is_empty());
        assert_eq!(s.prune_dangling().unwrap(), vec![old]);
    }

    #[test]
    fn built_image_on_existing_id_adds_tags_and_keeps_manifest() {
        let (_d, s) = store();
        let cfg = Digest::of(b"base");
        let rec = record("docker.io/library/base:1", cfg.clone(), vec![hexd('1')]);
        let man = rec.manifest_digest.clone();
        s.put_image(rec).unwrap();
        s.put_built_image(built(cfg.clone(), vec![hexd('2')]), &["docker.io/library/mine:latest".into()]).unwrap();

        let img = s.get_image("mine").unwrap();
        assert_eq!(img.id, cfg);
        assert_eq!(img.manifest_digest, Some(man));
        assert_eq!(img.chain_ids, vec![hexd('1')]);
        assert_eq!(img.size, 10);
        assert_eq!(img.repo_tags.len(), 2);
    }

    #[test]
    fn gc_keeps_a_built_images_config_blob() {
        let (_d, s) = store();
        let layer = hexd('1');
        add_layer(&s, &layer, 1);
        let cfg = s.put_blob(b"built config").unwrap();
        let stray = s.put_blob(b"stray").unwrap();
        s.put_built_image(built(cfg.clone(), vec![layer.clone()]), &["docker.io/library/b:1".into()]).unwrap();

        let report = s.gc(&HashSet::new()).unwrap();
        assert_eq!(report.blobs_removed, vec![stray]);
        assert!(report.layers_removed.is_empty());
        assert!(s.get_blob(&cfg).is_ok() && s.has_layer(&layer));
    }

    #[test]
    fn concurrent_commits_of_one_chain_both_succeed() {
        let (_d, s) = store();
        let chain = hexd('9');
        let meta = LayerMeta { chain_id: chain.clone(), diff_id: chain.clone(), parent: None, size: 1 };
        let tmps: Vec<_> = (0..2).map(|_| s.temp_dir().unwrap()).collect();
        let staged: Vec<PathBuf> = tmps
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let p = t.path().join("diff");
                fs::create_dir(&p).unwrap();
                fs::write(p.join("who"), i.to_string()).unwrap();
                p
            })
            .collect();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|sc| {
            let handles: Vec<_> = staged
                .iter()
                .map(|p| {
                    let (s, meta, barrier) = (&s, &meta, &barrier);
                    sc.spawn(move || {
                        barrier.wait();
                        s.commit_layer(p, meta)
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap().unwrap();
            }
        });
        assert!(s.has_layer(&chain));
        let winner = fs::read_to_string(s.layer_dir(&chain).join("who")).unwrap();
        assert!(winner == "0" || winner == "1");
        // Exactly one staged dir was moved; the other is still there for its owner to drop.
        assert_eq!(staged.iter().filter(|p| p.exists()).count(), 1);
        drop(tmps);
        assert_eq!(fs::read_dir(s.root().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn commit_layer_recovers_from_partial_previous_commit() {
        let (_d, s) = store();
        let chain = hexd('b');
        // Simulate a crash between rename and meta write: diff/ exists, meta.json does not.
        let partial = s.root().join("layers").join(chain.hex()).join("diff");
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("stale"), b"old").unwrap();
        assert!(!s.has_layer(&chain));

        add_layer(&s, &chain, 1);
        assert!(s.has_layer(&chain));
        assert_eq!(fs::read(s.layer_dir(&chain).join("f")).unwrap(), b"x");
        assert!(!s.layer_dir(&chain).join("stale").exists());
    }
}
