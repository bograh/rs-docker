//! Containers: the in-memory registry rebuilt from `containers/<id>/`, lookup by ID, prefix
//! or name, generated names, and removal.
pub mod config;
pub mod health;
pub mod lifecycle;
pub mod restart;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use serde::Serialize;
use tokio::sync::watch;
use tug_api::container::{ContainerInspect, ContainerStatus, ContainerSummary, EventType};
use tug_api::{ApiError, ErrorCode};
use tug_runtime::cgroup::Cgroup;
use tug_runtime::overlay;

pub use config::{StoredConfig, StoredState};

use crate::api::blocking;
use crate::daemon::AppState;
use crate::sys;

pub const CONFIG_FILE: &str = "config.json";
pub const STATE_FILE: &str = "state.json";
/// Overlay mount point (the container rootfs) inside the container dir.
pub const MERGED_DIR: &str = "merged";
pub const LOGS_DIR: &str = "logs";

pub struct Container {
    pub config: StoredConfig,
    /// `containers/<id>`: the runtime state dir.
    pub dir: PathBuf,
    /// Held across start/stop/restart/rm.
    pub lock: tokio::sync::Mutex<()>,
    state: Mutex<StoredState>,
    /// Bumped on every exit.
    exited: watch::Sender<u64>,
    /// The restart generation and backoff (see `restart`).
    restart: Mutex<restart::RestartCtl>,
    /// The healthcheck run: bumped for each run's monitor, which stops once it moves on
    /// (see `health`).
    health_run: AtomicU64,
}

impl Container {
    fn new(config: StoredConfig, dir: PathBuf, state: StoredState) -> Self {
        Self {
            config,
            dir,
            lock: tokio::sync::Mutex::new(()),
            state: Mutex::new(state),
            exited: watch::channel(0).0,
            restart: Mutex::new(restart::RestartCtl::default()),
            health_run: AtomicU64::new(0),
        }
    }

