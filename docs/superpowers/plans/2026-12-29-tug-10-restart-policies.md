# tug Plan 10: Restart Policies

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax.
>
> **Lean plan, as the user prefers:** it fixes the design, interfaces, behaviour and tests, with code only where the logic is tricky. Implementers follow `.superpowers/sdd/fast-mode.md`: write code and tests together, compile only the touched crates, once, at the end of the task. The source is the truth for existing signatures.

**Goal:** `tug run --restart no|on-failure[:N]|always|unless-stopped`, with Docker's semantics, so long-running services come back after a crash or a host reboot.

## Design

### Policy and state

- **`tug-api`:**
  - `pub enum RestartPolicyName { No, OnFailure, Always, UnlessStopped }`, serialised as `"no"`, `"on-failure"`, `"always"` and `"unless-stopped"`.
  - `pub struct RestartPolicy { pub name: RestartPolicyName, #[serde(default)] pub maximum_retry_count: u32 }`.
  - `ContainerCreate.restart_policy: Option<RestartPolicy>`, with serde default and `skip_serializing_if = "Option::is_none"`. `None` means `no`.
- **`ContainerState` gains two fields:**
  - `#[serde(default)] pub restart_count: u32`
  - `#[serde(default)] pub manually_stopped: bool`. This is persisted and shown in inspect. It is Docker's `HasBeenManuallyStopped`; tug shows it, where Docker doesn't.
- **`ContainerStatus` gains `Restarting`,** the state between an exit and the automatic start that follows it. `format::status_text` shows `Restarting (<code>) <ago>` the way `Exited` is shown. Every exhaustive `match` on `ContainerStatus` in the workspace (CLI, TUI, daemon) must handle it.
  - `Restarting` counts as **not running** for `is_running`, exec and attach.
  - It counts as **running for `ps` without `-a`,** as in Docker.
  - In the TUI it gets the same styling as `Exited`.

### Validation (daemon, 400)

- `maximum_retry_count > 0` is accepted only with `on-failure`. Otherwise: `maximum retry count cannot be used with restart policy "<name>"`.
- Any policy other than `no` together with `auto_remove`: `conflicting options: --restart and --rm`.

### CLI

`tug create` and `tug run` gain `--restart <POLICY>`. The accepted forms are:
- `no`
- `always`
- `unless-stopped`
- `on-failure`
- `on-failure:<N>`, with N ≥ 0

Anything else exits 125 with `invalid restart policy "<value>"`, as `--log-opt` errors do.

### When to restart

These are pure functions in `crates/tugd/src/container/restart.rs`:

```rust
pub struct Exit { pub code: i32, pub dead: bool }       // dead = lost shim (counts as failure)
pub fn should_restart(p: &RestartPolicy, exit: Exit, manually_stopped: bool, restart_count: u32) -> bool;
pub struct Backoff { delay: Duration }                    // in memory, per container
impl Backoff {
    pub const FIRST: Duration = Duration::from_millis(100);
    pub const MAX: Duration = Duration::from_secs(60);
    pub const STABLE: Duration = Duration::from_secs(10);
    /// The delay before the next restart, given how long the last run lasted. A run of at
    /// least STABLE resets the delay to FIRST; otherwise it doubles, capped at MAX.
    pub fn next(&mut self, ran_for: Duration) -> Duration;
}
```

`should_restart` rules:
- If `manually_stopped`, never restart.
- `no`: never.
- `always` and `unless-stopped`: always.
- `on-failure`: only if `exit.code != 0 || exit.dead`, and `maximum_retry_count == 0 || restart_count < maximum_retry_count`.

### Manual actions

