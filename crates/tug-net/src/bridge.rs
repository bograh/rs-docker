//! The bridge network: lazy host setup and per-container attach, detach and
//! reconcile, built on netlink, netns, IPAM and nftables.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use tug_api::container::{PortMapping, Protocol};

use crate::{Ipam, NetConfig, NetError, Netlink, Nft, netns, veth_name};

/// Name of the interface inside a container.
const CONTAINER_IF: &str = "eth0";
/// How long `attach` waits for an address held by a link that is being deleted.
const ADDRESS_WAIT: Duration = Duration::from_secs(2);
/// How long attaching a container without ports trusts the last check of the nft table.
const TABLE_RECHECK: Duration = Duration::from_secs(5);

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
    shared: Arc<Shared>,
}

struct Shared {
    /// The lock also serialises attach, detach and reconcile, which keeps the
    /// port conflict check and the rule insertion atomic within this process.
    state: Mutex<State>,
    /// Notified whenever an entry leaves `State::deleting`.
    deleted: Condvar,
}

#[derive(Default)]
struct State {
    /// Whether the host side is set up.
    ready: bool,
    /// Detached containers whose veth is being deleted in the background. They
    /// keep their lease until it is gone, so nobody else gets an address the
    /// old link could still answer for. The number tells deletions of one ID
    /// apart: a deletion overtaken by a new attach must not release its lease.
    deleting: HashMap<String, u64>,
    last_deletion: u64,
    /// Containers that may own nft rules, so that `nft` is not run for the others.
    /// `None` until the rules have been listed: then any container may.
    rule_owners: Option<HashSet<String>>,
    /// When the table was last known to be there.
    table_checked: Option<Instant>,
}

impl State {
    fn may_own_rules(&self, id: &str) -> bool {
        self.rule_owners.as_ref().is_none_or(|owners| owners.contains(id))
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is valid whatever happened while it was held.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a background deletion to finish, at most until `deadline`.
    fn wait_deleted<'a>(&self, state: MutexGuard<'a, State>, deadline: Instant) -> MutexGuard<'a, State> {
        let left = deadline.saturating_duration_since(Instant::now());
        self.deleted.wait_timeout(state, left).unwrap_or_else(|e| e.into_inner()).0
    }
}

impl BridgeNet {
    pub fn new(cfg: NetConfig) -> Self {
        let ipam = Ipam::new(&cfg);
        let nft = Nft::new(&cfg);
        let shared = Arc::new(Shared { state: Mutex::default(), deleted: Condvar::new() });
        BridgeNet { cfg, ipam, nft, shared }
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
        let deadline = Instant::now() + ADDRESS_WAIT;
        let mut state = self.shared.lock();
        loop {
            let result = self.attach_locked(&mut state, id, ports);
            if matches!(result, Err(NetError::Exhausted)) && !state.deleting.is_empty() && Instant::now() < deadline {
                state = self.shared.wait_deleted(state, deadline);
                continue;
            }
            if result.is_err() {
                // The host setup may have been removed behind our back.
                state.ready = false;
            }
            return result;
        }
    }

    /// Removes everything belonging to `id`. Idempotent and best-effort.
    ///
    /// The port rules and the namespace are gone on return. The host's veth and
    /// the address lease follow in the background, because deleting a link
    /// blocks for tens of milliseconds in the kernel; see [`Self::settle`]. If
    /// the process exits first, `reconcile` finishes the job.
    pub fn detach(&self, id: &str) {
        let mut state = self.shared.lock();
        self.remove_rules_and_netns(&mut state, id);
        if state.deleting.contains_key(id) {
            return;
        }
        let veth = veth_name(id);
        match Netlink::open().and_then(|mut nl| nl.link_index(&veth)) {
            Ok(Some(index)) => self.delete_in_background(&mut state, id, index),
            Ok(None) => release(&self.ipam, id),
            Err(e) => {
                tracing::warn!(id = %id, veth = %veth, error = %e, "cannot find veth");
                release(&self.ipam, id);
            }
        }
    }