    /// Taken before the state lock, never after.
    pub(crate) fn restart_ctl(&self) -> MutexGuard<'_, restart::RestartCtl> {
        self.restart.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_state(&self) -> MutexGuard<'_, StoredState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state(&self) -> StoredState {
        self.lock_state().clone()
    }

    /// Mutate the state, then persist `state.json` atomically. The in-memory state keeps
    /// the change even when writing fails.
    pub fn update_state(&self, f: impl FnOnce(&mut StoredState)) -> io::Result<()> {
        let mut st = self.lock_state();
        f(&mut st);
        write_json_atomic(&self.dir.join(STATE_FILE), &*st)
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<u64> {
        self.exited.subscribe()
    }

    /// Wake everyone waiting in `subscribe_exit`.
    pub fn notify_exit(&self) {
        self.exited.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub fn id(&self) -> &str {
        &self.config.id
    }

    pub fn short_id(&self) -> &str {
        self.config.id.get(..12).unwrap_or(&self.config.id)
    }

    pub fn is_running(&self) -> bool {
        self.lock_state().state.status == ContainerStatus::Running
    }

    pub fn rootfs(&self) -> PathBuf {
        self.dir.join(MERGED_DIR)
    }

    pub fn summary(&self) -> ContainerSummary {
        let c = &self.config;
        let state = self.state().state;
        // As Docker: listed only while they are published.
        let ports = if state.status == ContainerStatus::Running { c.ports.clone() } else { Vec::new() };
        ContainerSummary {
            id: c.id.clone(),
            name: c.name.clone(),
            image: c.image.clone(),
            image_id: c.image_id.to_string(),
            command: c.args.join(" "),
            created: c.created,
            state,
            ports,
        }
    }

    pub fn inspect(&self) -> ContainerInspect {
        let c = &self.config;
        ContainerInspect {
            id: c.id.clone(),
            name: c.name.clone(),
            image: c.image.clone(),
            image_id: c.image_id.to_string(),
            created: c.created,
            config: c.request.clone(),
            args: c.args.clone(),
            env: c.env.clone(),
            state: self.state().state,
            state_dir: self.dir.display().to_string(),
            rootfs: self.rootfs().display().to_string(),
            network: c.network,
            ports: c.ports.clone(),
        }
    }
}

impl std::fmt::Debug for Container {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Container")
            .field("id", &self.config.id)
            .field("name", &self.config.name)
            .field("dir", &self.dir)
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

/// Write `value` as JSON to `path` via a temp file, fsync and rename.
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let file_name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(&data)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let data = fs::read(path)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub struct ContainerStore {
    /// `containers/`.
    root: PathBuf,
    map: RwLock<BTreeMap<String, Arc<Container>>>,
}

impl ContainerStore {
    /// Read every `<root>/<id>/{config,state}.json`. Unreadable dirs are logged and skipped.
    pub fn load(root: &Path) -> io::Result<Self> {
        let mut map = BTreeMap::new();
        let entries = match fs::read_dir(root) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        for entry in entries.into_iter().flatten() {
            let dir = match entry {
                Ok(e) => e.path(),
                Err(e) => {
                    tracing::warn!("skipping unreadable entry in {}: {e}", root.display());
                    continue;
                }
            };
            if !dir.is_dir() {
                continue;
            }
            let config: StoredConfig = match read_json(&dir.join(CONFIG_FILE)) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("skipping container dir {}: {CONFIG_FILE}: {e}", dir.display());
                    continue;
                }
            };
            if dir.file_name().and_then(|n| n.to_str()) != Some(config.id.as_str()) {
                tracing::warn!("skipping container dir {}: config is for {}", dir.display(), config.id);
                continue;
            }
            let state: StoredState = match read_json(&dir.join(STATE_FILE)) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("skipping container dir {}: {STATE_FILE}: {e}", dir.display());
                    continue;
                }
            };
            map.insert(config.id.clone(), Arc::new(Container::new(config, dir, state)));
        }
        Ok(Self { root: root.to_path_buf(), map: RwLock::new(map) })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir_of(&self, id: &str) -> PathBuf {
        self.root.join(id)
    }

    fn read_map(&self) -> std::sync::RwLockReadGuard<'_, BTreeMap<String, Arc<Container>>> {
        self.map.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_map(&self) -> std::sync::RwLockWriteGuard<'_, BTreeMap<String, Arc<Container>>> {
        self.map.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Exact ID, then exact name (leading `/` optional), then a unique ID prefix.
    pub fn resolve(&self, key: &str) -> Result<Arc<Container>, ApiError> {
        let map = self.read_map();
        if let Some(c) = map.get(key) {
            return Ok(c.clone());
        }
        let name = key.strip_prefix('/').unwrap_or(key);
        if let Some(c) = map.values().find(|c| c.config.name == name) {
            return Ok(c.clone());
        }
        if !key.is_empty() && key.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut hits = map.range(key.to_string()..).take_while(|(id, _)| id.starts_with(key)).map(|(_, c)| c);
            match (hits.next(), hits.next()) {
                (Some(c), None) => return Ok(c.clone()),
                (Some(_), Some(_)) => return Err(ApiError::conflict(format!("multiple containers match {key:?}"))),
                (None, _) => {}
            }
        }
        Err(ApiError::not_found(format!("no such container: {key}")))
    }

    /// Persist `config.json` and a fresh `state.json` (status created) into the existing
    /// `<root>/<id>/` and register the container. Conflict if the ID or name is taken.
    pub fn insert(&self, config: StoredConfig) -> Result<Arc<Container>, ApiError> {
        // Write (and fsync) before taking the lock; the caller removes the dir on error.
        // A cheap pre-check keeps an ID clash from overwriting the existing container's files.
        if self.contains(&config.id) {
            return Err(ApiError::conflict(format!("container {} already exists", config.id)));
        }
        let dir = self.dir_of(&config.id);
        let state = StoredState::default();
        write_json_atomic(&dir.join(CONFIG_FILE), &config)
            .and_then(|()| write_json_atomic(&dir.join(STATE_FILE), &state))
            .map_err(|e| ApiError::internal(format!("writing container config: {e}")))?;
        let mut map = self.write_map();
        if map.contains_key(&config.id) {
            return Err(ApiError::conflict(format!("container {} already exists", config.id)));
        }
        if let Some(other) = map.values().find(|c| c.config.name == config.name) {
            return Err(name_conflict(&config.name, other.short_id()));
        }
        let c = Arc::new(Container::new(config, dir, state));
        map.insert(c.config.id.clone(), c.clone());
        Ok(c)
    }

    pub fn remove(&self, id: &str) {
        self.write_map().remove(id);
    }

    pub fn contains(&self, id: &str) -> bool {
        self.read_map().contains_key(id)
    }

    pub fn list(&self) -> Vec<Arc<Container>> {
        self.read_map().values().cloned().collect()
    }

    pub fn name_taken(&self, name: &str) -> bool {
        self.read_map().values().any(|c| c.config.name == name)
    }

    /// The container named `name`, if any.
    pub fn by_name(&self, name: &str) -> Option<Arc<Container>> {
        self.read_map().values().find(|c| c.config.name == name).cloned()
    }
}

