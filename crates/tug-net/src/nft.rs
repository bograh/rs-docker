//! NAT and published-port rules, applied through the `nft` binary.
//!
//! Every command names tug's own `ip` table; other tables are never listed or
//! changed. Rules are never parsed from text, only from `nft -j`.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tug_api::container::{PortMapping, Protocol};

use crate::{NetConfig, NetError, Subnet};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Prefix of the rule comment that records which container owns a rule.
const TAG: &str = "tug:";
/// Tables iptables-nft (and so Docker) owns; tug refuses to use these names.
const FOREIGN_TABLES: [&str; 5] = ["filter", "nat", "mangle", "raw", "security"];

/// Serialises "check, then create" so the base rules are never added twice.
static ENSURE: Mutex<()> = Mutex::new(());

/// Handle on tug's nftables table.
#[derive(Debug, Clone)]
pub struct Nft {
    bin: PathBuf,
    table: String,
    bridge: String,
    subnet: Subnet,
}

impl Nft {
    pub fn new(cfg: &NetConfig) -> Self {
        Nft { bin: cfg.nft_bin.clone(), table: cfg.nft_table.clone(), bridge: cfg.bridge.clone(), subnet: cfg.subnet }
    }

    /// Whether the `nft` binary can be run.
    pub fn available(&self) -> bool {
        self.run(&["--version"], None).is_ok()
    }

    pub fn table_exists(&self) -> Result<bool, NetError> {
        self.check_names()?;
        Ok(if_present(self.run(&["list", "table", "ip", &self.table], None))?.is_some())
    }

    /// Create the table, chains and static rules in one batch, unless the
    /// table is already there.
    pub fn ensure_table(&self) -> Result<(), NetError> {
        // The guarded data is `()`, so a poisoned lock is still usable.
        let _guard = ENSURE.lock().unwrap_or_else(|e| e.into_inner());
        if self.table_exists()? {
            return Ok(());
        }
        self.apply(&render_base_ruleset(&self.table, &self.bridge, self.subnet))
    }

    /// Publish all of a container's ports, atomically.
    pub fn add_ports(&self, id: &str, ip: Ipv4Addr, ports: &[PortMapping]) -> Result<(), NetError> {
        self.check_names()?;
        let rules = render_port_rules(&self.table, id, ip, ports)?;
        if rules.is_empty() {
            return Ok(());
        }
        self.apply(&rules)
    }

    /// Delete every rule tagged with `id`.
    pub fn delete_container(&self, id: &str) -> Result<(), NetError> {
        let Some(listing) = self.listing()? else {
            return Ok(());
        };
        let batch: String = tagged_handles(&listing, &format!("{TAG}{id}"))
            .into_iter()
            .map(|(chain, handle)| format!("delete rule ip {} {chain} handle {handle}\n", self.table))
            .collect();
        if batch.is_empty() {
            return Ok(());
        }
        self.apply(&batch)
    }

    /// IDs of the containers that own rules.
    pub fn tagged_containers(&self) -> Result<BTreeSet<String>, NetError> {
        Ok(self.listing()?.map(|l| tagged_ids(&l)).unwrap_or_default())
    }

    /// `(protocol, host address, host port)` of every published port.
    pub fn reserved_ports(&self) -> Result<Vec<(Protocol, Option<Ipv4Addr>, u16)>, NetError> {
        Ok(self.listing()?.map(|l| ports_in(&l)).unwrap_or_default())
    }

    /// Delete tug's table, if it exists.
    pub fn delete_table(&self) -> Result<(), NetError> {
        self.check_names()?;
        if_present(self.run(&["delete", "table", "ip", &self.table], None))?;
        Ok(())
    }

    /// The table as `nft -j` output, or `None` if there is no table.
    fn listing(&self) -> Result<Option<Value>, NetError> {
        self.check_names()?;
        let Some(out) = if_present(self.run(&["-j", "list", "table", "ip", &self.table], None))? else {
            return Ok(None);
        };
        serde_json::from_str(&out).map(Some).map_err(|e| NetError::Nft(format!("unreadable JSON listing: {e}")))
    }

    /// Reject names that could inject into a batch or hit a foreign table.
    fn check_names(&self) -> Result<(), NetError> {
        let word = |s: &str, extra: &str| {
            s.starts_with(|c: char| c.is_ascii_alphabetic())
                && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        };
        if !word(&self.table, "_") || FOREIGN_TABLES.contains(&self.table.as_str()) {
            return Err(NetError::Invalid(format!("nft table name {:?}", self.table)));
        }
        if !word(&self.bridge, "_.-") || self.bridge.len() > 15 {
            return Err(NetError::Invalid(format!("bridge name {:?}", self.bridge)));
        }
        Ok(())
    }

