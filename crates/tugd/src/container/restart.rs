//! Restart policies: whether an ended run is followed by an automatic start, the backoff
//! between attempts, and the per-container generation that makes cancelling a scheduled
//! restart race-free.
//!
//! Every manual action (start, stop, kill, rm) and every start bumps the generation. A run's
//! monitor and a scheduled restart remember the generation they belong to and do nothing
//! once it has moved on, so a stale restart can never start a container that was stopped,
//! removed or started by hand in the meantime.
//!
//! Locking: `Container::restart` (a std mutex) is taken before the state mutex, never after,
//! and only on blocking threads, since it is held across the `state.json` write. Every change
//! to or from `Restarting` is made under `Container::lock` as well.
use std::time::Duration;

use tug_api::container::{ContainerState, ContainerStatus, RestartPolicy, RestartPolicyName};

use tug_api::ApiError;

use super::Container;
use super::config::now_ns;
use super::lifecycle::LOST_EXIT_CODE;

/// How a run ended, as far as the policy cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    pub code: i32,
    /// The shim was lost: counts as a failure.
    pub dead: bool,
}

impl Exit {
    /// The last exit recorded in `st`.
    pub fn of(st: &ContainerState) -> Self {
        Self { code: st.exit_code.unwrap_or(LOST_EXIT_CODE), dead: st.status == ContainerStatus::Dead }
    }
}

/// Whether a run that ended with `exit` is followed by an automatic start.
pub fn should_restart(p: &RestartPolicy, exit: Exit, manually_stopped: bool, restart_count: u32) -> bool {
    if manually_stopped {
        return false;
    }
    match p.name {
        RestartPolicyName::No => false,
        RestartPolicyName::Always | RestartPolicyName::UnlessStopped => true,
        RestartPolicyName::OnFailure => {
            (exit.code != 0 || exit.dead) && (p.maximum_retry_count == 0 || restart_count < p.maximum_retry_count)
        }
    }
}

/// Docker's rules for a container found stopped at daemon startup: `always` starts even when
/// it was stopped by hand.
pub fn start_at_boot(p: &RestartPolicy, exit: Exit, manually_stopped: bool, restart_count: u32) -> bool {
    match p.name {
        RestartPolicyName::Always => true,
        RestartPolicyName::UnlessStopped => !manually_stopped,
        RestartPolicyName::OnFailure => should_restart(p, exit, manually_stopped, restart_count),
        RestartPolicyName::No => false,
    }
}

/// The delay between automatic restarts, per container and in memory only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backoff {
    /// The last delay handed out; zero when fresh.
    delay: Duration,
}

impl Backoff {
    pub const FIRST: Duration = Duration::from_millis(100);
    pub const MAX: Duration = Duration::from_secs(60);
    pub const STABLE: Duration = Duration::from_secs(10);

    /// The delay before the next restart, given how long the last run lasted. A run of at
    /// least STABLE resets the delay to FIRST; otherwise it doubles, capped at MAX.
    pub fn next(&mut self, ran_for: Duration) -> Duration {
        self.delay = if ran_for >= Self::STABLE || self.delay.is_zero() {
            Self::FIRST
        } else {
            self.delay.saturating_mul(2).min(Self::MAX)
        };
        self.delay
    }

    pub fn reset(&mut self) {
        self.delay = Duration::ZERO;
    }
}

/// The in-memory restart bookkeeping of a container.
#[derive(Debug, Default)]
pub struct RestartCtl {
    pub generation: u64,
    pub backoff: Backoff,
}

impl RestartCtl {
    fn bump(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }
}

/// Whether a restart scheduled at generation `scheduled` may still go ahead: the container is
/// still registered, still `Restarting`, and nothing has happened to it since.
pub fn restart_due(scheduled: u64, current: u64, registered: bool, status: ContainerStatus) -> bool {
    registered && scheduled == current && status == ContainerStatus::Restarting
}

/// Whether the end of the run of generation `run` may be followed by a restart decision: the
/// container is still registered, has ended, and nothing has happened to it since.
pub fn decision_due(run: u64, current: u64, registered: bool, status: ContainerStatus) -> bool {
    registered && run == current && matches!(status, ContainerStatus::Exited | ContainerStatus::Dead)
}