pub fn name_conflict(name: &str, holder: &str) -> ApiError {
    ApiError::conflict(format!("the container name {name:?} is already in use by container {holder}"))
}

/// `^[a-zA-Z0-9][a-zA-Z0-9_.-]*$`, at most 128 characters.
pub fn validate_name(name: &str) -> Result<(), ApiError> {
    let mut bytes = name.bytes();
    let ok = name.len() <= 128
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(ApiError::invalid(format!(
            "invalid container name {name:?}: must match [a-zA-Z0-9][a-zA-Z0-9_.-]* and be at most 128 characters"
        )))
    }
}

const ADJECTIVES: &[&str] = &[
    "admiring",
    "brave",
    "busy",
    "calm",
    "clever",
    "cool",
    "dazzling",
    "eager",
    "elastic",
    "festive",
    "focused",
    "gallant",
    "gentle",
    "happy",
    "jolly",
    "keen",
    "lucid",
    "modest",
    "nifty",
    "optimistic",
    "peaceful",
    "quirky",
    "serene",
    "sharp",
    "stoic",
    "tender",
    "vibrant",
    "wizardly",
    "zealous",
];

const NOUNS: &[&str] = &[
    "albattani",
    "babbage",
    "curie",
    "darwin",
    "einstein",
    "euler",
    "faraday",
    "fermat",
    "gauss",
    "hopper",
    "hypatia",
    "kepler",
    "lovelace",
    "maxwell",
    "newton",
    "noether",
    "pascal",
    "planck",
    "ramanujan",
    "ritchie",
    "shannon",
    "tesla",
    "thompson",
    "turing",
    "wozniak",
];

/// A random word index source: 16 random hex digits per call, or the clock if
/// `getrandom` fails.
fn random_u64() -> u64 {
    sys::random_hex_id()
        .ok()
        .and_then(|h| h.get(..16).and_then(|s| u64::from_str_radix(s, 16).ok()))
        .unwrap_or_else(config::now_ns)
}

fn random_pair() -> String {
    let r = random_u64();
    let adj = ADJECTIVES[(r % ADJECTIVES.len() as u64) as usize];
    let noun = NOUNS[((r >> 32) % NOUNS.len() as u64) as usize];
    format!("{adj}_{noun}")
}

/// `adjective_noun`, avoiding names for which `taken` is true: up to 10 retries, then a
/// numeric suffix `_<n>`.
pub fn random_name(taken: impl Fn(&str) -> bool) -> String {
    let mut name = random_pair();
    for _ in 0..10 {
        if !taken(&name) {
            return name;
        }
        name = random_pair();
    }
    (2u64..).map(|n| format!("{name}_{n}")).find(|candidate| !taken(candidate)).unwrap_or(name)
}

/// Remove a container and everything it owns: the cgroup, the network, the overlay mount
/// and `containers/<id>/`. A running container is refused unless `force`, which kills it
/// and waits for its exit first.
pub async fn remove_container(d: &AppState, c: &Arc<Container>, force: bool) -> Result<(), ApiError> {
    let _guard = c.lock.lock().await;
    if !d.containers.contains(c.id()) {
        return Err(ApiError::not_found(format!("no such container: {}", c.id())));
    }
    let busy = matches!(c.state().state.status, ContainerStatus::Running | ContainerStatus::Restarting);
    if busy && !force {
        return Err(ApiError::conflict(format!(
            "cannot remove running container {}; stop it or use force",
            c.short_id()
        )));
    }
    // Cancel a scheduled restart, and any restart decision still to come for an exit.
    let c2 = c.clone();
    if blocking(move || Ok::<_, ApiError>(c2.cancel_restart(false))).await.map_err(|e| e.0)? {
        // Waiters for the next exit get the last one, even if the removal fails below.
        c.notify_exit();
    }
    if c.is_running() {
        // Forced: SIGKILL through the shim and wait for the monitor to record the exit. If
        // the shim cannot be reached, kill the cgroup instead (the shim then sees the exit).
        if let Err(e) = lifecycle::kill_and_wait(d, c).await {
            tracing::warn!("{}: force remove: {e}; killing the cgroup", c.short_id());
            let mut rx = c.subscribe_exit();
            let cgroup = d.config.cgroup_parent.join(c.id());
            blocking(move || Cgroup::open(&cgroup).remove()).await.map_err(|e| e.0)?;
            if !lifecycle::wait_stopped(c, &mut rx, lifecycle::KILL_WAIT).await {
                return Err(ApiError::internal(format!("container {} did not exit after SIGKILL", c.short_id())));
            }
        }
    }

    let merged = c.rootfs();
    let cgroup = d.config.cgroup_parent.join(c.id());
    let dir = c.dir.clone();
    let network = d.network.clone();
    let id = c.id().to_string();
    blocking(move || {
        Cgroup::open(&cgroup)
            .remove()
            .map_err(|e| ApiError::internal(format!("removing cgroup {}: {e}", cgroup.display())))?;
        network.teardown(&id);
        remove_files(&merged, &dir)
    })
    .await
    .map_err(|e| e.0)?;

    d.containers.remove(c.id());
    // Wake waiters that will never see an exit.
    c.notify_exit();
    d.events.emit(EventType::Container, "destroy", c.id(), event_attrs(c));
    Ok(())
}

