//! Daemon-wide information types.
use serde::{Deserialize, Serialize};

/// Reply to `GET /v1/version`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    pub version: String,
    pub api_version: String,
    pub kernel: String,
    pub os: String,
    pub arch: String,
}

/// Reply to `GET /v1/info`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub containers: usize,
    pub running: usize,
    pub images: usize,
    pub root_dir: String,
    pub cgroup_parent: String,
}

/// Reply to `GET /v1/system/df`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    pub images_size: u64,
    pub containers_size: u64,
    pub layers: usize,
    /// Bytes of all volumes' data.
    #[serde(default)]
    pub volumes_size: u64,
    /// Number of volumes.
    #[serde(default)]
    pub volumes: usize,
}
