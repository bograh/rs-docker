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
    #[serde(default)]
    pub network: NetworkSetting,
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
        assert_eq!(c.network, NetworkSetting::None);
        assert_eq!(c.memory, None);
        assert_eq!(c.cpus, None);
        assert!(serde_json::from_str::<ContainerCreate>("{}").is_err());
        let m: MountSpec = serde_json::from_str(r#"{"source":"/a","destination":"/b"}"#).unwrap();
        assert!(!m.readonly);
    }
}
