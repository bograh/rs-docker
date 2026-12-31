//! The container lifecycle: prepare and start (through `tug-shim`), the per-container exit
//! monitor, stop/kill/restart/wait, and recovery at daemon startup.
//!
//! Locking: start, stop, restart and rm hold `Container::lock`. The monitor records the exit
//! without it (stop waits for that while holding it); it is the only writer of the
//! running → exited/dead transition. Only then does it take the lock to apply the restart
//! policy. Scheduled restarts take it after their delay, never across it. `kill` takes it
//! only to cancel a pending restart. See `restart` for the generation that keeps a stale
//! restart from starting anything.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, DirBuilder};
use std::io::{self, BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{MutexGuard, watch};
use tug_api::ApiError;
use tug_api::ErrorCode;
use tug_api::container::{ContainerState, ContainerStatus, EventType, Health, RestartPolicyName, WaitResponse};
use tug_runtime::cgroup::Cgroup;
use tug_runtime::logfmt;
use tug_runtime::proto::{self, ExitStatus, Request, Response, ShimClient, StartReply};
use tug_runtime::spec;
use tug_runtime::{BindMount, Cleanup, ProcessSpec, RuntimeError, RuntimeSpec, SetupError, overlay};

use super::config::is_volume;
use super::config::now_ns;
use super::health;
use super::restart::{self, Exit};
use super::{Container, auto_remove, event_attrs};
use crate::api::blocking;
use crate::daemon::{AppState, Daemon};
use crate::error::runtime_error;
use crate::network::PreparedNetwork;
use crate::volumes::copyup;

/// Bound on each blocking shim request (connect aside); a timed-out client is discarded.
const SHIM_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a SIGKILLed container gets to be reported exited.
pub const KILL_WAIT: Duration = Duration::from_secs(10);
/// Delay before re-sending `Wait` to a shim that is alive but dropped the connection.
const WAIT_RETRY: Duration = Duration::from_secs(1);
/// Longest stop timeout honoured (keeps deadline arithmetic far from overflow).
const MAX_STOP_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 3600);
/// Exit code recorded when no exit status could be recovered (as the shim does).
pub(crate) const LOST_EXIT_CODE: i32 = 255;

const HOST_HOSTS: &str = "/etc/hosts";
const HOST_RESOLV: &str = "/etc/resolv.conf";
const SYSTEMD_RESOLV: &str = "/run/systemd/resolve/resolv.conf";
const UPPER_DIR: &str = "upper";
const WORK_DIR: &str = "work";

/// Run `fut` as its own task so a disconnecting client cannot cancel it half way (a start
/// abandoned after launching the shim would leave a container without a monitor).
async fn detached<T: Send + 'static>(
    fut: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(fut).await.unwrap_or_else(|e| Err(ApiError::internal(format!("lifecycle task failed: {e}"))))
}

fn internal(what: &str, e: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!("{what}: {e}"))
}

fn not_running(c: &Container) -> ApiError {
    ApiError::conflict(format!("container {} is not running", c.short_id()))
}

fn shim_still_running(c: &Container) -> ApiError {
    ApiError::conflict(format!("a shim is still running for container {}", c.short_id()))
}

fn is_shim_still_running(c: &Container, e: &ApiError) -> bool {
    e.code == ErrorCode::Conflict && e.message == shim_still_running(c).message
}

fn ensure_registered(d: &Daemon, c: &Container) -> Result<(), ApiError> {
    if d.containers.contains(c.id()) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("no such container: {}", c.id())))
    }
}

fn cgroup_path(d: &Daemon, c: &Container) -> PathBuf {
    d.config.cgroup_parent.join(c.id())
}