    /// Run a batch through `nft -f -`; the kernel applies all of it or none.
    fn apply(&self, batch: &str) -> Result<(), NetError> {
        self.run(&["-f", "-"], Some(batch)).map(drop)
    }

    /// Run `nft`, returning stdout. A non-zero exit is `Nft(stderr)`.
    fn run(&self, args: &[&str], input: Option<&str>) -> Result<String, NetError> {
        let mut child = Command::new(&self.bin)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| NetError::Unavailable(format!("cannot run {}: {e}", self.bin.display())))?;

        // All three pipes are serviced off this thread so none can fill up and
        // stall the child, and so the deadline always applies.
        let stdin = child.stdin.take();
        let input = input.unwrap_or_default().to_owned();
        let writer = thread::spawn(move || match stdin {
            // Dropping the handle afterwards closes the pipe.
            Some(mut pipe) => pipe.write_all(input.as_bytes()),
            None => Ok(()),
        });
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());

        let deadline = Instant::now() + TIMEOUT;
        let status: ExitStatus = loop {
            let polled = child.try_wait().map_err(|e| NetError::io("waiting for nft", e))?;
            if let Some(status) = polled {
                break status;
            }
            if Instant::now() >= deadline {
                // Best effort: the child may have just exited.
                let _ = child.kill();
                let _ = child.wait();
                return Err(NetError::Nft("timed out".to_string()));
            }
            thread::sleep(Duration::from_millis(2));
        };

        let stdout = stdout.join().unwrap_or_default();
        let stderr = stderr.join().unwrap_or_default();
        if !status.success() {
            let message = stderr.trim();
            return Err(NetError::Nft(if message.is_empty() { status.to_string() } else { message.to_string() }));
        }
        // A successful exit with unread input would mean a truncated batch.
        match writer.join() {
            Ok(Ok(())) => Ok(stdout),
            Ok(Err(e)) => Err(NetError::io("writing to nft", e)),
            Err(_) => Err(NetError::Nft("stdin writer panicked".to_string())),
        }
    }
}

/// Read a child's pipe to the end on its own thread.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // A read error only shortens the output, which then fails to parse.
            let _: io::Result<usize> = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// Map "no such table" to `None`.
fn if_present(result: Result<String, NetError>) -> Result<Option<String>, NetError> {
    match result {
        Ok(out) => Ok(Some(out)),
        Err(NetError::Nft(message)) if message.contains("No such file or directory") => Ok(None),
        Err(e) => Err(e),
    }
}

/// The table, its base chains and the static NAT and forward rules.
pub(crate) fn render_base_ruleset(table: &str, bridge: &str, subnet: Subnet) -> String {
    format!(
        "add table ip {table}
add chain ip {table} prerouting {{ type nat hook prerouting priority -100; policy accept; }}
add chain ip {table} output {{ type nat hook output priority -100; policy accept; }}
add chain ip {table} postrouting {{ type nat hook postrouting priority 100; policy accept; }}
add chain ip {table} forward {{ type filter hook forward priority 0; policy accept; }}
add chain ip {table} guard {{ type filter hook prerouting priority -300; policy accept; }}
add rule ip {table} guard iifname \"{bridge}\" ip daddr 127.0.0.0/8 drop
add rule ip {table} postrouting ip saddr {subnet} oifname != \"{bridge}\" masquerade
add rule ip {table} postrouting ip saddr 127.0.0.0/8 oifname \"{bridge}\" masquerade
add rule ip {table} postrouting ip saddr {subnet} oifname \"{bridge}\" ct status dnat masquerade
add rule ip {table} forward iifname \"{bridge}\" accept
add rule ip {table} forward oifname \"{bridge}\" accept
"
    )
}