/// The container's policy; none means `no`.
pub fn policy(c: &Container) -> RestartPolicy {
    c.config.request.restart_policy.unwrap_or_default()
}

/// The container operations below block (they persist `state.json`): call them from
/// blocking threads only.
impl Container {
    fn persist(&self, f: impl FnOnce(&mut ContainerState)) {
        if let Err(e) = self.update_state(|s| f(&mut s.state)) {
            tracing::warn!("{}: persisting state: {e}", self.short_id());
        }
    }

    /// Start of a run, `lock` held: a new generation. A manual (or startup) start also resets
    /// the backoff, the restart count and the manual-stop flag.
    pub(crate) fn begin_start(&self, reset: bool) -> u64 {
        let mut ctl = self.restart_ctl();
        if reset {
            ctl.backoff.reset();
            let st = self.state().state;
            if st.restart_count != 0 || st.manually_stopped {
                self.persist(|s| {
                    s.restart_count = 0;
                    s.manually_stopped = false;
                });
            }
        }
        ctl.bump()
    }

    /// After the run of generation `run` ended (or an automatic start failed), `lock` held:
    /// apply the policy. When it says restart, the status becomes `Restarting` and the delay
    /// before the start is returned.
    pub(crate) fn plan_restart(&self, run: u64, registered: bool, ran_for: Duration) -> Option<Duration> {
        let mut ctl = self.restart_ctl();
        let st = self.state().state;
        if !decision_due(run, ctl.generation, registered, st.status)
            || !should_restart(&policy(self), Exit::of(&st), st.manually_stopped, st.restart_count)
        {
            return None;
        }
        let delay = ctl.backoff.next(ran_for);
        self.persist(|s| s.status = ContainerStatus::Restarting);
        Some(delay)
    }

    /// The scheduled restart of generation `scheduled`, `lock` held: if it is still due,
    /// count it and return true; the caller then starts the container.
    pub(crate) fn claim_restart(&self, scheduled: u64, registered: bool) -> bool {
        let ctl = self.restart_ctl();
        if !restart_due(scheduled, ctl.generation, registered, self.state().state.status) {
            return false;
        }
        self.persist(|s| s.restart_count = s.restart_count.saturating_add(1));
        true
    }

    /// The start at daemon startup decided at generation `seen`, `lock` held. A container
    /// left `Restarting` that is not to start becomes `Exited`. True when it is to start.
    pub(crate) fn claim_boot_start(&self, seen: u64, registered: bool, start: bool) -> bool {
        let ctl = self.restart_ctl();
        let status = self.state().state.status;
        if !registered || seen != ctl.generation {
            return false;
        }
        if status == ContainerStatus::Restarting && !start {
            self.persist(|s| s.status = ContainerStatus::Exited);
        }
        start && matches!(status, ContainerStatus::Exited | ContainerStatus::Dead | ContainerStatus::Restarting)
    }

    /// `stop`, `lock` held, before it signals: unless the container was never started, a new
    /// generation (cancelling a scheduled restart and any decision still pending for an exit)
    /// and the manual-stop flag. A `Restarting` container becomes `Exited`, keeping its last
    /// exit. Returns the status found.
    pub(crate) fn mark_for_stop(&self) -> ContainerStatus {
        let mut ctl = self.restart_ctl();
        let st = self.state().state;
        if st.status == ContainerStatus::Created {
            return st.status;
        }
        ctl.bump();
        if st.status == ContainerStatus::Restarting || !st.manually_stopped {
            self.persist(|s| {
                s.manually_stopped = true;
                if s.status == ContainerStatus::Restarting {
                    s.status = ContainerStatus::Exited;
                }
            });
        }
        st.status
    }

    /// `kill`, before it signals (`lock` not needed): a running or restarting container gets
    /// a new generation and the manual-stop flag. Returns the status found.
    pub(crate) fn mark_for_kill(&self) -> ContainerStatus {
        let mut ctl = self.restart_ctl();
        let st = self.state().state;
        if matches!(st.status, ContainerStatus::Running | ContainerStatus::Restarting) {
            ctl.bump();
            if !st.manually_stopped {
                self.persist(|s| s.manually_stopped = true);
            }
        }
        st.status
    }

