# tug Plan 12: Healthchecks

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax.
>
> **Lean plan, as the user prefers:** it fixes the design, interfaces, behaviour and tests, with code only where the logic is tricky. Implementers follow `.superpowers/sdd/fast-mode.md`: write code and tests together, compile only the touched crates, once, at the end of the task. The source is the truth for existing signatures.

**Goal:** container healthchecks with Docker's semantics:
- the image's `HEALTHCHECK`, overridden field by field by `--health-cmd`, `--health-interval`, `--health-timeout`, `--health-start-period`, `--health-start-interval` and `--health-retries`, or turned off with `--no-healthcheck`;
- a monitor per running container that runs the check through the exec machinery;
- `starting`, `healthy` and `unhealthy`, shown in `tug ps`, the TUI, `tug inspect` and as events.

**Why:** a container that is up isn't necessarily working. Healthchecks are how Docker users find out, and how scripts wait for a service to become ready.

## Design

### Wire types (`tug-api`)

**`crates/tug-api/src/container.rs`:**

```rust
/// A healthcheck as configured (Docker's `HealthConfig`). Durations are nanoseconds. A zero
/// (or empty `test`) means "unset": take the image's value, else the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthConfig {
    /// `[]` (inherit), `["NONE"]`, `["CMD", arg...]` or `["CMD-SHELL", command]`.
    #[serde(default)] pub test: Vec<String>,
    #[serde(default)] pub interval: u64,
    #[serde(default)] pub timeout: u64,
    #[serde(default)] pub start_period: u64,
    #[serde(default)] pub start_interval: u64,
    #[serde(default)] pub retries: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus { Starting, Healthy, Unhealthy }   // Display: "starting", "healthy", "unhealthy"

/// One check. Times are ns since the epoch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthLogEntry { pub start: u64, pub end: u64, pub exit_code: i32, pub output: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub status: HealthStatus,
    #[serde(default)] pub failing_streak: u32,
    /// The last `Health::MAX_LOG` checks, oldest first.
    #[serde(default)] pub log: Vec<HealthLogEntry>,
}
impl Health {
    pub const MAX_LOG: usize = 5;
    pub fn starting() -> Self;   // { Starting, 0, [] }
}
```

