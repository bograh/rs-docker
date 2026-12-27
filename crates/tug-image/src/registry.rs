//! OCI distribution API client (pull side) with anonymous/basic → bearer token auth.
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use reqwest::{Client, RequestBuilder, Response, StatusCode, header};
use serde::Deserialize;

use crate::digest::Digest;
use crate::error::{ImageError, Result};
use crate::oci::ACCEPT_MANIFESTS;
use crate::reference::Reference;

/// Largest manifest or index body accepted.
pub const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
/// Largest token-endpoint response accepted.
const MAX_TOKEN_BYTES: u64 = 4 * 1024 * 1024;
/// How much of a registry error body is read into the error message.
const MAX_ERROR_BODY_BYTES: u64 = 4 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-read idle timeout: a registry that stops sending (headers or body) for this long fails the request.
const READ_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BearerChallenge {
    pub realm: String,
    pub service: Option<String>,
    pub scope: Option<String>,
}

/// Parse `WWW-Authenticate: Bearer realm="…",service="…",scope="…"`.
pub fn parse_bearer_challenge(header: &str) -> Option<BearerChallenge> {
    let h = header.trim();
    let rest = h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer "))?;
    let mut params: HashMap<String, String> = HashMap::new();
    let mut chars = rest.chars().peekable();
    loop {
        while matches!(chars.peek(), Some(' ' | ',')) {
            chars.next();
        }
        let key = chars.by_ref().take_while(|&c| c != '=').collect::<String>().trim().to_lowercase();
        if key.is_empty() {
            break;
        }
        let value = if chars.peek() == Some(&'"') {
            chars.next();
            chars.by_ref().take_while(|&c| c != '"').collect::<String>()
        } else {
            chars.by_ref().take_while(|&c| c != ',').collect::<String>().trim().to_string()
        };
        params.insert(key, value);
    }
    Some(BearerChallenge {
        realm: params.remove("realm")?,
        service: params.remove("service"),
        scope: params.remove("scope"),
    })
}

#[derive(Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").field("username", &self.username).field("password", &"<redacted>").finish()
    }
}

pub struct RegistryClient {
    http: Client,
    credentials: HashMap<String, Credentials>,
    /// `"<registry>|<scope>"` → bearer token.
    tokens: Mutex<HashMap<String, String>>,
}

impl RegistryClient {
    pub fn new() -> Result<Self> {
        Self::with_credentials(HashMap::new())
    }

