//! `RuntimeSpec`: everything the shim needs to launch one container. The daemon builds it
//! from the image config plus CLI overrides after preparing the rootfs and cgroup, and hands
//! it to `rsd-shim` as JSON on stdin.
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RuntimeError};

/// `PATH` for processes whose environment does not set one (Docker's default).
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// `sun_path` is 108 bytes including the trailing NUL.
const MAX_SOCKET_PATH: usize = 107;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSpec {
    /// Container ID (also the cgroup leaf name).
    pub id: String,
    /// `containers/<id>/`: holds `shim.sock`, `exit.json`, `shim.log`, `logs/container.log`.
    pub state_dir: PathBuf,
    /// The mounted rootfs (the overlay's `merged/`).
    pub rootfs: PathBuf,
    /// The prepared cgroup directory the container is cloned into.
    pub cgroup: PathBuf,
    pub hostname: String,
    pub process: ProcessSpec,
    #[serde(default)]
    pub mounts: Vec<BindMount>,
    pub network: NetworkMode,
    #[serde(default)]
    pub cleanup: Cleanup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpec {
    /// argv; `args[0]` is looked up in the container's `PATH` when it has no `/`.
    pub args: Vec<String>,
    /// `KEY=value` entries; later duplicates win.
    #[serde(default)]
    pub env: Vec<String>,
    /// Absolute working directory inside the container (created if missing).
    pub cwd: String,
    /// Image `User`: `""` (root), `name`, `uid`, `name:group`, `uid:gid`.
    #[serde(default)]
    pub user: String,
    /// Allocate a pseudo-terminal for stdin/stdout/stderr.
    #[serde(default)]
    pub tty: bool,
    /// Keep stdin open (`-i`); otherwise the process reads `/dev/null`.
    #[serde(default)]
    pub stdin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindMount {
    /// Absolute host path (file or directory).
    pub source: PathBuf,
    /// Absolute path inside the container; created if missing.
    pub destination: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "path", rename_all = "snake_case")]
pub enum NetworkMode {
    /// Share the host network namespace.
    Host,
    /// A fresh network namespace with only `lo`, brought up.
    None,
    /// Join a prepared network namespace (bind-mounted at this path).
    Netns(PathBuf),
}

/// What the shim tears down after the container exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleanup {
    pub unmount_rootfs: bool,
    pub remove_cgroup: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Self { unmount_rootfs: true, remove_cgroup: true }
    }
}

/// A process to start inside a running container (`rsd exec`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecSpec {
    pub args: Vec<String>,
    /// Added to (and overriding) the container's environment.
    #[serde(default)]
    pub env: Vec<String>,
    /// Defaults to the container's working directory.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Defaults to the container's user.
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub tty: bool,
    #[serde(default)]
    pub stdin: bool,
}

pub fn socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join("shim.sock")
}

pub fn exit_path(state_dir: &Path) -> PathBuf {
    state_dir.join("exit.json")
}

pub fn log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("logs").join("container.log")
}

pub fn shim_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("shim.log")
}

impl RuntimeSpec {
    pub fn socket_path(&self) -> PathBuf {
        socket_path(&self.state_dir)
    }

    pub fn exit_path(&self) -> PathBuf {
        exit_path(&self.state_dir)
    }

    pub fn log_path(&self) -> PathBuf {
        log_path(&self.state_dir)
    }

    pub fn shim_log_path(&self) -> PathBuf {
        shim_log_path(&self.state_dir)
    }

    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty()
            || self.id.len() > 64
            || !self.id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return invalid(format!("invalid container id {:?}", self.id));
        }
        for (what, p) in [("state_dir", &self.state_dir), ("rootfs", &self.rootfs), ("cgroup", &self.cgroup)] {
            if !p.is_absolute() || has_nul(p) {
                return invalid(format!("{what} must be an absolute path"));
            }
        }
        if self.socket_path().as_os_str().len() > MAX_SOCKET_PATH {
            return invalid("state_dir is too long for a unix socket path".into());
        }
        if self.hostname.len() > 64 || self.hostname.contains('\0') {
            return invalid(format!("invalid hostname {:?}", self.hostname));
        }
        check_process(&self.process.args, &self.process.env)?;
        if !self.process.cwd.starts_with('/') || self.process.cwd.contains('\0') {
            return invalid(format!("working directory {:?} must be absolute", self.process.cwd));
        }
        if self.process.user.contains('\0') {
            return invalid("user contains NUL".into());
        }
        for m in &self.mounts {
            if !m.source.is_absolute() || has_nul(&m.source) {
                return invalid(format!("bind source {} must be absolute", m.source.display()));
            }
            if !m.destination.starts_with('/') || m.destination.contains('\0') {
                return invalid(format!("bind destination {:?} must be absolute", m.destination));
            }
            let dest = Path::new(&m.destination);
            if dest.components().any(|c| matches!(c, Component::ParentDir))
                || !dest.components().any(|c| matches!(c, Component::Normal(_)))
            {
                return invalid(format!("bind destination {:?} must not contain `..` or be `/`", m.destination));
            }
        }
        if let NetworkMode::Netns(p) = &self.network
            && (!p.is_absolute() || has_nul(p))
        {
            return invalid("netns path must be absolute".into());
        }
        Ok(())
    }
}

impl ExecSpec {
    pub fn validate(&self) -> Result<()> {
        check_process(&self.args, &self.env)?;
        if let Some(cwd) = &self.cwd
            && (!cwd.starts_with('/') || cwd.contains('\0'))
        {
            return invalid(format!("working directory {cwd:?} must be absolute"));
        }
        if self.user.as_deref().is_some_and(|u| u.contains('\0')) {
            return invalid("user contains NUL".into());
        }
        Ok(())
    }
}