Fields added to existing types:
- `ContainerCreate.healthcheck: Option<HealthConfig>`, with `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- `ContainerState.health: Option<Health>`, with the same attributes. `None` means the container has no healthcheck. `ContainerState` is in both `state.json` and the API, so Health is persisted with the other state fields.

`HealthConfig` methods:
- `pub const DEFAULT_INTERVAL: Duration = 30 s`, `DEFAULT_TIMEOUT = 30 s`, `DEFAULT_START_PERIOD = 0`, `DEFAULT_START_INTERVAL = 5 s`, `DEFAULT_RETRIES: u32 = 3`, `MIN_DURATION: Duration = 1 ms`.
- `pub fn merge(user: Option<&HealthConfig>, image: Option<&HealthConfig>) -> Option<HealthConfig>`. This is Docker's merge:
  - with no user config, take the image's as it is;
  - with no image config, take the user's;
  - with both, each empty or zero user field takes the image's value.
- `pub fn validate(&self) -> Result<(), String>`, applied to the **request** only. Its messages:
  - each non-zero duration below 1 ms: `Interval in Healthcheck cannot be less than 1ms` (also `Timeout`, `StartPeriod`, `StartInterval`), as Docker words it;
  - `test` must be empty, `["NONE"]`, `["CMD", ≥1 arg]` or `["CMD-SHELL", ≥1 arg]`. Otherwise `unknown healthcheck type "<t0>" (want NONE, CMD or CMD-SHELL)`, or `healthcheck <t0> needs a command`.

**Durations:** a new module, `crates/tug-api/src/duration.rs`, exported from `lib.rs`. There is no duration parser in the workspace today; stop timeouts are integer seconds.
- `pub fn parse_duration(s: &str) -> Result<Duration, String>` follows Go's `time.ParseDuration`:
  - an optional `+`;
  - then one or more `<decimal><unit>` parts, where a decimal may have a fraction (`1.5h`, `.5s`, `1.s`);
  - the units are `ns`, `us`, `µs` (U+00B5), `μs` (U+03BC), `ms`, `s`, `m` and `h`;
  - a bare `0` is allowed.

  It rejects:
  - a leading `-`, because these flags take no negative values (the CLI checks for `-` itself first; see below);
  - empty input;
  - a missing unit;
  - an unknown unit;
  - more than `i64::MAX` ns.

  The errors use Go's text: `time: invalid duration "<s>"`, `time: missing unit in duration "<s>"` and `time: unknown unit "<u>" in duration "<s>"`.
- `pub fn format_duration(d: Duration) -> String` follows Go's `Duration.String()`. It is used in the timeout message. The logic is fiddly, so here it is:

```rust
pub fn format_duration(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns == 0 { return "0s".into(); }
    // v / unit, with the fraction's trailing zeros trimmed.
    let frac = |v: u128, unit: u128| {
        let (whole, rest) = (v / unit, v % unit);
        if rest == 0 { return whole.to_string(); }
        let width = unit.ilog10() as usize;
        format!("{whole}.{}", format!("{rest:0width$}").trim_end_matches('0'))
    };
    if ns < 1_000 { return format!("{ns}ns"); }
    if ns < 1_000_000 { return format!("{}µs", frac(ns, 1_000)); }
    if ns < 1_000_000_000 { return format!("{}ms", frac(ns, 1_000_000)); }
    let (min, s) = (ns / 60_000_000_000, format!("{}s", frac(ns % 60_000_000_000, 1_000_000_000)));
    match (min / 60, min % 60) {
        (0, 0) => s,
        (0, m) => format!("{m}m{s}"),
        (h, m) => format!("{h}h{m}m{s}"),
    }
}
```

### Image (`tug-image`)

`crates/tug-image/src/oci.rs`: `ContainerConfig` gains `#[serde(skip_serializing_if = "Option::is_none")] pub healthcheck: Option<ImageHealthcheck>`. The struct is already `PascalCase` with `default`, so the key is `Healthcheck`.

```rust
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct ImageHealthcheck {
    #[serde(skip_serializing_if = "Option::is_none")] pub test: Option<Vec<String>>,
    pub interval: i64, pub timeout: i64, pub start_period: i64, pub start_interval: i64, pub retries: i64,
}
impl From<&ImageHealthcheck> for tug_api::container::HealthConfig { ... }  // negatives clamp to 0, retries to u32
```

### Create (tugd)

In `crates/tugd/src/container/config.rs::merge`:
- `req.healthcheck` is validated (400, `ApiError::invalid`);
- `HealthConfig::merge(req.healthcheck.as_ref(), image.map(From::from).as_ref())` gives the effective config;
- the effective config is stored as `request.healthcheck`, the way `log` is filled in today: `request: ContainerCreate { log: …, healthcheck: merged, ..req.clone() }`.

So `tug inspect` shows the effective config as `config.healthcheck`, and `state.health` as the state. tug's inspect prints the daemon's snake_case JSON, so these stand for Docker's `Config.Healthcheck` and `State.Health`. `StoredConfig` gets no new field. Containers created before this plan have no healthcheck, even if their image has one.

**What to run** (`Settings::of`, below): the merged `test` decides.
- `["CMD", args…]`: run `args`.
- `["CMD-SHELL", rest…]`: run `["/bin/sh", "-c", rest…]`. Docker does the same; tug-image has no `Shell` field.
- `["NONE"]` or empty: no check.
- Anything else (only possible from an image): no check, with a `warn!` at start.

### Running a check

