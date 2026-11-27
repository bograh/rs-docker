use std::fmt;

use crate::oci::PlatformSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub architecture: String,
    pub variant: Option<String>,
}

impl Platform {
    pub fn new(os: &str, architecture: &str, variant: Option<&str>) -> Self {
        Self { os: os.into(), architecture: architecture.into(), variant: variant.map(Into::into) }
    }

    /// The platform of the machine we're running on, in OCI naming.
    pub fn host() -> Self {
        match std::env::consts::ARCH {
            "x86_64" => Self::new("linux", "amd64", None),
            "aarch64" => Self::new("linux", "arm64", Some("v8")),
            "arm" => Self::new("linux", "arm", Some("v7")),
            other => Self::new("linux", other, None),
        }
    }

    /// OS and architecture must match; variant only has to match when both sides specify one.
    pub fn matches(&self, spec: &PlatformSpec) -> bool {
        spec.os == self.os
            && spec.architecture == self.architecture
            && match (&self.variant, &spec.variant) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.os, self.architecture)?;
        if let Some(v) = &self.variant {
            write!(f, "/{v}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(os: &str, arch: &str, variant: Option<&str>) -> PlatformSpec {
        PlatformSpec { os: os.into(), architecture: arch.into(), variant: variant.map(Into::into) }
    }

    #[test]
    fn matching_rules() {
        let arm = Platform::new("linux", "arm64", Some("v8"));
        assert!(arm.matches(&spec("linux", "arm64", Some("v8"))));
        assert!(arm.matches(&spec("linux", "arm64", None)));
        assert!(!arm.matches(&spec("linux", "arm64", Some("v9"))));
        assert!(!arm.matches(&spec("linux", "amd64", None)));
        assert!(!arm.matches(&spec("unknown", "unknown", None)));
        assert_eq!(arm.to_string(), "linux/arm64/v8");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn host_is_amd64() {
        assert_eq!(Platform::host(), Platform::new("linux", "amd64", None));
    }
}
