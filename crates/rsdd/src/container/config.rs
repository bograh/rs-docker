//! Container configuration: the image config merged with the create request (Docker
//! semantics), and the persisted `config.json` / `state.json` records.
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rsd_api::ApiError;
use rsd_api::container::{ContainerCreate, ContainerState, ContainerStatus, MountSpec, NetworkSetting};
use rsd_image::oci::ImageConfigFile;
use rsd_image::{Digest, Image};
use rsd_runtime::cgroup::{Limits, cpu_max};
use rsd_runtime::environ::merge_env;
use rsd_runtime::spec::DEFAULT_PATH;
use serde::{Deserialize, Serialize};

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
    pub hostname: String,
    pub stop_signal: Option<String>,
    pub auto_remove: bool,
    /// The create request as received.
    pub request: ContainerCreate,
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
    let network = req.network.unwrap_or_default();
    if !req.ports.is_empty() {
        return Err(ApiError::invalid("publishing ports is not yet supported"));
    }
    let hostname = match network {
        NetworkSetting::Host => host_hostname().unwrap_or_else(|| short(id).to_string()),
        NetworkSetting::None => non_empty(&req.hostname).unwrap_or(short(id)).to_string(),
        NetworkSetting::Bridge => return Err(ApiError::invalid("bridge networking is not yet supported")),
    };

    for m in &req.mounts {
        validate_mount(m)?;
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
        hostname,
        stop_signal: ic.stop_signal.clone(),
        auto_remove: req.auto_remove,
        request: req.clone(),
    })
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

fn validate_mount(m: &MountSpec) -> Result<(), ApiError> {
    let source = Path::new(&m.source);
    if !source.is_absolute() {
        return Err(ApiError::invalid(format!(
            "invalid volume source {:?}: named volumes are not supported (use an absolute host path)",
            m.source
        )));
    }
    if !source.exists() {
        return Err(ApiError::invalid(format!("bind mount source {:?} does not exist", m.source)));
    }
    if !m.destination.starts_with('/') {
        return Err(ApiError::invalid(format!(
            "invalid volume destination {:?}: must be an absolute path",
            m.destination
        )));
    }
    if m.destination == "/"
        || Path::new(&m.destination).components().any(|c| matches!(c, std::path::Component::ParentDir))
    {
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
    use rsd_api::ErrorCode;
    use rsd_image::oci::{ContainerConfig, RootFs};

    const ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn image() -> Image {
        Image {
            id: Digest::of(b"config"),
            repo_tags: vec!["docker.io/library/x:1".into()],
            manifest_digest: Digest::of(b"manifest"),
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
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint()).unwrap();
        assert_eq!(c.args, strs(&["/entry", "mine", "arg"]));

        let c = merge(ID, "n", &req(), &image(), &image_with_entrypoint()).unwrap();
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
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint()).unwrap();
        assert_eq!(c.args, strs(&["/other"]));

        r.cmd = Some(strs(&["x"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint()).unwrap();
        assert_eq!(c.args, strs(&["/other", "x"]));
    }

    #[test]
    fn empty_entrypoint_clears_it() {
        let mut r = req();
        r.entrypoint = Some(vec![]);
        r.cmd = Some(strs(&["sh", "-c", "true"]));
        let c = merge(ID, "n", &r, &image(), &image_with_entrypoint()).unwrap();
        assert_eq!(c.args, strs(&["sh", "-c", "true"]));
    }

    #[test]
    fn no_command_is_invalid() {
        let e = merge(ID, "n", &req(), &image(), &cfg(ContainerConfig::default())).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
        assert_eq!(e.message, "no command specified");

        // An empty entrypoint override with no cmd also leaves nothing to run.
        let mut r = req();
        r.entrypoint = Some(vec![]);
        let e = merge(ID, "n", &r, &image(), &image_with_entrypoint()).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
    }

    #[test]
    fn env_override_and_default_path() {
        let image_cfg =
            cfg(ContainerConfig { env: Some(strs(&["A=1", "B=2"])), cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        r.env = strs(&["B=3", "C=4"]);
        let c = merge(ID, "n", &r, &image(), &image_cfg).unwrap();
        assert_eq!(c.env, vec!["A=1".to_string(), "B=3".into(), "C=4".into(), format!("PATH={DEFAULT_PATH}")]);

        r.env = strs(&["PATH=/bin"]);
        let c = merge(ID, "n", &r, &image(), &image_cfg).unwrap();
        assert_eq!(c.env, strs(&["A=1", "B=2", "PATH=/bin"]));
    }

    #[test]
    fn relative_workdir_is_invalid() {
        let image_cfg =
            cfg(ContainerConfig { cmd: Some(strs(&["sh"])), working_dir: Some("/app".into()), ..Default::default() });
        let c = merge(ID, "n", &req(), &image(), &image_cfg).unwrap();
        assert_eq!(c.cwd, "/app");

        let mut r = req();
        r.working_dir = Some("rel/dir".into());
        let e = merge(ID, "n", &r, &image(), &image_cfg).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
    }

    #[test]
    fn relative_volume_source_is_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().display().to_string();

        let mut r = req();
        r.mounts = vec![MountSpec { source: "data".into(), destination: "/data".into(), readonly: false }];
        let e = merge(ID, "n", &r, &image(), &image_cfg).unwrap_err();
        assert_eq!(e.code, ErrorCode::Invalid);
        assert!(e.message.contains("named volumes are not supported"), "{}", e.message);

        r.mounts = vec![MountSpec { source: format!("{src}/missing"), destination: "/d".into(), readonly: false }];
        assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid);

        r.mounts = vec![MountSpec { source: src.clone(), destination: "rel".into(), readonly: false }];
        assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid);

        r.mounts = vec![MountSpec { source: src, destination: "/data".into(), readonly: true }];
        let c = merge(ID, "n", &r, &image(), &image_cfg).unwrap();
        assert_eq!(c.mounts, r.mounts);
    }

    #[test]
    fn bad_hostname_and_destination_are_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        for h in ["", "a/b", "a b", "a\nb", &"x".repeat(65)] {
            r.hostname = Some(h.to_string());
            assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid, "{h:?}");
        }
        r.hostname = Some("good-host".into());
        merge(ID, "n", &r, &image(), &image_cfg).unwrap();

        r.hostname = None;
        let src = tempfile::tempdir().unwrap().keep().display().to_string();
        for d in ["/", "/a/../b"] {
            r.mounts = vec![MountSpec { source: src.clone(), destination: d.into(), readonly: false }];
            assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid, "{d}");
        }
    }

    #[test]
    fn bad_cpus_is_invalid() {
        let image_cfg = cfg(ContainerConfig { cmd: Some(strs(&["sh"])), ..Default::default() });
        let mut r = req();
        r.cpus = Some(-1.0);
        assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid);
        r.cpus = Some(f64::NAN);
        assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid);

        r.cpus = Some(1.5);
        r.memory = Some(1024);
        assert_eq!(merge(ID, "n", &r, &image(), &image_cfg).unwrap_err().code, ErrorCode::Invalid);

        r.memory = Some(MIN_MEMORY);
        r.pids_limit = Some(64);
        let c = merge(ID, "n", &r, &image(), &image_cfg).unwrap();
        assert_eq!(c.limits, Limits { memory_bytes: Some(MIN_MEMORY), cpus: Some(1.5), pids: Some(64) });
    }
}
