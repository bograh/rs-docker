//! Serde types for OCI / Docker v2 manifests, indexes and image configs.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tug_api::container::HealthConfig;

use crate::digest::Digest;
use crate::error::{ImageError, Result};

pub const MT_DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
pub const MT_DOCKER_MANIFEST_LIST: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
pub const MT_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub const MT_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const ACCEPT_MANIFESTS: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.v2+json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
    pub media_type: String,
    pub digest: Digest,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<PlatformSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSpec {
    pub os: String,
    pub architecture: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageIndex {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub manifests: Vec<Descriptor>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageManifest {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub config: Descriptor,
    pub layers: Vec<Descriptor>,
}

/// The image config blob (its digest is the image ID).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageConfigFile {
    pub architecture: String,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default)]
    pub config: ContainerConfig,
    pub rootfs: RootFs,
}

/// Runtime defaults baked into the image (Docker's PascalCase keys).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ContainerConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposed_ports: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<ImageHealthcheck>,
}

/// An image's `HEALTHCHECK`. Durations are nanoseconds; zero means "unset".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageHealthcheck {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test: Option<Vec<String>>,
    pub interval: i64,
    pub timeout: i64,
    pub start_period: i64,
    pub start_interval: i64,
    pub retries: i64,
}

impl From<&ImageHealthcheck> for HealthConfig {
    fn from(h: &ImageHealthcheck) -> Self {
        let ns = |v: i64| u64::try_from(v).unwrap_or(0);
        HealthConfig {
            test: h.test.clone().unwrap_or_default(),
            interval: ns(h.interval),
            timeout: ns(h.timeout),
            start_period: ns(h.start_period),
            start_interval: ns(h.start_interval),
            retries: u32::try_from(h.retries.max(0)).unwrap_or(u32::MAX),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RootFs {
    #[serde(rename = "type")]
    pub kind: String,
    pub diff_ids: Vec<Digest>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Manifest {
    Index(ImageIndex),
    Image(ImageManifest),
}

/// Parse a manifest body by its Content-Type, sniffing the JSON shape when the
/// registry sends a generic type.
pub fn parse_manifest(media_type: &str, body: &[u8]) -> Result<Manifest> {
    let mt = media_type.split(';').next().unwrap_or_default().trim();
    match mt {
        MT_OCI_INDEX | MT_DOCKER_MANIFEST_LIST => Ok(Manifest::Index(serde_json::from_slice(body)?)),
        MT_OCI_MANIFEST | MT_DOCKER_MANIFEST => Ok(Manifest::Image(serde_json::from_slice(body)?)),
        _ => {
            let v: serde_json::Value = serde_json::from_slice(body)?;
            if v.get("manifests").is_some() {
                Ok(Manifest::Index(serde_json::from_value(v)?))
            } else if v.get("layers").is_some() {
                Ok(Manifest::Image(serde_json::from_value(v)?))
            } else {
                Err(ImageError::UnsupportedMediaType(mt.to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    #[test]
    fn parses_index_by_media_type() {
        let body = format!(
            r#"{{"schemaVersion":2,"mediaType":"{MT_OCI_INDEX}","manifests":[
                {{"mediaType":"{MT_OCI_MANIFEST}","digest":"{}","size":100,
                  "platform":{{"architecture":"arm64","os":"linux","variant":"v8"}}}}]}}"#,
            d('1')
        );
        let Manifest::Index(idx) = parse_manifest(MT_OCI_INDEX, body.as_bytes()).unwrap() else {
            panic!("expected index")
        };
        let p = idx.manifests[0].platform.as_ref().unwrap();
        assert_eq!((p.os.as_str(), p.architecture.as_str(), p.variant.as_deref()), ("linux", "arm64", Some("v8")));
    }

    #[test]
    fn parses_manifest_and_sniffs_unknown_media_type() {
        let body = format!(
            r#"{{"schemaVersion":2,"config":{{"mediaType":"x","digest":"{}","size":1}},
                "layers":[{{"mediaType":"y","digest":"{}","size":2}}]}}"#,
            d('2'),
            d('3')
        );
        let Manifest::Image(m) = parse_manifest(MT_DOCKER_MANIFEST, body.as_bytes()).unwrap() else {
            panic!("expected manifest")
        };
        assert_eq!(m.layers[0].size, 2);
        let sniffed = parse_manifest("application/json; charset=utf-8", body.as_bytes()).unwrap();
        assert!(matches!(sniffed, Manifest::Image(_)));
        assert!(matches!(parse_manifest("text/plain", b"{}"), Err(ImageError::UnsupportedMediaType(_))));
    }

    #[test]
    fn parses_docker_image_config() {
        let body = format!(
            r#"{{"architecture":"amd64","os":"linux","created":"2026-01-01T00:00:00Z",
                "config":{{"Env":["PATH=/bin"],"Cmd":["sh"],"WorkingDir":"/srv",
                           "ExposedPorts":{{"80/tcp":{{}}}},"User":"nobody","Entrypoint":null}},
                "rootfs":{{"type":"layers","diff_ids":["{}"]}}}}"#,
            d('4')
        );
        let cfg: ImageConfigFile = serde_json::from_str(&body).unwrap();
        assert_eq!(cfg.config.cmd.as_deref(), Some(&["sh".to_string()][..]));
        assert_eq!(cfg.config.working_dir.as_deref(), Some("/srv"));
        assert_eq!(cfg.config.user.as_deref(), Some("nobody"));
        assert!(cfg.config.entrypoint.is_none());
        assert!(cfg.config.exposed_ports.unwrap().contains_key("80/tcp"));
        assert_eq!(cfg.rootfs.diff_ids.len(), 1);
    }

    #[test]
    fn parses_an_image_healthcheck() {
        let json = r#"{"Healthcheck":{"Test":["CMD-SHELL","curl -f localhost"],"Interval":30000000000,"Retries":3}}"#;
        let cfg: ContainerConfig = serde_json::from_str(json).unwrap();
        let want = HealthConfig {
            test: vec!["CMD-SHELL".into(), "curl -f localhost".into()],
            interval: 30_000_000_000,
            retries: 3,
            ..Default::default()
        };
        assert_eq!(cfg.healthcheck.as_ref().map(HealthConfig::from), Some(want));

        let negative = ImageHealthcheck {
            test: None,
            interval: -1,
            timeout: -2,
            start_period: -3,
            start_interval: i64::MIN,
            retries: -4,
        };
        assert_eq!(HealthConfig::from(&negative), HealthConfig::default());
        let huge = ImageHealthcheck { retries: i64::MAX, ..Default::default() };
        assert_eq!(HealthConfig::from(&huge).retries, u32::MAX);

        let none: ContainerConfig = serde_json::from_str("{}").unwrap();
        assert!(none.healthcheck.is_none());
        assert!(!serde_json::to_string(&none).unwrap().contains("Healthcheck"));
    }
}
