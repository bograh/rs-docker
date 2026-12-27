//! Bridge networking through a real `tugd`. Needs root, `nft` and the host's `nc`:
//! `cargo test -p tugd --features tugd/root-tests -- --test-threads=1`.
#![cfg(feature = "root-tests")]

mod support;

use std::io::Write;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use tug_api::ErrorCode;
use tug_api::container::{ContainerStatus, ContainerSummary, NetworkSetting, PortMapping, Protocol, WaitResponse};
use tug_client::client::{ClientError, image_path};
use tug_net::{BridgeNet, veth_name};
use support::{
    Daemon, docker_user_rules, free_port, host_nft_table, host_output, link_exists, req, req_net, run_capture,
};
use tokio::sync::{Mutex, MutexGuard};

/// Port the listener containers serve on.
const PORT: u16 = 8080;
/// Accepts one connection after another, printing what each sends. `-p` is for traditional
/// netcat; OpenBSD's rejects it together with `-l`.
const LISTENER: &str = "while :; do nc -l -p 8080 2>/dev/null || nc -l 8080 || exit 1; done";
const TIMEOUT: Duration = Duration::from_secs(10);

/// One bridge test at a time: they inspect and compare host-wide network state.
static SERIAL: Mutex<()> = Mutex::const_new(());

async fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().await
}

fn mapping(host_port: u16, container_port: u16) -> PortMapping {
    PortMapping { host_ip: None, host_port, container_port, protocol: Protocol::Tcp }
}

async fn ip_of(d: &Daemon, id: &str) -> Ipv4Addr {
    let ip = d.inspect(id).await.state.ip_address.expect("running bridge container has an address");
    ip.parse().expect("IPv4 address")
}

/// Create and start a container running `LISTENER`.
async fn start_listener(d: &Daemon, ports: Vec<PortMapping>) -> String {
    let id = d.create(&req_net(&["sh", "-c", LISTENER], ports)).await;
    d.start_container(&id).await;
    id
}