/// After `c` was removed (`rm -v`, `--rm`): remove the anonymous volumes it was created
/// with, unless another container uses one. Named volumes always stay. Failures are only
/// logged: the container is gone either way.
pub async fn remove_anonymous_volumes(d: &AppState, c: &Container) {
    for name in c.config.anonymous_volumes() {
        match crate::volumes::remove_volume(d, name).await {
            Ok(()) => {}
            // In use by another container, or already removed.
            Err(e) if matches!(e.code, ErrorCode::Conflict | ErrorCode::NotFound) => {
                tracing::debug!("{}: keeping volume {name}: {e}", c.short_id());
            }
            Err(e) => tracing::warn!("{}: removing volume {name}: {e}", c.short_id()),
        }
    }
}

/// Auto-remove (`--rm`) of a container whose run ended: the container and its anonymous
/// volumes.
pub(crate) async fn auto_remove(d: &AppState, c: &Arc<Container>) {
    match remove_container(d, c, false).await {
        Ok(()) => remove_anonymous_volumes(d, c).await,
        // Removed by someone else meanwhile.
        Err(e) if e.code == ErrorCode::NotFound => {}
        Err(e) => tracing::warn!("{}: auto-remove: {e}", c.short_id()),
    }
}

/// The filesystem side of `remove_container`. Nothing is deleted if the rootfs stays
/// mounted.
fn remove_files(merged: &Path, dir: &Path) -> Result<(), ApiError> {
    let mounted = |p: &Path| overlay::is_mounted(p).map_err(|e| ApiError::internal(e.to_string()));
    if mounted(merged)? {
        overlay::unmount(merged).map_err(|e| ApiError::internal(e.to_string()))?;
        if mounted(merged)? {
            return Err(ApiError::internal(format!("{} is still mounted", merged.display())));
        }
    }
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ApiError::internal(format!("removing {}: {e}", dir.display()))),
    }
}

