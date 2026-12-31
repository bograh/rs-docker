//! Healthchecks: one monitor task per running container with a healthcheck, running the
//! check through the shim's exec machinery and keeping `ContainerState::health`.
//!
//! The pure core (`Settings`, `next_delay`, `apply`) follows Docker's monitor. The loop
//! (`monitor`) talks to the container, the check runner and the clock through traits, so it
//! can be driven by fakes under paused tokio time.
//!
//! Cancellation: every run's monitor gets a new value of `Container::health_run`, and does
//! nothing once that has moved on or the container is no longer `Running`. It is not keyed on
//! the restart generation, which `kill` bumps even when the signal does not end the
//! container. Both conditions are checked under the state lock before anything is written.
mod exec;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tug_api::ErrorCode;
use tug_api::container::{ContainerStatus, EventType, Health, HealthConfig, HealthLogEntry, HealthStatus};
use tug_api::duration::format_duration;
use tug_runtime::proto::{Request, Response};
use tug_runtime::spec;

pub use exec::ShimRunner;

use super::config::now_ns;
use super::{Container, STATE_FILE, StoredConfig, event_attrs, write_json_atomic};
use crate::api::streams::shim_call;
use crate::daemon::AppState;

/// Bytes of a check's output kept in the log.
pub const MAX_OUTPUT: usize = 4096;

/// How long a failed check waits for the run to end before it is recorded. The container's
/// exit kills a check in flight, and the shim may send the exec's exit before it has reaped
/// the container's init (which can only go once the exec is reaped).
pub const EXIT_GRACE: Duration = Duration::from_millis(500);

/// The effective settings, defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub argv: Vec<String>,
    pub interval: Duration,
    pub timeout: Duration,
    pub start_period: Duration,
    pub start_interval: Duration,
    pub retries: u32,
}

impl Settings {
    /// From the stored (merged) healthcheck. `None` when there is nothing to run: no
    /// healthcheck, `NONE`, or a test of an unknown type.
    pub fn of(cfg: &StoredConfig) -> Option<Settings> {
        let hc = cfg.request.healthcheck.as_ref()?;
        let argv = match hc.test.split_first() {
            Some((kind, args)) if kind == "CMD" && !args.is_empty() => args.to_vec(),
            Some((kind, args)) if kind == "CMD-SHELL" && !args.is_empty() => {
                ["/bin/sh", "-c"].into_iter().map(String::from).chain(args.iter().cloned()).collect()
            }
            _ => return None,
        };
        let or = |ns: u64, default: Duration| if ns == 0 { default } else { Duration::from_nanos(ns) };
        Some(Settings {
            argv,
            interval: or(hc.interval, HealthConfig::DEFAULT_INTERVAL),
            timeout: or(hc.timeout, HealthConfig::DEFAULT_TIMEOUT),
            start_period: or(hc.start_period, HealthConfig::DEFAULT_START_PERIOD),
            start_interval: or(hc.start_interval, HealthConfig::DEFAULT_START_INTERVAL),
            retries: if hc.retries == 0 { HealthConfig::DEFAULT_RETRIES } else { hc.retries },
        })
    }
}

/// Docker's monitor: the start interval while still starting inside the start period.
pub fn next_delay(s: &Settings, since_start: Duration, status: HealthStatus) -> Duration {
    if since_start < s.start_period && status == HealthStatus::Starting { s.start_interval } else { s.interval }
}

/// Docker's handleProbeResult. Returns the new status when it changed.
pub fn apply(h: &mut Health, s: &Settings, started_at: u64, e: HealthLogEntry) -> Option<HealthStatus> {
    let old = h.status;
    if e.exit_code == 0 {
        h.failing_streak = 0;
        h.status = HealthStatus::Healthy;
    } else {
        // Inside the start period a failure doesn't count, unless the container was already healthy.
        let in_start_period = Duration::from_nanos(e.start.saturating_sub(started_at)) < s.start_period;
        if !(h.status == HealthStatus::Starting && in_start_period) {
            h.failing_streak = h.failing_streak.saturating_add(1);
            if h.failing_streak >= s.retries {
                h.status = HealthStatus::Unhealthy;
            }
        }
    }
    h.log.push(e);
    let excess = h.log.len().saturating_sub(Health::MAX_LOG);
    h.log.drain(..excess);
    (h.status != old).then_some(h.status)
}