/// Whether a connect error proves nothing listens on the socket. Anything else (EMFILE,
/// ENFILE, EAGAIN on a full backlog, ...) says nothing about the shim, and must never make
/// us kill or clean up a container that may be healthy.
fn shim_gone(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

/// Whether a shim answers on `sock`. `Err` when that cannot be determined.
fn shim_alive(sock: &Path) -> io::Result<bool> {
    match std::os::unix::net::UnixStream::connect(sock) {
        Ok(_) => Ok(true),
        Err(e) if shim_gone(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Async probe: `Some(true)` alive, `Some(false)` provably gone, `None` undetermined.
async fn probe_shim(sock: &Path) -> Option<bool> {
    match tokio::net::UnixStream::connect(sock).await {
        Ok(_) => Some(true),
        Err(e) if shim_gone(&e) => Some(false),
        Err(e) => {
            tracing::warn!("{}: probing shim: {e}", sock.display());
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// start

pub async fn start(d: &AppState, c: &Arc<Container>) -> Result<(), ApiError> {
    let (d, c) = (d.clone(), c.clone());
    detached(async move {
        let guard = c.lock.lock().await;
        start_locked(&d, &c, &guard).await
    })
    .await
}

/// The manual `start` for a caller already holding `c.lock` (`guard`). It cancels a pending
/// restart and resets the restart count, the backoff and the manual-stop flag.
async fn start_locked(d: &AppState, c: &Arc<Container>, _guard: &MutexGuard<'_, ()>) -> Result<(), ApiError> {
    ensure_registered(d, c)?;
    if c.is_running() {
        return Err(ApiError::conflict(format!("container {} is already running", c.short_id())));
    }
    let res = launch(d, c, true).await.1;
    // The start cancelled a pending restart: a container still `Restarting` would stay so
    // for good. The policy is not applied to a failed manual start.
    if let Err(e) = &res
        && c.state().state.status == ContainerStatus::Restarting
    {
        record_failed_start(c, e.clone()).await;
    }
    res
}

/// Start a run, `c.lock` held and the container known not to be running: a new generation
/// (with the resets of a manual start if `reset`), then the start itself. Returns the run's
/// generation with the result.
async fn launch(d: &AppState, c: &Arc<Container>, reset: bool) -> (u64, Result<(), ApiError>) {
    let (d2, c2) = (d.clone(), c.clone());
    let started = tokio::task::spawn_blocking(move || {
        let generation = c2.begin_start(reset);
        (generation, start_blocking(&d2, &c2))
    })
    .await;
    match started {
        Ok((generation, Ok(()))) => {
            spawn_monitor(d.clone(), c.clone(), generation);
            for m in c.config.mounts.iter().filter(|m| is_volume(m)) {
                let attrs = BTreeMap::from([
                    ("driver".to_string(), "local".to_string()),
                    ("container".to_string(), c.id().to_string()),
                    ("destination".to_string(), m.destination.clone()),
                    ("read/write".to_string(), (!m.readonly).to_string()),
                ]);
                d.events.emit(EventType::Volume, "mount", &m.source, attrs);
            }
            d.events.emit(EventType::Container, "start", c.id(), event_attrs(c));
            (generation, Ok(()))
        }
        Ok((generation, Err(e))) => (generation, Err(e)),
        // Matches no generation, so nothing restarts off it.
        Err(e) => (u64::MAX, Err(internal("start task failed", e))),
    }
}

/// What to undo when a start fails, released in reverse order of preparation.
#[derive(Default)]
struct Undo {
    overlay: Option<PathBuf>,
    cgroup: Option<PathBuf>,
    network: bool,
}

impl Undo {
    fn run(self, d: &Daemon, id: &str) {
        if self.network {
            d.network.teardown(id);
        }
        if let Some(cg) = self.cgroup
            && let Err(e) = Cgroup::open(&cg).remove()
        {
            tracing::warn!("{id}: removing cgroup {}: {e}", cg.display());
        }
        if let Some(merged) = self.overlay
            && let Err(e) = overlay::unmount(&merged)
        {
            tracing::warn!("{id}: unmounting {}: {e}", merged.display());
        }
    }
}

/// The blocking part of start: prepare, launch the shim, record the outcome. On success the
/// container is running and the caller spawns its monitor.
fn start_blocking(d: &Daemon, c: &Container) -> Result<(), ApiError> {
    let sock = spec::socket_path(&c.dir);
    if shim_alive(&sock).map_err(|e| internal("probing shim socket", e))? {
        return Err(shim_still_running(c));
    }
    let log_offset = log_resume_offset(&spec::log_path(&c.dir), 0).map_err(|e| internal("reading container log", e))?;

    let mut undo = Undo::default();
    let (spec, ip) = match prepare(d, c, &mut undo) {
        Ok(s) => s,
        Err(e) => {
            undo.run(d, c.id());
            // Waiters learn the start failed.
            c.notify_exit();
            return Err(e);
        }
    };
    // The shim removes a stale exit.json too; doing it here keeps the monitor's fallback
    // from ever reading a previous run's exit.
    if let Err(e) = fs::remove_file(spec.exit_path())
        && e.kind() != io::ErrorKind::NotFound
    {
        undo.run(d, c.id());
        c.notify_exit();
        return Err(internal("removing stale exit.json", e));
    }

    match proto::launch_shim(&d.config.shim, &spec) {
        Ok(StartReply::Started { pid, shim_pid, started_at }) => {
            move_shim(&d.config.shim_cgroup, shim_pid);
            let res = c.update_state(|s| {
                s.state = ContainerState {
                    status: ContainerStatus::Running,
                    pid: Some(pid),
                    started_at: Some(started_at),
                    finished_at: None,
                    exit_code: None,
                    signal: None,
                    oom_killed: false,
                    error: None,
                    ip_address: ip.map(|ip| ip.to_string()),
                    restart_count: s.state.restart_count,
                    manually_stopped: s.state.manually_stopped,
                    health: health::Settings::of(&c.config).map(|_| Health::starting()),
                };
                // Under the state lock: a monitor of an earlier run can no longer record
                // into this one, even before `spawn_monitor` starts this run's.
                c.new_health_run();
                s.shim_pid = Some(shim_pid);
                s.log_offset = log_offset;
            });
            if let Err(e) = res {
                tracing::warn!("{}: persisting state: {e}", c.short_id());
            }
            Ok(())
        }
        Ok(StartReply::Failed { error, setup }) => {
            // The shim removed only its socket.
            undo.run(d, c.id());
            let code = setup.as_ref().map_or(125, SetupError::exit_code);
            record_start_failure(c, ContainerStatus::Exited, code, &error, log_offset);
            Err(match setup {
                Some(_) => ApiError::invalid(error).with_exit_code(code),
                None => ApiError::internal(error),
            })
        }
        Err(e) => {
            // Timeout or a bad reply: the shim may or may not be running the container.
            // Undetermined counts as alive: killing is the safe side here.
            if shim_alive(&sock).unwrap_or(true) {
                kill_and_wait_blocking(&sock);
            }
            // Cgroup removal kills whatever is left.
            undo.run(d, c.id());
            let msg = format!("starting shim: {e}");
            record_start_failure(c, ContainerStatus::Dead, 125, &msg, log_offset);
            Err(ApiError::internal(msg))
        }
    }
}

fn record_start_failure(c: &Container, status: ContainerStatus, code: i32, error: &str, log_offset: u64) {
    let res = c.update_state(|s| {
        s.state.status = status;
        s.state.pid = None;
        s.state.finished_at = Some(now_ns());
        s.state.exit_code = Some(code);
        s.state.signal = None;
        s.state.oom_killed = false;
        s.state.error = Some(error.to_string());
        s.shim_pid = None;
        s.log_offset = log_offset;
    });
    if let Err(e) = res {
        tracing::warn!("{}: persisting state: {e}", c.short_id());
    }
    // Waiters (e.g. `run`) learn the start failed.
    c.notify_exit();
}

/// SIGKILL through the shim and wait for it to report the exit (best effort).
pub(crate) fn kill_and_wait_blocking(sock: &Path) {
    let res = (|| {
        let mut client = ShimClient::connect(sock)?;
        client.set_timeout(Some(SHIM_TIMEOUT))?;
        client.request(&Request::Kill { signal: libc::SIGKILL })?;
        let mut client = ShimClient::connect(sock)?;
        client.set_timeout(Some(KILL_WAIT))?;
        client.request(&Request::Wait).map(|_| ())
    })();
    if let Err(e) = res {
        tracing::warn!("killing shim at {}: {e}", sock.display());
    }
}

/// Overlay → cgroup → network → files → spec, registering each undo step. Also returns the
/// container's bridge address.
fn prepare(d: &Daemon, c: &Container, undo: &mut Undo) -> Result<(RuntimeSpec, Option<Ipv4Addr>), ApiError> {
    // 1. Overlay rootfs. upper/ becomes the container's `/` (overlayfs takes the merged
    // root's mode from it), so it is 0755; the container dir above it is 0700.
    let merged = c.rootfs();
    let upper = c.dir.join(UPPER_DIR);
    let work = c.dir.join(WORK_DIR);
    for (dir, mode) in [(&upper, 0o755), (&work, 0o700)] {
        match DirBuilder::new().mode(mode).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(internal(&format!("creating {}", dir.display()), e)),
        }
    }
    if overlay::is_mounted(&merged).map_err(|e| runtime_error(&e))? {
        tracing::info!("{}: unmounting stale rootfs mount", c.short_id());
        overlay::unmount(&merged).map_err(|e| runtime_error(&e))?;
    }
    let lowers: Vec<PathBuf> = c.config.chain_ids.iter().rev().map(|id| d.store.layer_dir(id)).collect();
    overlay::mount_overlay(&lowers, &upper, &work, &merged).map_err(|e| runtime_error(&e))?;
    undo.overlay = Some(merged.clone());

    // 1b. Volumes: what each mounts, copying the image's content into new ones.
    let mut volume_mounts = Vec::new();
    for m in &c.config.mounts {
        let source = if is_volume(m) {
            let data = volume_data(d, &m.source)?;
            copyup::populate(&d.volumes, &m.source, &merged, &m.destination)?;
            data
        } else {
            PathBuf::from(&m.source)
        };
        volume_mounts.push(BindMount { source, destination: m.destination.clone(), readonly: m.readonly });
    }

    // 2. Cgroup (a leftover one from a crash is killed and removed first).
    let cg_path = cgroup_path(d, c);
    if fs::symlink_metadata(&cg_path).is_ok() {
        Cgroup::open(&cg_path).remove().map_err(|e| internal("removing stale cgroup", e))?;
    }
    let cgroup = Cgroup::create(&d.config.cgroup_parent, c.id(), &c.config.limits).map_err(|e| runtime_error(&e))?;
    undo.cgroup = Some(cgroup.path().to_path_buf());

    // 3. Network. Teardown is idempotent, so it is registered before a partial prepare.
    undo.network = true;
    let net = d.network.prepare(c.id(), &c.config.network, &c.config.ports)?;

    // 4. hostname/hosts/resolv.conf in the state dir, never in merged/.
    let mut mounts = write_files(&c.dir, &c.config.hostname, &net)?;
    mounts.extend(volume_mounts);

    // 5. The spec.
    let spec = RuntimeSpec {
        id: c.id().to_string(),
        state_dir: c.dir.clone(),
        rootfs: merged,
        cgroup: cgroup.path().to_path_buf(),
        hostname: c.config.hostname.clone(),
        process: ProcessSpec {
            args: c.config.args.clone(),
            env: c.config.env.clone(),
            cwd: c.config.cwd.clone(),
            user: c.config.user.clone(),
            tty: c.config.tty,
            stdin: c.config.stdin,
        },
        mounts,
        network: net.mode,
        cleanup: Cleanup::default(),
        log: c.config.log_limits(),
        seccomp: d.config.seccomp_mode(&c.config.request.security_opt)?,
        init: d.config.init_for(c.config.request.init),
        device_filter: d.config.device_filter_supported,
    };
    spec.validate().map_err(|e| ApiError::invalid(e.to_string()))?;
    Ok((spec, net.ip))
}

/// The directory to mount for volume `name`; an error if it was removed behind tug's back.
fn volume_data(d: &Daemon, name: &str) -> Result<PathBuf, ApiError> {
    let missing = || ApiError::not_found(format!("volume {name} is missing"));
    match d.volumes.get(name) {
        Ok(_) => {}
        Err(e) if e.code == ErrorCode::NotFound => return Err(missing()),
        Err(e) => return Err(e),
    }
    let data = d.volumes.data_path(name);
    if !data.is_dir() {
        return Err(missing());
    }
    Ok(data)
}

fn read_or_empty(path: &str) -> Result<String, ApiError> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(internal(&format!("reading {path}"), e)),
    }
}

/// Write `hostname`, `hosts` and `resolv.conf` into `dir`; returns their bind mounts.
pub(crate) fn write_files(dir: &Path, hostname: &str, net: &PreparedNetwork) -> Result<Vec<BindMount>, ApiError> {
    let hosts = if net.use_host_files {
        read_or_empty(HOST_HOSTS)?
    } else if let Some(ip) = net.ip {
        render_hosts(hostname, &[format!("{ip}\t{hostname}")])
    } else {
        render_hosts(hostname, &net.hosts_extra)
    };
    let resolv = if net.use_host_files {
        read_or_empty(HOST_RESOLV)?
    } else {
        let src = if Path::new(SYSTEMD_RESOLV).exists() { SYSTEMD_RESOLV } else { HOST_RESOLV };
        render_resolv_conf(&read_or_empty(src)?)
    };
    let files = [("hostname", format!("{hostname}\n")), ("hosts", hosts), ("resolv.conf", resolv)];
    let mut mounts = Vec::with_capacity(files.len());
    for (name, contents) in files {
        let path = dir.join(name);
        write_file(&path, contents.as_bytes()).map_err(|e| internal(&format!("writing {}", path.display()), e))?;
        mounts.push(BindMount { source: path, destination: format!("/etc/{name}"), readonly: false });
    }
    Ok(mounts)
}

fn write_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o644).open(path)?;
    f.write_all(data)
}

/// Move the shim into `shim_cgroup` so it outlives tugd's own cgroup (e.g. its systemd
/// unit). Failure is only a warning.
pub(crate) fn move_shim(shim_cgroup: &Path, shim_pid: i32) {
    let res = match DirBuilder::new().mode(0o755).create(shim_cgroup) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => fs::write(shim_cgroup.join("cgroup.procs"), shim_pid.to_string()),
    };
    if let Err(e) = res {
        tracing::warn!("moving shim {shim_pid} into {}: {e}", shim_cgroup.display());
    }
}

// ---------------------------------------------------------------------------------------
// monitor

/// How a container's run ended, as seen by the monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// `Wait` answered: the shim has already cleaned up.
    Exited(ExitStatus),
    /// The shim is gone but left `exit.json`; it may not have finished cleanup.
    ExitFile(ExitStatus),
    /// The shim is gone without an exit status.
    Lost,
}

