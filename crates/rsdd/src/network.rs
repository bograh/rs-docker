//! The container network hook. Plan 3 ships `BasicNetwork` (`none` and `host`); Plan 4
//! plugs bridge networking in through the same trait.
use std::collections::HashSet;

use rsd_api::ApiError;
use rsd_api::container::NetworkSetting;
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
}

/// Network setup for containers. Every method may block; the daemon calls them from
/// `spawn_blocking`.
pub trait Network: Send + Sync {
    /// Set up networking for a container that is about to start. On error, anything
    /// partially created must be undone by `teardown` (which the daemon calls).
    fn prepare(&self, id: &str, setting: &NetworkSetting) -> Result<PreparedNetwork, ApiError>;
    /// Release what `prepare` created. Idempotent: called after every exit, on removal and
    /// after failed starts, possibly when nothing was prepared.
    fn teardown(&self, id: &str);
    /// At startup, after recovery: release resources of every container not in `running`.
    fn reconcile(&self, running: &HashSet<String>);
}

/// `none` (own network namespace with only `lo`) and `host`. Nothing to tear down.
#[derive(Debug, Default, Clone, Copy)]
pub struct BasicNetwork;

impl Network for BasicNetwork {
    fn prepare(&self, _id: &str, setting: &NetworkSetting) -> Result<PreparedNetwork, ApiError> {
        Ok(match setting {
            NetworkSetting::None => {
                PreparedNetwork { mode: NetworkMode::None, hosts_extra: Vec::new(), use_host_files: false }
            }
            NetworkSetting::Host => {
                PreparedNetwork { mode: NetworkMode::Host, hosts_extra: Vec::new(), use_host_files: true }
            }
            NetworkSetting::Bridge => return Err(ApiError::invalid("bridge networking is not yet supported")),
        })
    }

    fn teardown(&self, _id: &str) {}

    fn reconcile(&self, _running: &HashSet<String>) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_network_modes() {
        let n = BasicNetwork;
        let none = n.prepare("x", &NetworkSetting::None).unwrap();
        assert_eq!((none.mode, none.use_host_files), (NetworkMode::None, false));
        let host = n.prepare("x", &NetworkSetting::Host).unwrap();
        assert_eq!((host.mode, host.use_host_files), (NetworkMode::Host, true));
        assert!(host.hosts_extra.is_empty());
        n.teardown("x");
        n.reconcile(&HashSet::new());
    }
}