/// Attributes of container events: name and image.
pub fn event_attrs(c: &Container) -> BTreeMap<String, String> {
    BTreeMap::from([("name".to_string(), c.config.name.clone()), ("image".to_string(), c.config.image.clone())])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashSet;
    use tug_api::ErrorCode;
    use tug_api::container::ContainerCreate;
    use tug_image::Digest;

    pub(crate) fn stored(id: &str, name: &str) -> StoredConfig {
        let request: ContainerCreate = serde_json::from_str(r#"{"image":"x:1"}"#).unwrap();
        StoredConfig {
            id: id.to_string(),
            name: name.to_string(),
            created: 1,
            image: "x:1".into(),
            image_id: Digest::of(b"img"),
            chain_ids: vec![Digest::of(b"l1")],
            args: vec!["sh".into()],
            env: vec![],
            cwd: "/".into(),
            user: String::new(),
            tty: false,
            stdin: false,
            mounts: vec![],
            limits: Default::default(),
            network: Default::default(),
            ports: vec![],
            hostname: id.get(..12).unwrap_or(id).to_string(),
            stop_signal: None,
            auto_remove: false,
            log: None,
            request,
        }
    }

    fn insert(store: &ContainerStore, id: &str, name: &str) -> Arc<Container> {
        fs::create_dir_all(store.dir_of(id)).unwrap();
        store.insert(stored(id, name)).unwrap()
    }

    #[test]
    fn resolve_by_id_prefix_name_and_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContainerStore::load(dir.path()).unwrap();
        let a = format!("abc1{}", "0".repeat(60));
        let b = format!("abc2{}", "0".repeat(60));
        insert(&store, &a, "web");
        insert(&store, &b, "db");

        assert_eq!(store.resolve(&a).unwrap().id(), a);
        assert_eq!(store.resolve("web").unwrap().id(), a);
        assert_eq!(store.resolve("/db").unwrap().id(), b);
        assert_eq!(store.resolve("abc2").unwrap().id(), b);
        assert_eq!(store.resolve("abc1000").unwrap().id(), a);

        let e = store.resolve("abc").unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("multiple containers"), "{}", e.message);
        let e = store.resolve("a").unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);

        let e = store.resolve("ffff").unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert_eq!(e.message, "no such container: ffff");
        assert_eq!(store.resolve("nope").unwrap_err().code, ErrorCode::NotFound);
        assert_eq!(store.resolve("").unwrap_err().code, ErrorCode::NotFound);

        // A name that looks like a prefix wins over the prefix match.
        let c = format!("dd{}", "0".repeat(62));
        insert(&store, &c, "abc");
        assert_eq!(store.resolve("abc").unwrap().id(), c);

        // Duplicate names and IDs are refused.
        let d = format!("ee{}", "0".repeat(62));
        fs::create_dir_all(store.dir_of(&d)).unwrap();
        assert_eq!(store.insert(stored(&d, "web")).unwrap_err().code, ErrorCode::Conflict);
        assert_eq!(store.insert(stored(&a, "other")).unwrap_err().code, ErrorCode::Conflict);
    }

    #[test]
    fn random_names_avoid_taken() {
        let name = random_name(|_| false);
        let (adj, noun) = name.split_once('_').unwrap();
        assert!(ADJECTIVES.contains(&adj) && NOUNS.contains(&noun), "{name}");
        assert!(ADJECTIVES.len() >= 24 && NOUNS.len() >= 24);

        // Every plain pair taken: falls back to a numeric suffix.
        let name = random_name(|n| n.matches('_').count() < 2);
        assert!(name.ends_with("_2"), "{name}");

        // Suffixes taken too, up to _4.
        let taken: HashSet<String> = ["_2", "_3", "_4"].iter().map(|s| s.to_string()).collect();
        let name = random_name(|n| n.matches('_').count() < 2 || taken.iter().any(|t| n.ends_with(t.as_str())));
        assert!(name.ends_with("_5"), "{name}");
        validate_name(&name).unwrap();
    }

    #[test]
    fn validate_name_rules() {
        for ok in ["web", "a", "My_app.v1-2", "0x", &"a".repeat(128)] {
            validate_name(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in ["", "_web", ".x", "-x", "a b", "a/b", "é", &"a".repeat(129)] {
            assert_eq!(validate_name(bad).unwrap_err().code, ErrorCode::Invalid, "{bad}");
        }
    }

    #[test]
    fn store_load_roundtrips_config_and_state() {
        let dir = tempfile::tempdir().unwrap();
        let id = "f".repeat(64);
        {
            let store = ContainerStore::load(dir.path()).unwrap();
            let c = insert(&store, &id, "web");
            c.update_state(|s| {
                s.state.status = ContainerStatus::Exited;
                s.state.exit_code = Some(3);
                s.log_offset = 99;
            })
            .unwrap();
        }
        // Junk that must be skipped.
        fs::create_dir_all(dir.path().join("broken")).unwrap();
        fs::write(dir.path().join("broken").join(CONFIG_FILE), b"{not json").unwrap();
        fs::write(dir.path().join("stray-file"), b"x").unwrap();

        let store = ContainerStore::load(dir.path()).unwrap();
        assert_eq!(store.list().len(), 1);
        let c = store.resolve("web").unwrap();
        assert_eq!(c.id(), id);
        assert_eq!(c.short_id(), &id[..12]);
        assert_eq!(c.dir, dir.path().join(&id));
        assert_eq!(c.config.args, vec!["sh".to_string()]);
        assert_eq!(c.config.chain_ids, vec![Digest::of(b"l1")]);
        let st = c.state();
        assert_eq!(st.state.status, ContainerStatus::Exited);
        assert_eq!((st.state.exit_code, st.log_offset), (Some(3), 99));
        assert!(!dir.path().join(&id).join("state.json.tmp").exists());

        let rx = c.subscribe_exit();
        c.notify_exit();
        assert!(rx.has_changed().unwrap());
    }
}