/// How one run of the check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    /// At most `MAX_OUTPUT` bytes of stdout and stderr, interleaved.
    Exited {
        code: i32,
        output: Vec<u8>,
    },
    TimedOut,
    Failed(String),
}

/// Runs the check.
pub trait Runner: Send + Sync + 'static {
    fn run(&self, argv: Vec<String>, timeout: Duration) -> impl Future<Output = RunOutcome> + Send;
}

/// Wall-clock time, ns since the epoch.
pub trait Clock: Send + Sync + 'static {
    fn now_ns(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ns(&self) -> u64 {
        now_ns()
    }
}

/// The container side.
pub trait Target: Send + Sync + 'static {
    /// The run's `started_at` and current status; `None` once the run is over.
    fn current(&self) -> Option<(u64, HealthStatus)>;
    /// Apply and persist a result. `None` once the run is over (nothing written), else the changed status.
    fn record(&self, e: HealthLogEntry) -> impl Future<Output = Option<Option<HealthStatus>>> + Send;
    fn emit(&self, status: HealthStatus);
    /// Whether the container is still running, as far as can be told: `false` only once it
    /// has provably exited, even if that is not recorded yet.
    fn live(&self) -> impl Future<Output = bool> + Send;
}

/// At most `MAX_OUTPUT` bytes of `b`, as text.
fn output_text(b: &[u8]) -> String {
    String::from_utf8_lossy(&b[..b.len().min(MAX_OUTPUT)]).into_owned()
}

/// One probe: stamps `start`/`end` with `clock` and maps the outcome as Docker records it.
pub async fn probe<R: Runner, C: Clock>(runner: &R, clock: &C, s: &Settings) -> HealthLogEntry {
    let start = clock.now_ns();
    let outcome = runner.run(s.argv.clone(), s.timeout).await;
    let end = clock.now_ns();
    let (exit_code, output) = match outcome {
        RunOutcome::Exited { code, output } => (code, output_text(&output)),
        RunOutcome::TimedOut => (-1, format!("Health check exceeded timeout ({})", format_duration(s.timeout))),
        RunOutcome::Failed(msg) => (-1, output_text(msg.as_bytes())),
    };
    HealthLogEntry { start, end, exit_code, output }
}

/// The monitor of one run: wait, probe, record, until the run is over. The first check comes
/// one delay after the start; the next delay starts once a probe has ended. `ended` cuts a
/// wait short; a probe runs to its end (the shim ends the exec stream when the container exits).
///
/// A failure is recorded only if the run outlives it: it waits `EXIT_GRACE` (at most one
/// interval, so short intervals are not slowed further) for `ended`, then
/// asks the target whether the container is still live. A check killed by the container's
/// exit, or refused while the shim drains after it, is no failure of the container's health.
pub async fn monitor<T: Target, R: Runner, C: Clock>(
    s: Settings,
    target: T,
    runner: R,
    clock: C,
    ended: impl Future<Output = ()> + Send,
) {
    let mut ended = std::pin::pin!(ended);
    let mut from = tokio::time::Instant::now();
    loop {
        let Some((started_at, status)) = target.current() else { return };
        let since_start = Duration::from_nanos(clock.now_ns().saturating_sub(started_at));
        tokio::select! {
            biased;
            () = &mut ended => return,
            () = tokio::time::sleep_until(from + next_delay(&s, since_start, status)) => {}
        }
        let e = probe(&runner, &clock, &s).await;
        from = tokio::time::Instant::now();
        if e.exit_code != 0 {
            tokio::select! {
                biased;
                () = &mut ended => return,
                () = tokio::time::sleep(EXIT_GRACE.min(s.interval)) => {}
            }
            if !target.live().await {
                return;
            }
        }
        match target.record(e).await {
            None => return,
            Some(Some(st)) => target.emit(st),
            Some(None) => {}
        }
    }
}

/// The container side of a run's monitor.
pub struct ContainerTarget {
    d: AppState,
    c: Arc<Container>,
    run: u64,
    settings: Settings,
}

impl Target for ContainerTarget {
    fn current(&self) -> Option<(u64, HealthStatus)> {
        if !self.c.health_run_is(self.run) {
            return None;
        }
        let st = self.c.state().state;
        if st.status != ContainerStatus::Running {
            return None;
        }
        Some((st.started_at.unwrap_or(0), st.health.map_or(HealthStatus::Starting, |h| h.status)))
    }