/// One task per running container: wait for the exit, record it, then auto-remove or apply
/// the restart policy. `generation` is the run's (see `restart`).
pub(crate) fn spawn_monitor(d: AppState, c: Arc<Container>, generation: u64) {
    health::spawn(&d, &c);
    tokio::spawn(async move {
        let outcome = watch_shim(&c.dir).await;
        record_exit(&d, &c, outcome).await;
        if c.config.auto_remove {
            auto_remove(&d, &c).await;
            return;
        }
        if restart::policy(&c).name == RestartPolicyName::No {
            return;
        }
        // Taken only now: a stop holding it waits for the exit recorded above.
        let guard = c.lock.lock().await;
        let st = c.state().state;
        let ran_for = Duration::from_nanos(st.finished_at.unwrap_or(0).saturating_sub(st.started_at.unwrap_or(0)));
        apply_policy(&d, &c, &guard, generation, ran_for).await;
    });
}

/// After the run of generation `run` ended (or an automatic start failed), `c.lock` held:
/// if the policy says so, mark the container `Restarting` and schedule its start.
async fn apply_policy(d: &AppState, c: &Arc<Container>, _guard: &MutexGuard<'_, ()>, run: u64, ran_for: Duration) {
    let registered = d.containers.contains(c.id());
    let c2 = c.clone();
    let delay = match tokio::task::spawn_blocking(move || c2.plan_restart(run, registered, ran_for)).await {
        Ok(delay) => delay,
        Err(e) => {
            tracing::warn!("{}: restart decision failed: {e}", c.short_id());
            None
        }
    };
    if let Some(delay) = delay {
        tracing::info!("{}: restarting in {delay:?}", c.short_id());
        schedule_restart(d.clone(), c.clone(), run, delay);
    }
}

