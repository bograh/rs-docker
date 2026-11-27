//! On-disk content store. Layout under `root`:
//! `blobs/sha256/<hex>`, `layers/<chain-hex>/{diff/,meta.json}`, `images/index.json`, `tmp/`.
//!
//! Not internally locked: callers serialize index writes, never commit the same chain ID
//! concurrently, and hold an exclusive lock for `gc` while pulls hold a shared one.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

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

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub layers_removed: Vec<Digest>,
    pub blobs_removed: Vec<Digest>,
    pub bytes_freed: u64,
}

pub struct Store {
    root: PathBuf,
}

type Index = BTreeMap<String, ImageRecord>;

impl Store {
    /// Open (creating if needed) the store at `root`, and delete everything left in `tmp/`
    /// by crashed or cancelled pulls.
    ///
    /// Must not be called while another pull is using the same root: its in-flight staging
    /// directories would be deleted from under it.
    ///
    /// The root, `layers/` and `tmp/` are forced to mode 0700: unpacked layers hold setuid
    /// binaries and private files that must not be reachable by other local users.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)?;
        }
        private_dir(&root)?;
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
        Ok(Self { root })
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
    pub fn commit_layer(&self, staged: &Path, meta: &LayerMeta) -> Result<()> {
        if self.has_layer(&meta.chain_id) {
            return Ok(());
        }
        let layer_root = self.layer_root(&meta.chain_id);
        if layer_root.exists() {
            // Left over from a crash between rename and meta write.
            fs::remove_dir_all(&layer_root)?;
        }
        fs::create_dir_all(&layer_root)?;
        let diff = layer_root.join("diff");
        fs::rename(staged, &diff)?;
        // meta.json marks the layer as complete, so the unpacked contents and the rename must
        // be on disk before it is. syncfs flushes the whole tree in one call.
        nix::unistd::syncfs(fs::File::open(&diff)?).map_err(io::Error::from)?;
        fs::File::open(&layer_root)?.sync_all()?;
        write_atomic(&self.layer_meta_path(&meta.chain_id), &serde_json::to_vec_pretty(meta)?)?;
        Ok(())
    }

    fn load_index(&self) -> Result<Index> {
        match fs::read(self.index_path()) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Index::new()),
            Err(e) => Err(e.into()),
        }
    }

    fn save_index(&self, idx: &Index) -> Result<()> {
        Ok(write_atomic(&self.index_path(), &serde_json::to_vec_pretty(idx)?)?)
    }

    pub fn put_image(&self, rec: ImageRecord) -> Result<()> {
        let mut idx = self.load_index()?;
        idx.insert(rec.reference.clone(), rec);
        self.save_index(&idx)
    }

    pub fn list_images(&self) -> Result<Vec<ImageRecord>> {
        Ok(self.load_index()?.into_values().collect())
    }

    /// Look up by reference (`alpine`, `docker.io/library/alpine:latest`) or by image ID
    /// / unique ID prefix of at least 4 hex chars (`sha256:ab12…`, `ab12…`).
    pub fn get_image(&self, name: &str) -> Result<ImageRecord> {
        let idx = self.load_index()?;
        lookup(&idx, name).map(|(rec, _)| rec.clone())
    }

    /// By reference: removes that one tag. By ID: removes every tag of that image.
    pub fn remove_image(&self, name: &str) -> Result<Vec<ImageRecord>> {
        let mut idx = self.load_index()?;
        let (rec, by_ref) = lookup(&idx, name).map(|(r, by_ref)| (r.clone(), by_ref))?;
        let removed: Vec<ImageRecord> = if by_ref {
            idx.remove(&rec.reference).into_iter().collect()
        } else {
            let keys: Vec<String> =
                idx.values().filter(|r| r.config_digest == rec.config_digest).map(|r| r.reference.clone()).collect();
            keys.iter().filter_map(|k| idx.remove(k)).collect()
        };
        self.save_index(&idx)?;
        Ok(removed)
    }

    /// Delete layers and blobs not referenced by any image nor listed in `in_use`.
    ///
    /// `in_use` must contain the *complete* chain (every chain ID from bottom to top) of each
    /// layer stack still needed by containers: overlayfs needs every lower layer, and `gc`
    /// does not follow `LayerMeta.parent`. Callers (the daemon) pass each container's full
    /// image `chain_ids`.
    pub fn gc(&self, in_use: &HashSet<Digest>) -> Result<GcReport> {
        let idx = self.load_index()?;
        let mut keep_layers = in_use.clone();
        let mut keep_blobs = HashSet::new();
        for r in idx.values() {
            keep_layers.extend(r.chain_ids.iter().cloned());
            keep_blobs.insert(r.manifest_digest.clone());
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

/// Returns the record and whether it matched by reference (vs. by ID).
fn lookup<'a>(idx: &'a Index, name: &str) -> Result<(&'a ImageRecord, bool)> {
    if let Some(r) = idx.get(name) {
        return Ok((r, true));
    }
    if let Ok(parsed) = Reference::parse(name) {
        if let Some(r) = idx.get(&parsed.to_string()) {
            return Ok((r, true));
        }
    }
    let prefix = name.strip_prefix("sha256:").unwrap_or(name);
    if prefix.len() >= 4 && prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hits: Vec<&ImageRecord> = idx.values().filter(|r| r.config_digest.hex().starts_with(prefix)).collect();
        let distinct: BTreeSet<&Digest> = hits.iter().map(|r| &r.config_digest).collect();
        match distinct.len() {
            0 => {}
            1 => return Ok((hits[0], false)),
            _ => return Err(ImageError::Ambiguous(name.to_string())),
        }
    }
    Err(ImageError::NotFound(name.to_string()))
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
        assert_eq!(s.get_image("docker.io/library/alpine:3.20").unwrap().config_digest, cfg);
        assert_eq!(s.get_image("alpine:3.20").unwrap().config_digest, cfg);
        assert_eq!(s.get_image(&cfg.hex()[..8]).unwrap().config_digest, cfg);
        assert_eq!(s.get_image(&format!("sha256:{}", &cfg.hex()[..8])).unwrap().config_digest, cfg);
        assert!(matches!(s.get_image("alpine:latest"), Err(ImageError::NotFound(_))));
        assert_eq!(s.list_images().unwrap().len(), 1);
    }

    #[test]
    fn ambiguous_id_prefix() {
        let (_d, s) = store();
        let a = Digest::from_hex(&format!("{}1", "a".repeat(63))).unwrap();
        let b = Digest::from_hex(&format!("{}2", "a".repeat(63))).unwrap();
        s.put_image(record("docker.io/library/x:1", a, vec![])).unwrap();
        s.put_image(record("docker.io/library/y:1", b, vec![])).unwrap();
        assert!(matches!(s.get_image("aaaa"), Err(ImageError::Ambiguous(_))));
    }

    #[test]
    fn remove_by_tag_vs_by_id() {
        let (_d, s) = store();
        let cfg = Digest::of(b"cfg");
        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        s.put_image(record("docker.io/library/a:2", cfg.clone(), vec![])).unwrap();
        let removed = s.remove_image("a:1").unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(s.list_images().unwrap().len(), 1);

        s.put_image(record("docker.io/library/a:1", cfg.clone(), vec![])).unwrap();
        let removed = s.remove_image(cfg.hex()).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(s.list_images().unwrap().is_empty());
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
