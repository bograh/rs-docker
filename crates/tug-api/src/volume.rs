//! Named and anonymous volumes (`/v1/volumes`).
use serde::{Deserialize, Serialize};

/// Reply to `GET/POST /v1/volumes` and `GET /v1/volumes/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    /// ns since the epoch.
    pub created: u64,
    /// Created without a name: removed with its container by `rm -v`, and by a plain prune.
    pub anonymous: bool,
    /// The host directory that gets mounted.
    pub mountpoint: String,
    /// Full IDs of the containers, in any state, that mount it.
    #[serde(default)]
    pub in_use_by: Vec<String>,
}

/// Body of `POST /v1/volumes`. Without a name the volume is anonymous.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeCreate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Body of `POST /v1/volumes/prune`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumePrune {
    /// Remove unused named volumes too, not only anonymous ones.
    #[serde(default)]
    pub all: bool,
}

/// Reply to `POST /v1/volumes/prune`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumePruneResponse {
    /// Names of the removed volumes, sorted.
    pub removed: Vec<String>,
    /// Bytes their data took.
    pub space_reclaimed: u64,
}
