//! Registry credentials from a Docker-style `auth.json` / `config.json`.
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;

use crate::error::{ImageError, Result};
use crate::reference::DEFAULT_REGISTRY;
use crate::registry::Credentials;

#[derive(Deserialize)]
struct AuthFile {
    #[serde(default)]
    auths: HashMap<String, AuthEntry>,
}

#[derive(Deserialize)]
struct AuthEntry {
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

/// Read `{"auths":{"<host>":{"auth":"base64(user:pass)"}}}` (or `username`/`password`
/// fields) into registry → credentials, keyed like `Reference::registry` (`docker.io`,
/// `ghcr.io`, `localhost:5000`). Entries without usable credentials (e.g. only an
/// `identitytoken`) are skipped. A missing file yields an empty map.
pub fn load_credentials(path: &Path) -> Result<HashMap<String, Credentials>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    let file: AuthFile = serde_json::from_slice(&bytes)?;
    let mut out = HashMap::new();
    for (key, entry) in file.auths {
        let host = normalize_host(&key);
        let creds = match (entry.auth.as_deref().filter(|a| !a.is_empty()), entry.username, entry.password) {
            (Some(auth), _, _) => decode_auth(auth).ok_or_else(|| {
                ImageError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: malformed \"auth\" for {key:?}", path.display()),
                ))
            })?,
            (None, Some(username), Some(password)) => Credentials { username, password },
            _ => continue,
        };
        out.insert(host, creds);
    }
    Ok(out)
}

fn decode_auth(auth: &str) -> Option<Credentials> {
    let raw = STANDARD.decode(auth.trim()).ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (user, pass) = text.split_once(':')?;
    Some(Credentials { username: user.to_string(), password: pass.to_string() })
}

/// `https://index.docker.io/v1/` → `docker.io`; strips scheme and path elsewhere.
fn normalize_host(key: &str) -> String {
    let rest = key.strip_prefix("https://").or_else(|| key.strip_prefix("http://")).unwrap_or(key);
    let host = rest.split('/').next().unwrap_or(rest);
    match host {
        "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => DEFAULT_REGISTRY.to_string(),
        h => h.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_docker_auths_and_normalizes_hub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let hub = STANDARD.encode("alice:s3cr:et");
        let json = serde_json::json!({
            "auths": {
                "https://index.docker.io/v1/": { "auth": hub },
                "ghcr.io": { "username": "bob", "password": "pw" },
                "http://localhost:5000/v2/": { "auth": STANDARD.encode("c:d") },
                "quay.io": { "identitytoken": "tok" }
            },
            "credsStore": "desktop"
        });
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();

        let creds = load_credentials(&path).unwrap();
        assert_eq!(creds.len(), 3, "{creds:?}");
        let hub = &creds["docker.io"];
        assert_eq!((hub.username.as_str(), hub.password.as_str()), ("alice", "s3cr:et"));
        assert_eq!(creds["ghcr.io"].username, "bob");
        assert_eq!(creds["localhost:5000"].password, "d");
    }

    #[test]
    fn missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_credentials(&dir.path().join("nope.json")).unwrap().is_empty());
    }

    #[test]
    fn malformed_json_is_json_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        fs::write(&path, b"{not json").unwrap();
        assert!(matches!(load_credentials(&path), Err(ImageError::Json(_))));
    }
}