    /// Waits until the links of all detached containers are deleted and their
    /// addresses released, at most `timeout`. Returns whether they are.
    pub fn settle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock();
        while !state.deleting.is_empty() {
            if Instant::now() >= deadline {
                return false;
            }
            state = self.shared.wait_deleted(state, deadline);
        }
        true
    }

    /// Removes the state of every container not in `running`. Never creates
    /// the bridge or the table.
    pub fn reconcile(&self, running: &HashSet<String>) {
        let mut state = self.shared.lock();

        match self.leases() {
            Ok(leases) => {
                for id in leases.keys().filter(|id| !running.contains(*id)) {
                    self.detach_locked(&mut state, id);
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
                state.rule_owners.get_or_insert_default().extend(tagged.iter().cloned());
                for id in tagged.iter().filter(|id| !running.contains(*id)) {
                    if let Err(e) = self.delete_rules(&mut state, id) {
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

    /// All leases, without creating the state directory when there are none.
    fn leases(&self) -> Result<BTreeMap<String, Ipv4Addr>, NetError> {
        existing_leases(&self.ipam)
    }

    fn attach_locked(&self, state: &mut State, id: &str, ports: &[PortMapping]) -> Result<Attached, NetError> {
        if !ports.is_empty() {
            self.check_ports(state, id, ports)?;
        }
        if !state.ready {
            self.ensure_host().map_err(unavailable)?;
            state.ready = true;
            state.table_checked = Some(Instant::now());
        } else if !ports.is_empty() || state.table_checked.is_none_or(|at| at.elapsed() >= TABLE_RECHECK) {
            // Restores a table flushed by someone else. It costs an `nft` run, so
            // containers without ports only pay for it now and then.
            self.nft.ensure_table().map_err(unavailable)?;
            state.table_checked = Some(Instant::now());
        }
        if state.rule_owners.is_none() {
            match self.nft.tagged_containers() {
                Ok(tagged) => state.rule_owners = Some(tagged.into_iter().collect()),
                Err(e) => tracing::warn!(error = %e, "cannot list port rules"),
            }
        }
        let ip = self.ipam.allocate(id)?;
        // The lease is ours again: an unfinished deletion must not release it.
        if state.deleting.remove(id).is_some() {
            self.shared.deleted.notify_all();
        }

        // Leftovers of an earlier run of this container.
        let path = self.cfg.netns_path(id);
        let veth = veth_name(id);
        let mut host = Netlink::open()?;
        delete_link(&mut host, &veth)?;
        netns::destroy(&path);
        self.delete_rules(state, id)?;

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
            // Recorded first, so that a batch that failed half way is still cleaned up.
            if let Some(owners) = state.rule_owners.as_mut() {
                owners.insert(id.to_string());
            }
            self.nft.add_ports(id, ip, ports)?;
        }
        Ok(Attached { ip, gateway, netns: path, veth })
    }

    /// Fails if a host port is claimed twice, by another container, or by a
    /// host process. Drops the rules `id` itself left behind, which would
    /// otherwise count against it.
    fn check_ports(&self, state: &mut State, id: &str, ports: &[PortMapping]) -> Result<(), NetError> {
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

        self.delete_rules(state, id).map_err(unavailable)?;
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

    /// Deletes `id`'s port rules, if it may have any.
    fn delete_rules(&self, state: &mut State, id: &str) -> Result<(), NetError> {
        if !state.may_own_rules(id) {
            return Ok(());
        }
        self.nft.delete_container(id)?;
        if let Some(owners) = state.rule_owners.as_mut() {
            owners.remove(id);
        }
        Ok(())
    }

    /// `detach`, all of it before returning.
    fn detach_locked(&self, state: &mut State, id: &str) {
        let veth = veth_name(id);
        if let Err(e) = Netlink::open().and_then(|mut nl| delete_link(&mut nl, &veth)) {
            tracing::warn!(id = %id, veth = %veth, error = %e, "cannot delete veth");
        }
        self.remove_rules_and_netns(state, id);
        release(&self.ipam, id);
    }

    fn remove_rules_and_netns(&self, state: &mut State, id: &str) {
        if let Err(e) = self.delete_rules(state, id) {
            tracing::warn!(id = %id, error = %e, "cannot delete port rules");
        }
        // An ID that is not a plain file name never had a namespace.
        if valid_id(id) {
            netns::destroy(&self.cfg.netns_path(id));
        }
    }

    /// Deletes link `index` of `id` on its own thread, then releases the lease
    /// unless `id` was attached again meanwhile.
    fn delete_in_background(&self, state: &mut State, id: &str, index: u32) {
        state.last_deletion += 1;
        let deletion = state.last_deletion;
        state.deleting.insert(id.to_string(), deletion);
        let (shared, ipam, owned_id) = (self.shared.clone(), self.ipam.clone(), id.to_string());
        let spawned = thread::Builder::new().name("tug-veth".to_string()).spawn(move || {
            // By index, not by name: a new attach may already have reused the name.
            delete_index(&owned_id, index);
            let mut state = shared.lock();
            if state.deleting.get(&owned_id) == Some(&deletion) {
                release(&ipam, &owned_id);
                state.deleting.remove(&owned_id);
                shared.deleted.notify_all();
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(id = %id, error = %e, "cannot spawn veth thread; deleting it now");
            delete_index(id, index);
            release(&self.ipam, id);
            state.deleting.remove(id);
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

fn delete_index(id: &str, index: u32) {
    if let Err(e) = Netlink::open().and_then(|mut nl| nl.del_link(index)) {
        tracing::warn!(id = %id, error = %e, "cannot delete veth");
    }
}

fn existing_leases(ipam: &Ipam) -> Result<BTreeMap<String, Ipv4Addr>, NetError> {
    if ipam.exists()? { ipam.leases() } else { Ok(BTreeMap::new()) }
}

fn release(ipam: &Ipam, id: &str) {
    let released = existing_leases(ipam).and_then(|leases| match leases.contains_key(id) {
        true => ipam.release(id),
        false => Ok(()),
    });
    if let Err(e) = released {
        tracing::warn!(id = %id, error = %e, "cannot release address");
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
        cfg.bridge = "tugnone0".to_string();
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

    /// An `nft` that logs its arguments and lists a table with one rule, owned by `old`.
    fn fake_nft(dir: &std::path::Path) -> (BridgeNet, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (bin, log) = (dir.join("nft"), dir.join("nft.log"));
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{}'
if [ "$1" = -j ]; then
    echo '{{"nftables":[{{"rule":{{"chain":"prerouting","handle":1,"comment":"tug:old","expr":[]}}}}]}}'
else
    cat > /dev/null
fi
"#,
            log.display()
        );
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        // Another test's fork can hold the script open for writing for a moment.
        while std::process::Command::new(&bin).stdin(std::process::Stdio::null()).output().is_err() {
            thread::sleep(Duration::from_millis(5));
        }
        fs::write(&log, "").unwrap();
        let mut cfg = NetConfig::new(dir.join("network"));
        cfg.nft_bin = bin;
        cfg.bridge = "tugnone0".to_string();
        (BridgeNet::new(cfg), log)
    }

    fn runs(log: &std::path::Path) -> usize {
        fs::read_to_string(log).unwrap().lines().count()
    }

    #[test]
    fn portless_attach_and_detach_do_not_run_nft_once_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let (net, log) = fake_nft(dir.path());
        {
            let mut state = net.shared.lock();
            state.ready = true;
            state.table_checked = Some(Instant::now());
            state.rule_owners = Some(HashSet::new());
        }
        // Fails at the namespace without root, after every step that could run nft.
        let _ = net.attach("abc", &[]);
        net.detach("abc");
        assert!(net.settle(Duration::from_secs(5)));
        assert_eq!(runs(&log), 0);
    }

    #[test]
    fn rules_are_deleted_only_for_containers_that_may_own_some() {
        let dir = tempfile::tempdir().unwrap();
        let (net, log) = fake_nft(dir.path());

        // Nothing listed yet: any container may own rules.
        net.detach("abc");
        assert_eq!(runs(&log), 1);

        // Reconcile learns the owners; `old` is running, so its rules stay.
        net.reconcile(&HashSet::from(["old".to_string()]));
        assert_eq!(runs(&log), 2);
        net.detach("abc");
        assert_eq!(runs(&log), 2);

        // `old` is listed, deleted, and then forgotten.
        net.detach("old");
        assert_eq!(runs(&log), 4, "list and delete");
        net.detach("old");
        assert_eq!(runs(&log), 4);
    }

    #[test]
    fn a_failed_delete_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let net = net(dir.path());
        net.shared.lock().rule_owners = Some(HashSet::from(["abc".to_string()]));
        net.detach("abc");
        assert!(net.shared.lock().may_own_rules("abc"));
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
