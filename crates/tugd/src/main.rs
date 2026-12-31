//! `tugd`: startup checks, socket setup, serve, graceful shutdown.
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tug_api::container::LogConfig;
use tug_api::size::parse_log_size;
use tug_image::{ImageError, RegistryClient, Store};
use tug_net::{NetConfig, Subnet};
use tug_runtime::{devices, seccomp};
use tugd::container::{ContainerStore, lifecycle};
use tugd::daemon::{Config, Daemon};
use tugd::network::BridgeNetwork;
use tugd::volumes::VolumeStore;
use tugd::{api, build, sys};

/// How long open connections (event streams, follows) get to finish after SIGTERM.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "tugd", version, about = "The tug container engine daemon")]
struct Flags {
    /// State root (image store and containers).
    #[arg(long, env = "TUGD_ROOT", default_value = "/var/lib/tug")]
    root: PathBuf,
    /// API unix socket.
    #[arg(long, env = "TUGD_SOCKET", default_value = "/run/tug/tug.sock")]
    socket: PathBuf,
    /// tug-shim binary [default: tug-shim next to tugd].
    #[arg(long, env = "TUGD_SHIM")]
    shim: Option<PathBuf>,
    /// Parent cgroup for containers.
    #[arg(long, env = "TUGD_CGROUP_PARENT", default_value = "/sys/fs/cgroup/tug")]
    cgroup_parent: PathBuf,
    /// Cgroup the shims are moved into.
    #[arg(long, env = "TUGD_SHIM_CGROUP", default_value = "/sys/fs/cgroup/tug-shims")]
    shim_cgroup: PathBuf,
    /// Docker-style registry credentials file.
    #[arg(long, env = "TUGD_AUTH_FILE", default_value = "/etc/tug/auth.json")]
    auth_file: PathBuf,
    /// Name of the bridge of bridge networking.
    #[arg(long, env = "TUGD_BRIDGE", default_value = "tug0")]
    bridge_name: String,
    /// Subnet of the bridge network.
    #[arg(long, env = "TUGD_BRIDGE_SUBNET", default_value = "172.29.0.0/16")]
    bridge_subnet: String,
    /// nftables table holding tug's NAT and port rules.
    #[arg(long, env = "TUGD_NFT_TABLE", default_value = "tug")]
    nft_table: String,
    /// Default size of a container log file before it is rotated (`0` turns rotation off).
    #[arg(long, env = "TUGD_LOG_MAX_SIZE", default_value = "10m", value_parser = parse_log_size)]
    log_max_size: u64,
    /// Default number of log files kept per container.
    #[arg(long, env = "TUGD_LOG_MAX_FILES", default_value_t = 5)]
    log_max_files: u32,
    /// Run an init as PID 1 in containers that don't say otherwise.
    #[arg(long, env = "TUGD_INIT", value_parser = clap::builder::FalseyValueParser::new())]
    init: bool,
}

impl Flags {
    fn into_config(self) -> Result<Config, String> {
        let shim = match self.shim {
            Some(p) => p,
            None => {
                let exe = std::env::current_exe().map_err(|e| format!("locating tugd: {e}"))?;
                exe.parent().unwrap_or_else(|| Path::new("/")).join("tug-shim")
            }
        };
        let subnet: Subnet = self.bridge_subnet.parse().map_err(|e| format!("--bridge-subnet: {e}"))?;
        let mut net = NetConfig::new(self.root.join("network"));
        net.bridge = self.bridge_name;
        net.subnet = subnet;
        net.nft_table = self.nft_table;
        let log_defaults = LogConfig { max_size: self.log_max_size, max_files: self.log_max_files };
        log_defaults.validate().map_err(|e| format!("--log-max-size/--log-max-files: {e}"))?;
        Ok(Config {
            root: self.root,
            socket: self.socket,
            shim,
            cgroup_parent: self.cgroup_parent,
            shim_cgroup: self.shim_cgroup,
            auth_file: self.auth_file,
            net,
            log_defaults,
            // `run` probes the kernel; until then, ask for the filter rather than drop it.
            seccomp_supported: true,
            // Until `run` probes, assume no device filter (and so no CAP_MKNOD): the safe side.
            device_filter_supported: false,
            init_default: self.init,
        })
    }
}

fn main() -> ExitCode {
    let flags = Flags::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_env("TUGD_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(io::stderr).init();

    match run(flags) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("tugd: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(flags: Flags) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return Err("must run as root".into());
    }
    sys::check_kernel()?;
    if !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        return Err("cgroup v2 is required (/sys/fs/cgroup/cgroup.controllers not found)".into());
    }
    let mut config = flags.into_config()?;
    if !config.shim.is_file() {
        return Err(format!("shim binary {} not found (use --shim)", config.shim.display()));
    }
    config.seccomp_supported = seccomp::supported_arch() && seccomp::kernel_supports_filters();
    if !config.seccomp_supported {
        tracing::warn!("seccomp filters are not supported here; containers run unconfined");
    }
    config.device_filter_supported = match devices::probe(&config.cgroup_parent) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("device cgroup filters are not supported here ({e}); containers run without CAP_MKNOD");
            false
        }
    };

    sys::private_dir(&config.root).map_err(|e| format!("{}: {e}", config.root.display()))?;
    // Mount-table comparisons (overlay::is_mounted) need the real path, not a symlink.
    config.root = std::fs::canonicalize(&config.root).map_err(|e| format!("{}: {e}", config.root.display()))?;
    config.net.dir = config.root.join("network");
    let containers = config.containers_dir();
    sys::private_dir(&containers).map_err(|e| format!("{}: {e}", containers.display()))?;
    let builds = build::builds_dir(&config.root);
    sys::private_dir(&builds).map_err(|e| format!("{}: {e}", builds.display()))?;
    let store = match Store::open(&config.root) {
        Ok(s) => Arc::new(s),
        Err(ImageError::StoreLocked(_)) => {
            return Err(format!("another tugd is running (store {} is locked)", config.root.display()));
        }
        Err(e) => return Err(format!("opening image store: {e}")),
    };

    let credentials = tug_image::load_credentials(&config.auth_file)
        .map_err(|e| format!("reading {}: {e}", config.auth_file.display()))?;
    let client = RegistryClient::with_credentials(credentials).map_err(|e| format!("registry client: {e}"))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting tokio runtime: {e}"))?;
    runtime.block_on(serve(config, store, client))
}

