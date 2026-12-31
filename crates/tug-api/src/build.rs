//! Wire types for `POST /v1/build`.
//!
//! The request body is a 4-byte big-endian length `n`, `n` bytes of [`BuildRequest`] JSON, then the context as an
//! uncompressed tar stream. The response is NDJSON, one [`BuildEvent`] per line.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// `Content-Type` of the build request body.
pub const CONTENT_TYPE: &str = "application/vnd.tug.build";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRequest {
    /// The Dockerfile's text, read by the CLI.
    pub dockerfile: String,
    /// For messages only, e.g. "Dockerfile".
    pub dockerfile_name: String,
    /// As typed; the daemon normalizes them.
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub build_args: BTreeMap<String, String>,
    #[serde(default)]
    pub target: Option<String>,
    /// Accepted; a no-op until the build cache exists.
    #[serde(default)]
    pub no_cache: bool,
    /// "default", "bridge" or "none"; `None` means default.
    #[serde(default)]
    pub network: Option<String>,
}

/// One line of the build response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BuildEvent {
    /// Builder text, printed verbatim: "Step 1/3 : FROM alpine\n", " ---> 1a2b3c4d5e6f\n".
    Status { text: String },
    /// RUN output, stdout and stderr in arrival order, printed verbatim.
    Output { text: String },
    /// Printed as "[Warning] <message>".
    Warning { message: String },
    /// The last line of a successful build.
    Done { image_id: String, tags: Vec<String> },
    /// The last line of a failed build.
    Error {
        message: String,
        /// The failing RUN's exit code, which the CLI exits with; absent (exit 1) for every other failure.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shape(event: BuildEvent, wire: serde_json::Value) {
        assert_eq!(serde_json::to_value(&event).unwrap(), wire);
        assert_eq!(serde_json::from_value::<BuildEvent>(wire).unwrap(), event);
    }

    #[test]
    fn events_are_tagged() {
        shape(BuildEvent::Status { text: "a\n".into() }, json!({"type": "status", "text": "a\n"}));
        shape(BuildEvent::Output { text: "b".into() }, json!({"type": "output", "text": "b"}));
        shape(BuildEvent::Warning { message: "w".into() }, json!({"type": "warning", "message": "w"}));
        shape(
            BuildEvent::Done { image_id: "sha256:ab".into(), tags: vec!["x:1".into()] },
            json!({"type": "done", "image_id": "sha256:ab", "tags": ["x:1"]}),
        );
        shape(
            BuildEvent::Error { message: "boom".into(), code: Some(3) },
            json!({"type": "error", "message": "boom", "code": 3}),
        );
    }

    #[test]
    fn error_without_a_code_omits_the_key() {
        shape(BuildEvent::Error { message: "boom".into(), code: None }, json!({"type": "error", "message": "boom"}));
    }

    #[test]
    fn request_defaults() {
        let req: BuildRequest =
            serde_json::from_value(json!({"dockerfile": "FROM a\n", "dockerfile_name": "Dockerfile"})).unwrap();
        let want =
            BuildRequest { dockerfile: "FROM a\n".into(), dockerfile_name: "Dockerfile".into(), ..Default::default() };
        assert_eq!(req, want);
    }

    #[test]
    fn request_shape() {
        let req = BuildRequest {
            dockerfile: "FROM a\n".into(),
            dockerfile_name: "Dockerfile".into(),
            tags: vec!["x".into()],
            build_args: BTreeMap::from([("K".into(), "V".into())]),
            target: Some("s".into()),
            no_cache: true,
            network: Some("none".into()),
        };
        let wire = json!({
            "dockerfile": "FROM a\n",
            "dockerfile_name": "Dockerfile",
            "tags": ["x"],
            "build_args": {"K": "V"},
            "target": "s",
            "no_cache": true,
            "network": "none",
        });
        assert_eq!(serde_json::to_value(&req).unwrap(), wire);
        assert_eq!(serde_json::from_value::<BuildRequest>(wire).unwrap(), req);
    }
}