fn check_process(args: &[String], env: &[String]) -> Result<()> {
    match args.first() {
        None => return invalid("args must not be empty".into()),
        Some(a) if a.is_empty() => return invalid("args[0] must not be empty".into()),
        Some(_) => {}
    }
    if args.iter().any(|a| a.contains('\0')) {
        return invalid("argument contains NUL".into());
    }
    for e in env {
        if e.contains('\0') || e.starts_with('=') || !e.contains('=') {
            return invalid(format!("invalid environment entry {e:?}"));
        }
    }
    Ok(())
}

fn has_nul(p: &Path) -> bool {
    p.as_os_str().as_bytes().contains(&0)
}

fn invalid(msg: String) -> Result<()> {
    Err(RuntimeError::InvalidSpec(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> RuntimeSpec {
        RuntimeSpec {
            id: "abc123".into(),
            state_dir: "/var/lib/rsd/containers/abc123".into(),
            rootfs: "/var/lib/rsd/containers/abc123/merged".into(),
            cgroup: "/sys/fs/cgroup/rsd/abc123".into(),
            hostname: "abc123".into(),
            process: ProcessSpec {
                args: vec!["sh".into(), "-c".into(), "echo hi".into()],
                env: vec!["PATH=/bin".into()],
                cwd: "/".into(),
                user: String::new(),
                tty: false,
                stdin: false,
            },
            mounts: vec![BindMount { source: "/tmp".into(), destination: "/mnt".into(), readonly: true }],
            network: NetworkMode::None,
            cleanup: Cleanup::default(),
        }
    }

    #[test]
    fn valid_spec_passes_and_roundtrips() {
        let s = sample();
        s.validate().unwrap();
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""network":{"mode":"none"}"#), "{json}");
        assert_eq!(serde_json::from_str::<RuntimeSpec>(&json).unwrap(), s);
    }

    #[test]
    fn netns_mode_carries_its_path() {
        let n = NetworkMode::Netns("/run/rsd/netns/abc".into());
        assert_eq!(serde_json::to_string(&n).unwrap(), r#"{"mode":"netns","path":"/run/rsd/netns/abc"}"#);
        assert_eq!(serde_json::to_string(&NetworkMode::Host).unwrap(), r#"{"mode":"host"}"#);
    }

    #[test]
    fn optional_fields_default() {
        let json = r#"{"id":"a","state_dir":"/s","rootfs":"/r","cgroup":"/c","hostname":"h",
            "process":{"args":["true"],"cwd":"/"},"network":{"mode":"host"}}"#;
        let s: RuntimeSpec = serde_json::from_str(json).unwrap();
        assert_eq!(s.cleanup, Cleanup { unmount_rootfs: true, remove_cgroup: true });
        assert!(s.mounts.is_empty() && s.process.env.is_empty() && !s.process.tty && !s.process.stdin);
        s.validate().unwrap();
    }

    #[test]
    fn rejects_bad_specs() {
        type Mutation = Box<dyn Fn(&mut RuntimeSpec)>;
        let cases: Vec<(&str, Mutation)> = vec![
            ("id", Box::new(|s| s.id = "../x".into())),
            ("empty id", Box::new(|s| s.id = String::new())),
            ("relative rootfs", Box::new(|s| s.rootfs = "merged".into())),
            ("long state dir", Box::new(|s| s.state_dir = PathBuf::from(format!("/{}", "a".repeat(120))))),
            ("empty args", Box::new(|s| s.process.args.clear())),
            ("nul arg", Box::new(|s| s.process.args.push("a\0b".into()))),
            ("env without =", Box::new(|s| s.process.env.push("FOO".into()))),
            ("relative cwd", Box::new(|s| s.process.cwd = "app".into())),
            ("relative bind dest", Box::new(|s| s.mounts[0].destination = "mnt".into())),
            ("dotdot bind dest", Box::new(|s| s.mounts[0].destination = "/../../../etc/cron.d".into())),
            ("embedded dotdot bind dest", Box::new(|s| s.mounts[0].destination = "/a/../b".into())),
            ("root bind dest", Box::new(|s| s.mounts[0].destination = "/".into())),
            ("relative netns", Box::new(|s| s.network = NetworkMode::Netns("netns/x".into()))),
        ];
        for (name, mutate) in cases {
            let mut s = sample();
            mutate(&mut s);
            assert!(matches!(s.validate(), Err(RuntimeError::InvalidSpec(_))), "{name} should be rejected");
        }
    }

    #[test]
    fn exec_spec_validation() {
        let mut e = ExecSpec {
            args: vec!["ls".into()],
            env: vec![],
            cwd: Some("/tmp".into()),
            user: None,
            tty: false,
            stdin: false,
        };
        e.validate().unwrap();
        e.cwd = Some("tmp".into());
        assert!(e.validate().is_err());
        e.cwd = None;
        e.args.clear();
        assert!(e.validate().is_err());
    }

    #[test]
    fn state_paths() {
        let s = sample();
        assert_eq!(s.socket_path(), Path::new("/var/lib/rsd/containers/abc123/shim.sock"));
        assert_eq!(s.exit_path(), Path::new("/var/lib/rsd/containers/abc123/exit.json"));
        assert_eq!(s.log_path(), Path::new("/var/lib/rsd/containers/abc123/logs/container.log"));
        assert_eq!(s.shim_log_path(), Path::new("/var/lib/rsd/containers/abc123/shim.log"));
    }
}
