//! RUN steps: the command runs in a temporary container, launched through tug-shim like any
//! container but not recorded in the container store, over the step's overlay.
//!
//! The order is fixed: `run.json` first (so recovery can find the run), then the run dir,
//! cgroup, network, files and spec, the shim, the log follow until the exit, and cleanup,
//! always. Cleanup removes the run's cgroup, which waits until it is empty: when [`run`]
//! returns, whatever the outcome, no process of the RUN is alive to write into the step's
//! upper dir.
//!
//! [`run`] must be driven to completion: it never returns while blocking work it started is
//! still running. It is cancelled by closing `out`, which kills the container.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{mpsc, watch};
use tug_api::ApiError;
use tug_api::build::BuildEvent;
use tug_api::container::NetworkSetting;
use tug_runtime::cgroup::{Cgroup, Limits};
use tug_runtime::logfmt::{Record, Stream};
use tug_runtime::proto::{self, StartReply};
use tug_runtime::{BindMount, Cleanup, LogLimits, NetworkMode, ProcessSpec, RuntimeSpec, overlay, spec};

use super::stepfs::StepFs;
use super::{BuildDir, make_dir};
use crate::container::lifecycle::{Outcome, kill_and_wait_blocking, move_shim, watch_shim, write_files};
use crate::container::write_json_atomic;
use crate::daemon::{AppState, Config, Daemon};
use crate::logs::{self, Chunk, LogFollower};
use crate::sys;

/// One RUN, as the driver resolved it from the stage state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStep {
    /// The process: SHELL plus the command, or the exec form.
    pub args: Vec<String>,
    /// `StageScope::run_env`; the runtime adds PATH, HOSTNAME and HOME (`finalize_env`).
    pub env: Vec<String>,
    /// The stage's `User`.
    pub user: String,
    /// The stage's `WorkingDir`; empty means `/`.
    pub cwd: String,
    pub network: NetworkSetting,
    /// `created_by` without the `|N` prefix, for the non-zero exit message.
    pub display: String,
}

/// Why a RUN failed: the text of the build's `Error` event, and for a non-zero exit its code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunError {
    pub message: String,
    pub code: Option<i32>,
}

/// The message of a cancelled build (`out` closed).
pub const CANCELLED: &str = "cancelled";

impl RunError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None }
    }

    pub fn cancelled() -> Self {
        Self::new(CANCELLED)
    }

    /// The command `display` exited with `code`, not 0.
    pub fn exit(display: &str, code: i32) -> Self {
        Self { message: format!("The command '{display}' returned a non-zero code: {code}"), code: Some(code) }
    }

    pub fn is_cancelled(&self) -> bool {
        self.code.is_none() && self.message == CANCELLED
    }
}

