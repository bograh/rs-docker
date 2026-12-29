//! Bridge networking against the real kernel. Needs root and `nft`.
#![cfg(feature = "root-tests")]

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::fd::AsFd;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use tug_api::container::{PortMapping, Protocol};
use tug_net::{Attached, BridgeNet, NetConfig, NetError, Netlink, Nft, netns, veth_name};

const GATEWAY: Ipv4Addr = Ipv4Addr::new(172, 31, 250, 1);
const TIMEOUT: Duration = Duration::from_secs(3);

/// The tests share one subnet.
static SERIAL: Mutex<()> = Mutex::new(());
static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Fixture {
    net: BridgeNet,
    attached: Vec<String>,
    dir: tempfile::TempDir,
    _serial: MutexGuard<'static, ()>,
}

fn fixture() -> Fixture {
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut cfg = NetConfig::new(dir.path().join("network"));
    cfg.bridge = format!("tugt{}n{n}", pid % 100_000);
    cfg.subnet = "172.31.250.0/24".parse().unwrap();
    cfg.nft_table = format!("tug_test_{pid}");
    Fixture { net: BridgeNet::new(cfg), attached: Vec::new(), dir, _serial: serial }
}

impl Fixture {
    fn attach(&mut self, id: &str, ports: &[PortMapping]) -> Result<Attached, NetError> {
        self.attached.push(id.to_string());
        self.net.attach(id, ports)
    }

    fn bridge_index(&self) -> u32 {
        link_index(&self.net.config().bridge).expect("bridge exists")
    }

    fn bridge_ports(&self) -> Vec<String> {
        let links = Netlink::open().unwrap().links_with_master(self.bridge_index()).unwrap();
        links.into_iter().map(|(_, name)| name).collect()
    }

    fn nft(&self) -> Nft {
        Nft::new(self.net.config())
    }

    /// Number of rules tagged with `id`.
    fn rules_of(&self, id: &str) -> usize {
        let listing = nft(&["list", "table", "ip", &self.net.config().nft_table]);
        listing.matches(&format!("comment \"tug:{id}\"")).count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for id in &self.attached {
            self.net.detach(id);
        }
        self.net.reconcile(&HashSet::new());
        if let Ok(mut nl) = Netlink::open()
            && let Ok(Some(index)) = nl.link_index(&self.net.config().bridge)
        {
            let _ = nl.del_link(index);
        }
        let _ = self.nft().delete_table();
        tug_net::docker::revoke(&self.net.config().bridge);
    }
}

fn nft(args: &[&str]) -> String {
    let out = Command::new("nft").args(args).output().unwrap();
    assert!(out.status.success(), "nft {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn link_index(name: &str) -> Option<u32> {
    Netlink::open().unwrap().link_index(name).unwrap()
}

/// Runs `f` inside the namespace; sockets it creates stay there.
fn inside<T: Send + 'static>(ns: &Path, f: impl FnOnce() -> T + Send + 'static) -> T {
    netns::run_in(ns, f).unwrap()
}

fn has_link(ns: &Path, name: &'static str) -> bool {
    inside(ns, move || link_index(name)).is_some()
}

fn connect(addr: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

fn read_all(mut stream: TcpStream) -> String {
    let mut out = String::new();
    stream.read_to_string(&mut out).unwrap();
    out
}

/// Answers every connection with "pong" until the test process exits.
fn serve_pong(listener: TcpListener) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let _ = stream.write_all(b"pong");
        }
    });
}

fn listen_in(ns: &Path, port: u16) -> TcpListener {
    inside(ns, move || TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))).unwrap()
}