    pub fn with_credentials(credentials: HashMap<String, Credentials>) -> Result<Self> {
        let http = Client::builder()
            .user_agent(concat!("tug/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .build()?;
        Ok(Self { http, credentials, tokens: Mutex::default() })
    }

    pub async fn fetch_manifest(&self, r: &Reference, object: &str) -> Result<(String, Bytes, Digest)> {
        let url = format!("{}/v2/{}/manifests/{}", r.registry_url(), r.repository, object);
        let resp = self
            .send(r, |c| c.get(&url).header(header::ACCEPT, ACCEPT_MANIFESTS), || ImageError::NotFound(r.familiar()))
            .await?;
        let media_type =
            resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let body = read_capped(resp, MAX_MANIFEST_BYTES).await?;
        let digest = Digest::of(&body);
        if let Ok(expected) = Digest::parse(object)
            && expected != digest
        {
            return Err(ImageError::DigestMismatch { expected: expected.to_string(), actual: digest.to_string() });
        }
        Ok((media_type, body, digest))
    }

    pub async fn fetch_blob(&self, r: &Reference, digest: &Digest) -> Result<Response> {
        let url = format!("{}/v2/{}/blobs/{}", r.registry_url(), r.repository, digest);
        // The manifest referenced this blob, so a 404 means the registry is inconsistent,
        // not that the image does not exist.
        self.send(r, |c| c.get(&url), || ImageError::Registry(format!("blob {digest} not found in {}", r.repository)))
            .await
    }

    async fn send(
        &self,
        r: &Reference,
        build: impl Fn(&Client) -> RequestBuilder,
        not_found: impl FnOnce() -> ImageError,
    ) -> Result<Response> {
        let key = format!("{}|repository:{}:pull", r.registry, r.repository);
        let cached = self.tokens.lock().expect("token cache poisoned").get(&key).cloned();
        let mut req = build(&self.http);
        if let Some(t) = &cached {
            req = req.bearer_auth(t);
        }
        let mut resp = req.send().await?;
        if resp.status() == StatusCode::UNAUTHORIZED {
            let challenge = resp
                .headers()
                .get(header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_bearer_challenge)
                .ok_or_else(|| ImageError::Registry(format!("{}: unauthorized", r.registry)))?;
            let token = self.fetch_token(r, &challenge).await?;
            self.tokens.lock().expect("token cache poisoned").insert(key, token.clone());
            resp = build(&self.http).bearer_auth(&token).send().await?;
        }
        check_status(resp, r, not_found).await
    }

    async fn fetch_token(&self, r: &Reference, ch: &BearerChallenge) -> Result<String> {
        #[derive(Deserialize)]
        struct TokenResponse {
            token: Option<String>,
            access_token: Option<String>,
        }
        let scope = ch.scope.clone().unwrap_or_else(|| format!("repository:{}:pull", r.repository));
        let mut query = vec![("scope", scope)];
        if let Some(s) = &ch.service {
            query.push(("service", s.clone()));
        }
        let mut req = self.http.get(&ch.realm).query(&query);
        if let Some(c) = self.credentials.get(&r.registry) {
            if !may_send_credentials(&ch.realm) {
                return Err(ImageError::Registry(format!(
                    "refusing to send credentials to non-https realm {}",
                    ch.realm
                )));
            }
            req = req.basic_auth(&c.username, Some(&c.password));
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(ImageError::Registry(format!("token request failed: {}", resp.status())));
        }
        let t: TokenResponse = serde_json::from_slice(&read_capped(resp, MAX_TOKEN_BYTES).await?)?;
        t.token.or(t.access_token).ok_or_else(|| ImageError::Registry("token response had no token".into()))
    }
}

/// Credentials go only to `https://` token realms, or to plain `http://` on loopback
/// (`localhost`, `127.0.0.1`, `[::1]`) for local test registries.
fn may_send_credentials(realm: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(realm) else { return false };
    match url.scheme() {
        "https" => true,
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

/// Read the whole body, failing once it exceeds `max` bytes.
pub(crate) async fn read_capped(resp: Response, max: u64) -> Result<Bytes> {
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(body_too_large(max));
    }
    let mut body = resp.bytes_stream();
    let mut buf = BytesMut::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if (buf.len() + chunk.len()) as u64 > max {
            return Err(body_too_large(max));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.freeze())
}

fn body_too_large(max: u64) -> ImageError {
    ImageError::Registry(format!("response body exceeds {max} bytes"))
}

/// Read at most `max` bytes of the body and ignore the rest (best effort, for error text).
async fn read_prefix(resp: Response, max: u64) -> Bytes {
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    let mut body = resp.bytes_stream();
    let mut buf = BytesMut::new();
    while buf.len() < max {
        match body.next().await {
            Some(Ok(chunk)) => buf.extend_from_slice(&chunk[..chunk.len().min(max - buf.len())]),
            _ => break,
        }
    }
    buf.freeze()
}

async fn check_status(resp: Response, r: &Reference, not_found: impl FnOnce() -> ImageError) -> Result<Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    if status == StatusCode::NOT_FOUND {
        return Err(not_found());
    }
    let raw = read_prefix(resp, MAX_ERROR_BODY_BYTES).await;
    let body: String = String::from_utf8_lossy(&raw).chars().take(200).collect();
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(ImageError::Registry(format!(
            "pull access denied for {}: repository does not exist or may require authentication",
            r.familiar()
        ))),
        _ => Err(ImageError::Registry(format!("{} returned {status}: {}", r.registry, body.trim()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_docker_hub_challenge_with_comma_in_scope() {
        let h = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull,push""#;
        assert_eq!(
            parse_bearer_challenge(h),
            Some(BearerChallenge {
                realm: "https://auth.docker.io/token".into(),
                service: Some("registry.docker.io".into()),
                scope: Some("repository:library/alpine:pull,push".into()),
            })
        );
    }

    #[test]
    fn tolerates_spacing_and_missing_optional_params() {
        let c = parse_bearer_challenge(r#"Bearer  realm="http://x/token" , service=reg"#).unwrap();
        assert_eq!(c.realm, "http://x/token");
        assert_eq!(c.service.as_deref(), Some("reg"));
        assert_eq!(c.scope, None);
    }

    #[test]
    fn credentials_debug_redacts_password() {
        let c = Credentials { username: "alice".into(), password: "hunter2-secret".into() };
        let dbg = format!("{c:?}");
        assert!(dbg.contains("alice"), "{dbg}");
        assert!(!dbg.contains("hunter2-secret"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
    }

    #[test]
    fn rejects_non_bearer_or_missing_realm() {
        assert_eq!(parse_bearer_challenge(r#"Basic realm="x""#), None);
        assert_eq!(parse_bearer_challenge(r#"Bearer service="x""#), None);
    }

    #[test]
    fn credentials_not_sent_to_plain_http_remote_realm() {
        for ok in [
            "https://auth.docker.io/token",
            "HTTPS://auth.example.com/token",
            "http://localhost:5000/token",
            "http://127.0.0.1/token",
            "http://[::1]:5000/token",
        ] {
            assert!(may_send_credentials(ok), "{ok} should be allowed");
        }
        for bad in [
            "http://auth.example.com/token",
            "http://localhost@evil.example.com/token",
            "http://127.0.0.1.evil.example.com/token",
            "ftp://localhost/token",
            "not a url",
        ] {
            assert!(!may_send_credentials(bad), "{bad} should be refused");
        }
    }
}