**The shim protocol gains a way to kill an exec process.** Today nothing can stop an exec once it has started.
- `crates/tug-runtime/src/proto.rs`: `Request::KillExec { exec_id: u32, signal: i32 }`, answered with `Response::Ok`. If there's no running session with that ID, the answer is an error, `no running exec session <id>`, as `ResizeExec` does.
- `crates/tug-shim/src/shim.rs::handle`: find the session as `ResizeExec` does, then call `s.process.signal(signal)`. That goes through the pidfd, so it can't race with PID reuse.
- A shim older than this change can't decode the request and closes the connection. The daemon logs a warning and moves on, and the exec keeps running.

**The real runner**, `crates/tugd/src/container/health/exec.rs`, has `ShimRunner { sock: PathBuf }`.
- It sends `Request::Exec` with `ExecSpec { args, env: vec![], cwd: None, user: None, tty: false, stdin: false }`. `None` and empty mean the container's own user, environment and working directory. Call `validate()` first.
- It reuses `shim_call`, `shim_error` and `fd_stream` from `crates/tugd/src/api/streams.rs`. Make them `pub(crate)`; don't copy them.
- It reads the exec socket with `tug_runtime::logfmt::decode`, the way `exec_output` does, and keeps stdout and stderr interleaved in arrival order:
  - it keeps the first `MAX_OUTPUT` (4096) bytes and drops the rest, but keeps reading until the exit record;
  - an exit record gives the exit code;
  - EOF without an exit record is a failure: `health check ended without an exit status`.
- **Timeout:** the deadline is the probe's start plus the timeout, and it covers the exec setup too. The read runs under `tokio::time::timeout_at(deadline, …)`. If the deadline passes:
  - send `KillExec { exec_id, signal: SIGKILL }`, logging a failure at warn;
  - drop the socket;
  - return `TimedOut`.

  A setup reply that arrives after the deadline takes the same path at once. The setup itself can't be interrupted, and the shim already bounds it at 10 s.
- **Errors:**
  - an `Error` reply, a failed shim call or a bad `ExecSpec` gives `Failed(message)`;
  - a lost connection after `ExecStarted` (the container died mid-check) is also `Failed`, but the monitor won't record it, because the run is over.

**Probe results**, as Docker records them:
- `Exited { code, output }`: `exit_code = code`, and the output is `String::from_utf8_lossy` of the first 4096 bytes.
- `TimedOut`: `exit_code = -1`, and the output is `Health check exceeded timeout (<format_duration(timeout)>)`.
- `Failed(msg)`: `exit_code = -1`, and the output is `msg`, truncated the same way.

Any exit code other than 0 is a failure, as in Docker.

### State machine and monitor

All of this lives in `crates/tugd/src/container/health.rs` (with `mod exec;`). The pure core is below.

```rust
pub const MAX_OUTPUT: usize = 4096;

/// The effective settings, defaults applied. `None` when there is nothing to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings { pub argv: Vec<String>, pub interval: Duration, pub timeout: Duration,
                      pub start_period: Duration, pub start_interval: Duration, pub retries: u32 }
impl Settings { pub fn of(cfg: &StoredConfig) -> Option<Settings>; }  // reads cfg.request.healthcheck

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
```

**The injected seams.** These are what make the loop testable:

```rust
pub enum RunOutcome { Exited { code: i32, output: Vec<u8> }, TimedOut, Failed(String) }
pub trait Runner: Send + Sync + 'static {
    fn run(&self, argv: Vec<String>, timeout: Duration) -> impl Future<Output = RunOutcome> + Send;
}
pub trait Clock: Send + Sync + 'static { fn now_ns(&self) -> u64; }
pub struct SystemClock;   // config::now_ns
/// The container side.
pub trait Target: Send + Sync + 'static {
    /// The run's `started_at` and current status; `None` once the run is over.
    fn current(&self) -> Option<(u64, HealthStatus)>;
    /// Apply and persist a result. `None` once the run is over (nothing written), else the changed status.
    fn record(&self, e: HealthLogEntry) -> impl Future<Output = Option<Option<HealthStatus>>> + Send;
    fn emit(&self, status: HealthStatus);
}
/// One probe: stamps `start`/`end` with `clock` and maps the outcome as in "Probe results".
pub async fn probe<R: Runner, C: Clock>(runner: &R, clock: &C, s: &Settings) -> HealthLogEntry;
pub async fn monitor<T: Target, R: Runner, C: Clock>(s: Settings, target: T, runner: R, clock: C,
                                                     ended: impl Future<Output = ()> + Send);
```