/// The pending restart: sleep (without the lock), then start the container if nothing has
/// happened to it since the decision of generation `run`.
fn schedule_restart(d: AppState, c: Arc<Container>, run: u64, delay: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        let guard = c.lock.lock().await;
        let registered = d.containers.contains(c.id());
        let c2 = c.clone();
        match tokio::task::spawn_blocking(move || c2.claim_restart(run, registered)).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::warn!("{}: scheduled restart failed: {e}", c.short_id());
                return;
            }
        }
        let (generation, res) = launch(&d, &c, false).await;
        if let Err(e) = res {
            start_failed(&d, &c, &guard, generation, e).await;
        }
    });
}

/// An automatic start (a scheduled restart or one at daemon startup) failed, `c.lock` held:
/// record it as a failed exit (again, if the start got as far as recording it; a failure to
/// prepare records nothing), then apply the policy again. Not when a shim is still running
/// for the container: retrying could never succeed while that process runs unmonitored, so
/// it is left `Exited` with the error for the user to sort out.
async fn start_failed(d: &AppState, c: &Arc<Container>, guard: &MutexGuard<'_, ()>, generation: u64, e: ApiError) {
    let orphan = is_shim_still_running(c, &e);
    tracing::warn!("{}: automatic start failed: {}", c.short_id(), e.message);
    record_failed_start(c, e).await;
    if orphan {
        tracing::warn!("{}: not restarting while an unmonitored shim runs; stop it by hand", c.short_id());
        return;
    }
    // A failed start ran for no time: the backoff keeps growing.
    apply_policy(d, c, guard, generation, Duration::ZERO).await;
}

/// `Container::record_failed_start` on a blocking thread.
async fn record_failed_start(c: &Arc<Container>, e: ApiError) {
    let c2 = c.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || c2.record_failed_start(&e)).await {
        tracing::warn!("{}: recording the failed start: {e}", c.short_id());
    }
}

pub(crate) async fn watch_shim(dir: &Path) -> Outcome {
    let sock = spec::socket_path(dir);
    loop {
        if let Some(exit) = wait_on_shim(&sock).await {
            return Outcome::Exited(exit);
        }
        // Still answering (e.g. it dropped us at its connection cap), or we can't tell
        // (fd exhaustion etc.): ask again rather than declare a maybe-healthy shim lost.
        if probe_shim(&sock).await != Some(false) {
            tracing::warn!("{}: shim dropped the wait connection; retrying", sock.display());
            tokio::time::sleep(WAIT_RETRY).await;
            continue;
        }
        // The shim writes exit.json before removing its socket, so this is final.
        let exit_path = spec::exit_path(dir);
        return match tokio::task::spawn_blocking(move || proto::read_exit_file(&exit_path)).await {
            Ok(Ok(Some(exit))) => Outcome::ExitFile(exit),
            Ok(Ok(None)) => Outcome::Lost,
            Ok(Err(e)) => {
                tracing::warn!("{}: reading exit.json: {e}", dir.display());
                Outcome::Lost
            }
            Err(e) => {
                tracing::warn!("{}: reading exit.json: {e}", dir.display());
                Outcome::Lost
            }
        };
    }
}

