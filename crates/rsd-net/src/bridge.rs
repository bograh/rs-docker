//! The bridge network: lazy host setup and per-container attach, detach and
//! reconcile, built on netlink, netns, IPAM and nftables.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use rsd_api::container::{PortMapping, Protocol};

use crate::{Ipam, NetConfig, NetError, Netlink, Nft, netns, veth_name};

/// Name of the interface inside a container.
const CONTAINER_IF: &str = "eth0";

/// What `attach` set up for a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attached {
    pub ip: Ipv4Addr,
    pub gateway: Ipv4Addr,
    /// Bind-mounted network namespace the container must join.
    pub netns: PathBuf,
    /// Host-side interface name.
    pub veth: String,
}

/// The shared bridge and the containers attached to it.
pub struct BridgeNet {
    cfg: NetConfig,
    ipam: Ipam,
    nft: Nft,
    /// Whether the host side is set up. The lock also serialises attach,
    /// detach and reconcile, which keeps the port conflict check and the rule
    /// insertion atomic within this process.
    ready: Mutex<bool>,
}

impl BridgeNet {
    pub fn new(cfg: NetConfig) -> Self {
        let ipam = Ipam::new(&cfg);
        let nft = Nft::new(&cfg);
        BridgeNet { cfg, ipam, nft, ready: Mutex::new(false) }
    }

    pub fn config(&self) -> &NetConfig {
        &self.cfg
    }

    /// Whether bridge networking can work here. Changes nothing.
    pub fn available(&self) -> bool {
        // SAFETY: geteuid takes no arguments and cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        root && self.nft.available()
            && Netlink::open().and_then(|mut nl| nl.link_index("lo")).is_ok_and(|i| i.is_some())
    }

    /// The address leased to `id`.
    pub fn address(&self, id: &str) -> Option<Ipv4Addr> {
        self.leases().ok()?.get(id).copied()
    }

    /// Connects `id` to the bridge in a new network namespace and publishes
    /// `ports`. On error, partial state is left for `detach(id)` to remove.
    pub fn attach(&self, id: &str, ports: &[PortMapping]) -> Result<Attached, NetError> {
        if !valid_id(id) {
            return Err(NetError::Invalid(format!("container id {id:?}")));
        }
        let mut ready = self.lock();
        let result = self.attach_locked(&mut ready, id, ports);
        if result.is_err() {
            // The host setup may have been removed behind our back.
            *ready = false;
        }
        result
    }

    /// Removes everything belonging to `id`. Idempotent and best-effort.
    pub fn detach(&self, id: &str) {
        let _guard = self.lock();
        self.detach_locked(id);
    }