impl From<ApiError> for RunError {
    fn from(e: ApiError) -> Self {
        Self::new(e.message)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn status(text: String) -> BuildEvent {
    BuildEvent::Status { text }
}

/// Run `step` in a temporary container over `fs` (mounted with `StepFs::mount_for_run`), streaming
/// its output to `out` as `Output` events. Prints ` ---> Running in <id>` once it runs and, after
/// a successful run, `Removing intermediate container <id>`.
///
/// When it returns, the container's processes are all dead and its cgroup, network and run dir
/// are gone (or the error says what could not be cleaned up), so the caller may commit `fs`.
/// `Err` carries the `Error` event's text and, for a non-zero exit, the code. Closing `out`
/// cancels: the container is killed and the result is [`RunError::cancelled`].
pub async fn run(
    d: &AppState,
    dir: &BuildDir,
    fs: &StepFs,
    step: RunStep,
    out: &mpsc::Sender<BuildEvent>,
) -> Result<(), RunError> {
    let run_id = sys::random_hex_id().map_err(|e| RunError::new(format!("RUN container ID: {e}")))?;
    let short = run_id[..12].to_string();
    let display = step.display.clone();

    let started = {
        let (d, dir, rootfs, run_id) = (d.clone(), dir.clone(), fs.merged().to_path_buf(), run_id.clone());
        tokio::task::spawn_blocking(move || start(&d, &dir, &rootfs, &run_id, &step))
            .await
            .unwrap_or_else(|e| Err(RunError::new(format!("starting the RUN container: {e}"))))
    };
    let result = match started {
        Ok(()) => {
            let _ = out.send(status(format!(" ---> Running in {short}\n"))).await;
            follow(&dir.run_dir(), out).await.and_then(|exit| match exit {
                0 => Ok(()),
                code => Err(RunError::exit(&display, code)),
            })
        }
        Err(e) => Err(e),
    };

    let cleaned = {
        let (d, dir, rootfs, run_id) = (d.clone(), dir.clone(), fs.merged().to_path_buf(), run_id.clone());
        tokio::task::spawn_blocking(move || cleanup(&d, &dir, &rootfs, &run_id))
            .await
            .unwrap_or_else(|e| Err(RunError::new(format!("cleaning up the RUN container: {e}"))))
    };
    // A failed cleanup may leave a process alive: the step must not be committed.
    let result = result.and(cleaned);
    if result.is_ok() {
        let _ = out.send(status(format!("Removing intermediate container {short}\n"))).await;
    }
    result
}

/// The blocking start: `run.json`, the run dir, cgroup, network, files, spec, shim.
fn start(d: &Daemon, dir: &BuildDir, rootfs: &Path, run_id: &str, step: &RunStep) -> Result<(), RunError> {
    let fail = |what: &str, e: &dyn std::fmt::Display| RunError::new(format!("{what}: {e}"));
    // Before anything is created, so recovery can find the cgroup and the network.
    write_json_atomic(&dir.run_json(), &serde_json::json!({ "id": run_id }))
        .map_err(|e| fail("writing run.json", &e))?;

    let run_dir = dir.run_dir();
    remove_dir(&run_dir).map_err(|e| fail(&format!("removing {}", run_dir.display()), &e))?;
    make_dir(&run_dir, 0o700).map_err(|e| fail(&format!("creating {}", run_dir.display()), &e))?;
    let logs_dir = log_dir(&run_dir);
    make_dir(&logs_dir, 0o700).map_err(|e| fail(&format!("creating {}", logs_dir.display()), &e))?;

    Cgroup::create(&d.config.cgroup_parent, run_id, &Limits::default())
        .map_err(|e| fail("creating the RUN's cgroup", &e))?;
    let net = d.network.prepare(run_id, &step.network, &[])?;
    let mounts = write_files(&run_dir, &run_id[..12], &net)?;
    let spec = runtime_spec(&d.config, dir, rootfs, run_id, step, net.mode, mounts)?;
    spec.validate().map_err(|e| RunError::new(e.to_string()))?;

    match proto::launch_shim(&d.config.shim, &spec) {
        Ok(StartReply::Started { shim_pid, .. }) => {
            move_shim(&d.config.shim_cgroup, shim_pid);
            Ok(())
        }
        // The shim removed only its socket; cleanup does the rest. A setup failure such as
        // "executable file not found" fails the build with its text.
        Ok(StartReply::Failed { error, .. }) => Err(RunError::new(error)),
        // Timeout or a bad reply: the shim may be running the container; cleanup kills it
        // through its socket and removes the cgroup.
        Err(e) => Err(fail("starting the RUN container", &e)),
    }
}

/// `<run>/logs`, where the shim writes the container log.
fn log_dir(run_dir: &Path) -> PathBuf {
    let log = spec::log_path(run_dir);
    log.parent().map_or_else(|| run_dir.join("logs"), Path::to_path_buf)
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The spec of the RUN container `run_id` over `rootfs`: like a container's, with the build's
/// defaults (no init, no TTY, no stdin, no limits, the default seccomp profile).
fn runtime_spec(
    config: &Config,
    dir: &BuildDir,
    rootfs: &Path,
    run_id: &str,
    step: &RunStep,
    network: NetworkMode,
    mounts: Vec<BindMount>,
) -> Result<RuntimeSpec, ApiError> {
    let cwd = if step.cwd.is_empty() { "/".to_string() } else { step.cwd.clone() };
    Ok(RuntimeSpec {
        id: run_id.to_string(),
        state_dir: dir.run_dir(),
        rootfs: rootfs.to_path_buf(),
        cgroup: config.cgroup_parent.join(run_id),
        hostname: run_id[..12].to_string(),
        process: ProcessSpec {
            args: step.args.clone(),
            env: step.env.clone(),
            cwd,
            user: step.user.clone(),
            tty: false,
            stdin: false,
        },
        mounts,
        network,
        cleanup: Cleanup::default(),
        log: LogLimits { max_size: config.log_defaults.max_size, max_files: config.log_defaults.max_files },
        seccomp: config.seccomp_mode(&[])?,
        init: false,
        device_filter: config.device_filter_supported,
    })
}

/// Stream the container log of the run in `run_dir` to `out` until the shim reports the exit;
/// the exit code. Closing `out` kills the container; the result is then `cancelled`, once the
/// shim has reported the exit.
async fn follow(run_dir: &Path, out: &mpsc::Sender<BuildEvent>) -> Result<i32, RunError> {
    let sock = spec::socket_path(run_dir);
    let mut follower = match LogFollower::open(&log_dir(run_dir), &spec::log_path(run_dir), 0) {
        Ok(f) => Some(f),
        Err(e) => {
            tracing::warn!("{}: following the RUN's log: {e}", run_dir.display());
            None
        }
    };
    let mut error = follower.is_none().then(|| RunError::new("following the RUN's output failed"));
    let (exit_tx, mut exit_rx) = watch::channel(0u64);
    // Polled to completion, never dropped half way: it may be reading exit.json on a
    // blocking thread.
    let watch = watch_shim(run_dir);
    tokio::pin!(watch);
    // Atomic rather than a `Cell`, so the future stays `Send` (the build runs in a spawned task).
    let exited = AtomicBool::new(false);
    let mut outcome = None;
    let mut text = OutputText::default();
    let mut kill = error.is_some();
    let mut killed = false;

    while outcome.is_none() || (follower.is_some() && !killed) {
        // Before waiting: a kill requested up front (the follower failed to open) or by the
        // previous pass must not wait for the container to exit on its own.
        if kill && !killed {
            killed = true;
            if outcome.is_none() {
                let sock = sock.clone();
                // Awaited: nothing blocking outlives `follow`.
                if let Err(e) = tokio::task::spawn_blocking(move || kill_and_wait_blocking(&sock)).await {
                    tracing::warn!("{}: killing the RUN container: {e}", run_dir.display());
                }
            }
            if outcome.is_some() {
                // Every branch below may now be disabled.
                break;
            }
        }
        tokio::select! {
            o = &mut watch, if outcome.is_none() => {
                outcome = Some(o);
                exited.store(true, Ordering::Relaxed);
                exit_tx.send_replace(1);
            }
            () = out.closed(), if !kill => kill = true,
            r = async {
                match follower.as_mut() {
                    Some(f) => f.next_chunk(&mut exit_rx, || exited.load(Ordering::Relaxed)).await,
                    None => std::future::pending().await,
                }
            }, if follower.is_some() && !killed => {
                let chunk = match r {
                    Ok(Some(Chunk::Records(records))) => text.records(&records),
                    Ok(Some(Chunk::Lost(n))) => String::from_utf8_lossy(&logs::lost_notice(n, false).data).into_owned(),
                    Ok(None) => {
                        follower = None;
                        text.finish()
                    }
                    Err(e) => {
                        tracing::warn!("{}: following the RUN's log: {e}", run_dir.display());
                        follower = None;
                        error.get_or_insert_with(|| RunError::new(format!("reading the RUN's output failed: {e}")));
                        kill = true;
                        text.finish()
                    }
                };
                if !chunk.is_empty() && out.send(BuildEvent::Output { text: chunk }).await.is_err() {
                    kill = true;
                }
            }
        }
    }
    if out.is_closed() {
        return Err(RunError::cancelled());
    }
    if let Some(e) = error {
        return Err(e);
    }
    match outcome {
        Some(Outcome::Exited(exit) | Outcome::ExitFile(exit)) => Ok(exit.code),
        Some(Outcome::Lost) | None => Err(RunError::new("the RUN container's shim exited without an exit status")),
    }
}

/// Undo `start`, always. Blocking. The run's cgroup is removed (its processes killed, and waited
/// for until it is empty) before anything else is released: an error here means a process of
/// the RUN may still be alive, and `run.json` is kept so the build's cleanup tries again.
fn cleanup(d: &Daemon, dir: &BuildDir, rootfs: &Path, run_id: &str) -> Result<(), RunError> {
    let run_dir = dir.run_dir();
    // Gone once the shim has finished (`Outcome::Exited`); still there if it never answered.
    let sock = spec::socket_path(&run_dir);
    if fs::symlink_metadata(&sock).is_ok() {
        kill_and_wait_blocking(&sock);
    }
    // The shim removes it on a normal exit; after `ExitFile` or `Lost`, or a failed start, it
    // may still be there. Every process of the container is in it, the PID namespace's init
    // included, so once it is removed (which waits for it to be empty) none is left.
    let cg = d.config.cgroup_parent.join(run_id);
    Cgroup::open(&cg)
        .remove()
        .map_err(|e| RunError::new(format!("removing the RUN container's cgroup {}: {e}", cg.display())))?;
    // The shim's cleanup unmounts it too; not mounted is fine. The step's commit unmounts
    // synchronously before reading the upper.
    if let Err(e) = overlay::unmount(rootfs) {
        tracing::warn!("unmounting {}: {e}", rootfs.display());
    }
    d.network.teardown(run_id);
    if let Err(e) = remove_dir(&run_dir) {
        tracing::warn!("removing {}: {e}", run_dir.display());
    }
    if let Err(e) = fs::remove_file(dir.run_json())
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("removing {}: {e}", dir.run_json().display());
    }
    Ok(())
}

/// RUN output as text: stdout and stderr each decoded as UTF-8, with invalid bytes replaced
/// (U+FFFD) and a sequence cut at the end of a chunk carried over to the next one.
#[derive(Debug, Default)]
struct OutputText {
    stdout: Utf8Carry,
    stderr: Utf8Carry,
}

impl OutputText {
    fn records(&mut self, records: &[Record]) -> String {
        let mut text = String::new();
        for r in records {
            match r.stream {
                Stream::Stdout => self.stdout.push(&r.data, &mut text),
                Stream::Stderr => self.stderr.push(&r.data, &mut text),
                Stream::Stdin | Stream::Exit => {}
            }
        }
        text
    }

    /// What is still carried, lossily: the output is over.
    fn finish(&mut self) -> String {
        let mut text = self.stdout.finish();
        text.push_str(&self.stderr.finish());
        text
    }
}

/// Incremental lossy UTF-8 decoding.
#[derive(Debug, Default)]
struct Utf8Carry {
    /// The start of a sequence that the last chunk cut off (at most 3 bytes).
    pending: Vec<u8>,
}

impl Utf8Carry {
    /// Decode `chunk` after what is carried into `text`, keeping an incomplete sequence at its
    /// end for the next call.
    fn push(&mut self, chunk: &[u8], text: &mut String) {
        let joined;
        let mut rest: &[u8] = if self.pending.is_empty() {
            chunk
        } else {
            self.pending.extend_from_slice(chunk);
            joined = std::mem::take(&mut self.pending);
            &joined
        };
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    text.push_str(s);
                    return;
                }
                Err(e) => {
                    let (valid, after) = rest.split_at(e.valid_up_to());
                    // The first `valid_up_to` bytes are valid UTF-8 by definition.
                    text.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match e.error_len() {
                        Some(n) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[n..];
                        }
                        // Cut off at the end: wait for the rest.
                        None => {
                            self.pending = after.to_vec();
                            return;
                        }
                    }
                }
            }
        }
    }

    fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.pending)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::Daemon;

    fn decode(chunks: &[&[u8]]) -> String {
        let mut carry = Utf8Carry::default();
        let mut text = String::new();
        for c in chunks {
            carry.push(c, &mut text);
        }
        text.push_str(&carry.finish());
        text
    }

    #[test]
    fn a_character_split_across_chunks_comes_out_whole() {
        let euro = "€".as_bytes();
        assert_eq!(decode(&[b"a", &euro[..1], &euro[1..2], &[euro[2], b'b']]), "a€b");
        // Nothing is emitted for the cut-off start until the rest arrives.
        let mut carry = Utf8Carry::default();
        let mut text = String::new();
        carry.push(&[b'x', euro[0], euro[1]], &mut text);
        assert_eq!(text, "x");
        carry.push(&euro[2..], &mut text);
        assert_eq!(text, "x€");
    }

    #[test]
    fn invalid_bytes_are_replaced() {
        assert_eq!(decode(&[b"a\xffb", b"\xc3("]), "a\u{fffd}b\u{fffd}(");
        // A sequence still cut off when the output ends is replaced too.
        assert_eq!(decode(&[b"z\xe2\x82"]), "z\u{fffd}");
    }

    #[test]
    fn stdout_and_stderr_carry_separately() {
        let euro = "€".as_bytes();
        let rec = |stream, data: &[u8]| Record { stream, ts_nanos: 0, data: data.to_vec() };
        let mut text = OutputText::default();
        let first = text.records(&[rec(Stream::Stdout, &euro[..2]), rec(Stream::Stderr, b"err\n")]);
        assert_eq!(first, "err\n");
        assert_eq!(text.records(&[rec(Stream::Stdout, &euro[2..])]), "€");
    }

    #[test]
    fn non_zero_exit_error_has_the_code() {
        let e = RunError::exit("/bin/sh -c exit 3", 3);
        assert_eq!(e.message, "The command '/bin/sh -c exit 3' returned a non-zero code: 3");
        assert_eq!(e.code, Some(3));
        assert!(!e.is_cancelled());
        assert!(RunError::cancelled().is_cancelled());
        assert_eq!(RunError::from(ApiError::internal("boom")).code, None);
    }

    #[test]
    fn run_step_becomes_a_runtime_spec() {
        let root = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(root.path());
        let dir = BuildDir::create(&d.config.root).unwrap();
        let run_id = "ab".repeat(32);
        let rootfs = dir.path.join("step/merged");
        let step = RunStep {
            args: vec!["/bin/sh".into(), "-c".into(), "true".into()],
            env: vec!["A=1".into()],
            user: "nobody".into(),
            cwd: String::new(),
            network: NetworkSetting::None,
            display: "/bin/sh -c true".into(),
        };
        let mounts =
            vec![BindMount { source: dir.run_dir().join("hosts"), destination: "/etc/hosts".into(), readonly: false }];
        let spec = runtime_spec(&d.config, &dir, &rootfs, &run_id, &step, NetworkMode::None, mounts.clone()).unwrap();
        assert_eq!(spec.id, run_id);
        assert_eq!(spec.state_dir, dir.run_dir());
        assert_eq!(spec.rootfs, rootfs);
        assert_eq!(spec.cgroup, d.config.cgroup_parent.join(&run_id));
        assert_eq!(spec.hostname, "abababababab");
        assert_eq!(spec.process.args, step.args);
        assert_eq!(spec.process.env, step.env);
        assert_eq!(spec.process.user, "nobody");
        assert_eq!(spec.process.cwd, "/");
        assert!(!spec.process.tty && !spec.process.stdin);
        assert_eq!(spec.mounts, mounts);
        assert_eq!(spec.network, NetworkMode::None);
        assert_eq!(spec.cleanup, Cleanup::default());
        assert_eq!(spec.log, LogLimits { max_size: 10 << 20, max_files: 5 });
        assert_eq!(spec.seccomp, tug_runtime::SeccompMode::Default);
        assert!(!spec.init);
        assert!(spec.device_filter);

        let mut config = d.config.clone();
        config.seccomp_supported = false;
        config.device_filter_supported = false;
        config.init_default = true;
        let step = RunStep { cwd: "/w".into(), ..step };
        let spec = runtime_spec(&config, &dir, &rootfs, &run_id, &step, NetworkMode::Host, vec![]).unwrap();
        assert_eq!(spec.process.cwd, "/w");
        assert_eq!(spec.seccomp, tug_runtime::SeccompMode::Unconfined);
        assert!(!spec.device_filter);
        // `--init` defaults don't apply to RUN.
        assert!(!spec.init);
    }
}