- `stop` and `kill` set `manually_stopped = true` before they signal. Set it even when the signal doesn't end the container. That matches Docker's kill, and the flag is cleared by the next manual start.
- `start` and `restart` set `manually_stopped = false` and `restart_count = 0`, and reset the backoff. Docker resets `RestartCount` on a manual start too.
- During `Restarting`:
  - `stop` (or `kill`) cancels the pending restart. The status becomes `Exited`, keeping the last exit's fields, and `manually_stopped` becomes true. Emit `stop` as usual, but no `die` (there's no process).
  - `start` (or `restart`) cancels the pending restart and starts at once.
  - `rm -f` cancels and removes. `rm` without `-f` is refused with the same message as for a running container.
  - `wait` keeps its current meaning: the next exit.

### Scheduling

- In `spawn_monitor`, after `record_exit`, apply the decision under `c.lock`:
  - If the container was removed meanwhile, do nothing.
  - If `should_restart` says no, do nothing.
  - Otherwise compute the delay from the backoff and the run's duration (`finished_at - started_at`). Set status `Restarting`, persist, and emit nothing extra; `die` was already emitted.
  - Then spawn the pending restart: one task per container that sleeps for the delay, then takes `c.lock` and checks the container is still registered and still `Restarting` with the same **generation**. If so, it increments `restart_count`, persists, and runs `start_locked`.
- **The generation** is an in-memory counter on `Container`, incremented by every manual action and every scheduled restart. It makes cancellation race-free without needing an abort handle. Keeping an abort handle as well is fine.
- **A failed automatic start** (an image or overlay problem, say) is recorded the way a failed manual start is. It counts as a failed exit for `on-failure`, and the policy is applied again, so the backoff keeps growing. Log it at warn.
- **Events:** each automatic restart emits `start`, as Docker does. Don't emit `restart`; that is for the command.

### Daemon startup

In `recover`, after exits are recorded and the network is reconciled, consider every container that isn't running. This includes:
- containers persisted as `Restarting`. Treat them as exited with their recorded exit.
- containers that died while tugd or the host was down.

The rules, which are Docker's:
- `always`: start it, even if it was manually stopped. Clear `manually_stopped`.
- `unless-stopped`: start it if `!manually_stopped`.
- `on-failure`: start it if `should_restart` with its last exit says yes.
- `no`: leave it.

Each start runs in its own spawned task, through the normal locked start path, so one slow start doesn't delay the others or the API. A container whose shim is still alive is just reattached as today; its policy applies at its next exit.

## Global constraints

- Edition 2024, `rust-version = "1.88"`, rustfmt max_width 120, clean under `clippy -D warnings`.
- No `unwrap()`/`expect()` on paths that can fail at run time, outside tests. No blocking calls on the runtime outside `blocking`/`spawn_blocking`. Never hold `c.lock` across a sleep.
- Existing commands keep their exact output and exit codes for containers without a policy. Old `config.json` and `state.json` files load unchanged.
- **Shared checkout.** Another session may commit release and installer work (README.md, install.*, .github/). Never run `cargo fmt --all`; use `cargo fmt -p <crate>`. Commit only files you changed, with explicit paths. Never touch web/ or bench/.
- Work and commit on `main`. Don't push.

## Tasks

**Order:** 1, then 2, then 3.

### Task 1: Types, validation, CLI and display

**Files:**
- `crates/tug-api/src/container.rs`
- `crates/tug-client/src/format.rs` (`status_text`)
- `crates/tugd/src/container/config.rs` (validation)
- `crates/tug/src/main.rs` (`--restart`)
- every crate where adding `Restarting` or the new fields breaks a `match` or a struct literal: the TUI, tugd, and tests across crates

**Steps:**
- Add the types, fields, validation, CLI flag and status text.
- Make `ps` without `-a` include `Restarting`. Find where the daemon filters by status.
- Don't add any restart behaviour yet. The daemon never sets `Restarting` in this task.

**Tests:**
- serde round trip, including old JSON without the new fields;
- the validation messages;
- CLI parsing of every form, plus the errors and their 125 exit code;
- `status_text` for `Restarting`;
- `ps` filtering.

