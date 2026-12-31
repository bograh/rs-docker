//! `RuntimeSpec`: everything the shim needs to launch one container. The daemon builds it
//! from the image config plus CLI overrides after preparing the rootfs and cgroup, and hands
//! it to `tug-shim` as JSON on stdin.
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, RuntimeError};
use crate::seccomp::{self, SeccompError};

/// `PATH` for processes whose environment does not set one (Docker's default).
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Where the cgroup v2 hierarchy is mounted.
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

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
    /// The prepared cgroup directory the container is cloned into:
    /// `/sys/fs/cgroup/<parent>/<id>` (canonical; the leaf must be `id`).
    pub cgroup: PathBuf,
    pub hostname: String,
    pub process: ProcessSpec,
    #[serde(default)]
    pub mounts: Vec<BindMount>,
    pub network: NetworkMode,
    #[serde(default)]
    pub cleanup: Cleanup,
    /// How large the container log may grow. Absent in older specs: no limit.
    #[serde(default)]
    pub log: LogLimits,
    /// The seccomp filter of the init process and of every exec. Absent in older specs:
    /// the default profile.
    #[serde(default)]
    pub seccomp: SeccompMode,
    /// Run a minimal init as PID 1 that forwards signals to `process` and reaps orphans
    /// (`--init`). Absent in older specs: no init, `process` is PID 1.
    #[serde(default)]
    pub init: bool,
    /// Attach the device cgroup filter (Docker's default device rules) to `cgroup` before the
    /// container starts, and keep CAP_MKNOD. Absent in older specs: no filter and no CAP_MKNOD.
    #[serde(default)]
    pub device_filter: bool,
}

/// Which system calls container processes may make.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeccompMode {
    /// Docker's default profile.
    #[default]
    Default,
    /// No filter.
    Unconfined,
}

impl SeccompMode {
    /// The filter program `spawn` and `exec_in` take for this mode: `None` when unconfined.
    /// Compile it before starting anything; the child only installs it.
    pub fn program(self) -> std::result::Result<Option<Vec<libc::sock_filter>>, SeccompError> {
        match self {
            SeccompMode::Default => seccomp::default_program().map(Some),
            SeccompMode::Unconfined => Ok(None),
        }
    }
}

/// Rotation limits of the container log: at most `max_files` files (the current one included)
/// of at most `max_size` bytes each. A record larger than `max_size` gets a file of its own.
/// The default is no limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLimits {
    /// 0 turns rotation off.
    pub max_size: u64,
    /// At least 2 when rotation is on (the shim treats smaller values as 2).
    pub max_files: u32,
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

/// A process to start inside a running container (`tug exec`).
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
        check_cgroup(&self.cgroup, &self.id)?;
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