/// Connect (retrying while the listener is not up yet), send `line` and close.
async fn send_line(addr: SocketAddr, line: &str) {
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = loop {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
            Ok(s) => break s,
            Err(e) => assert!(Instant::now() < deadline, "cannot connect to {addr}: {e}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    stream.write_all(line.as_bytes()).expect("send");
    stream.shutdown(Shutdown::Write).expect("close");
}

async fn wait_log(d: &Daemon, id: &str, want: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let logs = String::from_utf8_lossy(&d.logs(id, false).await).into_owned();
        if logs.contains(want) {
            return;
        }
        assert!(Instant::now() < deadline, "{want:?} not in the logs of {id}: {logs:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn stop(d: &Daemon, id: &str) {
    d.client.post::<(), ()>(&format!("/containers/{id}/stop?t=1"), None).await.expect("stop");
}

async fn remove(d: &Daemon, id: &str) {
    d.client.delete::<()>(&format!("/containers/{id}")).await.expect("remove");
}

/// The error of a start that must fail.
async fn start_error(d: &Daemon, id: &str) -> tug_api::ApiError {
    let err = d.client.post::<(), ()>(&format!("/containers/{id}/start"), None).await.unwrap_err();
    let ClientError::Api(api) = err else { panic!("expected an API error, got {err:?}") };
    api
}

async fn summary(d: &Daemon, id: &str) -> ContainerSummary {
    let rows: Vec<ContainerSummary> = d.client.get("/containers?all=true").await.expect("ps");
    rows.into_iter().find(|c| c.id == id).expect("container listed")
}

fn leases(d: &Daemon) -> serde_json::Map<String, serde_json::Value> {
    let path = d.net_config().dir.join("ipam.json");
    let text = std::fs::read_to_string(&path).expect("ipam.json");
    let v: serde_json::Value = serde_json::from_str(&text).expect("ipam.json is JSON");
    v["leases"].as_object().expect("leases").clone()
}

fn rule_tag(id: &str) -> String {
    format!("comment \"tug:{id}\"")
}

/// Nothing of the container's network is left on the host or in the daemon's state.
fn assert_released(d: &Daemon, id: &str) {
    let cfg = d.net_config();
    // The link and then the lease go in the background, soon after the container.
    let deadline = Instant::now() + TIMEOUT;
    let leased = || cfg.dir.join("ipam.json").exists() && leases(d).contains_key(id);
    while (link_exists(&veth_name(id)) || leased()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!link_exists(&veth_name(id)), "veth of {id} is left");
    let table = host_nft_table(&cfg.nft_table);
    assert!(!table.contains(&rule_tag(id)), "nft rules of {id} are left: {table}");
    // No lease file means nothing was ever allocated.
    assert!(!leased(), "lease of {id} is left");
    assert!(std::fs::symlink_metadata(cfg.netns_path(id)).is_err(), "netns file of {id} is left");
}

#[tokio::test(flavor = "current_thread")]
async fn bridge_container_gets_ip_and_gateway_route() {
    let _serial = serial().await;
    let d = Daemon::start();
    let id = d.create(&req_net(&["sh", "-c", "sleep 100"], Vec::new())).await;
    d.start_container(&id).await;
    let i = d.inspect(&id).await;
    assert_eq!(i.network, NetworkSetting::Bridge);
    let ip = ip_of(&d, &id).await;
    assert!(d.net.subnet.contains(ip) && ip != d.gateway(), "{ip} not in {}", d.net.subnet);

    let listener = TcpListener::bind((d.gateway(), 0)).expect("bind on the gateway");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("address").port().to_string();
    let gateway = d.gateway().to_string();
    let (out, err, code, _) = d.exec_capture(&id, &["nc", "-z", "-w", "2", &gateway, &port]).await;
    assert_eq!(code, 0, "{}{}", String::from_utf8_lossy(&out), String::from_utf8_lossy(&err));
    listener.accept().expect("the container's connection");
}

#[tokio::test(flavor = "current_thread")]
async fn host_reaches_container_ip_directly() {
    let _serial = serial().await;
    let d = Daemon::start();
    let id = start_listener(&d, Vec::new()).await;
    let ip = ip_of(&d, &id).await;
    send_line(SocketAddr::from((ip, PORT)), "hello\n").await;
    wait_log(&d, &id, "hello").await;
}

#[tokio::test(flavor = "current_thread")]
async fn published_port_reachable_from_host() {
    let _serial = serial().await;
    let d = Daemon::start();
    let ports = vec![mapping(free_port(), PORT)];
    let host_port = ports[0].host_port;
    let id = start_listener(&d, ports.clone()).await;

    send_line(SocketAddr::from((Ipv4Addr::LOCALHOST, host_port)), "via-localhost\n").await;
    wait_log(&d, &id, "via-localhost").await;
    send_line(SocketAddr::from((d.gateway(), host_port)), "via-gateway\n").await;
    wait_log(&d, &id, "via-gateway").await;

    assert_eq!(summary(&d, &id).await.ports, ports);
    assert_eq!(d.inspect(&id).await.ports, ports);
    stop(&d, &id).await;
    assert!(summary(&d, &id).await.ports.is_empty());
    assert_eq!(d.inspect(&id).await.ports, ports);
    assert_eq!(d.inspect(&id).await.state.ip_address, None);
}

#[tokio::test(flavor = "current_thread")]
async fn published_port_conflict_is_409() {
    let _serial = serial().await;
    let d = Daemon::start();

    // Held by a host process.
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).expect("listener");
    let taken = listener.local_addr().expect("address").port();
    let id = d.create(&req_net(&["sleep", "100"], vec![mapping(taken, 80)])).await;
    assert_eq!(start_error(&d, &id).await.code, ErrorCode::Conflict);
    let status = d.inspect(&id).await.state.status;
    assert!(matches!(status, ContainerStatus::Created | ContainerStatus::Exited), "{status:?}");
    assert_released(&d, &id);
    drop(listener);

    // Published by a running container.
    let port = free_port();
    let first = d.create(&req_net(&["sleep", "100"], vec![mapping(port, 80)])).await;
    d.start_container(&first).await;
    let second = d.create(&req_net(&["sleep", "100"], vec![mapping(port, 80)])).await;
    assert_eq!(start_error(&d, &second).await.code, ErrorCode::Conflict);
    assert_released(&d, &second);
    let table = host_nft_table(&d.net.nft_table);
    assert!(table.contains(&rule_tag(&first)), "the first container keeps its rules: {table}");
}

#[tokio::test(flavor = "current_thread")]
async fn etc_hosts_and_resolv_conf_in_bridge_mode() {
    let _serial = serial().await;
    let d = Daemon::start();
    let id = d.create(&req_net(&["sh", "-c", "sleep 100"], Vec::new())).await;
    d.start_container(&id).await;
    let ip = ip_of(&d, &id).await;

    let (hosts, _, code, _) = d.exec_capture(&id, &["cat", "/etc/hosts"]).await;
    assert_eq!(code, 0);
    let hosts = String::from_utf8_lossy(&hosts);
    assert!(hosts.contains(&format!("{ip}\t{}\n", &id[..12])), "{hosts}");
    assert!(hosts.contains("localhost"), "{hosts}");
    assert!(!hosts.contains("127.0.1.1"), "{hosts}");

    let (resolv, _, code, _) = d.exec_capture(&id, &["cat", "/etc/resolv.conf"]).await;
    assert_eq!(code, 0);
    let resolv = String::from_utf8_lossy(&resolv);
    let servers: Vec<&str> = resolv.lines().filter_map(|l| l.strip_prefix("nameserver")).map(str::trim).collect();
    assert!(!servers.is_empty(), "{resolv}");
    assert!(!servers.iter().any(|s| s.starts_with("127.")), "{resolv}");
}

#[tokio::test(flavor = "current_thread")]
async fn stop_leaves_no_veth_nft_rules_or_lease() {
    let _serial = serial().await;
    let d = Daemon::start();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = d.create(&req_net(&["sleep", "100"], vec![mapping(free_port(), 80)])).await;
        d.start_container(&id).await;
        ids.push(id);
    }
    for id in &ids {
        assert!(link_exists(&veth_name(id)), "veth of {id}");
        assert!(host_nft_table(&d.net.nft_table).contains(&rule_tag(id)), "rules of {id}");
        assert!(leases(&d).contains_key(id), "lease of {id}");
    }
    for id in &ids {
        stop(&d, id).await;
        assert_released(&d, id);
        remove(&d, id).await;
        assert_released(&d, id);
    }
    let table = host_nft_table(&d.net.nft_table);
    assert!(!table.contains("tug:"), "{table}");
    assert!(leases(&d).is_empty());
    let netns = std::fs::read_dir(d.net_config().dir.join("netns")).expect("netns dir");
    assert_eq!(netns.count(), 0);
    assert!(link_exists(&d.net.bridge), "the shared bridge stays");
}

#[tokio::test(flavor = "current_thread")]
async fn auto_remove_bridge_container_releases_network() {
    let _serial = serial().await;
    let d = Daemon::start();
    // The fixture has no `true`; `id` exits 0.
    let mut r = req_net(&["id"], vec![mapping(free_port(), 80)]);
    r.auto_remove = true;
    let id = d.create(&r).await;
    d.start_container(&id).await;
    // The container may already be gone by the time wait resolves it.
    let _ = d.client.post::<(), WaitResponse>(&format!("/containers/{id}/wait"), None).await;
    let deadline = Instant::now() + TIMEOUT;
    while d.container_dir(&id).exists() {
        assert!(Instant::now() < deadline, "container {id} was not removed");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_released(&d, &id);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_start_does_not_leak_network() {
    let _serial = serial().await;
    let d = Daemon::start();
    let id = d.create(&req_net(&["definitely-not-a-command"], vec![mapping(free_port(), 80)])).await;
    let err = start_error(&d, &id).await;
    assert_eq!((err.code, err.exit_code), (ErrorCode::Invalid, Some(127)), "{}", err.message);
    assert_released(&d, &id);
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_restart_keeps_running_bridge_container_and_reconciles_orphans() {
    let _serial = serial().await;
    let mut d = Daemon::start();
    let host_port = free_port();
    let a = start_listener(&d, vec![mapping(host_port, PORT)]).await;
    let b = d.create(&req_net(&["sleep", "100"], vec![mapping(free_port(), 80)])).await;
    d.start_container(&b).await;
    let a_ip = ip_of(&d, &a).await;
    let b_shim = d.shim_pid(&b);
    let b_pid = d.inspect(&b).await.state.pid.expect("pid");

    d.kill_daemon();
    // SAFETY: plain kill(2) on a pid read from state.json.
    assert_eq!(unsafe { libc::kill(b_shim, libc::SIGKILL) }, 0, "killing the shim");
    // SAFETY: plain kill(2) on the pid the daemon reported; it may already be gone.
    unsafe { libc::kill(b_pid, libc::SIGKILL) };
    // An attachment the daemon has no container for; only reconcile can remove it.
    let orphan = "0ffaced0ffaced";
    BridgeNet::new(d.net_config()).attach(orphan, &[mapping(free_port(), 80)]).expect("attach orphan");
    tokio::time::sleep(Duration::from_millis(300)).await;
    d.respawn();

    d.wait_status(&b, ContainerStatus::Dead, 5).await;
    assert_released(&d, &b);
    assert_released(&d, orphan);

    assert_eq!(d.inspect(&a).await.state.status, ContainerStatus::Running);
    assert_eq!(ip_of(&d, &a).await, a_ip);
    assert!(link_exists(&veth_name(&a)));
    assert!(leases(&d).contains_key(&a));
    assert!(d.net_config().netns_path(&a).exists());
    assert!(host_nft_table(&d.net.nft_table).contains(&rule_tag(&a)));
    send_line(SocketAddr::from((Ipv4Addr::LOCALHOST, host_port)), "after-restart\n").await;
    wait_log(&d, &a, "after-restart").await;
}

/// `family name` of every nftables table.
fn nft_tables() -> Vec<String> {
    let list = host_output("nft", &["list", "tables"]);
    list.lines().filter_map(|l| l.strip_prefix("table ")).map(str::to_string).collect()
}

/// A table without counters.
fn stateless(table: &str) -> String {
    let (family, name) = table.split_once(' ').expect("family and name");
    host_output("nft", &["-s", "list", "table", family, name])
}

#[tokio::test(flavor = "current_thread")]
async fn foreign_nft_tables_untouched_by_daemon() {
    let _serial = serial().await;
    let before: Vec<(String, String)> = nft_tables().into_iter().map(|t| (t.clone(), stateless(&t))).collect();

    let d = Daemon::start();
    let id = d.create(&req_net(&["sleep", "100"], vec![mapping(free_port(), 80)])).await;
    d.start_container(&id).await;
    stop(&d, &id).await;
    remove(&d, &id).await;

    let ours = format!("ip {}", d.net.nft_table);
    let mut names: Vec<String> = nft_tables().into_iter().filter(|t| *t != ours).collect();
    let mut expected: Vec<String> = before.iter().map(|(t, _)| t.clone()).collect();
    names.sort();
    expected.sort();
    assert_eq!(names, expected);
    // With iptables-nft the daemon's two DOCKER-USER rules show up in Docker's table.
    let bridge = format!("\"{}\"", d.net.bridge);
    let without_ours = |text: &str| text.lines().filter(|l| !l.contains(&bridge)).collect::<Vec<_>>().join("\n");
    for (table, text) in &before {
        assert_eq!(without_ours(&stateless(table)), without_ours(text), "table {table} changed");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn test_daemon_cleanup_leaves_nothing_on_the_host() {
    let _serial = serial().await;
    let d = Daemon::start();
    let id = d.create(&req_net(&["sleep", "100"], vec![mapping(free_port(), 80)])).await;
    d.start_container(&id).await;
    let net = d.net.clone();
    assert!(link_exists(&net.bridge));
    drop(d);

    assert!(!link_exists(&veth_name(&id)));
    assert!(!link_exists(&net.bridge));
    assert_eq!(host_nft_table(&net.nft_table), "");
    let rules = docker_user_rules();
    assert!(!rules.contains(&net.bridge), "{rules}");
}

#[tokio::test(flavor = "current_thread")]
async fn none_and_host_modes_still_work_with_bridge_daemon() {
    let _serial = serial().await;
    let d = Daemon::start();

    let (out, _, code) = run_capture(&d, req(&["cat", "/proc/net/dev"])).await;
    assert_eq!(code, 0);
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("lo:") && !out.contains("eth0"), "{out}");

    let mut host = req(&["cat", "/etc/hostname"]);
    host.network = Some(NetworkSetting::Host);
    let (out, _, code) = run_capture(&d, host).await;
    assert_eq!(code, 0);
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname").expect("hostname");
    assert_eq!(String::from_utf8_lossy(&out).trim(), hostname.trim());

    let mut default = req(&["sleep", "100"]);
    default.network = None;
    let id = d.create(&default).await;
    assert_eq!(d.inspect(&id).await.network, NetworkSetting::Bridge);
}

#[tokio::test(flavor = "current_thread")]
async fn explicit_bridge_without_nft_is_clear_error() {
    let _serial = serial().await;
    let d = Daemon::start_with_path_env("/nonexistent");

    let body = req_net(&["id"], Vec::new());
    let err = d.client.post::<_, serde_json::Value>("/containers", Some(&body)).await.unwrap_err();
    let ClientError::Api(api) = &err else { panic!("expected an API error, got {err:?}") };
    assert_eq!(api.code, ErrorCode::Invalid);
    assert!(api.message.contains("nft"), "{}", api.message);
    // Nothing was created from the image.
    d.client.delete::<serde_json::Value>(&image_path(support::FIXTURE)).await.map(drop).unwrap_or_else(|e| {
        panic!("the rejected create left a container behind: {e}");
    });
}

#[tokio::test(flavor = "current_thread")]
async fn default_network_without_nft_is_none() {
    let _serial = serial().await;
    let d = Daemon::start_with_path_env("/nonexistent");
    let mut r = req(&["id"]);
    r.network = None;
    let id = d.create(&r).await;
    assert_eq!(d.inspect(&id).await.network, NetworkSetting::None);
    d.start_container(&id).await;
    assert_eq!(d.wait(&id).await.status_code, 0);
}