/// Send one `Wait` and read its answer. `None` on connect failure, EOF, a decode error or
/// any answer other than `Exited`.
async fn wait_on_shim(sock: &Path) -> Option<ExitStatus> {
    let mut s = tokio::net::UnixStream::connect(sock).await.ok()?;
    s.write_all(&proto::encode_frame(&Request::Wait).ok()?).await.ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match proto::decode_frame::<Response>(&buf) {
            Ok(Some((Response::Exited { exit }, _))) => return Some(exit),
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) => {}
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Kill and remove the cgroup and unmount the rootfs of a container whose shim is gone.
fn cleanup_runtime(d: &Daemon, c: &Container) {
    let cg = cgroup_path(d, c);
    if let Err(e) = Cgroup::open(&cg).remove() {
        tracing::warn!("{}: removing cgroup {}: {e}", c.short_id(), cg.display());
    }
    let merged = c.rootfs();
    match overlay::is_mounted(&merged) {
        Ok(false) => {}
        Ok(true) => {
            if let Err(e) = overlay::unmount(&merged) {
                tracing::warn!("{}: unmounting {}: {e}", c.short_id(), merged.display());
            }
        }
        Err(e) => tracing::warn!("{}: {e}", c.short_id()),
    }
}

/// Record the end of a run: clean up after a vanished shim, tear the network down, then
/// persist the state, emit `die` and wake waiters. The network goes first so a start that
/// follows the state change never has its fresh network torn down (the veth, deleted in the
/// background, is matched by index, so that is safe too).
async fn record_exit(d: &AppState, c: &Arc<Container>, outcome: Outcome) {
    let (d2, c2) = (d.clone(), c.clone());
    let needs_cleanup = !matches!(outcome, Outcome::Exited(_));
    // All of it (unmount, network, the state.json fsync) is blocking: keep it off the
    // single-threaded runtime.
    let res = tokio::task::spawn_blocking(move || {
        if needs_cleanup {
            cleanup_runtime(&d2, &c2);
        }
        d2.network.teardown(c2.id());
        let res = c2.update_state(|s| {
            match &outcome {
                Outcome::Exited(exit) | Outcome::ExitFile(exit) => {
                    s.state.status = ContainerStatus::Exited;
                    s.state.finished_at = Some(exit.finished_at);
                    s.state.exit_code = Some(exit.code);
                    s.state.signal = exit.signal;
                    s.state.oom_killed = exit.oom_killed;
                    s.state.error = None;
                }
                Outcome::Lost => {
                    s.state.status = ContainerStatus::Dead;
                    s.state.finished_at = Some(now_ns());
                    s.state.exit_code = Some(LOST_EXIT_CODE);
                    s.state.signal = None;
                    s.state.oom_killed = false;
                    s.state.error = Some("shim exited without exit status".into());
                }
            }
            s.state.pid = None;
            s.state.ip_address = None;
            s.shim_pid = None;
        });
        if let Err(e) = res {
            tracing::warn!("{}: persisting state: {e}", c2.short_id());
        }
    })
    .await;
    if let Err(e) = res {
        tracing::warn!("{}: recording exit failed: {e}", c.short_id());
    }
    let mut attrs = event_attrs(c);
    attrs.insert("exitCode".into(), c.state().state.exit_code.unwrap_or(LOST_EXIT_CODE).to_string());
    d.events.emit(EventType::Container, "die", c.id(), attrs);
    c.notify_exit();
}

// ---------------------------------------------------------------------------------------
// kill / stop / restart / wait

/// `kill`: send `signal` to the container's init process. The container is marked manually
/// stopped first, whether or not the signal ends it. A `Restarting` container has its pending
/// restart cancelled instead and becomes `Exited`.
pub async fn kill(d: &AppState, c: &Arc<Container>, signal: i32) -> Result<(), ApiError> {
    // Detached: a client hanging up must not leave the mark without the signal.
    let (d, c) = (d.clone(), c.clone());
    detached(async move {
        let c2 = c.clone();
        let found = blocking(move || Ok::<_, ApiError>(c2.mark_for_kill())).await.map_err(|e| e.0)?;
        match found {
            // Marked: one that ended before the signal reached it counts as killed, as Docker.
            ContainerStatus::Running => kill_ok_if_exited(&d, &c, signal).await,
            ContainerStatus::Restarting => {
                // The lock orders this after a scheduled start already under way.
                let _guard = c.lock.lock().await;
                ensure_registered(&d, &c)?;
                match c.state().state.status {
                    ContainerStatus::Restarting => {
                        let c2 = c.clone();
                        blocking(move || Ok::<_, ApiError>(c2.cancel_restart(true))).await.map_err(|e| e.0)?;
                        c.notify_exit();
                        let mut attrs = event_attrs(&c);
                        attrs.insert("signal".into(), signal.to_string());
                        d.events.emit(EventType::Container, "kill", c.id(), attrs);
                        Ok(())
                    }
                    // That start went ahead: the signal is for the new run.
                    ContainerStatus::Running => kill_ok_if_exited(&d, &c, signal).await,
                    // Cancelled meanwhile.
                    _ => Ok(()),
                }
            }
            _ => Err(not_running(&c)),
        }
    })
    .await
}

/// Send `signal` to the container's init process through its shim, without marking it.
async fn signal_container(d: &AppState, c: &Arc<Container>, signal: i32) -> Result<(), ApiError> {
    if !c.is_running() {
        return Err(not_running(c));
    }
    let mut exit_rx = c.subscribe_exit();
    let sock = spec::socket_path(&c.dir);
    let res = tokio::task::spawn_blocking(move || {
        let mut client = ShimClient::connect(&sock)?;
        client.set_timeout(Some(SHIM_TIMEOUT))?;
        client.request(&Request::Kill { signal }).map(|(r, _)| r)
    })
    .await
    .map_err(|e| internal("kill task failed", e))?;
    match res {
        Ok(Response::Ok) => {
            let mut attrs = event_attrs(c);
            attrs.insert("signal".into(), signal.to_string());
            d.events.emit(EventType::Container, "kill", c.id(), attrs);
            Ok(())
        }
        Ok(Response::Error { message, .. }) if message == RuntimeError::NotRunning.to_string() => Err(not_running(c)),
        Ok(Response::Error { message, .. }) => Err(ApiError::internal(format!("kill: {message}"))),
        Ok(other) => Err(ApiError::internal(format!("kill: unexpected shim reply {other:?}"))),
        // The socket is gone or refuses: the shim has finished (or died; the monitor
        // records that).
        Err(RuntimeError::Io { source, .. })
            if matches!(source.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
        {
            Err(not_running(c))
        }
        // The connection broke mid-request: a shim shutting down after the container's exit
        // does that. It is only "not running" once the monitor records the exit.
        Err(RuntimeError::Io { ref source, .. })
            if matches!(
                source.kind(),
                io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe | io::ErrorKind::UnexpectedEof
            ) && wait_stopped(c, &mut exit_rx, SHIM_GONE_WAIT).await =>
        {
            Err(not_running(c))
        }
        Err(e) => Err(internal("kill", e)),
    }
}

/// How long a kill whose shim connection broke waits for the exit to be recorded.
const SHIM_GONE_WAIT: Duration = Duration::from_secs(2);

/// Wait until the container is no longer running, at most `timeout`. `rx` must have been
/// subscribed before whatever is expected to end the run.
pub(crate) async fn wait_stopped(c: &Container, rx: &mut watch::Receiver<u64>, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout.min(MAX_STOP_TIMEOUT);
    loop {
        if !c.is_running() {
            return true;
        }
        match tokio::time::timeout_at(deadline, rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => return !c.is_running(),
        }
    }
}

/// `signal_container`, where "not running" counts as success.
async fn kill_ok_if_exited(d: &AppState, c: &Arc<Container>, signal: i32) -> Result<(), ApiError> {
    match signal_container(d, c, signal).await {
        Err(e) if e.code == ErrorCode::Conflict => Ok(()),
        r => r,
    }
}

/// SIGKILL and wait (up to `KILL_WAIT`) for the monitor to record the exit.
pub(crate) async fn kill_and_wait(d: &AppState, c: &Arc<Container>) -> Result<(), ApiError> {
    let mut rx = c.subscribe_exit();
    kill_ok_if_exited(d, c, libc::SIGKILL).await?;
    if wait_stopped(c, &mut rx, KILL_WAIT).await {
        Ok(())
    } else {
        Err(ApiError::internal(format!("container {} did not exit after SIGKILL", c.short_id())))
    }
}

pub async fn stop(d: &AppState, c: &Arc<Container>, timeout: Duration) -> Result<(), ApiError> {
    // Detached: a client hanging up during the grace period must not cancel the SIGKILL.
    let (d, c) = (d.clone(), c.clone());
    detached(async move {
        let guard = c.lock.lock().await;
        stop_locked(&d, &c, timeout, &guard).await
    })
    .await
}

/// `stop` for a caller holding `c.lock`: the stop signal, then SIGKILL after `timeout`. The
/// container is marked manually stopped first (unless it was never started), which also
/// cancels a pending restart; a `Restarting` container just becomes `Exited`.
async fn stop_locked(
    d: &AppState,
    c: &Arc<Container>,
    timeout: Duration,
    _guard: &MutexGuard<'_, ()>,
) -> Result<(), ApiError> {
    let c2 = c.clone();
    match blocking(move || Ok::<_, ApiError>(c2.mark_for_stop())).await.map_err(|e| e.0)? {
        ContainerStatus::Running => {}
        ContainerStatus::Restarting => {
            // No process, so no `die`. Waiters for the next exit get the last one.
            d.events.emit(EventType::Container, "stop", c.id(), event_attrs(c));
            c.notify_exit();
            return Ok(());
        }
        _ => return Ok(()),
    }
    if !c.is_running() {
        return Ok(());
    }
    let signal = match c.config.stop_signal.as_deref() {
        Some(s) => parse_signal(s).unwrap_or_else(|e| {
            tracing::warn!("{}: bad stop signal ({e}); using SIGTERM", c.short_id());
            libc::SIGTERM
        }),
        None => libc::SIGTERM,
    };
    d.events.emit(EventType::Container, "stop", c.id(), event_attrs(c));
    let mut rx = c.subscribe_exit();
    kill_ok_if_exited(d, c, signal).await?;
    if wait_stopped(c, &mut rx, timeout).await {
        return Ok(());
    }
    tracing::info!("{}: no exit {timeout:?} after signal {signal}; sending SIGKILL", c.short_id());
    kill_and_wait(d, c).await
}

/// Stop (if running), then start, under one hold of `c.lock`.
pub async fn restart(d: &AppState, c: &Arc<Container>, timeout: Duration) -> Result<(), ApiError> {
    let (d, c) = (d.clone(), c.clone());
    detached(async move {
        let guard = c.lock.lock().await;
        ensure_registered(&d, &c)?;
        stop_locked(&d, &c, timeout, &guard).await?;
        start_locked(&d, &c, &guard).await
    })
    .await
}

fn wait_response(st: &ContainerState) -> WaitResponse {
    WaitResponse { status_code: st.exit_code.unwrap_or(LOST_EXIT_CODE), oom_killed: st.oom_killed, signal: st.signal }
}

/// The exit of an exited/dead container at once; otherwise (running or created) the next
/// exit.
pub async fn wait_exit(c: &Arc<Container>) -> WaitResponse {
    let mut rx = c.subscribe_exit();
    let st = c.state().state;
    if matches!(st.status, ContainerStatus::Exited | ContainerStatus::Dead) {
        return wait_response(&st);
    }
    // The sender lives in `c`, which we hold, so this only returns on a bump.
    let _ = rx.changed().await;
    wait_response(&c.state().state)
}

// ---------------------------------------------------------------------------------------
// recovery

/// At startup, before serving: reattach monitors to live shims, record exits that happened
/// while tugd was down, mark the rest dead (cleaning up after them), remove auto-remove
/// containers that have ended, reconcile the network, then start the stopped containers
/// whose restart policy says so.
pub async fn recover(d: &AppState) {
    let mut running = HashSet::new();
    for c in d.containers.list() {
        if !c.is_running() {
            continue;
        }
        let dir = c.dir.clone();
        // Undetermined → reattach; the monitor keeps probing and decides later.
        if probe_shim(&spec::socket_path(&dir)).await != Some(false) {
            tracing::info!("{}: shim alive; reattaching", c.short_id());
            running.insert(c.id().to_string());
            spawn_monitor(d.clone(), c.clone(), c.restart_ctl().generation);
            continue;
        }
        let exit_path = spec::exit_path(&dir);
        let outcome = match tokio::task::spawn_blocking(move || proto::read_exit_file(&exit_path)).await {
            Ok(Ok(Some(exit))) => Outcome::ExitFile(exit),
            Ok(Ok(None)) => Outcome::Lost,
            Ok(Err(e)) => {
                tracing::warn!("{}: reading exit.json: {e}", c.short_id());
                Outcome::Lost
            }
            Err(e) => {
                tracing::warn!("{}: reading exit.json: {e}", c.short_id());
                Outcome::Lost
            }
        };
        tracing::info!("{}: shim gone while tugd was down ({outcome:?})", c.short_id());
        record_exit(d, &c, outcome).await;
    }

    for c in d.containers.list() {
        let ended = matches!(c.state().state.status, ContainerStatus::Exited | ContainerStatus::Dead);
        if c.config.auto_remove && ended && !running.contains(c.id()) {
            auto_remove(d, &c).await;
        }
    }

    let net = d.network.clone();
    let reattached = running.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || net.reconcile(&running)).await {
        tracing::warn!("network reconcile failed: {e}");
    }

    for c in d.containers.list() {
        if !reattached.contains(c.id()) {
            boot_start(d, &c);
        }
    }
}

/// Docker's rules at daemon startup, for a container that is not running: `always` starts,
/// `unless-stopped` unless stopped by hand, `on-failure` if its last exit calls for it. One
/// task per container, through the normal locked start, so a slow start delays nothing else.
/// A container that was never started is left alone, and one left `Restarting` counts as
/// exited with its recorded exit.
fn boot_start(d: &AppState, c: &Arc<Container>) {
    let st = c.state().state;
    if !matches!(st.status, ContainerStatus::Exited | ContainerStatus::Dead | ContainerStatus::Restarting) {
        return;
    }
    let start = restart::start_at_boot(&restart::policy(c), Exit::of(&st), st.manually_stopped, st.restart_count);
    if !start && st.status != ContainerStatus::Restarting {
        return;
    }
    let seen = c.restart_ctl().generation;
    let (d, c) = (d.clone(), c.clone());
    tokio::spawn(async move {
        let guard = c.lock.lock().await;
        let registered = d.containers.contains(c.id());
        let c2 = c.clone();
        match tokio::task::spawn_blocking(move || c2.claim_boot_start(seen, registered, start)).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::warn!("{}: start at daemon startup failed: {e}", c.short_id());
                return;
            }
        }
        tracing::info!("{}: starting (restart policy)", c.short_id());
        // As Docker: a fresh start, so the count and the manual-stop flag are reset.
        let (generation, res) = launch(&d, &c, true).await;
        if let Err(e) = res {
            start_failed(&d, &c, &guard, generation, e).await;
        }
    });
}

