//! Container configuration: the image config merged with the create request (Docker
//! semantics), and the persisted `config.json` / `state.json` records.
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tug_api::ApiError;
use tug_api::container::{
    ContainerCreate, ContainerState, ContainerStatus, HealthConfig, LogConfig, MountSpec, NetworkSetting, PortMapping,
    RestartPolicyName,
};
use tug_image::oci::ImageConfigFile;
use tug_image::{Digest, Image};
use tug_runtime::LogLimits;
use tug_runtime::SeccompMode;
use tug_runtime::cgroup::{Limits, cpu_max};
use tug_runtime::environ::merge_env;
use tug_runtime::spec::DEFAULT_PATH;

/// Smallest memory limit accepted (as Docker).
pub const MIN_MEMORY: u64 = 6 * 1024 * 1024;

/// `containers/<id>/config.json`: everything needed to (re)start the container.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredConfig {
    pub id: String,
    pub name: String,
    /// Creation time, ns since the epoch.
    pub created: u64,
    /// The image reference as requested.
    pub image: String,
    pub image_id: Digest,
    /// Snapshot of the image layer chain, bottom to top.
    pub chain_ids: Vec<Digest>,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub cwd: String,
    pub user: String,
    pub tty: bool,
    pub stdin: bool,
    pub mounts: Vec<MountSpec>,
    pub limits: Limits,
    pub network: NetworkSetting,
    #[serde(default)]
    pub ports: Vec<PortMapping>,
    pub hostname: String,
    pub stop_signal: Option<String>,
    pub auto_remove: bool,
    /// Absent in containers created before log rotation: they have no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<LogConfig>,
    /// The create request as received, with `log` and `healthcheck` filled in.
    pub request: ContainerCreate,
}

impl StoredConfig {
    /// Names of the anonymous volumes this container was created with (`-v /path`): the
    /// ones `rm -v` and `--rm` remove. The stored mounts are the request's, in order, with
    /// the generated names filled in.
    pub fn anonymous_volumes(&self) -> Vec<&str> {
        self.request
            .mounts
            .iter()
            .zip(&self.mounts)
            .filter(|(asked, stored)| asked.source.is_empty() && !stored.source.is_empty() && is_volume(stored))
            .map(|(_, stored)| stored.source.as_str())
            .collect()
    }

    /// The limits the shim applies to the log.
    pub fn log_limits(&self) -> LogLimits {
        self.log.map(|l| LogLimits { max_size: l.max_size, max_files: l.max_files }).unwrap_or_default()
    }
}

/// `containers/<id>/state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredState {
    pub state: ContainerState,
    #[serde(default)]
    pub shim_pid: Option<i32>,
    /// Offset in `container.log` where the current (or last) run's output starts.
    #[serde(default)]
    pub log_offset: u64,
}

impl Default for StoredState {
    fn default() -> Self {
        Self {
            state: ContainerState {
                status: ContainerStatus::Created,
                pid: None,
                started_at: None,
                finished_at: None,
                exit_code: None,
                signal: None,
                oom_killed: false,
                error: None,
                ip_address: None,
                restart_count: 0,
                manually_stopped: false,
                health: None,
            },
            shim_pid: None,
            log_offset: 0,
        }
    }
}

/// Nanoseconds since the epoch.
pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

