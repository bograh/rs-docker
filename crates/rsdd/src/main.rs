//! `rsdd`: startup checks, socket setup, serve, graceful shutdown.
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use rsd_image::{ImageError, RegistryClient, Store};
use rsd_net::{NetConfig, Subnet};
use rsdd::container::{ContainerStore, lifecycle};
use rsdd::daemon::{Config, Daemon};
use rsdd::network::BridgeNetwork;
use rsdd::{api, sys};
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// How long open connections (event streams, follows) get to finish after SIGTERM.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "rsdd", version, about = "The rsd container engine daemon")]
struct Flags {
    /// State root (image store and containers).
    #[arg(long, env = "RSDD_ROOT", default_value = "/var/lib/rsd")]
    root: PathBuf,
    /// API unix socket.
    #[arg(long, env = "RSDD_SOCKET", default_value = "/run/rsd/rsd.sock")]
    socket: PathBuf,
    /// rsd-shim binary [default: rsd-shim next to rsdd].
    #[arg(long, env = "RSDD_SHIM")]
    shim: Option<PathBuf>,
    /// Parent cgroup for containers.
    #[arg(long, env = "RSDD_CGROUP_PARENT", default_value = "/sys/fs/cgroup/rsd")]
    cgroup_parent: PathBuf,
    /// Cgroup the shims are moved into.
    #[arg(long, env = "RSDD_SHIM_CGROUP", default_value = "/sys/fs/cgroup/rsd-shims")]
    shim_cgroup: PathBuf,
    /// Docker-style registry credentials file.
    #[arg(long, env = "RSDD_AUTH_FILE", default_value = "/etc/rsd/auth.json")]
    auth_file: PathBuf,
    /// Name of the bridge of bridge networking.
    #[arg(long, env = "RSDD_BRIDGE", default_value = "rsd0")]
    bridge_name: String,
    /// Subnet of the bridge network.
    #[arg(long, env = "RSDD_BRIDGE_SUBNET", default_value = "172.29.0.0/16")]
    bridge_subnet: String,
    /// nftables table holding rsd's NAT and port rules.
    #[arg(long, env = "RSDD_NFT_TABLE", default_value = "rsd")]
    nft_table: String,
}

impl Flags {
    fn into_config(self) -> Result<Config, String> {
        let shim = match self.shim {
            Some(p) => p,
            None => {
                let exe = std::env::current_exe().map_err(|e| format!("locating rsdd: {e}"))?;
                exe.parent().unwrap_or_else(|| Path::new("/")).join("rsd-shim")
            }
        };
        let subnet: Subnet = self.bridge_subnet.parse().map_err(|e| format!("--bridge-subnet: {e}"))?;
        let mut net = NetConfig::new(self.root.join("network"));
        net.bridge = self.bridge_name;
        net.subnet = subnet;
        net.nft_table = self.nft_table;
        Ok(Config {
            root: self.root,
            socket: self.socket,
            shim,
            cgroup_parent: self.cgroup_parent,
            shim_cgroup: self.shim_cgroup,
            auth_file: self.auth_file,
            net,
        })
    }
}

fn main() -> ExitCode {
    let flags = Flags::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_env("RSDD_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(io::stderr).init();

    match run(flags) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("rsdd: {msg}");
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

    sys::private_dir(&config.root).map_err(|e| format!("{}: {e}", config.root.display()))?;
    // Mount-table comparisons (overlay::is_mounted) need the real path, not a symlink.
    config.root = std::fs::canonicalize(&config.root).map_err(|e| format!("{}: {e}", config.root.display()))?;
    config.net.dir = config.root.join("network");
    let containers = config.containers_dir();
    sys::private_dir(&containers).map_err(|e| format!("{}: {e}", containers.display()))?;
    let store = match Store::open(&config.root) {
        Ok(s) => Arc::new(s),
        Err(ImageError::StoreLocked(_)) => {
            return Err(format!("another rsdd is running (store {} is locked)", config.root.display()));
        }
        Err(e) => return Err(format!("opening image store: {e}")),
    };

    let credentials = rsd_image::load_credentials(&config.auth_file)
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
    // Probes nft and netlink, which block.
    let net_config = config.net.clone();
    let network = Arc::new(
        tokio::task::spawn_blocking(move || BridgeNetwork::new(net_config))
            .await
            .map_err(|e| format!("network setup: {e}"))?,
    );
    let daemon = Daemon::new(config, store, client, containers, network);
    // Before serving: reattach to live shims, record exits that happened while we were down.
    lifecycle::recover(&daemon).await;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let server = axum::serve(listener, api::router(daemon)).with_graceful_shutdown(async move {
        let _ = stop_rx.wait_for(|stop| *stop).await;
    });
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    tracing::info!("rsdd {} listening on {}", env!("CARGO_PKG_VERSION"), socket.display());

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
        let argv = ["rsdd", "--root", "/r", "--shim", "/s"].iter().chain(args);
        Flags::try_parse_from(argv).map_err(|e| e.to_string())?.into_config()
    }

    #[test]
    fn flags_parse_bridge_options() {
        let net = config(&[]).unwrap().net;
        assert_eq!((net.bridge.as_str(), net.nft_table.as_str()), ("rsd0", "rsd"));
        assert_eq!(net.subnet.to_string(), "172.29.0.0/16");
        assert_eq!(net.dir, Path::new("/r/network"));

        let net = config(&["--bridge-name", "rsdt0", "--bridge-subnet", "172.31.250.0/24", "--nft-table", "rsd_test"])
            .unwrap()
            .net;
        assert_eq!((net.bridge.as_str(), net.nft_table.as_str()), ("rsdt0", "rsd_test"));
        assert_eq!(net.subnet.to_string(), "172.31.250.0/24");

        let e = config(&["--bridge-subnet", "172.31.250.1/24"]).unwrap_err();
        assert!(e.contains("--bridge-subnet"), "{e}");
    }
}
