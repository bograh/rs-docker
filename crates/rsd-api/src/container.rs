//! Container, exec, stats and event wire types.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Body of `POST /v1/containers/create`. Only `image` is required.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerCreate {
    pub image: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Overrides the image `Cmd`.
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    /// Overrides the image `Entrypoint`.
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    /// `KEY=VALUE` entries merged over the image environment.
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub tty: bool,
    /// Keep stdin open (`-i`).
    #[serde(default)]
    pub stdin: bool,
    #[serde(default)]
    pub mounts: Vec<MountSpec>,
    /// Memory limit in bytes.
    #[serde(default)]
    pub memory: Option<u64>,
    #[serde(default)]
    pub cpus: Option<f64>,
    #[serde(default)]
    pub pids_limit: Option<u64>,
    /// `None` lets the daemon pick its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkSetting>,
    /// Published ports (`-p`).
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    #[serde(default)]
    pub hostname: Option<String>,
    /// Remove the container once it exits (`--rm`).
    #[serde(default)]
    pub auto_remove: bool,
}

/// A bind mount (`-v source:destination[:ro]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountSpec {
    pub source: String,
    pub destination: String,
    #[serde(default)]
    pub readonly: bool,
}

/// Network mode requested at create time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkSetting {
    /// Own network namespace with only `lo`.
    #[default]
    None,
    /// Share the host network namespace.
    Host,
    /// Private address on the shared `rsd0` bridge, with NAT.
    Bridge,
}

/// Transport protocol of a published port.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        })
    }
}

/// A published port (`-p [hostip:]hostport:ctrport[/tcp|udp]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMapping {
    /// IPv4 literal to bind on the host; `None` means every address.
    #[serde(default)]
    pub host_ip: Option<String>,
    pub host_port: u16,
    pub container_port: u16,
    #[serde(default)]
    pub protocol: Protocol,
}

impl std::str::FromStr for PortMapping {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, String> {
        let bad = |why: &str| format!("{input:?}: {why} (use [hostip:]hostport:containerport[/tcp|udp])");
        let (addr, protocol) = match input.rsplit_once('/') {
            None => (input, Protocol::Tcp),
            Some((a, "tcp")) => (a, Protocol::Tcp),
            Some((a, "udp")) => (a, Protocol::Udp),
            Some((_, p)) => return Err(bad(&format!("unknown protocol {p:?}"))),
        };
        let port = |s: &str| match s.parse::<u16>() {
            Ok(p) if p >= 1 => Ok(p),
            _ => Err(bad(&format!("invalid port {s:?}"))),
        };
        let parts: Vec<&str> = addr.split(':').collect();
        match parts.as_slice() {
            [_] => Err(bad("random host ports are not supported, use host:container")),
            [h, c] => Ok(PortMapping { host_ip: None, host_port: port(h)?, container_port: port(c)?, protocol }),
            [ip, h, c] => {
                let parsed =
                    ip.parse::<std::net::Ipv4Addr>().map_err(|_| bad(&format!("invalid IPv4 address {ip:?}")))?;
                Ok(PortMapping {
                    host_ip: Some(parsed.to_string()),
                    host_port: port(h)?,
                    container_port: port(c)?,
                    protocol,
                })
            }
            _ => Err(bad("expected two or three ':'-separated fields")),
        }
    }
}

impl std::fmt::Display for PortMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{}->{}/{}",
            self.host_ip.as_deref().unwrap_or("0.0.0.0"),
            self.host_port,
            self.container_port,
            self.protocol
        )
    }
}

/// Reply to a successful create.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateResponse {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerStatus {
    Created,
    Running,
    Exited,
    Dead,
}

/// Runtime state of a container. Times are nanoseconds since the Unix epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerState {
    pub status: ContainerStatus,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub started_at: Option<u64>,
    #[serde(default)]
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Signal that killed the init process, if any.
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub oom_killed: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// Bridge address while the container is running.
    #[serde(default)]
    pub ip_address: Option<String>,
}

/// One row of `rsd ps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSummary {
    pub id: String,
    pub name: String,
    /// Reference the container was created from.
    pub image: String,
    pub image_id: String,
    pub command: String,
    /// Creation time, ns since the epoch.
    pub created: u64,
    pub state: ContainerState,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
}

/// Body of `GET /v1/containers/{id}/json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContainerInspect {
    pub id: String,
    pub name: String,
    pub image: String,
    pub image_id: String,
    pub created: u64,
    /// The create request as received.
    pub config: ContainerCreate,
    /// Resolved argv (entrypoint + cmd).
    pub args: Vec<String>,
    /// Resolved environment.
    pub env: Vec<String>,
    pub state: ContainerState,
    pub state_dir: String,
    pub rootfs: String,
    pub network: NetworkSetting,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
}

/// Reply to `POST /v1/containers/{id}/wait`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitResponse {
    pub status_code: i32,
    #[serde(default)]
    pub oom_killed: bool,
    #[serde(default)]
    pub signal: Option<i32>,
}

/// Body of `POST /v1/containers/{id}/exec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecCreate {
    pub cmd: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub stdin: bool,
    #[serde(default)]
    pub detach: bool,
}

/// Reply to a detached exec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecStarted {
    pub exec_id: u32,
    pub pid: i32,
}

/// One sample of `GET /v1/containers/{id}/stats`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsSample {
    /// ns since the epoch.
    pub read_at: u64,
    pub cpu_percent: f64,
    pub cpu_usage_usec: u64,
    /// Memory in use, excluding reclaimable inactive file cache.
    pub memory_usage: u64,
    /// `None` when unlimited.
    #[serde(default)]
    pub memory_limit: Option<u64>,
    pub pids: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    /// Bytes received / sent by the container (its point of view).
    #[serde(default)]
    pub net_rx_bytes: u64,
    #[serde(default)]
    pub net_tx_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    Container,
    Image,
}