/// Build the stored config of a new container from the create request and the image
/// config, the way Docker resolves them.
pub fn merge(
    id: &str,
    name: &str,
    req: &ContainerCreate,
    image: &Image,
    cfg: &ImageConfigFile,
    default_network: NetworkSetting,
    log_defaults: LogConfig,
) -> Result<StoredConfig, ApiError> {
    let ic = &cfg.config;

    // An explicit entrypoint (even an empty one) replaces the image's and drops its Cmd.
    let entrypoint = match &req.entrypoint {
        Some(e) => e.clone(),
        None => ic.entrypoint.clone().unwrap_or_default(),
    };
    let cmd = match &req.cmd {
        Some(c) if !c.is_empty() => c.clone(),
        _ if req.entrypoint.is_some() => Vec::new(),
        _ => ic.cmd.clone().unwrap_or_default(),
    };
    let args: Vec<String> = entrypoint.into_iter().chain(cmd).collect();
    if args.is_empty() {
        return Err(ApiError::invalid("no command specified"));
    }

    let mut env = merge_env(ic.env.as_deref().unwrap_or_default(), &req.env);
    if !env.iter().any(|e| e.split_once('=').is_some_and(|(k, _)| k == "PATH")) {
        env.push(format!("PATH={DEFAULT_PATH}"));
    }

    let cwd = non_empty(&req.working_dir).or(non_empty(&ic.working_dir)).unwrap_or("/").to_string();
    if !cwd.starts_with('/') {
        return Err(ApiError::invalid(format!("working directory {cwd:?} is not an absolute path")));
    }

    let user = non_empty(&req.user).or(non_empty(&ic.user)).unwrap_or_default().to_string();

    if let Some(h) = &req.hostname {
        validate_hostname(h)?;
    }
    let network = req.network.unwrap_or(default_network);
    validate_ports(&req.ports, network)?;
    let hostname = match network {
        NetworkSetting::Host => host_hostname().unwrap_or_else(|| short(id).to_string()),
        NetworkSetting::None | NetworkSetting::Bridge => non_empty(&req.hostname).unwrap_or(short(id)).to_string(),
    };

    let mut destinations = HashSet::new();
    for m in &req.mounts {
        validate_mount(m)?;
        // `/data`, `/data/` and `//data` are one mount point.
        let destination: PathBuf = Path::new(&m.destination).components().collect();
        if !destinations.insert(destination) {
            return Err(ApiError::invalid(format!("duplicate mount point: {}", m.destination)));
        }
    }

    if let Some(mem) = req.memory
        && mem < MIN_MEMORY
    {
        return Err(ApiError::invalid(format!("minimum memory limit is 6MiB (got {mem} bytes)")));
    }
    if let Some(cpus) = req.cpus {
        cpu_max(cpus).map_err(|e| ApiError::invalid(e.to_string()))?;
    }
    let limits = Limits { memory_bytes: req.memory, cpus: req.cpus, pids: req.pids_limit };

    let log = log_defaults.with(req.log.unwrap_or_default());
    log.validate().map_err(ApiError::invalid)?;
    parse_security_opts(&req.security_opt)?;
    validate_restart_policy(req)?;
    if let Some(h) = &req.healthcheck {
        h.validate().map_err(ApiError::invalid)?;
    }
    let image_check = ic.healthcheck.as_ref().map(HealthConfig::from);
    let healthcheck = HealthConfig::merge(req.healthcheck.as_ref(), image_check.as_ref());

    Ok(StoredConfig {
        id: id.to_string(),
        name: name.to_string(),
        created: now_ns(),
        image: req.image.clone(),
        image_id: image.id.clone(),
        chain_ids: image.chain_ids.clone(),
        args,
        env,
        cwd,
        user,
        tty: req.tty,
        stdin: req.stdin,
        mounts: req.mounts.clone(),
        limits,
        network,
        ports: req.ports.clone(),
        hostname,
        stop_signal: ic.stop_signal.clone(),
        auto_remove: req.auto_remove,
        log: Some(log),
        request: ContainerCreate { log: Some(log.into()), healthcheck, ..req.clone() },
    })
}

/// The seccomp mode `--security-opt` asks for; the last `seccomp=` wins. `no-new-privileges`
/// is accepted and changes nothing, since every container has it.
pub fn parse_security_opts(opts: &[String]) -> Result<SeccompMode, ApiError> {
    let mut mode = SeccompMode::Default;
    for opt in opts {
        match opt.as_str() {
            "seccomp=unconfined" => mode = SeccompMode::Unconfined,
            "seccomp=default" => mode = SeccompMode::Default,
            "no-new-privileges" | "no-new-privileges=true" => {}
            _ => {
                let hint =
                    if opt.starts_with("seccomp=") { " (custom seccomp profiles are not supported)" } else { "" };
                return Err(ApiError::invalid(format!("unsupported security option {opt:?}{hint}")));
            }
        }
    }
    Ok(mode)
}

fn validate_restart_policy(req: &ContainerCreate) -> Result<(), ApiError> {
    let Some(policy) = req.restart_policy else { return Ok(()) };
    if policy.maximum_retry_count > 0 && policy.name != RestartPolicyName::OnFailure {
        return Err(ApiError::invalid(format!(
            "maximum retry count cannot be used with restart policy \"{}\"",
            policy.name
        )));
    }
    if req.auto_remove && policy.name != RestartPolicyName::No {
        return Err(ApiError::invalid("conflicting options: --restart and --rm"));
    }
    Ok(())
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn host_hostname() -> Option<String> {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let h = h.trim();
    (!h.is_empty()).then(|| h.to_string())
}

fn validate_hostname(h: &str) -> Result<(), ApiError> {
    if h.is_empty() {
        return Err(ApiError::invalid("hostname must not be empty"));
    }
    if h.len() > 64 {
        return Err(ApiError::invalid("hostname is longer than 64 bytes"));
    }
    if h.contains('/') || h.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::invalid(format!("invalid hostname {h:?}")));
    }
    Ok(())
}