// ---------------------------------------------------------------------------------------
// helpers

/// Linux's real-time signal range, as Docker's `signal.SignalMap` numbers it.
const SIGRTMIN: i32 = 34;
const SIGRTMAX: i32 = 64;

/// A signal number, or a name with or without `SIG` (case-insensitive) from Docker's Linux `SignalMap`:
/// the standard set, `RTMIN`, `RTMIN+1`…`RTMIN+15`, `RTMAX-14`…`RTMAX-1` and `RTMAX`.
pub fn parse_signal(s: &str) -> Result<i32, ApiError> {
    let s = s.trim();
    let bad = || ApiError::invalid(format!("invalid signal {s:?}"));
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return match s.parse::<i32>() {
            Ok(n) if (1..=64).contains(&n) => Ok(n),
            _ => Err(bad()),
        };
    }
    let upper = s.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    Ok(match name {
        "ABRT" | "IOT" => libc::SIGABRT,
        "ALRM" => libc::SIGALRM,
        "BUS" => libc::SIGBUS,
        "CHLD" | "CLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "FPE" => libc::SIGFPE,
        "HUP" => libc::SIGHUP,
        "ILL" => libc::SIGILL,
        "INT" => libc::SIGINT,
        "IO" | "POLL" => libc::SIGIO,
        "KILL" => libc::SIGKILL,
        "PIPE" => libc::SIGPIPE,
        "PROF" => libc::SIGPROF,
        "PWR" => libc::SIGPWR,
        "QUIT" => libc::SIGQUIT,
        "SEGV" => libc::SIGSEGV,
        "STKFLT" => libc::SIGSTKFLT,
        "STOP" => libc::SIGSTOP,
        "SYS" => libc::SIGSYS,
        "TERM" => libc::SIGTERM,
        "TRAP" => libc::SIGTRAP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        "VTALRM" => libc::SIGVTALRM,
        "WINCH" => libc::SIGWINCH,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "RTMIN" => SIGRTMIN,
        "RTMAX" => SIGRTMAX,
        _ => return realtime_offset(name).ok_or_else(bad),
    })
}