    async fn record(&self, e: HealthLogEntry) -> Option<Option<HealthStatus>> {
        let (c, run, s) = (self.c.clone(), self.run, self.settings.clone());
        match tokio::task::spawn_blocking(move || c.record_health(run, &s, e)).await {
            Ok(res) => res,
            Err(err) => {
                tracing::warn!("{}: recording health check: {err}", self.c.short_id());
                None
            }
        }
    }

    fn emit(&self, status: HealthStatus) {
        let c = &self.c;
        self.d.events.emit(EventType::Container, &format!("health_status: {status}"), c.id(), event_attrs(c));
    }

    /// The shim's word: exited once it has reaped the init, or once it is gone. Anything
    /// undetermined counts as live (`record` still checks the recorded state).
    async fn live(&self) -> bool {
        match shim_call(spec::socket_path(&self.c.dir), Request::State).await {
            Ok((Response::State { state }, _)) => state.exit.is_none(),
            Err(e) if e.code == ErrorCode::Conflict => false,
            Ok(_) | Err(_) => true,
        }
    }
}

/// The healthcheck side of a container. Blocking (they persist `state.json`) where noted.
impl Container {
    /// A new healthcheck run: monitors of earlier ones stop.
    pub(crate) fn new_health_run(&self) -> u64 {
        self.health_run.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
    }

    fn health_run_is(&self, run: u64) -> bool {
        self.health_run.load(Ordering::SeqCst) == run
    }

    /// Persist the state, the state lock held.
    fn write_state(&self, st: &super::StoredState) {
        if let Err(e) = write_json_atomic(&self.dir.join(STATE_FILE), st) {
            tracing::warn!("{}: persisting state: {e}", self.short_id());
        }
    }

    /// Blocking. Apply the result of a check of run `run` and persist it. `None` without
    /// writing if the run is over, else the changed status. A missing `health` (only after
    /// a reattach to state from an older tugd) counts as starting.
    pub(crate) fn record_health(&self, run: u64, s: &Settings, e: HealthLogEntry) -> Option<Option<HealthStatus>> {
        let mut st = self.lock_state();
        if !self.health_run_is(run) || st.state.status != ContainerStatus::Running {
            return None;
        }
        let started_at = st.state.started_at.unwrap_or(0);
        let changed = apply(st.state.health.get_or_insert_with(Health::starting), s, started_at, e);
        self.write_state(&st);
        Some(changed)
    }

    /// Blocking. A run reattached after a tugd restart keeps its persisted health; state
    /// from a tugd without healthchecks has none, and starts from starting.
    fn ensure_health(&self, run: u64) {
        let mut st = self.lock_state();
        if self.health_run_is(run) && st.state.status == ContainerStatus::Running && st.state.health.is_none() {
            st.state.health = Some(Health::starting());
            self.write_state(&st);
        }
    }
}

