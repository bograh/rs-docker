//! The container network hook. Plan 3 ships `BasicNetwork` (`none` and `host`); Plan 4
//! plugs bridge networking in through the same trait.
use std::collections::HashSet;
use std::fs;
use std::net::Ipv4Addr;
use std::path::Path;

use rsd_api::ApiError;
use rsd_api::container::{NetworkSetting, PortMapping};
use rsd_net::{BridgeNet, NetConfig, NetError, Subnet, veth_name};
use rsd_runtime::NetworkMode;

/// What `Network::prepare` set up for one container start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedNetwork {
    /// Handed to the runtime spec.
    pub mode: NetworkMode,
    /// Extra `/etc/hosts` lines (`"ip name"`), e.g. the container's own address.
    pub hosts_extra: Vec<String>,
    /// Use the host's `/etc/hosts` and `/etc/resolv.conf` as they are (host networking).
    pub use_host_files: bool,
    /// The container's own address (bridge only).
    pub ip: Option<Ipv4Addr>,
}

/// Network setup for containers. Every method may block; the daemon calls them from
/// `spawn_blocking`.
pub trait Network: Send + Sync {
    /// Set up networking for a container that is about to start. On error, anything
    /// partially created must be undone by `teardown` (which the daemon calls).
    fn prepare(&self, id: &str, setting: &NetworkSetting, ports: &[PortMapping]) -> Result<PreparedNetwork, ApiError>;
    /// Release what `prepare` created. Idempotent: called after every exit, on removal and
    /// after failed starts, possibly when nothing was prepared.
    fn teardown(&self, id: &str);
    /// At startup, after recovery: release resources of every container not in `running`.
    fn reconcile(&self, running: &HashSet<String>);
    /// The mode of a container created without an explicit one.
    fn default_setting(&self) -> NetworkSetting {
        NetworkSetting::None
    }
    /// Bytes `(received, sent)` by the container, from its point of view.
    fn stats(&self, _id: &str) -> Option<(u64, u64)> {
        None
    }
}

/// `none` (own network namespace with only `lo`) and `host`. Nothing to tear down.
#[derive(Debug, Default, Clone, Copy)]
pub struct BasicNetwork;

impl Network for BasicNetwork {
    fn prepare(
        &self,
        _id: &str,
        setting: &NetworkSetting,
        _ports: &[PortMapping],
    ) -> Result<PreparedNetwork, ApiError> {
        let (mode, use_host_files) = match setting {
            NetworkSetting::None => (NetworkMode::None, false),
            NetworkSetting::Host => (NetworkMode::Host, true),
            NetworkSetting::Bridge => {
                return Err(ApiError::invalid("bridge networking is not enabled in this daemon"));
            }
        };
        Ok(PreparedNetwork { mode, hosts_extra: Vec::new(), use_host_files, ip: None })
    }

    fn teardown(&self, _id: &str) {}

    fn reconcile(&self, _running: &HashSet<String>) {}
}

/// Bridge networking through `rsd-net`, with `none` and `host` handled by `BasicNetwork`.
pub struct BridgeNetwork {
    net: BridgeNet,
    basic: BasicNetwork,
    /// Probed once at startup.
    available: bool,
}

impl BridgeNetwork {
    pub fn new(cfg: NetConfig) -> Self {
        let net = BridgeNet::new(cfg);
        let available = net.available();
        let cfg = net.config();
        if available {
            tracing::info!("default network: bridge ({}, {})", cfg.bridge, cfg.subnet);
        } else {
            tracing::warn!("default network: none (bridge networking needs nft and CAP_NET_ADMIN)");
        }
        Self { net, basic: BasicNetwork, available }
    }
}

impl Network for BridgeNetwork {
    fn prepare(&self, id: &str, setting: &NetworkSetting, ports: &[PortMapping]) -> Result<PreparedNetwork, ApiError> {
        if *setting != NetworkSetting::Bridge {
            return self.basic.prepare(id, setting, ports);
        }
        let attached = self.net.attach(id, ports).map_err(|e| net_error(e, self.net.config().subnet))?;
        let short = id.get(..12).unwrap_or(id);
        Ok(PreparedNetwork {
            mode: NetworkMode::Netns(attached.netns),
            // Informative: the daemon rebuilds the line with the configured hostname.
            hosts_extra: vec![format!("{}\t{short}", attached.ip)],
            use_host_files: false,
            ip: Some(attached.ip),
        })
    }