**The `monitor` loop:**
1. `target.current()`. If it returns `None`, return.
2. Sleep `next_delay(...)`, selected against `ended`; return if `ended` fires. The first check comes one delay after the start, as in Docker.
3. `probe`. It is not cancelled by `ended`: an abandoned exec couldn't be killed, and the shim ends the exec stream when the container exits anyway.
4. `record`: `None` means return, `Some(Some(st))` means `emit(st)`, and `Some(None)` means loop again.

Only one probe runs at a time, and the next delay starts after the probe ends, as in Docker.

**Cancellation: a separate run counter, not the restart generation.**
- `kill` bumps the restart generation even when the signal doesn't end the container (`mark_for_kill`). A monitor keyed on that generation would silently stop after `tug kill -s HUP`.
- So `Container` gains `health_run: AtomicU64`, which `health::spawn` bumps. A monitor stays live while `health_run` equals the value it was spawned with **and** the status is `Running`.
- `ended` is the container's exit watch (`c.subscribe_exit()`, taken before spawning), so a monitor stops promptly at stop, kill or exit. A dropped sender also counts as ended.

**The real target** is `ContainerTarget { d: AppState, c: Arc<Container>, run: u64, settings: Settings }`.
- `current` reads `c.state()`.
- `record` runs `c.record_health(run, &settings, e)` in `spawn_blocking`. That is a new `Container` method in `health.rs`:
  - it returns `None` without writing if `health_run != run` or the status isn't `Running`;
  - otherwise it calls `apply` inside `update_state` on `state.health` and returns the change. A missing `health` (impossible after start) is treated as `Health::starting()`.
- `emit` calls `d.events.emit(EventType::Container, &format!("health_status: {status}"), c.id(), event_attrs(&c))`. That is Docker's action string; it's emitted only on a change to healthy or unhealthy.

**Wiring:**
- `pub(crate) fn spawn(d: &AppState, c: &Arc<Container>)` in `health.rs`, called at the top of `lifecycle::spawn_monitor`. It does nothing when `Settings::of` returns `None`. `spawn_monitor` runs for every start and every reattach in `recover`, so that covers both. Steps:
  - bump `health_run`;
  - subscribe to the exit watch;
  - `tokio::spawn` the monitor with `ShimRunner { sock: spec::socket_path(&c.dir) }` and `SystemClock`.
- `lifecycle::start_blocking` builds the new `ContainerState` literal with `health: Settings::of(&c.config).map(|_| Health::starting())`, so every start, manual or automatic, resets Health.
- **Reattach after a tugd restart keeps the persisted Health.** Status, streak and log carry on, and the start period still counts from the persisted `started_at`. If `health` is `None` on reattach (state from an older tugd), the spawned task sets it to `Health::starting()` first, in `spawn_blocking`.
- **On exit, Health is left as it was.** `inspect` shows the last result, and `status_text` shows health only while the container is `Running`.

### Display

`crates/tug-client/src/format.rs::status_text`, in the `Running` arm, appends:
- ` (health: starting)` for `Starting`;
- ` (healthy)` for `Healthy`;
- ` (unhealthy)` for `Unhealthy`;
- nothing for `None`.

That gives `Up 5 minutes (healthy)`, exactly as Docker shows it. `tug ps` and the TUI (`app.rs`, `view.rs`) use this function, so both get it. The TUI already reloads on any event, so `health_status` events refresh it.

### CLI