/// Start the healthcheck monitor of `c`'s current run, if it has a healthcheck. Called for
/// every start and every reattach.
pub(crate) fn spawn(d: &AppState, c: &Arc<Container>) {
    let Some(settings) = Settings::of(&c.config) else {
        if let Some(hc) = &c.config.request.healthcheck
            && !matches!(hc.test.first().map(String::as_str), None | Some("NONE"))
        {
            tracing::warn!(
                "{}: ignoring healthcheck {:?}: want NONE, or CMD or CMD-SHELL with a command",
                c.short_id(),
                hc.test
            );
        }
        return;
    };
    let run = c.new_health_run();
    let mut exit = c.subscribe_exit();
    let runner = ShimRunner { sock: spec::socket_path(&c.dir) };
    let target = ContainerTarget { d: d.clone(), c: c.clone(), run, settings: settings.clone() };
    let c = c.clone();
    tokio::spawn(async move {
        let c2 = c.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || c2.ensure_health(run)).await {
            tracing::warn!("{}: initialising health: {e}", c.short_id());
        }
        // A dropped sender counts as ended too.
        let ended = async move {
            let _ = exit.changed().await;
        };
        monitor(settings, target, runner, SystemClock, ended).await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::tests::stored;
    use crate::container::{ContainerStore, StoredState};
    use crate::daemon::Daemon;
    use HealthStatus::{Healthy, Starting, Unhealthy};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use tokio::time::Instant;

    const S: u64 = 1_000_000_000;

    fn settings(retries: u32, start_period: Duration) -> Settings {
        Settings {
            argv: vec!["true".into()],
            interval: Duration::from_secs(30),
            timeout: Duration::from_secs(30),
            start_period,
            start_interval: Duration::from_secs(5),
            retries,
        }
    }

    fn entry(start: u64, exit_code: i32) -> HealthLogEntry {
        HealthLogEntry { start, end: start + 1, exit_code, output: String::new() }
    }

    fn health(status: HealthStatus, failing_streak: u32) -> Health {
        Health { status, failing_streak, log: Vec::new() }
    }

    #[test]
    fn apply_table() {
        let s = settings(3, Duration::from_secs(60));
        let (inside, after) = (10 * S, 61 * S);
        // (status, streak, start, exit code, want status, want streak, want return)
        let cases = [
            (Starting, 0, inside, 0, Healthy, 0, Some(Healthy)),
            (Unhealthy, 5, after, 0, Healthy, 0, Some(Healthy)),
            (Healthy, 0, after, 0, Healthy, 0, None),
            // Failures inside the start period while starting don't count.
            (Starting, 0, inside, 1, Starting, 0, None),
            (Starting, 2, inside, 1, Starting, 2, None),
            // ... unless it was healthy already.
            (Healthy, 0, inside, 1, Healthy, 1, None),
            (Healthy, 2, inside, 1, Unhealthy, 3, Some(Unhealthy)),
            // After it they count, and turn unhealthy at exactly `retries`.
            (Starting, 0, after, 1, Starting, 1, None),
            (Starting, 1, after, 1, Starting, 2, None),
            (Starting, 2, after, 1, Unhealthy, 3, Some(Unhealthy)),
            (Healthy, 2, after, -1, Unhealthy, 3, Some(Unhealthy)),
            // Unhealthy stays unhealthy and keeps counting.
            (Unhealthy, 3, after, 1, Unhealthy, 4, None),
            (Unhealthy, u32::MAX, after, 1, Unhealthy, u32::MAX, None),
        ];
        for (i, (status, streak, start, code, want, want_streak, want_ret)) in cases.into_iter().enumerate() {
            let mut h = health(status, streak);
            let ret = apply(&mut h, &s, 0, entry(start, code));
            assert_eq!((h.status, h.failing_streak, ret), (want, want_streak, want_ret), "case {i}");
            assert_eq!(h.log, vec![entry(start, code)], "case {i}");
        }
    }

    #[test]
    fn apply_counts_the_start_period_from_started_at() {
        let s = settings(1, Duration::from_secs(60));
        let mut h = Health::starting();
        assert_eq!(apply(&mut h, &s, 100 * S, entry(150 * S, 1)), None);
        assert_eq!(apply(&mut h, &s, 100 * S, entry(160 * S, 1)), Some(Unhealthy));
    }

    #[test]
    fn apply_keeps_the_last_five_entries() {
        let s = settings(3, Duration::ZERO);
        let mut h = Health::starting();
        for i in 0..8 {
            apply(&mut h, &s, 0, entry(i, 0));
        }
        assert_eq!(h.log.iter().map(|e| e.start).collect::<Vec<_>>(), vec![3, 4, 5, 6, 7]);
    }

    #[test]
    fn next_delay_uses_the_start_interval_only_while_starting() {
        let s = settings(3, Duration::from_secs(60));
        let (i, si) = (s.interval, s.start_interval);
        assert_eq!(next_delay(&s, Duration::from_secs(10), Starting), si);
        assert_eq!(next_delay(&s, Duration::from_secs(10), Healthy), i);
        assert_eq!(next_delay(&s, Duration::from_secs(10), Unhealthy), i);
        assert_eq!(next_delay(&s, Duration::from_secs(60), Starting), i);
        assert_eq!(next_delay(&s, Duration::from_secs(61), Healthy), i);
        let s = settings(3, Duration::ZERO);
        assert_eq!(next_delay(&s, Duration::ZERO, Starting), i);
    }

    fn cfg_with(test: &[&str]) -> StoredConfig {
        let mut cfg = stored(&"a".repeat(64), "web");
        cfg.request.healthcheck =
            Some(HealthConfig { test: test.iter().map(|s| s.to_string()).collect(), ..Default::default() });
        cfg
    }

    #[test]
    fn settings_of_applies_defaults_and_builds_argv() {
        let s = Settings::of(&cfg_with(&["CMD", "curl", "-f", "x"])).unwrap();
        assert_eq!(
            s,
            Settings {
                argv: vec!["curl".into(), "-f".into(), "x".into()],
                interval: Duration::from_secs(30),
                timeout: Duration::from_secs(30),
                start_period: Duration::ZERO,
                start_interval: Duration::from_secs(5),
                retries: 3,
            }
        );
        let s = Settings::of(&cfg_with(&["CMD-SHELL", "curl -f x || exit 1"])).unwrap();
        assert_eq!(s.argv, vec!["/bin/sh", "-c", "curl -f x || exit 1"]);

        let mut cfg = cfg_with(&["CMD", "true"]);
        cfg.request.healthcheck = Some(HealthConfig {
            test: vec!["CMD".into(), "true".into()],
            interval: S,
            timeout: 2 * S,
            start_period: 3 * S,
            start_interval: 4 * S,
            retries: 7,
        });
        let s = Settings::of(&cfg).unwrap();
        assert_eq!(
            (s.interval, s.timeout, s.start_period, s.start_interval, s.retries),
            (Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(3), Duration::from_secs(4), 7)
        );

        for test in [&["NONE"][..], &[], &["CMD"], &["CMD-SHELL"], &["WHAT", "x"]] {
            assert_eq!(Settings::of(&cfg_with(test)), None, "{test:?}");
        }
        assert_eq!(Settings::of(&stored(&"a".repeat(64), "web")), None);
    }

    /// A runner that answers from a script (then exits 0), taking `took` per run, and
    /// records when each run started.
    #[derive(Clone)]
    struct FakeRunner {
        script: Arc<Mutex<VecDeque<RunOutcome>>>,
        calls: Arc<Mutex<Vec<Duration>>>,
        t0: Instant,
        took: Duration,
    }

    impl FakeRunner {
        fn new(script: Vec<RunOutcome>, took: Duration) -> Self {
            Self { script: Arc::new(Mutex::new(script.into())), calls: Arc::default(), t0: Instant::now(), took }
        }

        fn calls(&self) -> Vec<Duration> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Runner for FakeRunner {
        async fn run(&self, _argv: Vec<String>, _timeout: Duration) -> RunOutcome {
            self.calls.lock().unwrap().push(self.t0.elapsed());
            let outcome = self.script.lock().unwrap().pop_front();
            tokio::time::sleep(self.took).await;
            outcome.unwrap_or(RunOutcome::Exited { code: 0, output: Vec::new() })
        }
    }

    /// `base` plus the (paused) tokio time elapsed since creation.
    struct FakeClock {
        base: u64,
        t0: Instant,
    }

    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.base + self.t0.elapsed().as_nanos() as u64
        }
    }

    const BASE: u64 = 1_000 * S;

    /// A container that accepts `records` results, then reports its run over. `live` is what
    /// the shim would say.
    #[derive(Clone)]
    struct FakeTarget {
        health: Arc<Mutex<Health>>,
        records: Arc<AtomicUsize>,
        emitted: Arc<Mutex<Vec<HealthStatus>>>,
        settings: Settings,
        live: Arc<std::sync::atomic::AtomicBool>,
    }

    impl FakeTarget {
        fn new(settings: &Settings, records: usize) -> Self {
            Self {
                health: Arc::new(Mutex::new(Health::starting())),
                records: Arc::new(AtomicUsize::new(records)),
                emitted: Arc::default(),
                settings: settings.clone(),
                live: Arc::new(true.into()),
            }
        }

        fn emitted(&self) -> Vec<HealthStatus> {
            self.emitted.lock().unwrap().clone()
        }
    }

    impl Target for FakeTarget {
        fn current(&self) -> Option<(u64, HealthStatus)> {
            Some((BASE, self.health.lock().unwrap().status))
        }

        async fn record(&self, e: HealthLogEntry) -> Option<Option<HealthStatus>> {
            let left = self.records.load(Ordering::SeqCst).checked_sub(1)?;
            self.records.store(left, Ordering::SeqCst);
            Some(apply(&mut self.health.lock().unwrap(), &self.settings, BASE, e))
        }

        fn emit(&self, status: HealthStatus) {
            self.emitted.lock().unwrap().push(status);
        }

        async fn live(&self) -> bool {
            self.live.load(Ordering::SeqCst)
        }
    }

    fn fail() -> RunOutcome {
        RunOutcome::Exited { code: 1, output: b"nope".to_vec() }
    }

    fn ok() -> RunOutcome {
        RunOutcome::Exited { code: 0, output: Vec::new() }
    }

    fn secs(s: &[f64]) -> Vec<Duration> {
        s.iter().map(|&s| Duration::from_secs_f64(s)).collect()
    }

    async fn run_monitor(
        s: &Settings,
        target: &FakeTarget,
        runner: &FakeRunner,
        ended: impl Future<Output = ()> + Send,
    ) {
        let clock = FakeClock { base: BASE, t0: Instant::now() };
        monitor(s.clone(), target.clone(), runner.clone(), clock, ended).await;
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_turns_unhealthy_at_retries_then_healthy() {
        let mut s = settings(2, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        let target = FakeTarget::new(&s, 3);
        let runner = FakeRunner::new(vec![fail(), fail(), ok()], Duration::from_millis(250));
        run_monitor(&s, &target, &runner, std::future::pending()).await;
        // Each delay starts when the previous probe ended; the fourth record ends the run.
        assert_eq!(runner.calls(), secs(&[1.0, 2.25, 3.5, 4.75]));
        assert_eq!(target.emitted(), vec![Unhealthy, Healthy]);
        let h = target.health.lock().unwrap().clone();
        assert_eq!((h.status, h.failing_streak, h.log.len()), (Healthy, 0, 3));
        assert_eq!(h.log[0].start, BASE + S);
        assert_eq!(h.log[0].end, BASE + S + S / 4);
        assert_eq!(h.log[0].output, "nope");
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_uses_the_start_interval_while_starting() {
        let s = settings(3, Duration::from_secs(60));
        let target = FakeTarget::new(&s, 4);
        let runner = FakeRunner::new(vec![fail(), fail(), ok(), ok()], Duration::ZERO);
        run_monitor(&s, &target, &runner, std::future::pending()).await;
        assert_eq!(runner.calls(), secs(&[5.0, 10.0, 15.0, 45.0, 75.0]));
        assert_eq!(target.emitted(), vec![Healthy]);
        assert_eq!(target.health.lock().unwrap().failing_streak, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_stops_when_ended_during_the_wait() {
        let s = settings(3, Duration::ZERO);
        let target = FakeTarget::new(&s, 10);
        let runner = FakeRunner::new(vec![], Duration::ZERO);
        let t0 = Instant::now();
        run_monitor(&s, &target, &runner, tokio::time::sleep(Duration::from_secs(10))).await;
        assert_eq!(t0.elapsed(), Duration::from_secs(10));
        assert!(runner.calls().is_empty());
        assert!(target.health.lock().unwrap().log.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_finishes_a_probe_running_when_ended() {
        let mut s = settings(3, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        let target = FakeTarget::new(&s, 10);
        let runner = FakeRunner::new(vec![], Duration::from_millis(500));
        run_monitor(&s, &target, &runner, tokio::time::sleep(Duration::from_millis(1200))).await;
        assert_eq!(runner.calls(), secs(&[1.0]));
        assert_eq!(target.health.lock().unwrap().log.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_stops_when_record_says_the_run_is_over() {
        let mut s = settings(3, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        let target = FakeTarget::new(&s, 0);
        let runner = FakeRunner::new(vec![], Duration::ZERO);
        run_monitor(&s, &target, &runner, std::future::pending()).await;
        assert_eq!(runner.calls(), secs(&[1.0]));
        assert!(target.health.lock().unwrap().log.is_empty());
        assert!(target.emitted().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_the_run_does_not_outlive_is_not_recorded() {
        let mut s = settings(1, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        s.timeout = Duration::from_secs(5);
        let target = FakeTarget::new(&s, 10);
        // The check is killed by the container's exit: the target still says running when
        // the exec's exit arrives, and the run ends just after.
        let runner =
            FakeRunner::new(vec![RunOutcome::Exited { code: 137, output: Vec::new() }], Duration::from_secs(1));
        let ended = tokio::time::sleep(Duration::from_millis(2100));
        let t0 = Instant::now();
        run_monitor(&s, &target, &runner, ended).await;
        assert_eq!(t0.elapsed(), Duration::from_millis(2100));
        assert_eq!(runner.calls(), secs(&[1.0]));
        assert!(target.health.lock().unwrap().log.is_empty());
        assert!(target.emitted().is_empty());
        assert_eq!(target.records.load(Ordering::SeqCst), 10, "nothing recorded");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_after_the_shim_saw_the_exit_is_not_recorded() {
        let mut s = settings(1, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        let target = FakeTarget::new(&s, 10);
        target.live.store(false, Ordering::SeqCst);
        let runner = FakeRunner::new(vec![RunOutcome::Failed("container is not running".into())], Duration::ZERO);
        run_monitor(&s, &target, &runner, std::future::pending()).await;
        assert_eq!(runner.calls(), secs(&[1.0]));
        assert!(target.health.lock().unwrap().log.is_empty());
        assert!(target.emitted().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_is_recorded_without_asking() {
        let mut s = settings(1, Duration::ZERO);
        s.interval = Duration::from_secs(1);
        let target = FakeTarget::new(&s, 1);
        target.live.store(false, Ordering::SeqCst);
        let runner = FakeRunner::new(vec![ok()], Duration::ZERO);
        run_monitor(&s, &target, &runner, std::future::pending()).await;
        assert_eq!(target.health.lock().unwrap().log.len(), 1);
        assert_eq!(target.emitted(), vec![Healthy]);
    }

    struct OneShot(RunOutcome);

    impl Runner for OneShot {
        async fn run(&self, _argv: Vec<String>, _timeout: Duration) -> RunOutcome {
            self.0.clone()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn probe_maps_outcomes() {
        let mut s = settings(3, Duration::ZERO);
        s.timeout = Duration::from_millis(500);
        let clock = FakeClock { base: BASE, t0: Instant::now() };

        let mut output = vec![b'x'; MAX_OUTPUT - 1];
        output.extend_from_slice("é and more".as_bytes());
        let e = probe(&OneShot(RunOutcome::Exited { code: 3, output }), &clock, &s).await;
        assert_eq!((e.start, e.end, e.exit_code), (BASE, BASE, 3));
        // The cut goes through the `é`: its first byte becomes a replacement character.
        assert_eq!(e.output, format!("{}\u{FFFD}", "x".repeat(MAX_OUTPUT - 1)));

        let e = probe(&OneShot(RunOutcome::TimedOut), &clock, &s).await;
        assert_eq!((e.exit_code, e.output.as_str()), (-1, "Health check exceeded timeout (500ms)"));

        let e = probe(&OneShot(RunOutcome::Failed("container is not running".into())), &clock, &s).await;
        assert_eq!((e.exit_code, e.output.as_str()), (-1, "container is not running"));
        let e = probe(&OneShot(RunOutcome::Failed("y".repeat(5000))), &clock, &s).await;
        assert_eq!(e.output.len(), MAX_OUTPUT);

        // Times come from the clock, around the run.
        let runner = FakeRunner::new(vec![], Duration::from_millis(300));
        tokio::time::advance(Duration::from_secs(2)).await;
        let e = probe(&runner, &clock, &s).await;
        assert_eq!((e.start, e.end), (BASE + 2 * S, BASE + 2 * S + 300_000_000));
    }

    fn container(store: &ContainerStore) -> Arc<Container> {
        let id = "a".repeat(64);
        std::fs::create_dir_all(store.dir_of(&id)).unwrap();
        let c = store.insert(cfg_with(&["CMD", "true"])).unwrap();
        c.update_state(|s| {
            s.state.status = ContainerStatus::Running;
            s.state.started_at = Some(BASE);
            s.state.health = Some(Health::starting());
        })
        .unwrap();
        c
    }

    fn on_disk(c: &Container) -> StoredState {
        super::super::read_json(&c.dir.join(STATE_FILE)).unwrap()
    }

    #[test]
    fn record_health_writes_only_for_the_current_running_run() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContainerStore::load(dir.path()).unwrap();
        let c = container(&store);
        let s = Settings::of(&c.config).unwrap();
        let run = c.new_health_run();

        assert_eq!(c.record_health(run.wrapping_sub(1), &s, entry(BASE, 0)), None, "stale run");
        assert_eq!(on_disk(&c).state.health, Some(Health::starting()));

        assert_eq!(c.record_health(run, &s, entry(BASE + S, 0)), Some(Some(Healthy)));
        assert_eq!(c.record_health(run, &s, entry(BASE + 2 * S, 0)), Some(None));
        let h = on_disk(&c).state.health.unwrap();
        assert_eq!((h.status, h.log.len()), (Healthy, 2));
        assert_eq!(c.state().state.health, Some(h.clone()));

        // A new start's run makes the old one stale.
        c.new_health_run();
        assert_eq!(c.record_health(run, &s, entry(BASE + 3 * S, 1)), None);
        let run = c.new_health_run();
        c.update_state(|s| s.state.status = ContainerStatus::Exited).unwrap();
        assert_eq!(c.record_health(run, &s, entry(BASE + 3 * S, 1)), None, "not running");
        assert_eq!(on_disk(&c).state.health, Some(h));
    }

    #[test]
    fn missing_health_starts_from_starting() {
        let dir = tempfile::tempdir().unwrap();
        let store = ContainerStore::load(dir.path()).unwrap();
        let c = container(&store);
        c.update_state(|s| s.state.health = None).unwrap();
        let s = Settings::of(&c.config).unwrap();
        let run = c.new_health_run();
        c.ensure_health(run.wrapping_add(1));
        assert_eq!(on_disk(&c).state.health, None, "stale run");
        c.ensure_health(run);
        assert_eq!(on_disk(&c).state.health, Some(Health::starting()));

        c.update_state(|s| s.state.health = None).unwrap();
        assert_eq!(c.record_health(run, &s, entry(BASE, 1)), Some(None));
        let h = on_disk(&c).state.health.unwrap();
        assert_eq!((h.status, h.failing_streak), (Starting, 1));
    }

    #[tokio::test]
    async fn container_target_records_and_emits() {
        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(dir.path());
        let c = container(&d.containers);
        let settings = Settings::of(&c.config).unwrap();
        let run = c.new_health_run();
        let target = ContainerTarget { d: d.clone(), c: c.clone(), run, settings };
        let mut events = d.events.subscribe();

        assert_eq!(target.current(), Some((BASE, Starting)));
        assert_eq!(target.record(entry(BASE + S, 0)).await, Some(Some(Healthy)));
        assert_eq!(target.current(), Some((BASE, Healthy)));
        assert_eq!(on_disk(&c).state.health.unwrap().status, Healthy);
        target.emit(Healthy);
        let ev = events.try_recv().unwrap();
        assert_eq!(
            (ev.r#type, ev.action.as_str(), ev.id.as_str()),
            (EventType::Container, "health_status: healthy", c.id())
        );
        assert_eq!(ev.attrs.get("name").map(String::as_str), Some("web"));

        c.new_health_run();
        assert_eq!(target.current(), None, "stale run");
        assert_eq!(target.record(entry(BASE + 2 * S, 1)).await, None);
    }

    #[tokio::test]
    async fn container_target_live_asks_the_shim() {
        use crate::api::streams::tests::fake_shim;
        use tug_runtime::proto::{ExitStatus, ShimState};

        let dir = tempfile::tempdir().unwrap();
        let d = Daemon::for_tests(dir.path());
        let c = container(&d.containers);
        let settings = Settings::of(&c.config).unwrap();
        let target = ContainerTarget { d: d.clone(), c: c.clone(), run: c.new_health_run(), settings };
        assert!(!target.live().await, "no shim");

        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let exited2 = exited.clone();
        fake_shim(&spec::socket_path(&c.dir), move |req| {
            assert_eq!(req, &Request::State);
            let exit = exited2.load(Ordering::SeqCst).then(|| ExitStatus::new(137, Some(9), false, BASE));
            (Response::State { state: ShimState { shim_pid: 1, pid: 2, started_at: BASE, exit } }, vec![])
        });
        assert!(target.live().await, "running");
        exited.store(true, Ordering::SeqCst);
        assert!(!target.live().await, "exited, not yet recorded");
    }
}