/// Checks `ns` can reach a listener on the gateway, which needs `eth0` up.
fn assert_reaches_gateway(ns: &Path) {
    let listener = TcpListener::bind((GATEWAY, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    serve_pong(listener);
    let stream = inside(ns, move || connect(addr)).unwrap();
    assert_eq!(read_all(stream), "pong");
}

fn mapping(host_port: u16, container_port: u16, protocol: Protocol) -> PortMapping {
    PortMapping { host_ip: None, host_port, container_port, protocol }
}

fn free_tcp_port() -> u16 {
    TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap().local_addr().unwrap().port()
}

fn free_udp_port() -> u16 {
    UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap().local_addr().unwrap().port()
}

#[test]
fn attach_creates_bridge_veth_netns_and_address() {
    let mut fx = fixture();
    let a = fx.attach("a1", &[]).unwrap();

    assert_eq!(a.ip, Ipv4Addr::new(172, 31, 250, 2));
    assert_eq!(a.gateway, GATEWAY);
    assert_eq!(a.veth, veth_name("a1"));
    assert_eq!(fx.net.address("a1"), Some(a.ip));
    TcpListener::bind((GATEWAY, 0)).expect("the bridge holds the gateway address");
    assert_eq!(fx.bridge_ports(), std::slice::from_ref(&a.veth));
    assert!(netns::is_mounted(&a.netns));
    assert!(has_link(&a.netns, "eth0"));

    // lo is up.
    let ping = inside(&a.netns, || {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        connect(listener.local_addr()?).map(drop)
    });
    ping.unwrap();
    assert_reaches_gateway(&a.netns);

    let leases = fs::read_to_string(fx.net.config().dir.join("ipam.json")).unwrap();
    assert!(leases.contains("\"a1\":\"172.31.250.2\""), "{leases}");
}

#[test]
fn second_attach_gets_next_ip_and_is_isolated_from_first() {
    let mut fx = fixture();
    let a = fx.attach("a1", &[]).unwrap();
    let b = fx.attach("a2", &[]).unwrap();
    assert_eq!(a.ip, Ipv4Addr::new(172, 31, 250, 2));
    assert_eq!(b.ip, Ipv4Addr::new(172, 31, 250, 3));
    assert_ne!(a.netns, b.netns);

    serve_pong(listen_in(&a.netns, 80));
    let addr = SocketAddr::from((a.ip, 80));
    let stream = inside(&b.netns, move || connect(addr)).unwrap();
    assert_eq!(read_all(stream), "pong");
}

#[test]
fn detach_removes_everything() {
    let mut fx = fixture();
    let a = fx.attach("a1", &[mapping(free_tcp_port(), 80, Protocol::Tcp)]).unwrap();

    for _ in 0..2 {
        fx.net.detach("a1");
        assert!(!a.netns.exists());
        assert_eq!(fx.rules_of("a1"), 0);
        assert!(fx.net.settle(TIMEOUT));
        assert_eq!(link_index(&a.veth), None);
        assert_eq!(fx.net.address("a1"), None);
        // The bridge is shared and stays.
        fx.bridge_index();
    }
}

/// The veth is deleted in the background, but an address is never leased to
/// another container while the link that had it still exists.
#[test]
fn address_is_not_reused_before_the_old_link_is_gone() {
    let mut fx = fixture();
    let mut old = fx.attach("a0", &[]).unwrap();
    for n in 1..10 {
        fx.net.detach(&format!("a{}", n - 1));
        let new = fx.attach(&format!("a{n}"), &[]).unwrap();
        assert!(new.ip != old.ip || link_index(&old.veth).is_none(), "{} was reused early", old.ip);
        assert_reaches_gateway(&new.netns);
        old = new;
    }
}

#[test]
fn reattach_right_after_detach_keeps_the_lease() {
    let mut fx = fixture();
    let first = fx.attach("a1", &[]).unwrap();
    for _ in 0..5 {
        fx.net.detach("a1");
        assert_eq!(fx.attach("a1", &[]).unwrap(), first);
        assert!(fx.net.settle(TIMEOUT));
        // Give an overtaken deletion time to do damage.
        thread::sleep(Duration::from_millis(100));
        assert_eq!(fx.net.address("a1"), Some(first.ip));
        assert_eq!(fx.bridge_ports(), std::slice::from_ref(&first.veth));
        assert_reaches_gateway(&first.netns);
    }
}

#[test]
fn attach_waits_for_an_address_that_is_being_released() {
    let mut fx = fixture();
    let mut cfg = fx.net.config().clone();
    // Five addresses besides the gateway.
    cfg.subnet = "172.31.250.0/29".parse().unwrap();
    fx.net = BridgeNet::new(cfg);
    let first = fx.attach("a1", &[]).unwrap();
    for n in 2..=5 {
        fx.attach(&format!("a{n}"), &[]).unwrap();
    }
    assert!(matches!(fx.attach("a6", &[]), Err(NetError::Exhausted)));
    fx.net.detach("a1");
    assert_eq!(fx.attach("a6", &[]).unwrap().ip, first.ip);
}

#[test]
fn published_port_reachable_from_host_localhost_and_gateway() {
    let mut fx = fixture();
    let port = free_tcp_port();
    let p = fx.attach("p1", &[mapping(port, 80, Protocol::Tcp)]).unwrap();
    serve_pong(listen_in(&p.netns, 80));

    let targets = [SocketAddr::from((Ipv4Addr::LOCALHOST, port)), SocketAddr::from((GATEWAY, port))];
    for addr in targets {
        assert_eq!(read_all(connect(addr).unwrap()), "pong", "{addr}");
    }
    fx.net.detach("p1");
    for addr in targets {
        let error = connect(addr).expect_err("unpublished");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused, "{addr}");
    }
}

#[test]
fn udp_published_port_roundtrips() {
    let mut fx = fixture();
    let port = free_udp_port();
    let p = fx.attach("u1", &[mapping(port, 53, Protocol::Udp)]).unwrap();
    let server = inside(&p.netns, || UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 53))).unwrap();
    thread::spawn(move || {
        let mut buf = [0; 64];
        while let Ok((n, peer)) = server.recv_from(&mut buf) {
            let _ = server.send_to(&buf[..n], peer);
        }
    });

    for target in [Ipv4Addr::LOCALHOST, GATEWAY] {
        let client = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        client.connect((target, port)).unwrap();
        client.send(b"ping").unwrap();
        let mut buf = [0; 64];
        let n = client.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"ping", "{target}");
    }
}