/// Bind the socket (we hold the store lock, so a leftover socket file is stale) and
/// restrict its permissions.
fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        // Only directories we create get 0755; never touch an existing parent (e.g. /tmp).
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::DirBuilder::new().recursive(true).mode(0o755).create(parent)?;
        }
    }
    match fs::remove_file(path) {
        Ok(()) => tracing::info!("removed stale socket {}", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    sys::secure_socket(path)?;
    Ok(listener)
}

async fn serve(config: Config, store: Arc<Store>, client: RegistryClient) -> Result<(), String> {
    let socket = config.socket.clone();
    let listener = bind_socket(&socket).map_err(|e| format!("socket {}: {e}", socket.display()))?;
    let containers_dir = config.containers_dir();
    let containers = ContainerStore::load(&containers_dir)
        .map_err(|e| format!("loading containers from {}: {e}", containers_dir.display()))?;
    let volumes =
        VolumeStore::open(&config.root).map_err(|e| format!("opening volumes in {}: {e}", config.root.display()))?;
    // Probes nft and netlink, which block.
    let net_config = config.net.clone();
    let network = Arc::new(
        tokio::task::spawn_blocking(move || BridgeNetwork::new(net_config))
            .await
            .map_err(|e| format!("network setup: {e}"))?,
    );
    let daemon = Daemon::new(config, store, client, containers, volumes, network);
    // Before serving: remove what interrupted builds left (killing their RUNs), then reattach
    // to live shims and record exits that happened while we were down.
    build::recover(&daemon).await;
    lifecycle::recover(&daemon).await;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = axum::serve(listener, api::router(daemon)).with_graceful_shutdown(async move {
        let _ = stop_rx.wait_for(|stop| *stop).await;
    });
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tracing::info!("tugd {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());

    let result = tokio::select! {
        r = &mut server => r,
        () = shutdown_signal() => {
            tracing::info!("shutting down; containers keep running");
            let _ = stop_tx.send(true);
            match tokio::time::timeout(SHUTDOWN_GRACE, &mut server).await {
                Ok(r) => r,
                Err(_) => {
                    tracing::warn!("connections still open after {SHUTDOWN_GRACE:?}; closing them");
                    Ok(())
                }
            }
        }
    };
    if let Err(e) = fs::remove_file(&socket)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("removing {}: {e}", socket.display());
    }
    result.map_err(|e| format!("server: {e}"))
}

/// Resolves on the first SIGTERM or SIGINT. If the handlers cannot be installed it logs
/// and never resolves (the daemon then stops only when killed).
async fn shutdown_signal() {
    let (mut term, mut int) = match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
        (Ok(t), Ok(i)) => (t, i),
        (Err(e), _) | (_, Err(e)) => {
            tracing::error!("installing signal handlers: {e}");
            return std::future::pending().await;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(args: &[&str]) -> Result<Config, String> {
        let argv = ["tugd", "--root", "/r", "--shim", "/s"].iter().chain(args);
        Flags::try_parse_from(argv).map_err(|e| e.to_string())?.into_config()
    }

    #[test]
    fn flags_parse_bridge_options() {
        let net = config(&[]).unwrap().net;
        assert_eq!((net.bridge.as_str(), net.nft_table.as_str()), ("tug0", "tug"));
        assert_eq!(net.subnet.to_string(), "172.29.0.0/16");
        assert_eq!(net.dir, Path::new("/r/network"));

        let net = config(&["--bridge-name", "tugt0", "--bridge-subnet", "172.31.250.0/24", "--nft-table", "tug_test"])
            .unwrap()
            .net;
        assert_eq!((net.bridge.as_str(), net.nft_table.as_str()), ("tugt0", "tug_test"));
        assert_eq!(net.subnet.to_string(), "172.31.250.0/24");

        let e = config(&["--bridge-subnet", "172.31.250.1/24"]).unwrap_err();
        assert!(e.contains("--bridge-subnet"), "{e}");
    }

    #[test]
    fn flags_parse_log_limits() {
        assert_eq!(config(&[]).unwrap().log_defaults, LogConfig { max_size: 10 << 20, max_files: 5 });
        let c = config(&["--log-max-size", "1g", "--log-max-files", "3"]).unwrap();
        assert_eq!(c.log_defaults, LogConfig { max_size: 1 << 30, max_files: 3 });
        assert_eq!(config(&["--log-max-size", "0"]).unwrap().log_defaults.max_size, 0);
        let rounds_to_zero = [["--log-max-size", "0.5"], ["--log-max-size", "0.00001k"]];
        let others = [["--log-max-size", "lots"], ["--log-max-size", "1k"], ["--log-max-files", "1"]];
        for bad in others.into_iter().chain(rounds_to_zero) {
            let e = config(&bad).unwrap_err();
            assert!(e.contains(bad[0]), "{e}");
        }
    }

    #[test]
    fn flags_parse_init() {
        assert!(!config(&[]).unwrap().init_default);
        assert!(config(&["--init"]).unwrap().init_default);
    }
}