/// `RTMIN+n` (1–15) or `RTMAX-n` (1–14), spelled exactly as Docker's map keys.
fn realtime_offset(name: &str) -> Option<i32> {
    let (base, max, sign, n) = if let Some(n) = name.strip_prefix("RTMIN+") {
        (SIGRTMIN, 15, 1, n)
    } else {
        (SIGRTMAX, 14, -1, name.strip_prefix("RTMAX-")?)
    };
    let off: i32 = n.parse().ok()?;
    ((1..=max).contains(&off) && n == off.to_string()).then_some(base + sign * off)
}

/// The container's `/etc/hosts` (non-host networking). `extra` names the container's own
/// address; without it the hostname resolves to 127.0.1.1.
pub fn render_hosts(hostname: &str, extra: &[String]) -> String {
    let mut out = String::from("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n");
    for line in extra {
        out.push_str(line);
        out.push('\n');
    }
    if extra.is_empty() {
        out.push_str(&format!("127.0.1.1\t{hostname}\n"));
    }
    out
}

fn is_loopback_nameserver(addr: &str) -> bool {
    let addr = addr.split('%').next().unwrap_or(addr);
    addr.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The container's `/etc/resolv.conf` from the host's: loopback nameservers (unreachable
/// from the container's namespace) are dropped, and public resolvers fill in when none is
/// left. `search`, `options` and the rest are kept.
pub fn render_resolv_conf(host_resolv: &str) -> String {
    let mut out = String::new();
    let mut servers = 0;
    for line in host_resolv.lines() {
        let mut words = line.split_whitespace();
        if words.next() == Some("nameserver") {
            match words.next() {
                Some(addr) if !is_loopback_nameserver(addr) => servers += 1,
                _ => continue,
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if servers == 0 {
        out.push_str("nameserver 8.8.8.8\nnameserver 8.8.4.4\n");
    }
    out
}

/// The logical end of the log whose current file is `path`: just after its last complete
/// record at or after offset `from`, a record boundary (`from` itself if there is no log, and
/// clamped to the log's end). Scanned from 0 it is where the next run's output will start.
pub fn log_resume_offset(path: &Path, from: u64) -> io::Result<u64> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let Some(last) = crate::logs::segments::parts(dir)?.pop() else { return Ok(from) };
    // No `container.log`: the log ends with the newest old segment.
    if !last.current {
        return Ok(last.end());
    }
    let (base, len) = (last.start, last.len);
    let mut pos = from.saturating_sub(base).min(len);
    let Some(file) = last.open(pos)? else { return Ok(base) };
    let mut r = BufReader::with_capacity(64 * 1024, file);
    let mut header = [0u8; logfmt::HEADER_LEN];
    loop {
        if len - pos < logfmt::HEADER_LEN as u64 {
            return Ok(base + pos);
        }
        r.read_exact(&mut header)?;
        let Ok((_, _, data_len)) = logfmt::decode_header(&header) else {
            return Ok(base + pos);
        };
        let end = pos + (logfmt::HEADER_LEN + data_len) as u64;
        if end > len {
            return Ok(base + pos);
        }
        r.seek_relative(data_len as i64)?;
        pos = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;
    use tug_runtime::logfmt::Stream;

    #[test]
    fn parse_signal_names_numbers_and_rejects_junk() {
        assert_eq!(parse_signal("9").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("15").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("SIGTERM").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("term").unwrap(), libc::SIGTERM);
        assert_eq!(parse_signal("SigHup").unwrap(), libc::SIGHUP);
        assert_eq!(parse_signal("KILL").unwrap(), libc::SIGKILL);
        assert_eq!(parse_signal("winch").unwrap(), libc::SIGWINCH);
        assert_eq!(parse_signal("usr2").unwrap(), libc::SIGUSR2);
        assert_eq!(parse_signal("SIGABRT").unwrap(), libc::SIGABRT);
        assert_eq!(parse_signal("iot").unwrap(), libc::SIGABRT);
        assert_eq!(parse_signal("SIGALRM").unwrap(), libc::SIGALRM);
        assert_eq!(parse_signal("SIGPIPE").unwrap(), libc::SIGPIPE);
        assert_eq!(parse_signal("cld").unwrap(), libc::SIGCHLD);
        assert_eq!(parse_signal("SIGRTMIN").unwrap(), 34);
        assert_eq!(parse_signal("SIGRTMIN+3").unwrap(), 37);
        assert_eq!(parse_signal("rtmin+15").unwrap(), 49);
        assert_eq!(parse_signal("SIGRTMAX-14").unwrap(), 50);
        assert_eq!(parse_signal("RTMAX").unwrap(), 64);
        for bad in [
            "",
            "0",
            "65",
            "-1",
            "SIG",
            "FOO",
            "SIGFOO",
            "9x",
            "99999999999",
            "RTMIN+0",
            "RTMIN+16",
            "RTMIN+03",
            "RTMAX-15",
            "RTMAX-0",
            "RTMAX+1",
        ] {
            assert_eq!(parse_signal(bad).unwrap_err().code, ErrorCode::Invalid, "{bad}");
        }
    }

    #[test]
    fn render_hosts_has_localhost_and_hostname() {
        let h = render_hosts("abc123", &[]);
        assert!(h.starts_with("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n"), "{h}");
        assert!(h.ends_with("127.0.1.1\tabc123\n"), "{h}");
        assert_eq!(h.lines().count(), 3);
    }

    #[test]
    fn render_hosts_with_container_ip_omits_loopback_alias() {
        let h = render_hosts("abc123", &["10.0.0.2\tabc123".to_string()]);
        assert!(h.ends_with("10.0.0.2\tabc123\n"), "{h}");
        assert!(!h.contains("127.0.1.1"), "{h}");
        assert_eq!(h.lines().count(), 3);
    }

    #[test]
    fn write_files_bridge_uses_container_ip() {
        let dir = tempfile::tempdir().unwrap();
        let ip = Ipv4Addr::new(172, 29, 0, 9);
        let net = PreparedNetwork {
            mode: tug_runtime::NetworkMode::Netns("/n".into()),
            hosts_extra: vec![format!("{ip}\tshortid")],
            use_host_files: false,
            ip: Some(ip),
        };
        let mounts = write_files(dir.path(), "myhost", &net).unwrap();
        assert_eq!(mounts.len(), 3);
        let hosts = fs::read_to_string(dir.path().join("hosts")).unwrap();
        assert!(hosts.contains("172.29.0.9\tmyhost\n"), "{hosts}");
        assert!(!hosts.contains("shortid") && !hosts.contains("127.0.1.1"), "{hosts}");
    }

    #[test]
    fn resolv_conf_drops_loopback_and_falls_back() {
        let out = render_resolv_conf("nameserver 127.0.0.53\nnameserver ::1\nnameserver 127.1.2.3\n");
        assert!(!out.contains("127."), "{out}");
        assert!(!out.contains("::1"), "{out}");
        assert!(out.contains("nameserver 8.8.8.8\n") && out.contains("nameserver 8.8.4.4\n"), "{out}");
        let out = render_resolv_conf("");
        assert_eq!(out, "nameserver 8.8.8.8\nnameserver 8.8.4.4\n");
    }

    #[test]
    fn resolv_conf_keeps_search_options_and_real_servers() {
        let host = "# generated\nsearch example.com corp\nnameserver 127.0.0.53\nnameserver 192.168.1.1\nnameserver fe80::1%eth0\noptions edns0 trust-ad\n";
        let out = render_resolv_conf(host);
        assert!(out.contains("search example.com corp\n"));
        assert!(out.contains("options edns0 trust-ad\n"));
        assert!(out.contains("nameserver 192.168.1.1\n"));
        assert!(out.contains("nameserver fe80::1%eth0\n"));
        assert!(!out.contains("127.0.0.53"));
        assert!(!out.contains("8.8.8.8"), "{out}");
    }

    #[test]
    fn log_resume_offset_ignores_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.log");
        assert_eq!(log_resume_offset(&path, 0).unwrap(), 0);

        let mut buf = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"hello\n", &mut buf);
        logfmt::encode(Stream::Stderr, 2, b"oops\n", &mut buf);
        let complete = buf.len() as u64;
        buf.extend_from_slice(&[1, 0, 0, 0, 0]);
        fs::write(&path, &buf).unwrap();
        assert_eq!(log_resume_offset(&path, 0).unwrap(), complete);

        // A full header whose payload is cut short is a torn tail too.
        let mut torn = buf[..complete as usize].to_vec();
        logfmt::encode(Stream::Stdout, 3, b"0123456789", &mut torn);
        torn.truncate(torn.len() - 4);
        fs::write(&path, &torn).unwrap();
        assert_eq!(log_resume_offset(&path, 0).unwrap(), complete);

        fs::write(&path, b"").unwrap();
        assert_eq!(log_resume_offset(&path, 0).unwrap(), 0);
    }

    #[test]
    fn resume_offset_is_logical() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("container.log");
        let mut old = Vec::new();
        logfmt::encode(Stream::Stdout, 1, b"old\n", &mut old);
        let mut current = Vec::new();
        logfmt::encode(Stream::Stdout, 2, b"current\n", &mut current);
        let (base, end) = (100 + old.len() as u64, 100 + (old.len() + current.len()) as u64);
        fs::write(dir.path().join(tug_runtime::logseg::segment_name(100)), &old).unwrap();

        // No current file: the end of the newest old segment.
        for from in [0, 100, base, base + 50] {
            assert_eq!(log_resume_offset(&path, from).unwrap(), base, "from {from}");
        }
        current.extend_from_slice(&[1, 0, 0]);
        fs::write(&path, &current).unwrap();
        for from in [0, 100, base, end, end + 50] {
            // Past the end is clamped to the file, torn tail included, as without segments.
            let want = if from > end { base + current.len() as u64 } else { end };
            assert_eq!(log_resume_offset(&path, from).unwrap(), want, "from {from}");
        }
    }

    #[tokio::test]
    async fn wait_on_shim_reads_exited_from_fake_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("shim.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let exit = ExitStatus::new(137, Some(9), true, 42);
        let reply = exit.clone();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 256];
            let req = loop {
                if let Some((req, _)) = proto::decode_frame::<Request>(&buf).unwrap() {
                    break req;
                }
                let n = s.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
            };
            assert_eq!(req, Request::Wait);
            let frame = proto::encode_frame(&Response::Exited { exit: reply }).unwrap();
            // Split the frame to exercise reassembly.
            s.write_all(&frame[..3]).await.unwrap();
            s.flush().await.unwrap();
            s.write_all(&frame[3..]).await.unwrap();
        });
        assert_eq!(wait_on_shim(&sock).await, Some(exit));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn wait_on_shim_eof_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("shim.sock");
        // Nothing listening: connect fails.
        assert_eq!(wait_on_shim(&sock).await, None);

        let listener = UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            drop(s);
        });
        assert_eq!(wait_on_shim(&sock).await, None);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn watch_shim_falls_back_to_exit_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(watch_shim(dir.path()).await, Outcome::Lost);
        let exit = ExitStatus::new(3, None, false, 7);
        proto::write_exit_file(&spec::exit_path(dir.path()), &exit).unwrap();
        assert_eq!(watch_shim(dir.path()).await, Outcome::ExitFile(exit));
    }
}