**Commands:** `cargo test` for each changed crate (`-p tug-api --lib`, `-p tug-client --lib`, `-p tugd --lib --tests`, `-p tug --bins --tests`, `-p tug-tui`), and `cargo check -p tugd --tests --features root-tests`.

**Commit:** `feat: --restart policy types, validation and display`.

### Task 2: Restarting containers

**Files:** `crates/tugd/src/container/{restart.rs (new), lifecycle.rs, mod.rs}`, and `crates/tugd/tests/root_daemon.rs` for the root tests.

- Implement "When to restart", "Manual actions", "Scheduling" and "Daemon startup".

**Unit tests** (no root):
- `should_restart` as a full table over the policies, exits, the manual flag and the retry counts;
- `Backoff` doubling, capping and resetting;
- the generation check: a stale scheduled restart does nothing. Structure the scheduling so the check is a plain function you can test.

**Root tests**, written and compile-checked, not run:
- `on_failure_restarts_until_the_limit`: `sh -c 'exit 3'` with `on-failure:2` ends `Exited` with `restart_count == 2` and 3 runs' output in the log.
- `always_restarts_after_exit_0` and `stop_ends_always`: `stop` during a run and during `Restarting` both leave it `Exited` and `manually_stopped`, with no further restarts within 2 s.
- `unless_stopped_survives_daemon_restart`: kill tugd, kill the container's shim and init as a reboot would, respawn tugd, and the container is running again. With `--restart no` it's `Dead` or `Exited` and stays that way.
- `rm_force_during_restarting`.

**Commands:** `cargo test -p tugd --lib --tests` and `cargo check -p tugd --tests --features root-tests`.

**Commit:** `feat(tugd): restart policies`.

### Task 3: Docs

The controller does this one.
- README: add the bullet `Restart containers automatically with --restart on-failure, always or unless-stopped.`
- Execution notes.

## Open items to note at the end
- `tug update --restart` (changing the policy of an existing container) is not implemented.
- Healthchecks don't trigger restarts. Docker's don't either; that's Swarm's job.

---

## Execution notes (2026-12-29)

**Status:** Tasks 1–3 are done and reviewed. The five root tests have run. **Root run (2026-12-31, WSL 2, kernel 6.18):** every root suite passed (tug-runtime, tug-shim, tug-image, tug-net, tugd), after two test fixes and one daemon fix in 1a755cf/55f52b5.

**Commits:** f8a7410 (plan), 6b82cfc (types, validation, display), 95a4f08 (restarting), d497403 (edge cases), 7dba075 (TUI).

**Verification:** `cargo fmt --all --check`, clippy with every root-tests feature at `-D warnings`, and `cargo test --workspace` (487 passed) are all clean.

**Deviations:**
- A start at daemon startup resets `restart_count` and `manually_stopped`, as Docker's `resetRestartManager` does.
- `stop` on an already exited container sets `manually_stopped` and bumps the generation. This closes a race between the exit and the restart decision.
- If a manual start fails on a container in `Restarting`, it is recorded as `Exited` without applying the policy, so it can't be stranded.
- If a `kill` finds the process already gone after marking it, it answers 204, as Docker does.
- If startup finds a live orphan shim (a crash between launching and persisting), it records the failure and leaves the container `Exited`, without reattaching: the saved state has no pid for that run.
- The TUI treats `Restarting` as active for the list filter, `s` and removal, but not for the shell.

**Open minor items:**
- A cancelled restart of a lost-shim exit shows `Exited (255)` instead of `Dead`.
- An `always` container whose first start failed is started at daemon startup, where Docker's `HasBeenStartedBefore` would skip it.
- `rmi -f` succeeds on the image of a `Restarting` container. Its layers are kept, so the restart still works.
- Root-test gaps: an `unless-stopped` container stopped by hand across a daemon restart, a stopped `always` container coming back, and kill during `Restarting`.
- A foreground `tug run` with a policy returns after the first exit.
- `tug update --restart` is not implemented.