`CreateFlags` in `crates/tug/src/main.rs` gains seven flags:
- `--health-cmd <CMD>` (`Option<String>`);
- `--health-interval`, `--health-timeout`, `--health-start-period` and `--health-start-interval`, each `<DURATION>` (`Option<String>`, `allow_hyphen_values = true`);
- `--health-retries <N>` (`Option<i64>`, `allow_hyphen_values = true`);
- `--no-healthcheck` (`bool`).

`fn healthcheck(&self) -> Result<Option<HealthConfig>, String>` follows Docker's `opts.go`:
- **"Given"** means a non-empty `--health-cmd` or a non-zero value. Docker tests values, not presence.
- **`--no-healthcheck`** together with anything given is an error: `--no-healthcheck conflicts with --health-* options`. On its own it gives `Some(HealthConfig { test: vec!["NONE".into()], ..Default::default() })`.
- **If anything is given,** the result is `Some(HealthConfig { test, interval, timeout, start_period, start_interval, retries })`. `test` is `["CMD-SHELL", cmd]` when `--health-cmd` is non-empty, and `[]` otherwise.
- **A value starting with `-`** gives `--health-<name> cannot be negative`. A parse error gives `invalid argument "<v>" for "--health-<name>" flag: <parse_duration error>`.
- **Otherwise** the result is `None`.

`create_request` checks `healthcheck()` next to `restart_policy()`, so its errors exit 125. `to_request` fills `healthcheck`.

### Out of scope

- An unhealthy container doesn't restart; Docker's don't either.
- No `ps --filter health=`.
- No exec events for the checks.

## Global constraints

- Edition 2024, `rust-version = "1.88"`, rustfmt max_width 120, clean under `clippy -D warnings`.
- No `unwrap()`/`expect()` on paths that can fail at run time, outside tests. No blocking calls on the runtime outside `blocking`/`spawn_blocking`; persisting `state.json` is blocking. Never hold `c.lock` or the state mutex across an await or a probe. Health recording doesn't need `c.lock`.
- Existing commands keep their exact output and exit codes for containers without a healthcheck. Old `config.json` and `state.json` files, and image configs without `Healthcheck`, load unchanged.
- No new crate dependencies. Turning on tokio's `test-util` feature in tugd's `[dev-dependencies]` is allowed (tug-tui already does).
- **Shared checkout.** Another session may commit release and installer work (README.md, install.*, .github/). Never run `cargo fmt --all`; use `cargo fmt -p <crate>`. Commit only files you changed, with explicit paths. Never touch web/ or bench/.
- Implementers compile and test only their crates, once, at the end of the task.
- Work and commit on `main`. Don't push.

## Tasks

**Order:** 1, then 2 and 3 at the same time (2 is tugd, the runtime and the shim; 3 is the CLI and tug-client), then 4.

### Task 1: Types, parsing and merging

**Files:**
- `crates/tug-api/src/{container.rs, duration.rs (new), lib.rs}`
- `crates/tug-image/src/oci.rs`
- `crates/tugd/src/container/config.rs`: merge, validation, and `StoredState::default` (`health: None`)
- Struct literals that the new fields break. Set `healthcheck: None` or `health: None` in each:
  - `crates/tugd/src/container/lifecycle.rs`, the `ContainerState` literal in `start_blocking`. Set `health: None` for now; Task 2 replaces it.
  - `crates/tug/src/main.rs`, the `ContainerCreate` literal in `to_request`;
  - `crates/tug-client/src/format.rs` (tests);
  - `crates/tug-tui/src/app/testutil.rs`;
  - `crates/tug/tests/tui_pty.rs`;
  - `crates/tugd/tests/support/mod.rs` (`req`);
  - `crates/tugd/src/container/config.rs` tests (`req()`).

  Then grep again for `ContainerState {` and `ContainerCreate {` across `crates/` to catch any others.

**Interfaces produced:** everything in "Wire types", `ImageHealthcheck` with its `From`, and `parse_duration`/`format_duration`. Tasks 2 and 3 rely on these names.