    /// Removes the state of every container not in `running`. Never creates
    /// the bridge or the table.
    pub fn reconcile(&self, running: &HashSet<String>) {
        let _guard = self.lock();

        match self.leases() {
            Ok(leases) => {
                for id in leases.keys().filter(|id| !running.contains(*id)) {
                    self.detach_locked(id);
                }
            }
            Err(e) => tracing::warn!(error = %e, "cannot read address leases"),
        }

        match fs::read_dir(self.cfg.dir.join("netns")) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let keep = entry.file_name().to_str().is_some_and(|name| running.contains(name));
                    if !keep {
                        netns::destroy(&entry.path());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(error = %e, "cannot list network namespaces"),
        }

        match self.nft.tagged_containers() {
            Ok(tagged) => {
                for id in tagged.iter().filter(|id| !running.contains(*id)) {
                    if let Err(e) = self.nft.delete_container(id) {
                        tracing::warn!(id = %id, error = %e, "cannot delete port rules");
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "cannot list port rules"),
        }

        if let Err(e) = self.delete_stray_links(running) {
            tracing::warn!(error = %e, "cannot remove stray bridge links");
        }
    }

    fn lock(&self) -> MutexGuard<'_, bool> {
        // The flag is valid whatever happened while it was held.
        self.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// All leases, without creating the state directory when there are none.
    fn leases(&self) -> Result<BTreeMap<String, Ipv4Addr>, NetError> {
        let path = self.cfg.dir.join("ipam.json");
        if !path.try_exists().map_err(|e| NetError::io(format!("checking {}", path.display()), e))? {
            return Ok(BTreeMap::new());
        }
        self.ipam.leases()
    }

    fn attach_locked(&self, ready: &mut bool, id: &str, ports: &[PortMapping]) -> Result<Attached, NetError> {
        if !ports.is_empty() {
            self.check_ports(id, ports)?;
        }
        if *ready {
            // Cheap when present; restores a table flushed by someone else.
            self.nft.ensure_table().map_err(unavailable)?;
        } else {
            self.ensure_host().map_err(unavailable)?;
            *ready = true;
        }
        let ip = self.ipam.allocate(id)?;

        // Leftovers of an earlier run of this container.
        let path = self.cfg.netns_path(id);
        let veth = veth_name(id);
        let mut host = Netlink::open()?;
        delete_link(&mut host, &veth)?;
        netns::destroy(&path);
        self.nft.delete_container(id)?;

        netns::create(&path)?;

        let ns = File::open(&path).map_err(|e| NetError::io(format!("open netns {}", path.display()), e))?;
        host.add_veth(&veth, CONTAINER_IF, ns.as_fd())?;
        let index = require_link(&mut host, &veth)?;
        let bridge = require_link(&mut host, &self.cfg.bridge)?;
        host.set_master(index, bridge)?;
        host.set_up(index)?;

        let gateway = self.cfg.subnet.gateway();
        let mut inside = Netlink::open_in(&path)?;
        let lo = require_link(&mut inside, "lo")?;
        inside.set_up(lo)?;
        let eth = require_link(&mut inside, CONTAINER_IF)?;
        inside.add_addr4(eth, ip, self.cfg.subnet.prefix)?;
        inside.set_up(eth)?;
        inside.add_default_route4(gateway)?;

        if !ports.is_empty() {
            self.nft.add_ports(id, ip, ports)?;
        }
        Ok(Attached { ip, gateway, netns: path, veth })
    }

    /// Fails if a host port is claimed twice, by another container, or by a
    /// host process. Drops the rules `id` itself left behind, which would
    /// otherwise count against it.
    fn check_ports(&self, id: &str, ports: &[PortMapping]) -> Result<(), NetError> {
        let mut wanted: Vec<(Protocol, Option<Ipv4Addr>, u16)> = Vec::with_capacity(ports.len());
        for port in ports {
            if port.host_port == 0 || port.container_port == 0 {
                return Err(NetError::Invalid("port 0 cannot be published".to_string()));
            }
            let address = match &port.host_ip {
                None => None,
                Some(s) => Some(s.parse::<Ipv4Addr>().map_err(|_| NetError::Invalid(format!("host address {s:?}")))?),
            };
            let entry = (port.protocol, address.filter(|a| !a.is_unspecified()), port.host_port);
            if wanted.iter().any(|other| overlaps(*other, entry)) {
                return Err(in_use(entry));
            }
            wanted.push(entry);
        }

        self.nft.delete_container(id).map_err(unavailable)?;
        let reserved = self.nft.reserved_ports().map_err(unavailable)?;
        for entry in wanted {
            if reserved.iter().any(|other| overlaps(*other, entry)) {
                return Err(in_use(entry));
            }
            trial_bind(entry)?;
        }
        Ok(())
    }

    /// Creates the bridge, enables forwarding and installs the nft table.
    fn ensure_host(&self) -> Result<(), NetError> {
        // Checked first so a host without nft is left untouched.
        if !self.nft.available() {
            return Err(NetError::Unavailable(format!("cannot run {}", self.cfg.nft_bin.display())));
        }
        let bridge = &self.cfg.bridge;
        let mut nl = Netlink::open()?;
        if nl.link_index(bridge)?.is_none() {
            nl.add_bridge(bridge)?;
        }
        let index = require_link(&mut nl, bridge)?;
        nl.add_addr4(index, self.cfg.subnet.gateway(), self.cfg.subnet.prefix)?;
        nl.set_up(index)?;

        enable_ip_forward()?;
        // The table (with its loopback guard) goes in before route_localnet is enabled.
        self.nft.ensure_table()?;
        write_sysctl(&format!("/proc/sys/net/ipv4/conf/{bridge}/route_localnet"))?;
        crate::docker::allow(bridge);
        Ok(())
    }

    fn detach_locked(&self, id: &str) {
        let veth = veth_name(id);
        if let Err(e) = Netlink::open().and_then(|mut nl| delete_link(&mut nl, &veth)) {
            tracing::warn!(id = %id, veth = %veth, error = %e, "cannot delete veth");
        }
        if let Err(e) = self.nft.delete_container(id) {
            tracing::warn!(id = %id, error = %e, "cannot delete port rules");
        }
        // An ID that is not a plain file name never had a namespace.
        if valid_id(id) {
            netns::destroy(&self.cfg.netns_path(id));
        }
        let released = self.leases().and_then(|leases| match leases.contains_key(id) {
            true => self.ipam.release(id),
            false => Ok(()),
        });
        if let Err(e) = released {
            tracing::warn!(id = %id, error = %e, "cannot release address");
        }
    }

    /// Deletes bridge ports that belong to no lease and no running container.
    fn delete_stray_links(&self, running: &HashSet<String>) -> Result<(), NetError> {
        let mut nl = Netlink::open()?;
        let Some(bridge) = nl.link_index(&self.cfg.bridge)? else {
            return Ok(());
        };
        // Without the leases nothing can be told apart, so an error stops here.
        let leases = self.leases()?;
        let keep: HashSet<String> = leases.keys().chain(running).map(|id| veth_name(id)).collect();
        for (index, name) in nl.links_with_master(bridge)? {
            if !keep.contains(&name)
                && let Err(e) = nl.del_link(index)
            {
                tracing::warn!(link = %name, error = %e, "cannot delete stray link");
            }
        }
        Ok(())
    }
}

/// Whether `id` is safe as a file name and in an nft comment.
fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id != "."
        && id != ".."
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Whether two published ports claim the same host socket. No address means
/// every address.
fn overlaps(a: (Protocol, Option<Ipv4Addr>, u16), b: (Protocol, Option<Ipv4Addr>, u16)) -> bool {
    a.0 == b.0 && a.2 == b.2 && (a.1.is_none() || b.1.is_none() || a.1 == b.1)
}

fn in_use((protocol, _, port): (Protocol, Option<Ipv4Addr>, u16)) -> NetError {
    NetError::PortInUse(format!("port {port}/{protocol} is already allocated"))
}

/// Binds the host port and releases it at once, to find a host process on it.
fn trial_bind(entry: (Protocol, Option<Ipv4Addr>, u16)) -> Result<(), NetError> {
    let (protocol, address, port) = entry;
    let address = (address.unwrap_or(Ipv4Addr::UNSPECIFIED), port);
    let bound = match protocol {
        Protocol::Tcp => TcpListener::bind(address).map(drop),
        Protocol::Udp => UdpSocket::bind(address).map(drop),
    };
    bound.map_err(|e| match e.kind() {
        io::ErrorKind::AddrInUse => in_use(entry),
        _ => NetError::io(format!("cannot publish port {port}/{protocol} on {}", address.0), e),
    })
}

fn unavailable(cause: NetError) -> NetError {
    let cause = match cause {
        NetError::Unavailable(message) => message,
        other => other.to_string(),
    };
    NetError::Unavailable(format!("bridge networking needs nft and CAP_NET_ADMIN: {cause}"))
}

fn require_link(nl: &mut Netlink, name: &str) -> Result<u32, NetError> {
    nl.link_index(name)?.ok_or(NetError::Netlink { op: "find link", errno: libc::ENODEV })
}

fn delete_link(nl: &mut Netlink, name: &str) -> Result<(), NetError> {
    match nl.link_index(name)? {
        Some(index) => nl.del_link(index),
        None => Ok(()),
    }
}

fn write_sysctl(path: &str) -> Result<(), NetError> {
    fs::write(path, "1").map_err(|e| NetError::io(format!("writing {path}"), e))
}

/// Turns IPv4 forwarding on if it is off. It is deliberately never turned off.
fn enable_ip_forward() -> Result<(), NetError> {
    const PATH: &str = "/proc/sys/net/ipv4/ip_forward";
    let value = fs::read_to_string(PATH).map_err(|e| NetError::io(format!("reading {PATH}"), e))?;
    if value.trim() == "0" {
        write_sysctl(PATH)?;
        tracing::info!("enabled net.ipv4.ip_forward");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(dir: &std::path::Path) -> BridgeNet {
        let mut cfg = NetConfig::new(dir.join("network"));
        cfg.nft_bin = PathBuf::from("/nonexistent/nft");
        cfg.bridge = "rsdnone0".to_string();
        BridgeNet::new(cfg)
    }

    fn mapping(host_ip: Option<&str>, host_port: u16) -> PortMapping {
        PortMapping { host_ip: host_ip.map(str::to_string), host_port, container_port: 80, protocol: Protocol::Tcp }
    }

    #[test]
    fn missing_state_has_no_address_and_no_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let net = net(dir.path());
        assert!(!net.available());
        net.detach("abc");
        net.reconcile(&HashSet::new());
        assert_eq!(net.address("abc"), None);
        assert!(!dir.path().join("network").exists());
    }

    #[test]
    fn duplicate_ports_and_hostile_ids_are_rejected_first() {
        let dir = tempfile::tempdir().unwrap();
        let net = net(dir.path());
        let ports = [mapping(None, 8080), mapping(Some("127.0.0.1"), 8080)];
        assert!(matches!(net.attach("abc", &ports), Err(NetError::PortInUse(_))));
        for id in ["", ".", "..", "a/b"] {
            assert!(matches!(net.attach(id, &[]), Err(NetError::Invalid(_))), "{id:?}");
        }
        assert!(matches!(net.attach("abc", &[]), Err(NetError::Unavailable(_))));
        assert!(!dir.path().join("network").exists());
    }

    #[test]
    fn ports_overlap_by_protocol_port_and_address() {
        let ip = |last| Some(Ipv4Addr::new(10, 0, 0, last));
        assert!(overlaps((Protocol::Tcp, None, 80), (Protocol::Tcp, ip(1), 80)));
        assert!(overlaps((Protocol::Tcp, ip(1), 80), (Protocol::Tcp, ip(1), 80)));
        assert!(!overlaps((Protocol::Tcp, ip(1), 80), (Protocol::Tcp, ip(2), 80)));
        assert!(!overlaps((Protocol::Tcp, None, 80), (Protocol::Udp, None, 80)));
        assert!(!overlaps((Protocol::Tcp, None, 80), (Protocol::Tcp, None, 81)));
    }
}
