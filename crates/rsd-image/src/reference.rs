use std::fmt;

use crate::digest::Digest;
use crate::error::{ImageError, Result};

pub const DEFAULT_REGISTRY: &str = "docker.io";
pub const DEFAULT_TAG: &str = "latest";

/// A normalized image reference, e.g. `docker.io/library/alpine:3.20`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<Digest>,
}

impl Reference {
    pub fn parse(input: &str) -> Result<Self> {
        let err = |why: &'static str| ImageError::InvalidReference(input.to_string(), why);
        if input.is_empty() {
            return Err(err("empty"));
        }
        // A digest never contains '/', so an '@' before the first '/' is userinfo in a host.
        if input.split_once('/').is_some_and(|(first, _)| first.contains('@')) {
            return Err(err("invalid registry host"));
        }
        let (name_tag, digest) = match input.split_once('@') {
            Some((n, d)) => (n, Some(Digest::parse(d).map_err(|_| err("bad digest"))?)),
            None => (input, None),
        };
        let (registry, rest) = match name_tag.split_once('/') {
            Some((first, rest)) if first.contains('.') || first.contains(':') || first == "localhost" => {
                (first.to_string(), rest)
            }
            _ => (DEFAULT_REGISTRY.to_string(), name_tag),
        };
        if !is_valid_registry_host(&registry) {
            return Err(err("invalid registry host"));
        }
        let registry = if registry == "index.docker.io" { DEFAULT_REGISTRY.to_string() } else { registry };

        let last_segment = rest.rfind('/').map_or(0, |i| i + 1);
        let (repo, tag) = match rest[last_segment..].rfind(':') {
            Some(i) => (&rest[..last_segment + i], Some(rest[last_segment + i + 1..].to_string())),
            None => (rest, None),
        };
        let repo_ok = !repo.is_empty() && repo.split('/').all(is_valid_path_component);
        if !repo_ok {
            return Err(err("repository must be non-empty lowercase [a-z0-9._-/]"));
        }
        if let Some(t) = &tag {
            let tag_ok = t.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
                && t.len() <= 128
                && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
            if !tag_ok {
                return Err(err("invalid tag"));
            }
        }
        let repository = if registry == DEFAULT_REGISTRY && !repo.contains('/') {
            format!("library/{repo}")
        } else {
            repo.to_string()
        };
        let tag = if tag.is_none() && digest.is_none() { Some(DEFAULT_TAG.to_string()) } else { tag };
        Ok(Self { registry, repository, tag, digest })
    }

    /// The manifest identifier to request: the digest if pinned, else the tag.
    pub fn object(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(d), _) => d.to_string(),
            (None, Some(t)) => t.clone(),
            (None, None) => DEFAULT_TAG.to_string(),
        }
    }

    pub fn registry_url(&self) -> String {
        let host = self.registry.split(':').next().unwrap_or_default();
        if self.registry == DEFAULT_REGISTRY {
            "https://registry-1.docker.io".to_string()
        } else if host == "localhost" || host == "127.0.0.1" {
            format!("http://{}", self.registry)
        } else {
            format!("https://{}", self.registry)
        }
    }

    /// Short form as Docker prints it.
    pub fn familiar(&self) -> String {
        let mut s = if self.registry == DEFAULT_REGISTRY {
            self.repository.strip_prefix("library/").unwrap_or(&self.repository).to_string()
        } else {
            format!("{}/{}", self.registry, self.repository)
        };
        if let Some(t) = &self.tag {
            s.push(':');
            s.push_str(t);
        }
        if let Some(d) = &self.digest {
            s.push('@');
            s.push_str(&d.to_string());
        }
        s
    }
}

/// `[A-Za-z0-9.-]+(:port)?` or `[ipv6](:port)?`, with port 1..=65535.
fn is_valid_registry_host(host: &str) -> bool {
    let (name, port) = if let Some(rest) = host.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else { return false };
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        match after {
            "" => return true,
            p => match p.strip_prefix(':') {
                Some(port) => (None, Some(port)),
                None => return false,
            },
        }
    } else {
        match host.split_once(':') {
            Some((n, p)) => (Some(n), Some(p)),
            None => (Some(host), None),
        }
    };
    let name_ok =
        name.is_none_or(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')));
    let port_ok = port.is_none_or(|p| {
        (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0)
    });
    name_ok && port_ok
}

