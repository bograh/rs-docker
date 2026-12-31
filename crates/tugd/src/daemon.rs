//! Shared daemon state.
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::RwLock;
use tug_api::ApiError;
use tug_api::container::LogConfig;
use tug_image::{Digest, PullOptions, Puller, RegistryClient, Store};
use tug_net::NetConfig;
use tug_runtime::SeccompMode;

use crate::build;
use crate::container::{ContainerStore, config};
use crate::events::Events;
use crate::network::Network;
use crate::volumes::VolumeStore;

/// Paths the daemon works with; set from flags in `main`.
#[derive(Debug, Clone)]
pub struct Config {
    /// State root: the image store plus `containers/`.
    pub root: PathBuf,
    /// API unix socket.
    pub socket: PathBuf,
    /// The `tug-shim` binary.
    pub shim: PathBuf,
    /// Parent cgroup of container cgroups.
    pub cgroup_parent: PathBuf,
    /// Cgroup the shims are moved into.
    pub shim_cgroup: PathBuf,
    /// Docker-style registry credentials file.
    pub auth_file: PathBuf,
    /// Bridge network settings; its `dir` is `<root>/network`.
    pub net: NetConfig,
    /// Log limits of containers that don't set their own (`--log-max-*`).
    pub log_defaults: LogConfig,
    /// Whether seccomp filters can be installed here (probed once, in `main`). When they
    /// can't, every container runs unconfined, as with Docker.
    pub seccomp_supported: bool,
    /// Whether the device cgroup filter can be attached here (probed once, in `main`). When it
    /// can, every container gets it and keeps `CAP_MKNOD`, as with Docker; when it can't,
    /// containers run without the filter and without `CAP_MKNOD`.
    pub device_filter_supported: bool,
    /// Whether containers that don't say run under an init (`--init`).
    pub init_default: bool,
}

impl Config {
    pub fn containers_dir(&self) -> PathBuf {
        self.root.join("containers")
    }

    /// Whether a container created with `requested` runs under an init.
    pub fn init_for(&self, requested: Option<bool>) -> bool {
        requested.unwrap_or(self.init_default)
    }

    /// The seccomp mode of a container created with `security_opt`.
    pub fn seccomp_mode(&self, security_opt: &[String]) -> Result<SeccompMode, ApiError> {
        let mode = config::parse_security_opts(security_opt)?;
        Ok(if self.seccomp_supported { mode } else { SeccompMode::Unconfined })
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
    /// races a pull whose layers are committed but whose image is not recorded yet. Work
    /// that holds it shared across blocking work takes it with `read_owned` and moves the
    /// guard into the blocking closure, so a dropped future can't release it early.
    pub image_gate: Arc<RwLock<()>>,
    pub volumes: VolumeStore,
    /// Container creation holds it shared from resolving its volumes until the container
    /// is recorded; volume removal and prune hold it exclusively. Take it (`read_owned`)
    /// after `image_gate`, and move the guard into the blocking work.
    pub volume_gate: Arc<RwLock<()>>,
    pub containers: ContainerStore,
    /// Container networking.
    pub network: Arc<dyn Network>,
    /// Layers running builds use or have committed, kept by `gc` (see `in_use_chains`).
    pub build_leases: build::Leases,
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
    pub fn new(
        config: Config,
        store: Arc<Store>,
        client: RegistryClient,
        containers: ContainerStore,
        volumes: VolumeStore,
        network: Arc<dyn Network>,
    ) -> AppState {
        let puller = Puller::new(store.clone(), Arc::new(client), PullOptions::for_host());
        Arc::new(Self {
            config,
            store,
            puller,
            events: Events::new(),
            image_gate: Arc::new(RwLock::new(())),
            volumes,
            volume_gate: Arc::new(RwLock::new(())),
            containers,
            network,
            build_leases: build::Leases::default(),
        })
    }

    /// Containers that use image `image_id`.
    pub fn containers_using(&self, image_id: &Digest) -> ImageUse {
        let mut usage = ImageUse::default();
        for c in self.containers.list().iter().filter(|c| c.config.image_id == *image_id) {
            let running = c.is_running();
            if usage.container.is_none() || (running && !usage.running) {
                usage.container = Some(c.short_id().to_string());
            }
            usage.running |= running;
        }
        usage
    }

    /// Full IDs of the containers, in any state, with a mount of volume `name`, sorted.
    pub fn containers_using_volume(&self, name: &str) -> Vec<String> {
        // A volume mount's source is its name; bind sources are absolute paths.
        let mut ids: Vec<String> = self
            .containers
            .list()
            .iter()
            .filter(|c| c.config.mounts.iter().any(|m| m.source == name))
            .map(|c| c.id().to_string())
            .collect();
        ids.sort();
        ids
    }

    /// Complete layer chains needed by existing containers and running builds, for `Store::gc`:
    /// the union of every container's `chain_ids` and the builds' leases.
    pub fn in_use_chains(&self) -> HashSet<Digest> {
        let mut chains: HashSet<Digest> =
            self.containers.list().iter().flat_map(|c| c.config.chain_ids.iter().cloned()).collect();
        chains.extend(self.build_leases.chains());
        chains
    }

    /// A daemon on a temp root, without root/kernel checks or credentials.
    #[cfg(test)]
    pub fn for_tests(root: &std::path::Path) -> AppState {
        Self::for_tests_with(root, Arc::new(crate::network::BasicNetwork))
    }

    /// `for_tests` with another network hook.
    #[cfg(test)]
    pub fn for_tests_with(root: &std::path::Path, network: Arc<dyn Network>) -> AppState {
        let config = Config {
            root: root.to_path_buf(),
            socket: root.join("tug.sock"),
            shim: root.join("tug-shim"),
            cgroup_parent: root.join("cgroup/tug"),
            shim_cgroup: root.join("cgroup/tug-shims"),
            auth_file: root.join("auth.json"),
            net: NetConfig::new(root.join("network")),
            log_defaults: LogConfig { max_size: 10 << 20, max_files: 5 },
            seccomp_supported: true,
            device_filter_supported: true,
            init_default: false,
        };
        let store = Arc::new(Store::open(root).unwrap());
        crate::sys::private_dir(&config.containers_dir()).unwrap();
        crate::sys::private_dir(&crate::build::builds_dir(root)).unwrap();
        let containers = ContainerStore::load(&config.containers_dir()).unwrap();
        let volumes = VolumeStore::open(root).unwrap();
        Self::new(config, store, RegistryClient::new().unwrap(), containers, volumes, network)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_default_applies_only_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Daemon::for_tests(dir.path()).config.clone();
        for default in [false, true] {
            config.init_default = default;
            assert_eq!(config.init_for(None), default);
            assert!(config.init_for(Some(true)));
            assert!(!config.init_for(Some(false)));
        }
    }

    #[test]
    fn seccomp_mode_is_unconfined_without_kernel_support() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Daemon::for_tests(dir.path()).config.clone();
        let unconfined = vec!["seccomp=unconfined".to_string()];
        assert_eq!(config.seccomp_mode(&[]).unwrap(), SeccompMode::Default);
        assert_eq!(config.seccomp_mode(&unconfined).unwrap(), SeccompMode::Unconfined);

        config.seccomp_supported = false;
        assert_eq!(config.seccomp_mode(&[]).unwrap(), SeccompMode::Unconfined);
        assert_eq!(config.seccomp_mode(&["seccomp=default".to_string()]).unwrap(), SeccompMode::Unconfined);
        // Bad options are still refused.
        assert!(config.seccomp_mode(&["bogus".to_string()]).is_err());
    }
}