**Tests:**
- `duration.rs`:
  - parse `0`, `1s`, `1m30s`, `500ms`, `1.5h`, `.5s`, `1.s`, `+2s`, `1h2m3.004s`, `10us`, `10µs`, `10μs`, `7ns`;
  - reject `""`, `"1"`, `"s"`, `"1x"`, `"-1s"`, `"1.s.s"` and an overflow, checking each error text;
  - format: `0s`, `7ns`, `1.5µs`, `500ms`, `1.5ms`, `1s`, `1.5s`, `1m30s`, `1h0m0s`, `2h3m4.005s`;
  - `format_duration(parse_duration(x))` round trips for the canonical forms.
- `container.rs`:
  - serde round trips of `HealthConfig`, `Health` and `HealthStatus` (`"starting"`, …);
  - old JSON without `healthcheck`/`health` loads, and they're omitted when `None`;
  - the `merge` table: none and none, user only, image only, field-by-field fill, user `NONE` over an image check;
  - each `validate` message.
- `oci.rs`: a Docker image config with `"Healthcheck":{"Test":["CMD-SHELL","curl -f localhost"],"Interval":30000000000,"Retries":3}` parses. Converting it gives the expected `HealthConfig`, and negatives clamp to 0.
- `config.rs`:
  - `merge` stores the merged healthcheck in `request.healthcheck`, from the image alone, from the request alone, and from both field by field;
  - a bad request healthcheck is a 400 with the message;
  - an image with an odd `Test` doesn't fail the create.

**Commands:** `cargo test -p tug-api --lib`, `cargo test -p tug-image --lib`, `cargo test -p tugd --lib --tests`, `cargo test -p tug-client --lib`, `cargo test -p tug-tui`, `cargo test -p tug --bins --tests`, and `cargo check -p tugd --tests --features root-tests`.

**Commit:** `feat: healthcheck types, duration parsing and merging`.

### Task 2: Running checks in tugd

**Files:**
- `crates/tug-runtime/src/proto.rs` (`KillExec`)
- `crates/tug-shim/src/shim.rs` (handle `KillExec`)
- `crates/tugd/src/container/{health.rs (new), health/exec.rs (new), mod.rs, lifecycle.rs}`:
  - `mod.rs` gets `pub mod health;` and `health_run: AtomicU64` in `Container`, initialised in `Container::new`;
  - `lifecycle.rs` gets the Health reset in `start_blocking` and the `health::spawn` call in `spawn_monitor`.
- `crates/tugd/src/api/streams.rs`: make `shim_call`, `shim_error` and `fd_stream` `pub(crate)`.
- `crates/tugd/Cargo.toml`: dev-dependency `tokio = { workspace = true, features = ["test-util"] }`.

**Steps:** implement "Running a check" and "State machine and monitor".

**Interfaces consumed:** `HealthConfig`, `Health`, `HealthStatus`, `HealthLogEntry`, `ContainerState.health` and `format_duration` from Task 1.

**Unit tests** (no root):
- `apply` as a table:
  - a success from starting, unhealthy or healthy goes to healthy with the streak at 0;
  - failures inside the start period while starting don't count;
  - a failure inside the start period while healthy counts;
  - failures after the start period count, and turn unhealthy exactly at `retries`;
  - an unhealthy container that fails again stays unhealthy and keeps counting;
  - the log keeps the last 5 entries, oldest first;
  - the return value is `Some` only on a change.
- `next_delay`: the start interval while starting inside the start period; the interval once healthy inside it, after it, and with a start period of 0.
- `Settings::of`: defaults; `CMD` and `CMD-SHELL` argv (`["/bin/sh","-c",…]`); `NONE`, empty and an unknown type give `None`.
- `probe`, with a fake runner and a fake clock:
  - output truncated to 4096 bytes, including a cut through a multibyte character;
  - `TimedOut` gives -1 and `Health check exceeded timeout (500ms)`;
  - `Failed` gives -1 and the message;
  - `start` and `end` come from the clock.