/// A repository path component: `[a-z0-9._-]+`, starting and ending with `[a-z0-9]`.
/// This rejects `.`, `..`, leading/trailing separators and empty components.
fn is_valid_path_component(c: &str) -> bool {
    let is_edge = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    match (c.bytes().next(), c.bytes().last()) {
        (Some(first), Some(last)) => {
            is_edge(first) && is_edge(last) && c.bytes().all(|b| is_edge(b) || matches!(b, b'.' | b'_' | b'-'))
        }
        _ => false,
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(t) = &self.tag {
            write!(f, ":{t}")?;
        }
        if let Some(d) = &self.digest {
            write!(f, "@{d}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_official_images() {
        let r = Reference::parse("nginx").unwrap();
        assert_eq!(r.registry, "docker.io");
        assert_eq!(r.repository, "library/nginx");
        assert_eq!(r.tag.as_deref(), Some("latest"));
        assert_eq!(r.to_string(), "docker.io/library/nginx:latest");
        assert_eq!(r.familiar(), "nginx:latest");
        assert_eq!(r.registry_url(), "https://registry-1.docker.io");
    }

    #[test]
    fn user_repo_with_tag() {
        let r = Reference::parse("user/app:1.2").unwrap();
        assert_eq!((r.registry.as_str(), r.repository.as_str()), ("docker.io", "user/app"));
        assert_eq!(r.object(), "1.2");
        assert_eq!(r.familiar(), "user/app:1.2");
    }

    #[test]
    fn custom_registries() {
        let r = Reference::parse("ghcr.io/o/r:v1").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "o/r");
        assert_eq!(r.registry_url(), "https://ghcr.io");
        assert_eq!(r.familiar(), "ghcr.io/o/r:v1");

        let l = Reference::parse("localhost:5000/foo").unwrap();
        assert_eq!(l.registry, "localhost:5000");
        assert_eq!(l.repository, "foo");
        assert_eq!(l.registry_url(), "http://localhost:5000");

        let ip = Reference::parse("127.0.0.1:41234/test/app:v1").unwrap();
        assert_eq!(ip.registry_url(), "http://127.0.0.1:41234");
        assert_eq!(ip.repository, "test/app");

        assert_eq!(Reference::parse("index.docker.io/library/alpine").unwrap().registry, "docker.io");
    }

    #[test]
    fn digest_pins() {
        let hex = "a".repeat(64);
        let r = Reference::parse(&format!("alpine@sha256:{hex}")).unwrap();
        assert_eq!(r.tag, None);
        assert_eq!(r.object(), format!("sha256:{hex}"));
        assert_eq!(r.to_string(), format!("docker.io/library/alpine@sha256:{hex}"));
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "",
            "Nginx",
            "nginx:",
            "nginx@sha256:short",
            "a//b",
            "/abs",
            "nginx:bad tag",
            "a/../b",
            "a/./b",
            "-a",
            "foo.",
            "a/_b",
            "nginx:.x",
            "nginx:-x",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn accepts_separators_inside_components() {
        for good in ["my-app", "my_app/sub.repo", "a__b", "nginx:_tag", "nginx:1.25.3-alpine"] {
            assert!(Reference::parse(good).is_ok(), "{good:?} should be accepted");
        }
    }

    #[test]
    fn rejects_bad_registry_hosts() {
        for bad in ["a@b.com/x", "bad_host:5000/x", "host:99999/x", "host:/x", "host:0/x", "[zz]:5000/x", "u:p@h.io/x"]
        {
            match Reference::parse(bad) {
                Err(ImageError::InvalidReference(_, why)) => assert_eq!(why, "invalid registry host", "{bad:?}"),
                other => panic!("{bad:?} should be rejected as a bad host, got {other:?}"),
            }
        }
        for good in ["[::1]:5000/x", "[::1]/x", "my-reg.example.com:443/a/b", "localhost/x"] {
            assert!(Reference::parse(good).is_ok(), "{good:?} should be accepted");
        }
    }
}