/// One NDJSON line of `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub r#type: EventType,
    /// e.g. `create`, `start`, `die`, `destroy`, `pull`, `delete`.
    pub action: String,
    pub id: String,
    /// ns since the epoch.
    pub time: u64,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
}

/// Reply to `DELETE /v1/images/{ref}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageDeleteResponse {
    pub untagged: Vec<String>,
    pub deleted: Vec<String>,
}

/// Reply to container and image prune.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneResponse {
    pub deleted: Vec<String>,
    pub space_reclaimed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_setting_defaults_to_none_and_is_snake_case() {
        assert_eq!(NetworkSetting::default(), NetworkSetting::None);
        assert_eq!(serde_json::to_string(&NetworkSetting::None).unwrap(), r#""none""#);
        assert_eq!(serde_json::to_string(&NetworkSetting::Host).unwrap(), r#""host""#);
        assert_eq!(serde_json::from_str::<NetworkSetting>(r#""host""#).unwrap(), NetworkSetting::Host);
        assert_eq!(serde_json::to_string(&ContainerStatus::Exited).unwrap(), r#""exited""#);
    }

    #[test]
    fn event_type_serializes_as_type() {
        let ev = Event {
            r#type: EventType::Container,
            action: "start".into(),
            id: "abc".into(),
            time: 7,
            attrs: BTreeMap::from([("name".to_string(), "web".to_string())]),
        };
        let json = serde_json::to_string(&ev).unwrap();
        assert_eq!(json, r#"{"type":"container","action":"start","id":"abc","time":7,"attrs":{"name":"web"}}"#);
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), ev);
    }

    #[test]
    fn create_minimal_json_fills_defaults() {
        let c: ContainerCreate = serde_json::from_str(r#"{"image":"x"}"#).unwrap();
        assert_eq!(c.image, "x");
        assert_eq!(c.name, None);
        assert_eq!(c.cmd, None);
        assert!(c.env.is_empty() && c.mounts.is_empty());
        assert!(!c.tty && !c.stdin && !c.auto_remove);
        assert_eq!(c.network, None);
        assert!(c.ports.is_empty());
        assert_eq!(c.memory, None);
        assert_eq!(c.cpus, None);
        assert!(serde_json::from_str::<ContainerCreate>("{}").is_err());
        let m: MountSpec = serde_json::from_str(r#"{"source":"/a","destination":"/b"}"#).unwrap();
        assert!(!m.readonly);
    }

    #[test]
    fn network_setting_bridge_serializes_snake_case() {
        assert_eq!(serde_json::to_string(&NetworkSetting::Bridge).unwrap(), r#""bridge""#);
        assert_eq!(serde_json::from_str::<NetworkSetting>(r#""bridge""#).unwrap(), NetworkSetting::Bridge);
        assert_eq!(NetworkSetting::default(), NetworkSetting::None);
    }

    #[test]
    fn create_without_network_is_none_and_ports_default_empty() {
        let c: ContainerCreate = serde_json::from_str(r#"{"image":"x"}"#).unwrap();
        assert_eq!(c.network, None);
        assert!(c.ports.is_empty());
        assert_eq!(NetworkSetting::default(), NetworkSetting::None);
    }

    #[test]
    fn port_mapping_parses_all_forms() {
        let p: PortMapping = "8080:80".parse().unwrap();
        assert_eq!(p, PortMapping { host_ip: None, host_port: 8080, container_port: 80, protocol: Protocol::Tcp });
        let p: PortMapping = "8080:80/udp".parse().unwrap();
        assert_eq!(p.protocol, Protocol::Udp);
        let p: PortMapping = "127.0.0.1:8080:80/tcp".parse().unwrap();
        assert_eq!(p.host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!((p.host_port, p.container_port, p.protocol), (8080, 80, Protocol::Tcp));
    }

    #[test]
    fn port_mapping_rejects_bad_input() {
        for bad in ["80", "0:80", "70000:80", "a:b", "1.2.3:80:80", "8080:80/sctp", "::1:80:80", "[::1]:80:80", ""] {
            let err = bad.parse::<PortMapping>().unwrap_err();
            assert!(err.contains(&format!("{bad:?}")), "{err}");
        }
    }

    #[test]
    fn port_mapping_display_round_trips() {
        let p: PortMapping = "8080:80".parse().unwrap();
        assert_eq!(p.to_string(), "0.0.0.0:8080->80/tcp");
        let p: PortMapping = "127.0.0.1:53:53/udp".parse().unwrap();
        assert_eq!(p.to_string(), "127.0.0.1:53->53/udp");
        assert_eq!(serde_json::from_str::<PortMapping>(&serde_json::to_string(&p).unwrap()).unwrap(), p);
    }

    #[test]
    fn old_state_json_without_ip_parses() {
        let s: ContainerState = serde_json::from_str(r#"{"status":"running"}"#).unwrap();
        assert_eq!(s.ip_address, None);
        let m: StatsSample = serde_json::from_str(
            r#"{"read_at":1,"cpu_percent":0.0,"cpu_usage_usec":0,"memory_usage":0,"pids":1,"io_read_bytes":0,"io_write_bytes":0}"#,
        )
        .unwrap();
        assert_eq!((m.net_rx_bytes, m.net_tx_bytes), (0, 0));
    }
}