/// DNAT rules for a container's published ports. Everything interpolated is
/// validated here, because the result is fed to `nft` as a script.
pub(crate) fn render_port_rules(
    table: &str,
    id: &str,
    ip: Ipv4Addr,
    ports: &[PortMapping],
) -> Result<String, NetError> {
    let valid_id = (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    if !valid_id {
        return Err(NetError::Invalid(format!("container id {id:?}")));
    }
    let mut rules = String::new();
    for port in ports {
        let (host, container, protocol) = (port.host_port, port.container_port, port.protocol);
        if host == 0 || container == 0 {
            return Err(NetError::Invalid("port 0 cannot be published".to_string()));
        }
        let host_ip = match &port.host_ip {
            None => None,
            Some(s) => Some(s.parse::<Ipv4Addr>().map_err(|_| NetError::Invalid(format!("host address {s:?}")))?),
        };
        // 0.0.0.0 means every local address, not a literal destination.
        let destination = match host_ip.filter(|a| !a.is_unspecified()) {
            Some(address) => format!("ip daddr {address}"),
            None => "fib daddr type local".to_string(),
        };
        for chain in ["prerouting", "output"] {
            rules.push_str(&format!(
                "add rule ip {table} {chain} {destination} {protocol} dport {host} dnat to {ip}:{container} comment \"{TAG}{id}\"\n"
            ));
        }
    }
    Ok(rules)
}

/// The rule objects of an `nft -j` listing.
fn rules(json: &Value) -> impl Iterator<Item = &Value> {
    json["nftables"].as_array().into_iter().flatten().filter_map(|o| o.get("rule"))
}

/// `(chain, handle)` of every rule whose comment is exactly `tag`.
fn tagged_handles(json: &Value, tag: &str) -> Vec<(String, u64)> {
    rules(json)
        .filter(|r| r["comment"].as_str() == Some(tag))
        .filter_map(|r| Some((r["chain"].as_str()?.to_string(), r["handle"].as_u64()?)))
        .collect()
}

fn tagged_ids(json: &Value) -> BTreeSet<String> {
    rules(json).filter_map(|r| r["comment"].as_str()?.strip_prefix(TAG)).map(str::to_string).collect()
}

/// Published ports, once each although every mapping has a rule in two chains.
fn ports_in(json: &Value) -> Vec<(Protocol, Option<Ipv4Addr>, u16)> {
    let mut found: Vec<(Protocol, Option<Ipv4Addr>, u16)> = Vec::new();
    for rule in rules(json).filter(|r| r["comment"].as_str().is_some_and(|c| c.starts_with(TAG))) {
        let mut address = None;
        let mut port = None;
        for expr in rule["expr"].as_array().into_iter().flatten() {
            let matched = &expr["match"];
            let payload = &matched["left"]["payload"];
            match (payload["protocol"].as_str(), payload["field"].as_str()) {
                (Some("ip"), Some("daddr")) => address = matched["right"].as_str().and_then(|s| s.parse().ok()),
                (Some(protocol @ ("tcp" | "udp")), Some("dport")) => {
                    let protocol = if protocol == "udp" { Protocol::Udp } else { Protocol::Tcp };
                    port = matched["right"].as_u64().and_then(|p| u16::try_from(p).ok()).map(|p| (protocol, p));
                }
                _ => {}
            }
        }
        if let Some((protocol, port)) = port {
            let entry = (protocol, address, port);
            if !found.contains(&entry) {
                found.push(entry);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(host_ip: Option<&str>, host_port: u16, container_port: u16, protocol: Protocol) -> PortMapping {
        PortMapping { host_ip: host_ip.map(str::to_string), host_port, container_port, protocol }
    }

    const IP: Ipv4Addr = Ipv4Addr::new(172, 31, 250, 2);

    #[test]
    fn base_ruleset_text_is_exact() {
        let subnet = "172.31.250.0/24".parse().unwrap();
        let expected = concat!(
            "add table ip tug_test\n",
            "add chain ip tug_test prerouting { type nat hook prerouting priority -100; policy accept; }\n",
            "add chain ip tug_test output { type nat hook output priority -100; policy accept; }\n",
            "add chain ip tug_test postrouting { type nat hook postrouting priority 100; policy accept; }\n",
            "add chain ip tug_test forward { type filter hook forward priority 0; policy accept; }\n",
            "add chain ip tug_test guard { type filter hook prerouting priority -300; policy accept; }\n",
            "add rule ip tug_test guard iifname \"tugt0\" ip daddr 127.0.0.0/8 drop\n",
            "add rule ip tug_test postrouting ip saddr 172.31.250.0/24 oifname != \"tugt0\" masquerade\n",
            "add rule ip tug_test postrouting ip saddr 127.0.0.0/8 oifname \"tugt0\" masquerade\n",
            "add rule ip tug_test postrouting ip saddr 172.31.250.0/24 oifname \"tugt0\" ct status dnat masquerade\n",
            "add rule ip tug_test forward iifname \"tugt0\" accept\n",
            "add rule ip tug_test forward oifname \"tugt0\" accept\n",
        );
        assert_eq!(render_base_ruleset("tug_test", "tugt0", subnet), expected);
    }

    #[test]
    fn port_rules_cover_tcp_udp_and_hostip() {
        let ports = [
            mapping(None, 8080, 80, Protocol::Tcp),
            mapping(Some("10.0.0.5"), 5353, 53, Protocol::Udp),
            mapping(Some("0.0.0.0"), 9000, 90, Protocol::Tcp),
        ];
        let expected = concat!(
            "add rule ip tug prerouting fib daddr type local tcp dport 8080 dnat to 172.31.250.2:80 comment \"tug:web\"\n",
            "add rule ip tug output fib daddr type local tcp dport 8080 dnat to 172.31.250.2:80 comment \"tug:web\"\n",
            "add rule ip tug prerouting ip daddr 10.0.0.5 udp dport 5353 dnat to 172.31.250.2:53 comment \"tug:web\"\n",
            "add rule ip tug output ip daddr 10.0.0.5 udp dport 5353 dnat to 172.31.250.2:53 comment \"tug:web\"\n",
            "add rule ip tug prerouting fib daddr type local tcp dport 9000 dnat to 172.31.250.2:90 comment \"tug:web\"\n",
            "add rule ip tug output fib daddr type local tcp dport 9000 dnat to 172.31.250.2:90 comment \"tug:web\"\n",
        );
        assert_eq!(render_port_rules("tug", "web", IP, &ports).unwrap(), expected);
    }

    #[test]
    fn port_rules_reject_hostile_ids() {
        let ports = [mapping(None, 80, 80, Protocol::Tcp)];
        let long = "a".repeat(65);
        for id in ["", "a\"; flush ruleset; \"", "a b", "a\nb", "é", long.as_str()] {
            let result = render_port_rules("tug", id, IP, &ports);
            assert!(matches!(result, Err(NetError::Invalid(_))), "{id:?}");
        }
        assert!(render_port_rules("tug", &"a".repeat(64), IP, &ports).is_ok());
        let hostile = [mapping(Some("1.2.3.4; flush ruleset"), 80, 80, Protocol::Tcp)];
        assert!(render_port_rules("tug", "web", IP, &hostile).is_err());
    }

    fn fixture() -> Value {
        let rule = |chain: &str, handle: u64, comment: Option<&str>, expr: Value| {
            let mut rule = serde_json::json!({
                "family": "ip", "table": "tug", "chain": chain, "handle": handle, "expr": expr
            });
            if let Some(comment) = comment {
                rule["comment"] = comment.into();
            }
            serde_json::json!({ "rule": rule })
        };
        let matches = |protocol: &str, field: &str, right: Value| {
            serde_json::json!({ "match": {
                "op": "==", "left": { "payload": { "protocol": protocol, "field": field } }, "right": right
            }})
        };
        let fib = serde_json::json!({ "match": {
            "op": "==", "left": { "fib": { "result": "type", "flags": ["daddr"] } }, "right": "local"
        }});
        let dnat = serde_json::json!({ "dnat": { "addr": "172.31.250.2", "port": 80 } });
        let tcp = serde_json::json!([fib, matches("tcp", "dport", 8080.into()), dnat]);
        let udp =
            serde_json::json!([matches("ip", "daddr", "10.0.0.5".into()), matches("udp", "dport", 5353.into()), dnat]);
        serde_json::json!({ "nftables": [
            { "metainfo": { "json_schema_version": 1 } },
            { "table": { "family": "ip", "name": "tug", "handle": 1 } },
            { "chain": { "family": "ip", "table": "tug", "name": "prerouting", "handle": 1 } },
            rule("forward", 8, None, serde_json::json!([{ "accept": null }])),
            rule("forward", 9, Some("someone else's"), serde_json::json!([matches("tcp", "dport", 22.into())])),
            rule("prerouting", 10, Some("tug:web"), tcp.clone()),
            rule("output", 11, Some("tug:web"), tcp),
            rule("prerouting", 12, Some("tug:web2"), udp),
        ]})
    }

    #[test]
    fn tagged_handles_picks_only_matching_comments() {
        let json = fixture();
        let expected = vec![("prerouting".to_string(), 10), ("output".to_string(), 11)];
        assert_eq!(tagged_handles(&json, "tug:web"), expected);
        assert!(tagged_handles(&json, "tug:we").is_empty());
        assert_eq!(tagged_ids(&json), BTreeSet::from(["web".to_string(), "web2".to_string()]));
    }

    #[test]
    fn reserved_ports_from_fixture_json() {
        let expected = vec![(Protocol::Tcp, None, 8080), (Protocol::Udp, Some(Ipv4Addr::new(10, 0, 0, 5)), 5353)];
        assert_eq!(ports_in(&fixture()), expected);
    }

    #[test]
    fn nft_missing_binary_reports_unavailable() {
        let mut cfg = NetConfig::new(PathBuf::from("/nonexistent"));
        cfg.nft_bin = PathBuf::from("/nonexistent/nft");
        let nft = Nft::new(&cfg);
        assert!(!nft.available());
        assert!(matches!(nft.ensure_table(), Err(NetError::Unavailable(_))));
    }

    #[test]
    fn foreign_and_hostile_names_are_rejected() {
        for table in ["filter", "nat", "", "tug; flush ruleset"] {
            let mut cfg = NetConfig::new(PathBuf::from("/nonexistent"));
            cfg.nft_table = table.to_string();
            assert!(matches!(Nft::new(&cfg).delete_table(), Err(NetError::Invalid(_))), "{table:?}");
        }
    }
}