- `monitor`, run under `#[tokio::test(start_paused = true)]` with:
  - a scripted fake `Runner` (a queue of outcomes that records the instants it was called at);
  - a fake `Clock` (a base plus `tokio::time::Instant` elapsed);
  - a fake `Target` (a `Mutex<Health>`, an `alive` flag and a list of emitted statuses).

  Cases:
  - with retries 2 and interval 1 s: probes at 1 s and 2 s, unhealthy after the second, `emit(Unhealthy)` once;
  - a success after that emits `Healthy`;
  - start interval 5 s and start period 60 s: probes every 5 s while starting, then the interval once healthy;
  - `ended` firing during the sleep returns without probing;
  - `record` returning `None` ends the loop.
- `ContainerTarget`/`record_health` on a stored container, as `restart.rs`'s tests build one:
  - a stale `run` writes nothing;
  - a non-`Running` status writes nothing;
  - otherwise `state.json` holds the new Health.
- `exec.rs`'s reader, fed a byte stream of logfmt records (`exec_output`'s tests show how): mixed stdout and stderr in order, truncation while still reaching the exit code, and EOF without an exit record giving `Failed`.
- `exec.rs` against a fake shim socket (`api/streams.rs`'s tests have `fake_shim`): an exec that never finishes is answered with `KillExec { exec_id, signal: 9 }` after the timeout, and the result is `TimedOut`.
- The shim: `KillExec` for an unknown session answers `no running exec session 7`, like the `ResizeExec` test.

**Commands:** `cargo test -p tug-runtime --lib`, `cargo test -p tug-shim --bins` (it's a binary crate), `cargo test -p tugd --lib --tests`, and `cargo check -p tugd --tests --features root-tests`.

**Commit:** `feat(tugd): run healthchecks`.

### Task 3: CLI and display

**Files:**
- `crates/tug/src/main.rs` (flags, `healthcheck()`, `create_request`, `to_request`)
- `crates/tug-client/src/format.rs` (`status_text`)

**Steps:** implement "CLI" and "Display". The wire types come from Task 1.

**Tests:**
- `status_text` for `Running` with each of the three statuses and with `None`, plus `Exited` with a stale `Unhealthy` health, which shows no suffix.
- Flags:
  - `--health-cmd 'test -f /tmp/ok' --health-interval 1s --health-retries 2` builds `["CMD-SHELL","test -f /tmp/ok"]`, 1e9 and 2;
  - every duration flag parses into its field (`1m30s`, `500ms`);
  - `--no-healthcheck` alone gives `["NONE"]`;
  - no flags give `None`;
  - `--health-interval 0s` alone gives `None`;
  - both `tug run` and `tug create` accept the flags.
- Errors, each exiting 125 with its exact message:
  - `--no-healthcheck --health-cmd x` (the conflict);
  - `--health-timeout -1s` (negative);
  - `--health-retries -1` (negative);
  - `--health-interval abc` (parse error).

**Commands:** `cargo test -p tug --bins --tests`, `cargo test -p tug-client --lib` and `cargo test -p tug-tui`.

**Commit:** `feat(cli): healthcheck flags and status`.

### Task 4: Root tests and docs

**Root tests** go to an implementer. They are written and compile-checked, not run.

**File:** `crates/tugd/tests/root_daemon.rs`. Add a helper `req_health(cmd, hc: HealthConfig) -> ContainerCreate` and a poll helper, `wait_health(d, id, want: HealthStatus, secs) -> ContainerInspect`, shaped like `wait_status`. The fixture image's binaries are `sh`, `cat`, `sleep`, `id`, `dd`, `mknod`, `nc`, `true` and `unshare`. There's no `touch`, `grep` or `ps`, but `test` and `:` are `sh` builtins, `/tmp` exists (mode 1777) and `/bin/sh` is there.

The tests:
- **`health_goes_unhealthy_then_healthy`** runs `sleep 100` with `test: ["CMD-SHELL", "test -f /tmp/ok"]`, interval 1 s and retries 2. This is the same config that `--health-cmd 'test -f /tmp/ok' --health-interval 1s --health-retries 2` produces.
  - Right after start, `state.health` is `starting` with an empty log.
  - Within 10 s it is `unhealthy`, with `failing_streak >= 2` and log entries whose `exit_code` is 1.
  - Then `d.exec_capture(&id, &["sh", "-c", ": > /tmp/ok"])` exits 0.
  - Within 5 s it is `healthy`, with `failing_streak == 0` and a last log entry with `exit_code == 0`.
  - `config.healthcheck` in inspect equals the request's.
- **`health_timeout_kills_the_check`** uses `test: ["CMD", "sleep", "30"]`, interval 1 s, timeout 500 ms and retries 1.
  - It becomes `unhealthy`, and the last log entry is `-1` / `Health check exceeded timeout (500ms)`.
  - Checking `/proc` with `exec_capture(["sh","-c","cat /proc/[0-9]*/cmdline"])` finds no `sleep\x0030`, so the kill worked.
- **`health_survives_daemon_restart`** starts with a healthy container (`["CMD","true"]`, interval 1 s).
  - Then `d.restart()`.
  - Within 5 s the log has an entry whose `start` is after the restart, and the status is still `healthy`.
  - After `stop`, the log stops growing for 2 s.

**Commands:** `cargo check -p tugd --tests --features root-tests`.

**Commit:** `test(tugd): healthcheck root tests`.

**Docs:** the controller does these.
- README: add the bullet `Check container health with --health-cmd or the image's HEALTHCHECK; tug ps shows (healthy) or (unhealthy).`, after the restart-policy bullet.
- Execution notes in this file.

## Open items to note at the end

- An unhealthy container is not restarted (Docker's isn't either), and there's no `ps --filter health=`.
- Containers created before this plan get no healthcheck from their image. The merge happens at create.
- A shim started before this change can't kill a timed-out check; its exec runs on until it ends by itself.
- Image healthchecks of an unknown type are ignored with a warning; Docker also only warns.
- The TUI shows the health text but doesn't colour unhealthy containers differently.
- The website's `cli.json` needs refreshing.

---

## Execution notes (2026-12-31)

**Status:** Tasks 1–4 are done and reviewed. The three root tests have run. **Root run (2026-12-31, WSL 2, kernel 6.18):** every root suite passed (tug-runtime, tug-shim, tug-image, tug-net, tugd), after two test fixes and one daemon fix in 1a755cf/55f52b5.

**Commits:**
- 2862956 (types, durations, merging)
- 587aa5c (CLI and display)
- d775dab (monitor)
- 720fae0 (root tests)
- 63cfb82 (TUI column widths)
- 816d614 (review fix)

**Deviations:**
- `start_blocking` also bumps `health_run` under the state lock, so a check left over from the previous run can't record into the new one.
- A failed check is held for up to 500 ms, then the shim's state is checked. A check killed because the container exited, or refused because the container was draining, is dropped rather than recorded as a failure. Successes are recorded at once. The hold is at most one interval, so checks under 500 ms still run close to their interval, though a failure each still waits one interval before it is recorded.
- The TUI widens STATUS to 40 when a running container has health, and lets name and image shrink first. At 80 columns with published ports shown, the suffix can still be cut.
- `["NONE", ...]` with arguments is rejected with `healthcheck NONE takes no arguments`.
- A non-numeric `--health-retries` exits 2 (clap) rather than Docker's 125, consistent with tug's other numeric flags.

**Also open:**
- `KillExec` signals only the check's own process. Children of a `CMD-SHELL` pipeline are left behind, as in Docker.
- Each check writes `state.json` (atomic, fsynced), as Docker checkpoints on every probe.