    /// A failed start, `lock` held: an `Exited` exit (a `Dead` one stays `Dead`) with the
    /// error's exit code (125 by default) and message. Wakes waiters.
    pub(crate) fn record_failed_start(&self, e: &ApiError) {
        let res = self.update_state(|s| {
            if s.state.status != ContainerStatus::Dead {
                s.state.status = ContainerStatus::Exited;
            }
            s.state.pid = None;
            s.state.finished_at = Some(now_ns());
            s.state.exit_code = Some(e.exit_code.unwrap_or(125));
            s.state.signal = None;
            s.state.oom_killed = false;
            s.state.error = Some(e.message.clone());
            s.shim_pid = None;
        });
        if let Err(err) = res {
            tracing::warn!("{}: persisting state: {err}", self.short_id());
        }
        self.notify_exit();
    }

    /// `lock` held: a new generation, and a `Restarting` container becomes `Exited` (with the
    /// manual-stop flag if `manual`). True if it was `Restarting`.
    pub(crate) fn cancel_restart(&self, manual: bool) -> bool {
        let mut ctl = self.restart_ctl();
        ctl.bump();
        if self.state().state.status != ContainerStatus::Restarting {
            return false;
        }
        self.persist(|s| {
            s.status = ContainerStatus::Exited;
            s.manually_stopped |= manual;
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::ContainerStore;
    use crate::container::tests::stored;
    use std::sync::Arc;
    use tug_api::container::RestartPolicyName::{Always, No, OnFailure, UnlessStopped};

    fn p(name: RestartPolicyName, max: u32) -> RestartPolicy {
        RestartPolicy { name, maximum_retry_count: max }
    }

    const OK: Exit = Exit { code: 0, dead: false };
    const FAIL: Exit = Exit { code: 3, dead: false };
    const LOST: Exit = Exit { code: 0, dead: true };

    #[test]
    fn should_restart_table() {
        // (policy, exit, manually_stopped, restart_count, want)
        let cases = [
            (p(No, 0), OK, false, 0, false),
            (p(No, 0), FAIL, false, 0, false),
            (p(No, 0), LOST, false, 0, false),
            (p(Always, 0), OK, false, 0, true),
            (p(Always, 0), FAIL, false, 99, true),
            (p(Always, 0), OK, true, 0, false),
            (p(UnlessStopped, 0), OK, false, 0, true),
            (p(UnlessStopped, 0), FAIL, false, 7, true),
            (p(UnlessStopped, 0), FAIL, true, 0, false),
            (p(OnFailure, 0), OK, false, 0, false),
            (p(OnFailure, 0), FAIL, false, 0, true),
            (p(OnFailure, 0), LOST, false, 0, true),
            (p(OnFailure, 0), FAIL, false, 1000, true),
            (p(OnFailure, 0), FAIL, true, 0, false),
            (p(OnFailure, 2), FAIL, false, 0, true),
            (p(OnFailure, 2), FAIL, false, 1, true),
            (p(OnFailure, 2), FAIL, false, 2, false),
            (p(OnFailure, 2), LOST, false, 3, false),
            (p(OnFailure, 2), OK, false, 0, false),
            (p(OnFailure, 1), Exit { code: -1, dead: false }, false, 0, true),
        ];
        for (i, (policy, exit, manual, count, want)) in cases.into_iter().enumerate() {
            assert_eq!(
                should_restart(&policy, exit, manual, count),
                want,
                "case {i}: {policy:?} {exit:?} {manual} {count}"
            );
        }
    }

    #[test]
    fn start_at_boot_table() {
        let cases = [
            (p(No, 0), FAIL, false, 0, false),
            (p(Always, 0), OK, false, 0, true),
            (p(Always, 0), OK, true, 0, true),
            (p(UnlessStopped, 0), OK, false, 0, true),
            (p(UnlessStopped, 0), LOST, true, 0, false),
            (p(OnFailure, 0), OK, false, 0, false),
            (p(OnFailure, 0), LOST, false, 0, true),
            (p(OnFailure, 0), FAIL, true, 0, false),
            (p(OnFailure, 3), FAIL, false, 3, false),
            (p(OnFailure, 3), FAIL, false, 2, true),
        ];
        for (i, (policy, exit, manual, count, want)) in cases.into_iter().enumerate() {
            assert_eq!(start_at_boot(&policy, exit, manual, count), want, "case {i}");
        }
    }

    #[test]
    fn exit_of_state() {
        let mut st = crate::container::StoredState::default().state;
        st.status = ContainerStatus::Dead;
        assert_eq!(Exit::of(&st), Exit { code: LOST_EXIT_CODE, dead: true });
        st.status = ContainerStatus::Exited;
        st.exit_code = Some(0);
        assert_eq!(Exit::of(&st), OK);
    }

    #[test]
    fn backoff_doubles_caps_and_resets() {
        let short = Duration::from_millis(5);
        let mut b = Backoff::default();
        let delays: Vec<Duration> = (0..12).map(|_| b.next(short)).collect();
        assert_eq!(delays[0], Backoff::FIRST);
        assert_eq!(delays[1], Duration::from_millis(200));
        assert_eq!(delays[2], Duration::from_millis(400));
        assert_eq!(delays[9], Duration::from_millis(51_200));
        assert_eq!(delays[10], Backoff::MAX);
        assert_eq!(delays[11], Backoff::MAX);
        // A stable run resets it.
        assert_eq!(b.next(Backoff::STABLE), Backoff::FIRST);
        assert_eq!(b.next(Backoff::STABLE - short), Duration::from_millis(200));
        assert_eq!(b.next(Duration::from_secs(3600)), Backoff::FIRST);
        b.next(short);
        b.reset();
        assert_eq!(b.next(short), Backoff::FIRST);
    }

    #[test]
    fn stale_generations_are_not_due() {
        use ContainerStatus::*;
        assert!(restart_due(4, 4, true, Restarting));
        assert!(!restart_due(4, 5, true, Restarting), "a manual action came in between");
        assert!(!restart_due(4, 4, false, Restarting), "removed");
        for s in [Created, Running, Exited, Dead] {
            assert!(!restart_due(4, 4, true, s), "{s:?}");
        }
        assert!(decision_due(2, 2, true, Exited));
        assert!(decision_due(2, 2, true, Dead));
        assert!(!decision_due(2, 3, true, Exited));
        assert!(!decision_due(2, 2, false, Exited));
        assert!(!decision_due(2, 2, true, Running), "started again meanwhile");
        assert!(!decision_due(2, 2, true, Restarting));
    }

    fn container(policy: RestartPolicyName) -> (tempfile::TempDir, Arc<Container>) {
        let dir = tempfile::tempdir().unwrap();
        let store = ContainerStore::load(dir.path()).unwrap();
        let id = "a".repeat(64);
        std::fs::create_dir_all(store.dir_of(&id)).unwrap();
        let mut cfg = stored(&id, "web");
        cfg.request.restart_policy = Some(p(policy, 0));
        let c = store.insert(cfg).unwrap();
        c.update_state(|s| {
            s.state.status = ContainerStatus::Exited;
            s.state.exit_code = Some(1);
        })
        .unwrap();
        (dir, c)
    }

    #[test]
    fn scheduled_restart_goes_ahead_once() {
        let (_dir, c) = container(Always);
        let run = c.begin_start(true);
        c.update_state(|s| s.state.status = ContainerStatus::Exited).unwrap();
        assert_eq!(c.plan_restart(run, true, Duration::ZERO), Some(Backoff::FIRST));
        assert_eq!(c.state().state.status, ContainerStatus::Restarting);
        // A second decision for the same run finds it no longer ended.
        assert_eq!(c.plan_restart(run, true, Duration::ZERO), None);
        assert!(c.claim_restart(run, true));
        assert_eq!(c.state().state.restart_count, 1);
        // The start bumps the generation: the same schedule is stale now.
        let next = c.begin_start(false);
        assert_ne!(next, run);
        assert!(!c.claim_restart(run, true));
        // An automatic start keeps the count; a manual one resets it and the flag.
        assert_eq!(c.state().state.restart_count, 1);
        c.update_state(|s| s.state.manually_stopped = true).unwrap();
        c.begin_start(true);
        let st = c.state().state;
        assert_eq!((st.restart_count, st.manually_stopped), (0, false));
    }

    #[test]
    fn stop_kill_start_and_rm_cancel_a_scheduled_restart() {
        // stop: Exited, flagged, and the schedule is stale.
        let (_dir, c) = container(Always);
        let run = c.begin_start(true);
        assert!(c.plan_restart(run, true, Duration::ZERO).is_some());
        assert_eq!(c.mark_for_stop(), ContainerStatus::Restarting);
        let st = c.state().state;
        assert_eq!((st.status, st.manually_stopped, st.exit_code), (ContainerStatus::Exited, true, Some(1)));
        assert!(!c.claim_restart(run, true));

        // stop between an exit and its decision: the decision does nothing.
        let (_dir, c) = container(Always);
        let run = c.begin_start(true);
        assert_eq!(c.mark_for_stop(), ContainerStatus::Exited);
        assert_eq!(c.plan_restart(run, true, Duration::ZERO), None);
        assert_eq!(c.state().state.status, ContainerStatus::Exited);

        // kill marks but leaves the cancelling to `cancel_restart` under the lock.
        let (_dir, c) = container(UnlessStopped);
        let run = c.begin_start(true);
        assert!(c.plan_restart(run, true, Duration::ZERO).is_some());
        assert_eq!(c.mark_for_kill(), ContainerStatus::Restarting);
        assert!(c.state().state.manually_stopped);
        assert!(!c.claim_restart(run, true));
        assert!(c.cancel_restart(true));
        assert_eq!(c.state().state.status, ContainerStatus::Exited);
        // kill of an ended container changes nothing.
        assert_eq!(c.mark_for_kill(), ContainerStatus::Exited);

        // A manual start in between: the schedule is stale.
        let (_dir, c) = container(Always);
        let run = c.begin_start(true);
        assert!(c.plan_restart(run, true, Duration::ZERO).is_some());
        c.begin_start(true);
        assert!(!c.claim_restart(run, true));

        // rm: unregistered, or cancelled first.
        let (_dir, c) = container(Always);
        let run = c.begin_start(true);
        assert!(c.plan_restart(run, true, Duration::ZERO).is_some());
        assert!(!c.claim_restart(run, false));
        assert!(c.cancel_restart(false));
        assert!(!c.state().state.manually_stopped);
        assert!(!c.claim_restart(run, true));

        // A policy of no never restarts; a created container is not marked by stop.
        let (_dir, c) = container(No);
        let run = c.begin_start(true);
        assert_eq!(c.plan_restart(run, true, Duration::ZERO), None);
        c.update_state(|s| s.state.status = ContainerStatus::Created).unwrap();
        assert_eq!(c.mark_for_stop(), ContainerStatus::Created);
        assert!(!c.state().state.manually_stopped);
    }

    #[test]
    fn failed_start_leaves_restarting() {
        let (_dir, c) = container(Always);
        c.update_state(|s| s.state.status = ContainerStatus::Restarting).unwrap();
        let rx = c.subscribe_exit();
        c.begin_start(true);
        c.record_failed_start(&ApiError::invalid("no such file").with_exit_code(127));
        let st = c.state().state;
        assert_eq!((st.status, st.exit_code), (ContainerStatus::Exited, Some(127)));
        assert_eq!(st.error.as_deref(), Some("no such file"));
        assert!(rx.has_changed().unwrap());
        c.update_state(|s| s.state.status = ContainerStatus::Dead).unwrap();
        c.record_failed_start(&ApiError::internal("x"));
        let st = c.state().state;
        assert_eq!((st.status, st.exit_code), (ContainerStatus::Dead, Some(125)));
    }

    #[test]
    fn boot_start_claims() {
        let (_dir, c) = container(Always);
        let seen = c.restart_ctl().generation;
        assert!(c.claim_boot_start(seen, true, true));
        assert!(!c.claim_boot_start(seen, false, true));
        assert!(!c.claim_boot_start(seen + 1, true, true));
        c.update_state(|s| s.state.status = ContainerStatus::Restarting).unwrap();
        assert!(!c.claim_boot_start(seen, true, false));
        assert_eq!(c.state().state.status, ContainerStatus::Exited);
        c.update_state(|s| s.state.status = ContainerStatus::Created).unwrap();
        assert!(!c.claim_boot_start(seen, true, true));
    }
}