fn validate_ports(ports: &[PortMapping], network: NetworkSetting) -> Result<(), ApiError> {
    if !ports.is_empty() && network != NetworkSetting::Bridge {
        return Err(ApiError::invalid("port publishing (-p) requires --network bridge"));
    }
    let mut seen = HashSet::new();
    for p in ports {
        if p.host_port == 0 || p.container_port == 0 {
            return Err(ApiError::invalid("port 0 cannot be published"));
        }
        let ip = match &p.host_ip {
            None => Ipv4Addr::UNSPECIFIED,
            Some(s) => s.parse().map_err(|_| ApiError::invalid(format!("invalid IPv4 host address {s:?}")))?,
        };
        if !seen.insert((p.protocol.to_string(), ip, p.host_port)) {
            return Err(ApiError::invalid(format!("host port {ip}:{}/{} is published twice", p.host_port, p.protocol)));
        }
    }
    Ok(())
}

/// Whether the mount is of a volume (by name; empty for an anonymous one still to be
/// created) rather than a bind mount of a host path.
pub fn is_volume(m: &MountSpec) -> bool {
    !m.source.starts_with('/')
}

fn validate_mount(m: &MountSpec) -> Result<(), ApiError> {
    if !is_volume(m) {
        if !Path::new(&m.source).exists() {
            return Err(ApiError::invalid(format!("bind mount source {:?} does not exist", m.source)));
        }
    } else if !m.source.is_empty() && !crate::volumes::is_valid_name(&m.source) {
        return Err(ApiError::invalid(format!(
            "invalid volume name {:?}: only [a-zA-Z0-9][a-zA-Z0-9_.-]+ is allowed (a bind mount needs an absolute \
             host path)",
            m.source
        )));
    }
    if !m.destination.starts_with('/') {
        return Err(ApiError::invalid(format!(
            "invalid volume destination {:?}: must be an absolute path",
            m.destination
        )));
    }
    // Normalised (`/.`, `//` and the like are `/` too).
    let is_root = Path::new(&m.destination).components().all(|c| matches!(c, Component::RootDir | Component::CurDir));
    if is_root || Path::new(&m.destination).components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ApiError::invalid(format!(
            "invalid volume destination {:?}: must not be / or contain ..",
            m.destination
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tug_api::ErrorCode;
    use tug_api::container::{LogOptions, RestartPolicy};
    use tug_image::oci::{ContainerConfig, ImageHealthcheck, RootFs};

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    const LOG: LogConfig = LogConfig { max_size: 10 << 20, max_files: 5 };

    fn image() -> Image {
        Image {
            id: Digest::of(b"config"),
            repo_tags: vec!["docker.io/library/x:1".into()],
            manifest_digest: Some(Digest::of(b"manifest")),
            chain_ids: vec![Digest::of(b"l1"), Digest::of(b"l2")],
            size: 1,
            created: None,
        }
    }

    fn cfg(config: ContainerConfig) -> ImageConfigFile {
        ImageConfigFile {
            architecture: "amd64".into(),
            os: "linux".into(),
            created: None,
            config,
            rootfs: RootFs { kind: "layers".into(), diff_ids: vec![] },
            ..Default::default()
        }
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn req() -> ContainerCreate {
        serde_json::from_str(r#"{"image":"x:1"}"#).unwrap()
    }

    fn image_with_entrypoint() -> ImageConfigFile {
        cfg(ContainerConfig {
            entrypoint: Some(strs(&["/entry"])),
            cmd: Some(strs(&["default"])),
            ..Default::default()
        })
    }

    #[test]
    fn cmd_overrides_image_cmd_keeps_entrypoint() {
        let mut r = req();
        r.cmd = Some(strs(&["mine", "arg"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.args, strs(&["/entry", "mine", "arg"]));

        let c = merge(ID, "n", &req(), &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.args, strs(&["/entry", "default"]));
        assert_eq!(c.image_id, image().id);
        assert_eq!(c.chain_ids, image().chain_ids);
        assert_eq!(c.hostname, &ID[..12]);
        assert_eq!((c.cwd.as_str(), c.user.as_str()), ("/", ""));
    }

    #[test]
    fn entrypoint_override_drops_image_cmd() {
        let mut r = req();
        r.entrypoint = Some(strs(&["/other"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.args, strs(&["/other"]));

        r.cmd = Some(strs(&["x"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.args, strs(&["/other", "x"]));
    }

    #[test]
    fn empty_entrypoint_clears_it() {
        let mut r = req();
        r.entrypoint = Some(vec![]);
        r.cmd = Some(strs(&["sh", "-c", "true"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.args, strs(&["sh", "-c", "true"]));
    }

    #[test]
    fn no_command_is_invalid() {
        let e =
            merge(ID, "n", &req(), &image(), &cfg(ContainerConfig::default()), NetworkSetting::None, LOG).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
        assert_eq!(e.message, "no command specified");

        // An empty entrypoint override with no cmd also leaves nothing to run.
        let mut r = req();
        r.entrypoint = Some(vec![]);
        let e = merge(ID, "n", &r, &image(), &image_with_entrypoint(), NetworkSetting::None, LOG).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
    }

    #[test]
    fn env_override_and_default_path() {
        let image_cfg =
            cfg(ContainerConfig { env: Some(strs(&["A=1", "B=2"])), cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        r.env = strs(&["B=3", "C=4"]);
        let c = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.env, vec!["A=1".to_string(), "B=3".into(), "C=4".into(), format!("PATH={DEFAULT_PATH}")]);

        r.env = strs(&["PATH=/bin"]);
        let c = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.env, strs(&["A=1", "B=2", "PATH=/bin"]));
    }

    #[test]
    fn relative_workdir_is_invalid() {
        let image_cfg =
            cfg(ContainerConfig { cmd: Some(strs(&["sh"])), working_dir: Some("/app".into()), ..Default::default() });
        let c = merge(ID, "n", &req(), &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.cwd, "/app");

        let mut r = req();
        r.working_dir = Some("rel/dir".into());
        let e = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
    }

    fn mount(source: &str, destination: &str) -> MountSpec {
        MountSpec { source: source.into(), destination: destination.into(), readonly: false }
    }

    #[test]
    fn volume_and_bind_sources() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().display().to_string();

        // Named and anonymous volumes are kept as asked; the caller resolves them.
        let mut r = req();
        r.mounts = vec![mount("data", "/data"), mount("", "/anon"), mount(&src, "/bind")];
        let c = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.mounts, r.mounts);
        assert!(c.anonymous_volumes().is_empty(), "not resolved yet");
        let mut resolved = c.clone();
        resolved.mounts[1].source = "f".repeat(64);
        assert_eq!(resolved.anonymous_volumes(), [&*"f".repeat(64)]);

        for bad in ["a/b", "x", "_x", "a b", "./data", "~/data"] {
            r.mounts = vec![mount(bad, "/data")];
            let e = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err();
            assert_eq!(e.code, ErrorCode::Invalid, "{bad:?}");
            assert!(e.message.starts_with("invalid volume name"), "{}", e.message);
        }

        r.mounts = vec![MountSpec { source: format!("{src}/missing"), destination: "/d".into(), readonly: false }];
        assert_eq!(
            merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
            ErrorCode::Invalid
        );

        r.mounts = vec![MountSpec { source: src.clone(), destination: "rel".into(), readonly: false }];
        assert_eq!(
            merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
            ErrorCode::Invalid
        );

        r.mounts = vec![MountSpec { source: src, destination: "/data".into(), readonly: true }];
        let c = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.mounts, r.mounts);
    }

    #[test]
    fn duplicate_destinations_are_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let src = tempfile::tempdir().unwrap();
        let src = src.path().display().to_string();
        let mut r = req();
        for (a, b) in [("/data", "/data"), ("/data", "/data/"), ("/data", "//data"), ("/a/b", "/a/./b")] {
            r.mounts = vec![mount("v1", a), mount(&src, b)];
            let e = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err();
            assert_eq!((e.code, e.message), (ErrorCode::Invalid, format!("duplicate mount point: {b}")));
        }
        r.mounts = vec![mount("v1", "/data"), mount("", "/data/sub")];
        merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
    }

    #[test]
    fn root_destinations_are_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        for d in ["/", "/.", "//", "/./", "///.//.", "/./."] {
            r.mounts = vec![mount("v1", d)];
            let e = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err();
            assert_eq!(e.code, ErrorCode::Invalid, "{d}");
            assert!(e.message.contains("must not be /"), "{d}: {}", e.message);
        }
        r.mounts = vec![mount("v1", "/./data")];
        merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
    }

    #[test]
    fn bad_hostname_and_destination_are_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        for h in ["", "a/b", "a b", "a\nb", &"x".repeat(65)] {
            r.hostname = Some(h.to_string());
            assert_eq!(
                merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
                ErrorCode::Invalid,
                "{h:?}"
            );
        }
        r.hostname = Some("good-host".into());
        merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();

        r.hostname = None;
        let src = tempfile::tempdir().unwrap().keep().display().to_string();
        for d in ["/", "/a/../b"] {
            r.mounts = vec![MountSpec { source: src.clone(), destination: d.into(), readonly: false }];
            assert_eq!(
                merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
                ErrorCode::Invalid,
                "{d}"
            );
        }
    }

    #[test]
    fn bad_cpus_is_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        r.cpus = Some(-1.0);
        assert_eq!(
            merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
            ErrorCode::Invalid
        );
        r.cpus = Some(f64::NAN);
        assert_eq!(
            merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
            ErrorCode::Invalid
        );

        r.cpus = Some(1.5);
        r.memory = Some(1024);
        assert_eq!(
            merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap_err().code,
            ErrorCode::Invalid
        );

        r.memory = Some(MIN_MEMORY);
        r.pids_limit = Some(64);
        let c = merge(ID, "n", &r, &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.limits, Limits { memory_bytes: Some(MIN_MEMORY), cpus: Some(1.5), pids: Some(64) });
    }

    fn merged(req: &ContainerCreate, default: NetworkSetting) -> Result<StoredConfig, ApiError> {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        merge(ID, "n", req, &image(), &image_cfg, default, LOG)
    }

    fn publish(specs: &[&str]) -> ContainerCreate {
        ContainerCreate { ports: specs.iter().map(|s| s.parse().unwrap()).collect(), ..req() }
    }

    #[test]
    fn ports_require_bridge() {
        let mut r = publish(&["8080:80"]);
        for default in [NetworkSetting::None, NetworkSetting::Host] {
            let e = merged(&r, default).unwrap_err();
            assert_eq!(e.code, ErrorCode::Invalid);
            assert_eq!(e.message, "port publishing (-p) requires --network bridge");
        }
        assert_eq!(merged(&r, NetworkSetting::Bridge).unwrap().ports, r.ports);
        r.network = Some(NetworkSetting::None);
        assert_eq!(merged(&r, NetworkSetting::Bridge).unwrap_err().code, ErrorCode::Invalid);

        // Values serde accepts but no port can have.
        let breakages: [fn(&mut PortMapping); 4] = [
            |p| p.host_port = 0,
            |p| p.container_port = 0,
            |p| p.host_ip = Some("::1".into()),
            |p| p.host_ip = Some("localhost".into()),
        ];
        for breakage in breakages {
            let mut r = publish(&["8080:80"]);
            breakage(&mut r.ports[0]);
            assert_eq!(merged(&r, NetworkSetting::Bridge).unwrap_err().code, ErrorCode::Invalid, "{:?}", r.ports);
        }
    }

    #[test]
    fn duplicate_ports_rejected() {
        for dup in [["8080:80", "8080:81"], ["8080:80", "0.0.0.0:8080:80"]] {
            let e = merged(&publish(&dup), NetworkSetting::Bridge).unwrap_err();
            assert_eq!(e.code, ErrorCode::Invalid, "{dup:?}");
        }
        merged(&publish(&["8080:80", "8080:80/udp", "8081:80"]), NetworkSetting::Bridge).unwrap();
        merged(&publish(&["127.0.0.1:8080:80", "10.0.0.1:8080:80"]), NetworkSetting::Bridge).unwrap();
    }

    #[test]
    fn none_network_resolves_to_daemon_default() {
        for default in [NetworkSetting::Bridge, NetworkSetting::None] {
            let c = merged(&req(), default).unwrap();
            assert_eq!(c.network, default);
            assert_eq!(c.request.network, None);
        }
    }

    #[test]
    fn explicit_network_overrides_default() {
        let r = ContainerCreate { network: Some(NetworkSetting::None), ..req() };
        assert_eq!(merged(&r, NetworkSetting::Bridge).unwrap().network, NetworkSetting::None);
        let r = ContainerCreate { network: Some(NetworkSetting::Bridge), ..req() };
        assert_eq!(merged(&r, NetworkSetting::None).unwrap().network, NetworkSetting::Bridge);
    }

    #[test]
    fn bridge_hostname_is_short_id() {
        assert_eq!(merged(&req(), NetworkSetting::Bridge).unwrap().hostname, &ID[..12]);
        let r = ContainerCreate { hostname: Some("web".into()), ..req() };
        assert_eq!(merged(&r, NetworkSetting::Bridge).unwrap().hostname, "web");
    }

    #[test]
    fn log_defaults_fill_missing_fields() {
        let c = merged(&req(), NetworkSetting::None).unwrap();
        assert_eq!(c.log, Some(LOG));
        assert_eq!(c.request.log, Some(LOG.into()));
        assert_eq!(c.log_limits(), LogLimits { max_size: 10 << 20, max_files: 5 });

        let r = ContainerCreate { log: Some(LogOptions { max_size: Some(1 << 20), max_files: None }), ..req() };
        let c = merged(&r, NetworkSetting::None).unwrap();
        assert_eq!(c.log, Some(LogConfig { max_size: 1 << 20, max_files: 5 }));
        assert_eq!(c.request.log, c.log.map(LogOptions::from));

        let r = ContainerCreate { log: Some(LogOptions { max_size: None, max_files: Some(3) }), ..req() };
        assert_eq!(merged(&r, NetworkSetting::None).unwrap().log, Some(LogConfig { max_files: 3, ..LOG }));
    }

    #[test]
    fn bad_log_limits_are_invalid() {
        let size = "invalid log max-size: must be 0 (no limit) or between 64KiB and 1TiB (got 100 bytes)";
        let few = "invalid log max-file: must be between 2 and 100 (got 1)";
        let many = "invalid log max-file: must be between 2 and 100 (got 101)";
        for (max_size, max_files, message) in [(Some(100), None, size), (None, Some(1), few), (None, Some(101), many)] {
            let r = ContainerCreate { log: Some(LogOptions { max_size, max_files }), ..req() };
            let e = merged(&r, NetworkSetting::None).unwrap_err();
            assert_eq!((e.code, e.message.as_str()), (ErrorCode::Invalid, message));
        }
    }

    #[test]
    fn init_is_kept_as_given() {
        for init in [None, Some(true), Some(false)] {
            let r = ContainerCreate { init, ..req() };
            assert_eq!(merged(&r, NetworkSetting::None).unwrap().request.init, init);
        }
    }

    #[test]
    fn security_options_select_the_seccomp_mode() {
        use SeccompMode::{Default, Unconfined};
        for (opts, mode) in [
            (&[][..], Default),
            (&["seccomp=default"], Default),
            (&["seccomp=unconfined"], Unconfined),
            (&["no-new-privileges"], Default),
            (&["no-new-privileges=true", "seccomp=unconfined"], Unconfined),
            (&["seccomp=unconfined", "seccomp=default"], Default),
        ] {
            let r = ContainerCreate { security_opt: strs(opts), ..req() };
            assert_eq!(parse_security_opts(&r.security_opt).unwrap(), mode, "{opts:?}");
            assert_eq!(merged(&r, NetworkSetting::None).unwrap().request.security_opt, r.security_opt);
        }
    }

    #[test]
    fn unsupported_security_options_are_invalid() {
        let custom = " (custom seccomp profiles are not supported)";
        for (opt, hint) in [
            ("apparmor=unconfined", ""),
            ("no-new-privileges=false", ""),
            ("seccomp", ""),
            ("", ""),
            ("seccomp=/etc/profile.json", custom),
            ("seccomp=", custom),
        ] {
            let r = ContainerCreate { security_opt: strs(&["seccomp=unconfined", opt]), ..req() };
            let e = merged(&r, NetworkSetting::None).unwrap_err();
            let message = format!("unsupported security option \"{opt}\"{hint}");
            assert_eq!((e.code, e.message), (ErrorCode::Invalid, message));
        }
    }

    fn with_restart(name: RestartPolicyName, maximum_retry_count: u32, auto_remove: bool) -> ContainerCreate {
        let restart_policy = Some(RestartPolicy { name, maximum_retry_count });
        ContainerCreate { restart_policy, auto_remove, ..req() }
    }

    #[test]
    fn restart_policies_are_accepted_and_kept() {
        use RestartPolicyName::{Always, No, OnFailure, UnlessStopped};
        for (name, count, rm) in [
            (No, 0, false),
            (No, 0, true),
            (OnFailure, 0, false),
            (OnFailure, 5, false),
            (Always, 0, false),
            (UnlessStopped, 0, false),
        ] {
            let r = with_restart(name, count, rm);
            let c = merged(&r, NetworkSetting::None).unwrap();
            assert_eq!(c.request.restart_policy, r.restart_policy);
        }
    }

    #[test]
    fn bad_restart_policies_are_invalid() {
        use RestartPolicyName::{Always, No, OnFailure, UnlessStopped};
        let retries = |name| format!("maximum retry count cannot be used with restart policy \"{name}\"");
        let rm = "conflicting options: --restart and --rm".to_string();
        for (r, message) in [
            (with_restart(No, 1, false), retries("no")),
            (with_restart(Always, 1, false), retries("always")),
            (with_restart(UnlessStopped, 2, false), retries("unless-stopped")),
            (with_restart(OnFailure, 0, true), rm.clone()),
            (with_restart(Always, 0, true), rm.clone()),
            (with_restart(UnlessStopped, 0, true), rm),
        ] {
            let e = merged(&r, NetworkSetting::None).unwrap_err();
            assert_eq!((e.code, e.message), (ErrorCode::Invalid, message));
        }
    }

    fn image_with_healthcheck(test: &[&str]) -> ImageConfigFile {
        let healthcheck =
            ImageHealthcheck { test: Some(strs(test)), interval: 7_000_000, retries: 4, ..Default::default() };
        cfg(ContainerConfig { cmd: Some(strs(&["sh"])), healthcheck: Some(healthcheck), ..Default::default() })
    }

    #[test]
    fn healthcheck_is_merged_into_the_stored_request() {
        let image_cfg = image_with_healthcheck(&["CMD", "true"]);
        let stored = |r: &ContainerCreate, image_cfg: &ImageConfigFile| {
            merge(ID, "n", r, &image(), image_cfg, NetworkSetting::None, LOG).unwrap().request.healthcheck
        };
        let from_image =
            HealthConfig { test: strs(&["CMD", "true"]), interval: 7_000_000, retries: 4, ..Default::default() };
        assert_eq!(stored(&req(), &image_cfg), Some(from_image.clone()));

        let asked = HealthConfig { test: strs(&["CMD-SHELL", "false"]), timeout: 2_000_000, ..Default::default() };
        let r = ContainerCreate { healthcheck: Some(asked.clone()), ..req() };
        assert_eq!(merged(&r, NetworkSetting::None).unwrap().request.healthcheck, Some(asked.clone()));
        let both = HealthConfig { interval: 7_000_000, retries: 4, ..asked };
        assert_eq!(stored(&r, &image_cfg), Some(both));

        let r = ContainerCreate { healthcheck: Some(HealthConfig { retries: 9, ..Default::default() }), ..req() };
        assert_eq!(stored(&r, &image_cfg), Some(HealthConfig { retries: 9, ..from_image }));
        assert_eq!(merged(&req(), NetworkSetting::None).unwrap().request.healthcheck, None);
    }

    #[test]
    fn only_the_requested_healthcheck_is_validated() {
        let bad = HealthConfig { test: strs(&["CMD"]), ..Default::default() };
        let r = ContainerCreate { healthcheck: Some(bad), ..req() };
        let e = merged(&r, NetworkSetting::None).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), (ErrorCode::Invalid, "healthcheck CMD needs a command"));

        let image_cfg = image_with_healthcheck(&["BOGUS"]);
        let c = merge(ID, "n", &req(), &image(), &image_cfg, NetworkSetting::None, LOG).unwrap();
        assert_eq!(c.request.healthcheck.map(|h| h.test), Some(strs(&["BOGUS"])));
    }

    #[test]
    fn stored_config_without_log_has_no_limit() {
        let mut json = serde_json::to_value(merged(&req(), NetworkSetting::None).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("log");
        json["request"].as_object_mut().unwrap().remove("log");
        let old: StoredConfig = serde_json::from_value(json).unwrap();
        assert_eq!(old.log_limits(), LogLimits::default());
    }
}