    fn teardown(&self, id: &str) {
        // Without bridge support and without a lease there is nothing to remove, and
        // trying would only log failures.
        if self.available || self.net.address(id).is_some() {
            self.net.detach(id);
        }
    }

    fn reconcile(&self, running: &HashSet<String>) {
        self.net.reconcile(running);
    }

    fn default_setting(&self) -> NetworkSetting {
        if self.available { NetworkSetting::Bridge } else { NetworkSetting::None }
    }

    fn stats(&self, id: &str) -> Option<(u64, u64)> {
        let dir = Path::new("/sys/class/net").join(veth_name(id)).join("statistics");
        let read = |name: &str| fs::read_to_string(dir.join(name)).ok()?.trim().parse::<u64>().ok();
        // These are the host end's counters: what it sends, the container receives.
        Some((read("tx_bytes")?, read("rx_bytes")?))
    }
}

fn net_error(e: NetError, subnet: Subnet) -> ApiError {
    match e {
        NetError::PortInUse(_) => ApiError::conflict(e.to_string()),
        NetError::Unavailable(_) => ApiError::invalid(format!("{e} (use --network none or host)")),
        NetError::Exhausted => ApiError::conflict(format!("no free addresses in {subnet}")),
        e => ApiError::internal(format!("setting up bridge network: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsd_api::ErrorCode;

    fn unavailable_bridge(dir: &Path) -> BridgeNetwork {
        let mut cfg = NetConfig::new(dir.join("network"));
        cfg.nft_bin = "/nonexistent".into();
        cfg.bridge = "rsdnone0".to_string();
        BridgeNetwork::new(cfg)
    }

    #[test]
    fn basic_network_modes() {
        let n = BasicNetwork;
        let none = n.prepare("x", &NetworkSetting::None, &[]).unwrap();
        assert_eq!((none.mode, none.use_host_files, none.ip), (NetworkMode::None, false, None));
        let host = n.prepare("x", &NetworkSetting::Host, &[]).unwrap();
        assert_eq!((host.mode, host.use_host_files, host.ip), (NetworkMode::Host, true, None));
        assert!(host.hosts_extra.is_empty());
        assert_eq!((n.default_setting(), n.stats("x")), (NetworkSetting::None, None));
        n.teardown("x");
        n.reconcile(&HashSet::new());
    }

    #[test]
    fn basic_rejects_bridge() {
        let e = BasicNetwork.prepare("x", &NetworkSetting::Bridge, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
        assert_eq!(e.message, "bridge networking is not enabled in this daemon");
    }

    #[test]
    fn bridge_network_unavailable_defaults_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let n = unavailable_bridge(dir.path());
        assert_eq!(n.default_setting(), NetworkSetting::None);
        let e = n.prepare("abc", &NetworkSetting::Bridge, &[]).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
        assert!(e.message.contains("use --network none or host"), "{}", e.message);
        assert_eq!(n.prepare("abc", &NetworkSetting::Host, &[]).unwrap().mode, NetworkMode::Host);
        assert_eq!(n.stats("abc"), None);
        n.teardown("abc");
        assert!(!dir.path().join("network").exists());
    }

    #[test]
    fn net_error_mapping() {
        let subnet: Subnet = "172.31.250.0/24".parse().unwrap();
        let map = |e| net_error(e, subnet);
        assert_eq!(map(NetError::PortInUse("p".into())).code, ErrorCode::Conflict);
        assert_eq!(map(NetError::Unavailable("u".into())).code, ErrorCode::Invalid);
        let e = map(NetError::Exhausted);
        assert_eq!((e.code, e.message.as_str()), (ErrorCode::Conflict, "no free addresses in 172.31.250.0/24"));
        for other in [
            NetError::Netlink { op: "x", errno: libc::EPERM },
            NetError::Nft("n".into()),
            NetError::Io { context: "c".into(), source: std::io::Error::other("s") },
            NetError::Invalid("i".into()),
        ] {
            assert_eq!(map(other).code, ErrorCode::Internal);
        }
    }
}