#[test]
fn port_conflict_is_detected_before_any_state_changes() {
    let mut fx = fixture();
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let ports = [mapping(port, 80, Protocol::Tcp)];

    assert!(matches!(fx.attach("c1", &ports), Err(NetError::PortInUse(_))));
    assert_eq!(fx.net.address("c1"), None);
    assert_eq!(link_index(&veth_name("c1")), None);
    assert!(!fx.net.config().netns_path("c1").exists());

    drop(listener);
    fx.attach("p1", &ports).unwrap();
    assert!(matches!(fx.attach("c2", &ports), Err(NetError::PortInUse(_))));
    assert_eq!(fx.net.address("c2"), None);
    assert_eq!(fx.rules_of("p1"), 2);
}

#[test]
fn reconcile_removes_orphans_keeps_running() {
    let mut fx = fixture();
    let r1 = fx.attach("r1", &[mapping(free_tcp_port(), 80, Protocol::Tcp)]).unwrap();
    let r2 = fx.attach("r2", &[mapping(free_tcp_port(), 80, Protocol::Tcp)]).unwrap();

    // A veth and a namespace file that nothing owns.
    let other_ns = fx.dir.path().join("stray-peer");
    netns::create(&other_ns).unwrap();
    let mut nl = Netlink::open().unwrap();
    nl.add_veth("tugzzz0001", "eth9", File::open(&other_ns).unwrap().as_fd()).unwrap();
    let stray = link_index("tugzzz0001").unwrap();
    nl.set_master(stray, fx.bridge_index()).unwrap();
    let stray_ns = fx.net.config().netns_path("stray");
    netns::create(&stray_ns).unwrap();

    fx.net.reconcile(&HashSet::from(["r1".to_string()]));

    let left = (link_index("tugzzz0001"), stray_ns.exists());
    netns::destroy(&other_ns);
    assert_eq!(left, (None, false));

    assert_eq!(link_index(&r2.veth), None);
    assert!(!r2.netns.exists());
    assert_eq!(fx.net.address("r2"), None);
    assert_eq!(fx.rules_of("r2"), 0);

    assert_eq!(fx.bridge_ports(), std::slice::from_ref(&r1.veth));
    assert!(netns::is_mounted(&r1.netns));
    assert_eq!(fx.net.address("r1"), Some(r1.ip));
    assert_eq!(fx.rules_of("r1"), 2);
    assert!(has_link(&r1.netns, "eth0"));
    assert_reaches_gateway(&r1.netns);
}

/// A table that is not tug's, removed even if the test fails.
struct Sentinel(String);

impl Drop for Sentinel {
    fn drop(&mut self) {
        let _ = Command::new("nft").args(["delete", "table", "ip", &self.0]).status();
    }
}

#[test]
fn foreign_nft_tables_are_untouched() {
    let mut fx = fixture();
    let sentinel = Sentinel(format!("tug_test_sentinel_{}", std::process::id()));
    nft(&["add", "table", "ip", &sentinel.0]);
    nft(&["add", "chain", "ip", &sentinel.0, "keep"]);
    let before = nft(&["list", "table", "ip", &sentinel.0]);

    fx.attach("f1", &[mapping(free_tcp_port(), 80, Protocol::Tcp)]).unwrap();
    fx.net.detach("f1");
    fx.net.reconcile(&HashSet::new());
    fx.nft().delete_table().unwrap();

    assert_eq!(nft(&["list", "table", "ip", &sentinel.0]), before);
}

#[test]
fn attach_is_idempotent_for_same_id() {
    let mut fx = fixture();
    let ports = [mapping(free_tcp_port(), 80, Protocol::Tcp)];
    let first = fx.attach("a1", &ports).unwrap();
    let second = fx.attach("a1", &ports).unwrap();

    assert_eq!(first, second);
    assert_eq!(fx.bridge_ports(), std::slice::from_ref(&second.veth));
    assert_eq!(fx.rules_of("a1"), 2);
    assert_reaches_gateway(&second.netns);
}

#[test]
fn portless_attach_and_detach_run_no_nft_after_setup() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = fixture();
    let (bin, log) = (f.dir.path().join("nft"), f.dir.path().join("nft.log"));
    fs::write(&bin, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexec nft \"$@\"\n", log.display())).unwrap();
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = f.net.config().clone();
    cfg.nft_bin = bin;
    f.net = BridgeNet::new(cfg);

    f.attach("first", &[]).unwrap();
    fs::write(&log, "").unwrap();
    f.attach("second", &[]).unwrap();
    f.net.detach("second");
    f.net.detach("first");
    assert_eq!(fs::read_to_string(&log).unwrap(), "");
}
