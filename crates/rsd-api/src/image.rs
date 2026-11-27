use serde::{Deserialize, Serialize};

/// One row of `rsd images`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSummary {
    /// Config digest, `sha256:<hex>`.
    pub id: String,
    /// Familiar references, e.g. `alpine:3.20`.
    pub repo_tags: Vec<String>,
    pub created: Option<String>,
    /// Unpacked size in bytes.
    pub size: u64,
}

/// Body of `POST /v1/images/pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub reference: String,
}

/// One NDJSON line streamed back during a pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PullProgress {
    Resolved { reference: String, manifest_digest: String, layers: usize },
    LayerExists { digest: String },
    LayerDownloading { digest: String, current: u64, total: u64 },
    LayerDone { digest: String },
    Done { image_id: String },
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_progress_is_tagged_by_status() {
        let p = PullProgress::LayerDone { digest: "sha256:ab".into() };
        assert_eq!(
            serde_json::to_string(&p).unwrap(),
            r#"{"status":"layer_done","digest":"sha256:ab"}"#
        );
        let back: PullProgress =
            serde_json::from_str(r#"{"status":"done","image_id":"sha256:cd"}"#).unwrap();
        assert_eq!(back, PullProgress::Done { image_id: "sha256:cd".into() });
    }
}
