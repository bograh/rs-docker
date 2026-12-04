//! Shared daemon state.
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use rsd_image::{Digest, PullOptions, Puller, RegistryClient, Store};
use tokio::sync::RwLock;

use crate::events::Events;

/// Paths the daemon works with; set from flags in `main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// State root: the image store plus `containers/`.
    pub root: PathBuf,
    /// API unix socket.
    pub socket: PathBuf,
    /// The `rsd-shim` binary.
    pub shim: PathBuf,
    /// Parent cgroup of container cgroups.
    pub cgroup_parent: PathBuf,
    /// Cgroup the shims are moved into.
    pub shim_cgroup: PathBuf,
    /// Docker-style registry credentials file.
    pub auth_file: PathBuf,
}

impl Config {
    pub fn containers_dir(&self) -> PathBuf {
        self.root.join("containers")
    }
}

pub struct Daemon {
    pub config: Config,
    /// The one `Store` for `config.root` (it holds the store lock).
    pub store: Arc<Store>,
    /// The one `Puller`: layer single-flight only works within one instance.
    pub puller: Puller,
    pub events: Events,
    /// Pulls hold it shared; image removal and prune hold it exclusively, so `gc` never
    /// races a pull whose layers are committed but whose image is not recorded yet.
    pub image_gate: RwLock<()>,
}

pub type AppState = Arc<Daemon>;

/// Who uses an image (see `Daemon::containers_using`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageUse {
    /// Short ID of one container using the image, preferring a running one. `None` when
    /// unused.
    pub container: Option<String>,
    /// Whether any container using it is running.
    pub running: bool,
}

impl Daemon {
    pub fn new(config: Config, store: Arc<Store>, client: RegistryClient) -> AppState {
        let puller = Puller::new(store.clone(), Arc::new(client), PullOptions::for_host());
        Arc::new(Self { config, store, puller, events: Events::new(), image_gate: RwLock::new(()) })
    }

    /// Containers that use image `image_id`. Containers arrive in Task 4; until then no
    /// image is in use.
    pub fn containers_using(&self, _image_id: &Digest) -> ImageUse {
        ImageUse::default()
    }

    /// Complete layer chains needed by existing containers, for `Store::gc`. Empty until
    /// containers exist (Task 4).
    pub fn in_use_chains(&self) -> HashSet<Digest> {
        HashSet::new()
    }

    /// A daemon on a temp root, without root/kernel checks or credentials.
    #[cfg(test)]
    pub fn for_tests(root: &std::path::Path) -> AppState {
        let config = Config {
            root: root.to_path_buf(),
            socket: root.join("rsd.sock"),
            shim: root.join("rsd-shim"),
            cgroup_parent: root.join("cgroup/rsd"),
            shim_cgroup: root.join("cgroup/rsd-shims"),
            auth_file: root.join("auth.json"),
        };
        let store = Arc::new(Store::open(root).unwrap());
        Self::new(config, store, RegistryClient::new().unwrap())
    }
}
