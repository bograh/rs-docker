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
///
/// Keys tug does not model (`container_config`, `docker_version`, `variant`, …) are kept in
/// `extra` and written back, so a config derived from a pulled one loses nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageConfigFile {
    pub architecture: String,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default)]
    pub config: ContainerConfig,
    pub rootfs: RootFs,
    #[serde(default, deserialize_with = "null_as_empty", skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<History>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// `"history": null` reads as no history: `#[serde(default)]` only covers a missing key, and
/// such configs loaded before `history` was modelled.
fn null_as_empty<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<History>, D::Error> {
    Ok(Option::<Vec<History>>::deserialize(d)?.unwrap_or_default())
}

/// One entry of an image config's `history`, bottom to top.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct History {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_layer: Option<bool>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volumes: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_build: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<Vec<String>>,
    /// Keys tug does not model (`ArgsEscaped`, `Hostname`, …), kept as they were.
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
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

impl Default for RootFs {
    fn default() -> Self {
        Self { kind: "layers".to_string(), diff_ids: Vec::new() }
    }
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

    /// A trimmed Docker Hub `alpine` config (classic builder output).
    const ALPINE_CONFIG: &str = r##"{
        "architecture": "amd64",
        "config": {
            "Hostname": "",
            "Env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"],
            "Cmd": ["/bin/sh"],
            "Image": "sha256:5b8658701c96acefe1cd3a21b2a80220badf9124891ad440d95a7fa500d48765",
            "Volumes": null,
            "WorkingDir": "",
            "Entrypoint": null,
            "OnBuild": ["RUN echo hi"],
            "Labels": null,
            "ArgsEscaped": true
        },
        "container": "4ad3f57821a165b2174de22a9710123f0d35e5884dca772295c6ebe85f74fe57",
        "container_config": {
            "Hostname": "4ad3f57821a1",
            "Cmd": ["/bin/sh", "-c", "#(nop) ", "CMD [\"/bin/sh\"]"]
        },
        "created": "2024-01-27T00:30:56.150825642Z",
        "docker_version": "20.10.23",
        "author": "someone",
        "history": [
            {"created": "2024-01-27T00:30:56.034436167Z",
             "created_by": "/bin/sh -c #(nop) ADD file:37a76ec18f9887751cd8473744917d08b7431fc4085097bb6a09d81b41775473 in / "},
            {"created": "2024-01-27T00:30:56.150825642Z",
             "created_by": "/bin/sh -c #(nop)  CMD [\"/bin/sh\"]",
             "empty_layer": true}
        ],
        "os": "linux",
        "rootfs": {
            "type": "layers",
            "diff_ids": ["sha256:d4fc045c9e3a848011de66f34b81f052d4f2c15a17bb196d637e526349601820"]
        }
    }"##;

    #[test]
    fn null_history_reads_as_empty() {
        let cfg: ImageConfigFile = serde_json::from_str(
            r#"{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]},"history":null}"#,
        )
        .unwrap();
        assert!(cfg.history.is_empty());
    }

    #[test]
    fn config_round_trip_keeps_unknown_keys_and_types_history() {
        let cfg: ImageConfigFile = serde_json::from_str(ALPINE_CONFIG).unwrap();
        assert_eq!(cfg.author.as_deref(), Some("someone"));
        assert_eq!(cfg.history.len(), 2);
        assert!(cfg.history[0].created_by.as_deref().unwrap().contains("#(nop) ADD file:"));
        assert_eq!(cfg.history[0].empty_layer, None);
        assert_eq!(cfg.history[1].empty_layer, Some(true));
        assert_eq!(cfg.config.on_build.as_deref(), Some(&["RUN echo hi".to_string()][..]));
        assert!(cfg.config.volumes.is_none());
        assert_eq!(cfg.config.extra["ArgsEscaped"], serde_json::json!(true));
        for key in ["container", "container_config", "docker_version"] {
            assert!(cfg.extra.contains_key(key), "{key} not kept");
        }
        assert!(!cfg.extra.contains_key("history") && !cfg.extra.contains_key("author"));

        let out: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        let orig: serde_json::Value = serde_json::from_str(ALPINE_CONFIG).unwrap();
        for key in orig.as_object().unwrap().keys() {
            assert!(out.get(key).is_some(), "top-level {key} dropped");
        }
        for key in ["Hostname", "Env", "Cmd", "Image", "WorkingDir", "OnBuild", "ArgsEscaped"] {
            assert_eq!(out["config"][key], orig["config"][key], "config.{key}");
        }
        assert_eq!(out["container_config"], orig["container_config"]);
        assert_eq!(out["history"], orig["history"]);
        // Parsing what was written gives the same config.
        assert_eq!(serde_json::from_value::<ImageConfigFile>(out).unwrap(), cfg);
    }

    #[test]
    fn minimal_config_serializes_without_new_keys() {
        let cfg = ImageConfigFile {
            architecture: "amd64".into(),
            os: "linux".into(),
            config: ContainerConfig { cmd: Some(vec!["sh".into()]), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_string(&cfg).unwrap(),
            r#"{"architecture":"amd64","os":"linux","config":{"Cmd":["sh"]},"rootfs":{"type":"layers","diff_ids":[]}}"#
        );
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