/// The container's cgroup must be a canonical path at least two levels below the cgroup v2
/// mount (`<root>/<parent>/<id>`, never the parent itself) whose leaf is the container id,
/// so a bad spec can neither escape the cgroupfs nor make the shim kill and remove a parent
/// (or another container's) cgroup on cleanup.
fn check_cgroup(cgroup: &Path, id: &str) -> Result<()> {
    let root = Path::new(CGROUP_ROOT);
    let rebuilt: PathBuf = cgroup.components().collect();
    let canonical = rebuilt.as_os_str() == cgroup.as_os_str()
        && cgroup.components().skip(1).all(|c| matches!(c, Component::Normal(_)));
    let below = cgroup.strip_prefix(root).map(|rest| rest.components().count()).unwrap_or(0);
    if !canonical || below < 2 || cgroup.file_name() != Some(std::ffi::OsStr::new(id)) {
        return invalid(format!("cgroup {} must be a canonical path {CGROUP_ROOT}/<parent>/{id}", cgroup.display()));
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
            state_dir: "/var/lib/tug/containers/abc123".into(),
            rootfs: "/var/lib/tug/containers/abc123/merged".into(),
            cgroup: "/sys/fs/cgroup/tug/abc123".into(),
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
            log: LogLimits { max_size: 1 << 20, max_files: 3 },
            seccomp: SeccompMode::Unconfined,
            init: true,
            device_filter: true,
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
    fn seccomp_modes_on_the_wire_and_as_programs() {
        assert_eq!(serde_json::to_string(&SeccompMode::Default).unwrap(), r#""default""#);
        assert_eq!(serde_json::to_string(&SeccompMode::Unconfined).unwrap(), r#""unconfined""#);
        assert!(SeccompMode::Unconfined.program().unwrap().is_none());
        if seccomp::supported_arch() {
            assert!(SeccompMode::Default.program().unwrap().is_some_and(|p| !p.is_empty()));
        }
    }

    #[test]
    fn netns_mode_carries_its_path() {
        let n = NetworkMode::Netns("/run/tug/netns/abc".into());
        assert_eq!(serde_json::to_string(&n).unwrap(), r#"{"mode":"netns","path":"/run/tug/netns/abc"}"#);
        assert_eq!(serde_json::to_string(&NetworkMode::Host).unwrap(), r#"{"mode":"host"}"#);
    }

    #[test]
    fn optional_fields_default() {
        let json = r#"{"id":"a","state_dir":"/s","rootfs":"/r","cgroup":"/sys/fs/cgroup/tug/a","hostname":"h",
            "process":{"args":["true"],"cwd":"/"},"network":{"mode":"host"}}"#;
        let s: RuntimeSpec = serde_json::from_str(json).unwrap();
        assert_eq!(s.cleanup, Cleanup { unmount_rootfs: true, remove_cgroup: true });
        assert!(s.mounts.is_empty() && s.process.env.is_empty() && !s.process.tty && !s.process.stdin);
        assert_eq!(s.log, LogLimits { max_size: 0, max_files: 0 }, "no limit");
        assert_eq!(s.seccomp, SeccompMode::Default, "an old spec gets the default profile");
        assert!(!s.init, "an old spec runs without an init");
        assert!(!s.device_filter, "an old spec runs without the device filter or CAP_MKNOD");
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
            ("cgroup outside cgroupfs", Box::new(|s| s.cgroup = "/tmp/tug/abc123".into())),
            ("cgroupfs root", Box::new(|s| s.cgroup = "/sys/fs/cgroup".into())),
            ("cgroup is the default parent", Box::new(|s| s.cgroup = crate::cgroup::DEFAULT_PARENT.into())),
            ("cgroup directly under the root", Box::new(|s| s.cgroup = "/sys/fs/cgroup/abc123".into())),
            ("cgroup leaf is not the id", Box::new(|s| s.cgroup = "/sys/fs/cgroup/tug/other".into())),
            ("cgroup with dotdot", Box::new(|s| s.cgroup = "/sys/fs/cgroup/tug/../abc123".into())),
            ("cgroup escaping with dotdot", Box::new(|s| s.cgroup = "/sys/fs/cgroup/../../abc123".into())),
            ("cgroup with dot", Box::new(|s| s.cgroup = "/sys/fs/cgroup/tug/./abc123".into())),
            ("cgroup with double slash", Box::new(|s| s.cgroup = "/sys/fs/cgroup//tug/abc123".into())),
            ("cgroup with trailing slash", Box::new(|s| s.cgroup = "/sys/fs/cgroup/tug/abc123/".into())),
            ("cgroup prefix lookalike", Box::new(|s| s.cgroup = "/sys/fs/cgroupx/tug/abc123".into())),
        ];
        for (name, mutate) in cases {
            let mut s = sample();
            mutate(&mut s);
            assert!(matches!(s.validate(), Err(RuntimeError::InvalidSpec(_))), "{name} should be rejected");
        }
    }

    #[test]
    fn accepts_nested_cgroups_named_after_the_id() {
        let mut s = sample();
        for ok in ["/sys/fs/cgroup/tug/abc123", "/sys/fs/cgroup/tug-test/abc123", "/sys/fs/cgroup/a/b/abc123"] {
            s.cgroup = ok.into();
            s.validate().unwrap_or_else(|e| panic!("{ok}: {e}"));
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
        assert_eq!(s.socket_path(), Path::new("/var/lib/tug/containers/abc123/shim.sock"));
        assert_eq!(s.exit_path(), Path::new("/var/lib/tug/containers/abc123/exit.json"));
        assert_eq!(s.log_path(), Path::new("/var/lib/tug/containers/abc123/logs/container.log"));
        assert_eq!(s.shim_log_path(), Path::new("/var/lib/tug/containers/abc123/shim.log"));
    }
}
