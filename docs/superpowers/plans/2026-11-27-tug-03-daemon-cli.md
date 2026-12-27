# tug Plan 3 — Daemon & CLI Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.
>
> **Lean plan: interfaces + behaviour, code not pre-written or pre-compiled. Implementers follow `.superpowers/sdd/fast-mode.md`.** Each task lists exact files, the existing signatures it consumes (copied from the code at commit `539b13a`), the public items it produces, behaviour requirements, the tests to write, and short sketches only where the logic is tricky. Implementers write the code and tests together and compile once per task, for that crate only (`cargo test -p <crate> --lib --tests`). The root suite runs once, at the end of the plan (Task 9).

**Goal:** Build `tugd`, the daemon that owns `/var/lib/tug` and serves the v1 HTTP API on `/run/tug/tug.sock` (images, the container lifecycle, logs, attach, exec, stats, events, restart recovery), and `tug`, the Docker-style CLI that talks to it. Close every Plan 1 and Plan 2 carry-forward obligation that belongs to the daemon.

**Architecture:** `tugd` is a tokio current-thread axum 0.8 server on a unix socket. `Daemon` (shared `Arc` state) holds the image `Store` + `Puller`, a `Containers` registry (in-memory map rebuilt from `containers/<id>/{config,state}.json` at startup, with a per-container async lock), an event broadcast channel, and a `Network` hook (Plan 3: `none`/`host`; Plan 4 plugs in bridge). `start` prepares overlay → cgroup → network → hostname/hosts/resolv.conf files, then runs `tug-shim` through `proto::launch_shim` in `spawn_blocking`, moves the shim into its own cgroup, and spawns a monitor task that holds an async `Wait` on `shim.sock` and records the exit. Container output always comes from `logs/container.log` (followed via inotify from the offset where the current run started), so `run` never loses early output. Stdin goes to the shim's `Attach` socket and exec streams go through the shim's `Exec` socket. Both are bridged to HTTP-upgraded connections using the `[stream:u8][len:u32]` framing, with a final exit frame. `tug` is a clap CLI plus a small library (`tug::client`) that speaks HTTP/1.1 over the unix socket with hyper. The root tests reuse that library.

**Tech Stack:** Rust 2024, tokio (current-thread; net, io-util, signal, fs), axum 0.8, hyper 1 + hyper-util + http-body-util (upgrades, client), clap 4 (derive, env), serde/serde_json, libc (inotify, termios, flock, uname, getrandom), base64 (auth.json), futures; tower (tests only).

**Spec:** `docs/superpowers/specs/2026-11-27-tug-engine-v1-design.md` (§1 process model, §2 storage/GC, §3 containers: create, start, recovery, logs, stats, stop/kill, exec; §5 API/CLI/errors; §6 testing). §4 networking is Plan 4.

## Plan sequence (Engine v1)

| # | Plan | Delivers | Status |
|---|---|---|---|
| 1 | Workspace & images | `tug-api`, `tug-image` | done |
| 2 | Runtime & shim | `tug-runtime`, `tug-shim` | done |
| **3** | **Daemon & CLI** (this plan) | `tugd`, `tug`; Plan 1/2 daemon obligations | ready |
| 4 | Networking | `tug-net`, bridge mode via the `Network` hook from this plan | after Plan 3 |
| 5 | Benchmarks | `bench/` | after Plan 4 |

## Global Constraints

- Linux only. Edition 2024, `rust-version = "1.88"`. Don't use std APIs stabilized after 1.88 (`File::lock` isn't available: use `libc::flock`).
- Daemon state root `/var/lib/tug` (0700): the image store (`blobs/ layers/ images/ tmp/ lock`) and `containers/<id>/` (0700) share it. The socket is `/run/tug/tug.sock`, mode 0660, group `tug` when that group exists. Both can be overridden by flags (`--root`, `--socket`); the CLI overrides the socket with `TUG_HOST` (a path, or `unix://<path>`).
- API prefix `/v1`. Errors are JSON `ApiError {code, message, exit_code?}`. The codes `not_found|conflict|invalid|internal` map to 404/409/400/500. A container is looked up by full ID, unique ID prefix, or name. An ambiguous prefix returns `conflict`.
- The daemon calls into the shim only through `tug_runtime::proto` (`launch_shim`, `ShimClient`, `encode_frame`/`decode_frame`). Blocking calls run in `spawn_blocking`. Only `Wait` uses the async path. A `ShimClient` is discarded after any error.
- Per-container `tokio::sync::Mutex` held across start/stop/restart/rm. Never launch a shim while `shim.sock` accepts connections.
- Plan 3 network modes: `none` (default: own netns + `lo`, `NetworkMode::None`) and `host` (`NetworkMode::Host`). Plan 4 adds `bridge` through the `Network` trait (Task 5), which returns the `NetworkMode::Netns(path)` the runtime spec gets.
- Exit codes (CLI): container exit code for `run`/`exec`/`start -a`; 125 for daemon/engine errors in `run`/`create`/`exec`; 126/127 when the command can't be executed (from `ApiError.exit_code` or the exit frame); 1 for other client errors.
- Root tests are gated behind `tugd/root-tests` and use the hermetic fixture from `tug_runtime::testing` (no network). Tests that need the internet are `#[ignore]`.
- No `unwrap()`/`expect()` on fallible runtime paths in library/daemon code (tests may unwrap). Every `unsafe` block has a `// SAFETY:` comment.
- **Fast mode:** per task, compile only the touched crate(s) once (`cargo test -p <crate> --lib --tests`), and run `cargo fmt --all`. Workspace tests, clippy (`-D warnings`) and the root suite run once at the end (Task 9).

---

## Design decisions (binding)

1. **Output from the log file, not the shim's Attach stream.** The shim's `Attach` only delivers output produced after attaching. `start` therefore records `log_offset` (the end of the last complete record in `container.log`) in `state.json` before launching the shim, and attach/`run` follow the log from that offset. The shim's `Attach` socket is opened only for stdin (`-i`). Its output records are read and discarded so the shim never drops the client. No shim changes are needed.
2. **Upgraded streams are always framed**, TTY included: daemon→client frames are `[stream:u8][len:u32 BE][bytes]` with stream 1=stdout, 2=stderr, 3=exit (payload `i32` BE code). Client→daemon is raw stdin bytes, and a write half-close means stdin EOF. This deviates from spec §5 ("TTY streams are raw") so that TTY exec/run still carry the exit code. Resize is out-of-band (`POST …/resize`).
3. **Async `Wait`, blocking everything else.** The monitor task holds one async `tokio::net::UnixStream` per running container and sends `Request::Wait` framed with `proto::encode_frame`/`decode_frame`, so there is no blocked thread per container. Kill/State/Resize/Attach/Exec use `ShimClient` in `spawn_blocking` with a 5 s timeout.
4. **Shim cgroup:** after `StartReply::Started { shim_pid, .. }` the daemon writes `shim_pid` to `<shim_cgroup>/cgroup.procs` (default `/sys/fs/cgroup/tug-shims`, a sibling of `tug/`, created 0755). A failure there is a warning. `contrib/tugd.service` also uses `KillMode=process`, so stopping tugd never kills shims.
5. **`--rm` is daemon-side** (`auto_remove` in the container config). The monitor removes the container after recording the exit and sending the attach exit frame.
6. **Image index re-keyed by image ID** (config digest) with a separate tag→ID map. Untagged images show as `<none>` and are what `image prune` removes. Locking lives inside `tug-image` (index mutex, `flock` on `<root>/lock`, per-chain single-flight). The daemon also serializes prune/rmi against pulls with an `RwLock`.
7. **TTY scope:** `-t`/`-it` are fully supported (raw mode, SIGWINCH→resize, framed output) with the Plan 2 deviations: the pty comes from the host devpts and there is no `/dev/console`. Detach keys (Ctrl-P Ctrl-Q) are out of scope.
8. **Default ulimits / oom_score_adj:** containers inherit tugd's rlimits (no override in v1). tugd never lowers its own `oom_score_adj` and never sets `PR_SET_CHILD_SUBREAPER`.

---

## File Structure

```
Cargo.toml                                   + workspace deps: clap, hyper, hyper-util, http-body-util, tower, base64; tug = path
crates/tug-image/src/store.rs                ID-keyed index + tag map, index mutex, flock, .tmp sweep, prune_dangling
crates/tug-image/src/pull.rs                 per-chain single-flight; commit/syncfs/put_blob off the runtime
crates/tug-image/src/registry.rs             https-realm rule for credentials
crates/tug-image/src/reference.rs            registry host validation
crates/tug-image/src/error.rs                StoreLocked; 4xx mapping
crates/tug-image/src/auth.rs                 load_credentials (Docker-style auth.json)
crates/tug-api/src/error.rs                  ApiError.exit_code
crates/tug-api/src/container.rs              create/summary/inspect/state/wait/exec/stats/event types
crates/tug-api/src/system.rs                 VersionInfo, SystemInfo, DiskUsage
crates/tug-api/src/stream.rs                 frame codec for logs/attach/exec
crates/tug-runtime/src/cgroup.rs             CgroupStats.memory_inactive_file
crates/tug-runtime/src/testing.rs            fixture_image() for daemon root tests
crates/tugd/Cargo.toml                       bin tugd; feature root-tests
crates/tugd/src/main.rs                      flags, startup checks, serve, shutdown
crates/tugd/src/daemon.rs                    Daemon state, Config
crates/tugd/src/sys.rs                       kernel check, private dirs, socket perms, inotify, random id
crates/tugd/src/error.rs                     IntoResponse for ApiError, RuntimeError/ImageError mapping
crates/tugd/src/events.rs                    broadcast bus + /events NDJSON
crates/tugd/src/api/mod.rs                   router
crates/tugd/src/api/images.rs                pull (NDJSON), list, inspect, delete, prune
crates/tugd/src/api/containers.rs            create, list, inspect, rm, prune, start/stop/kill/restart/wait
crates/tugd/src/api/streams.rs               logs, attach, exec, resize, stats (upgrades + framing)
crates/tugd/src/container/mod.rs             Container, ContainerStore, resolution, names, locks
crates/tugd/src/container/config.rs          config merge (image config + create request), files rendering
crates/tugd/src/container/lifecycle.rs       prepare/start/stop/kill/rm, monitor, recovery
crates/tugd/src/network.rs                   Network trait + BasicNetwork (none/host)
crates/tugd/src/logs.rs                      log scanning, tail, timestamps, LogFollower
crates/tugd/tests/support/mod.rs             root: spawn tugd on a temp root, fixture image, client
crates/tugd/tests/root_daemon.rs             root: end-to-end daemon/CLI-library tests
crates/tug/Cargo.toml                        lib + bin tug
crates/tug/src/lib.rs                        pub mod client, stream, format
crates/tug/src/client.rs                     hyper unix-socket client, upgrades, NDJSON
crates/tug/src/format.rs                     tables, human durations/sizes, parse_memory
crates/tug/src/tty.rs                        raw mode guard, window size
crates/tug/src/main.rs                       clap commands, exit codes
crates/tug/src/run.rs                        run/attach/exec stream drivers
contrib/tugd.service                         systemd unit (KillMode=process)
```

---

### Task 1: `tug-image` — daemon readiness (Plan 1 carry-forward)

**Files:** Modify `crates/tug-image/src/{store.rs,pull.rs,registry.rs,reference.rs,error.rs,lib.rs}`. Create `crates/tug-image/src/auth.rs`. Modify `crates/tug-image/tests/pull.rs` where it uses the old index API. Add `base64` to workspace deps and to tug-image.

**Interfaces**
- Consumes (existing): `Store::open(root: impl Into<PathBuf>) -> Result<Self>`, `Store::put_image(&self, rec: ImageRecord) -> Result<()>`, `Store::list_images(&self) -> Result<Vec<ImageRecord>>`, `Store::get_image(&self, name: &str) -> Result<ImageRecord>`, `Store::remove_image(&self, name: &str) -> Result<Vec<ImageRecord>>`, `Store::gc(&self, in_use: &HashSet<Digest>) -> Result<GcReport>`, `Store::commit_layer(&self, staged: &Path, meta: &LayerMeta) -> Result<()>`, private `lookup`, `write_atomic`, `Puller::pull(&self, reference: &Reference, progress: &ProgressTx) -> Result<ImageRecord>`, private `Puller::fetch_layer`/`verify_and_commit`, `RegistryClient::with_credentials(HashMap<String, Credentials>)`, private `fetch_token`, `Reference::parse`, `impl From<ImageError> for ApiError`.
- Produces:
  - `pub struct Image { pub id: Digest, pub repo_tags: Vec<String>, pub manifest_digest: Digest, pub chain_ids: Vec<Digest>, pub size: u64, pub created: Option<String> }` (`repo_tags` holds canonical references; an empty list means dangling).
  - `Store::list_images(&self) -> Result<Vec<Image>>` (changed return type), `Store::get_image(&self, name: &str) -> Result<Image>` (changed), `Store::remove_image(&self, name: &str) -> Result<RemoveOutcome>` (changed), `pub struct RemoveOutcome { pub untagged: Vec<String>, pub deleted: Option<Digest> }`, `Store::prune_dangling(&self) -> Result<Vec<Digest>>`. `put_image(rec: ImageRecord)` keeps its signature.
  - `ImageError::StoreLocked(PathBuf)` → `conflict`. `NoMatchingPlatform`/`UnsupportedMediaType` → `invalid`.
  - `pub fn tug_image::auth::load_credentials(path: &Path) -> Result<HashMap<String, Credentials>>`, re-exported as `tug_image::load_credentials`.

**Behaviour**
- Index file `images/index.json` v2: `{"version":2,"images":{"<config-hex>":{manifest_digest,config_digest,chain_ids,size,created}},"tags":{"<canonical ref>":"<config-hex>"}}`. When the loader finds the v1 shape (a map of reference→`ImageRecord`), it migrates in memory. The next save writes v2.
- `put_image(rec)`: inserts or overwrites `images[rec.config_digest]` and points `tags[rec.reference]` at it. An image that loses its last tag stays, as dangling.
- `lookup(name)` order: exact tag, then normalized `Reference::parse(name)` tag, then ID prefix (≥4 hex, optional `sha256:`). Ambiguous → `Ambiguous`.
- `remove_image(name)`: by tag, it untags. When the image then has no tags it is deleted (`deleted = Some(id)`). By ID, it removes all tags and the image. The caller runs `gc` for layers.
- `prune_dangling()` deletes the untagged images and returns their IDs. It does not run gc.
- An index `std::sync::Mutex<()>` field in `Store` is held across every load→modify→save (`put_image`, `remove_image`, `prune_dangling`, and `gc` while it reads the index).
- `Store::open` takes a non-blocking exclusive `libc::flock` on `<root>/lock` (opened O_CLOEXEC, 0600) and keeps the `File` in `Store`. `EWOULDBLOCK` → `StoreLocked`. It still clears `tmp/`, and it also removes stray `.tmp*` files (left by `NamedTempFile`) in `images/` and `blobs/sha256/`.
- `Puller` gains `inflight: std::sync::Mutex<HashMap<Digest, Arc<tokio::sync::Mutex<()>>>>`. `fetch_layer` locks the chain ID's mutex, re-checks `store.has_layer`, and emits `LayerExists` if another pull committed it meanwhile. It removes the map entry when it is the last holder (`Arc::strong_count == 2` while locked).
- `verify_and_commit` (including `commit_layer`'s `syncfs`), `put_blob` of the config/manifest, and `put_image` run in `tokio::task::spawn_blocking`.
- `Reference::parse` rejects registry hosts that aren't `[A-Za-z0-9.-]+(:[0-9]{1,5})?` or `[ipv6]:port`, and any `@` or userinfo in the host part (`InvalidReference(_, "invalid registry host")`).
- `fetch_token`: when credentials exist for the registry and the realm URL isn't `https://`, credentials are sent only if the realm host is `localhost`, `127.0.0.1` or `[::1]`. Otherwise it fails with `Registry("refusing to send credentials to non-https realm …")`.
- `load_credentials`: reads Docker's `{"auths":{"<host>":{"auth":"base64(user:pass)"}}}` (also accepts `username`/`password` fields). Keys are normalized (`https://index.docker.io/v1/` → `docker.io`, scheme and path stripped). A missing file returns an empty map. Malformed JSON returns `Json`.

**Tests** (all non-root)
- `store::tests::index_v1_is_migrated_on_load`: writes a v1 index by hand, and `list_images` returns one `Image` with the right `repo_tags`.
- `store::tests::retag_leaves_dangling_image`: two `put_image` calls with the same reference and different configs. The first image has empty `repo_tags`, and `prune_dangling` returns exactly its ID.
- `store::tests::remove_by_tag_keeps_other_tags_then_deletes_last`.
- `store::tests::remove_by_id_removes_all_tags`.
- `store::tests::open_twice_is_store_locked`: a second `Store::open` on the same root → `StoreLocked`. After dropping the first, it succeeds.
- `store::tests::open_sweeps_stray_tmp_files`.
- Update `get_image_by_reference_short_name_and_id_prefix`, `ambiguous_id_prefix`, `remove_by_tag_vs_by_id` and `gc_removes_unreferenced_but_keeps_images_and_in_use` for the new types.
- `reference::tests::rejects_bad_registry_hosts` (`a@b.com/x`, `bad_host:5000/x`, `host:99999/x`).
- `auth::tests::loads_docker_auths_and_normalizes_hub`, `auth::tests::missing_file_is_empty`.
- `error::tests::platform_and_media_type_errors_are_invalid`.
- `tests/pull.rs::concurrent_pulls_of_same_image_download_each_layer_once` (fake registry counts blob GETs; two `pull`s joined concurrently).
- `registry` unit test `credentials_not_sent_to_plain_http_remote_realm` (pure helper `fn may_send_credentials(realm: &str) -> bool`).

**Commit:** `feat(image): id-keyed index, store locking, pull single-flight, auth.json, registry hardening`

---

### Task 2: `tug-api` — container, system and stream types; `CgroupStats.memory_inactive_file`

**Files:** Modify `crates/tug-api/src/{lib.rs,error.rs}`. Create `crates/tug-api/src/{container.rs,system.rs,stream.rs}`. Modify `crates/tug-runtime/src/cgroup.rs` (+ the existing cgroup root test assertion if it constructs `CgroupStats`).

**Interfaces**
- Consumes: `ApiError { code: ErrorCode, message: String }`, `ApiError::{new, not_found, conflict, invalid, internal}`, `ErrorCode::http_status(self) -> u16`, `CgroupStats { memory_current, memory_max, oom_kills, cpu_usage_usec, pids_current, io_read_bytes, io_write_bytes }`, `Cgroup::stats(&self) -> Result<CgroupStats>`.
- Produces (all `Debug, Clone, PartialEq, Serialize, Deserialize`. Optional fields use `#[serde(default)]`):
  - `ApiError.exit_code: Option<i32>` (`#[serde(default, skip_serializing_if = "Option::is_none")]`) and `ApiError::with_exit_code(self, code: i32) -> Self`. `new(..)` sets `None`.
  - `container.rs`: `ContainerCreate { image: String, name: Option<String>, cmd: Option<Vec<String>>, entrypoint: Option<Vec<String>>, env: Vec<String>, working_dir: Option<String>, user: Option<String>, tty: bool, stdin: bool, mounts: Vec<MountSpec>, memory: Option<u64>, cpus: Option<f64>, pids_limit: Option<u64>, network: NetworkSetting, hostname: Option<String>, auto_remove: bool }`. `MountSpec { source: String, destination: String, readonly: bool }`. `enum NetworkSetting { #[default] None, Host }` (snake_case strings, so Plan 4 can add `Bridge`). `CreateResponse { id: String, name: String }`. `enum ContainerStatus { Created, Running, Exited, Dead }` (snake_case). `ContainerState { status, pid: Option<i32>, started_at: Option<u64>, finished_at: Option<u64>, exit_code: Option<i32>, signal: Option<i32>, oom_killed: bool, error: Option<String> }` (times are ns since the epoch). `ContainerSummary { id, name, image, image_id, command: String, created: u64, state: ContainerState }`. `ContainerInspect { id, name, image, image_id, created: u64, config: ContainerCreate, args: Vec<String>, env: Vec<String>, state: ContainerState, state_dir: String, rootfs: String, network: NetworkSetting }`. `WaitResponse { status_code: i32, oom_killed: bool, signal: Option<i32> }`. `ExecCreate { cmd: Vec<String>, env: Vec<String>, working_dir: Option<String>, user: Option<String>, tty: bool, stdin: bool, detach: bool }`. `ExecStarted { exec_id: u32, pid: i32 }`. `StatsSample { read_at: u64, cpu_percent: f64, cpu_usage_usec: u64, memory_usage: u64, memory_limit: Option<u64>, pids: u64, io_read_bytes: u64, io_write_bytes: u64 }`. `Event { r#type: EventType, action: String, id: String, time: u64, attrs: BTreeMap<String,String> }` with `enum EventType { Container, Image }` (serialized under the key `"type"`). `ImageDeleteResponse { untagged: Vec<String>, deleted: Vec<String> }`. `PruneResponse { deleted: Vec<String>, space_reclaimed: u64 }`.
  - `system.rs`: `VersionInfo { version: String, api_version: String, kernel: String, os: String, arch: String }`. `SystemInfo { containers: usize, running: usize, images: usize, root_dir: String, cgroup_parent: String }`. `DiskUsage { images_size: u64, containers_size: u64, layers: usize }`.
  - `stream.rs`: `pub const STDOUT: u8 = 1; pub const STDERR: u8 = 2; pub const EXIT: u8 = 3; pub const HEADER_LEN: usize = 5; pub const MAX_FRAME: usize = 1 << 20; pub const CONTENT_TYPE: &str = "application/vnd.tug.stream"; pub const UPGRADE_PROTO: &str = "tug-stream";` `pub fn encode_frame(stream: u8, data: &[u8], out: &mut Vec<u8>)`, `pub fn encode_exit(code: i32, out: &mut Vec<u8>)`, `pub enum Frame { Stdout(Vec<u8>), Stderr(Vec<u8>), Exit(i32) }`, `pub struct FrameDecoder` with `push(&mut self, bytes: &[u8])` and `next(&mut self) -> Result<Option<Frame>, ApiError>` (an unknown stream, length > MAX_FRAME, or an exit payload ≠ 4 bytes → `invalid`).
  - `tug-runtime`: `CgroupStats.memory_inactive_file: u64` (from `memory.stat` key `inactive_file`, 0 when missing).

**Behaviour:** pure types and codec, no I/O. `encode_frame` with data > MAX_FRAME splits it into several frames.

**Tests:** `error::tests::exit_code_is_omitted_when_none_and_roundtrips`. `container::tests::network_setting_defaults_to_none_and_is_snake_case`. `container::tests::event_type_serializes_as_type`. `container::tests::create_minimal_json_fills_defaults` (`{"image":"x"}` parses). `stream::tests::frames_roundtrip_across_arbitrary_chunking` (push 1 byte at a time). `stream::tests::large_payload_is_split`. `stream::tests::rejects_unknown_stream_and_bad_exit_len`. In tug-runtime: extend the existing `flat_keyed` test or add `cgroup::tests::inactive_file_parsed_from_memory_stat` (via the private parser on a sample string).

**Commit:** `feat(api): container, system and stream-framing types; cgroup inactive_file`

---

### Task 3: `tugd` skeleton — startup, socket, errors, events, image endpoints

**Files:** Create `crates/tugd/{Cargo.toml, src/main.rs, src/daemon.rs, src/sys.rs, src/error.rs, src/events.rs, src/api/mod.rs, src/api/images.rs}`, `contrib/tugd.service`. Modify root `Cargo.toml` (workspace deps `clap = { version = "4", features = ["derive", "env"] }`, `hyper = { version = "1", features = ["http1", "server", "client"] }`, `hyper-util = { version = "0.1", features = ["tokio"] }`, `http-body-util = "0.1"`, `tower = { version = "0.5", features = ["util"] }`, `tug = { path = "crates/tug" }` (added in Task 8; leave it out until then)).

`crates/tugd/Cargo.toml`: deps `tug-api, tug-image, tug-runtime, axum, hyper, hyper-util, http-body-util, tokio (features rt, macros, sync, time, net, io-util, signal, fs), futures, bytes, serde, serde_json, clap, libc, tracing, tracing-subscriber = "0.3"` (add to the workspace). Features `root-tests = ["tug-runtime/test-support"]`. Dev-deps `tempfile, tower, http-body-util`.

**Interfaces**
- Consumes: `Store::open`, `Puller::new(store: Arc<Store>, client: Arc<RegistryClient>, opts: PullOptions) -> Self`, `PullOptions::for_host() -> Self`, `RegistryClient::with_credentials(credentials: HashMap<String, Credentials>) -> Result<Self>`, `tug_image::load_credentials`, `Puller::pull`, `ProgressTx = mpsc::UnboundedSender<PullProgress>`, `PullProgress::{Done, Error, ..}`, `Reference::parse(&str) -> Result<Self>`, `Reference::familiar(&self) -> String`, `Store::{list_images, get_image, remove_image, prune_dangling, gc}` (Task 1), `ImageSummary { id, repo_tags, created, size }`, `PullRequest { reference }`, `impl From<ImageError> for ApiError`.
- Produces:
  - `pub struct Config { pub root: PathBuf, pub socket: PathBuf, pub shim: PathBuf, pub cgroup_parent: PathBuf, pub shim_cgroup: PathBuf, pub auth_file: PathBuf }`. Flags (clap, each with an env fallback `TUGD_*`): `--root /var/lib/tug`, `--socket /run/tug/tug.sock`, `--shim` (default: `tug-shim` next to `current_exe()`), `--cgroup-parent /sys/fs/cgroup/tug`, `--shim-cgroup /sys/fs/cgroup/tug-shims`, `--auth-file /etc/tug/auth.json`.
  - `pub struct Daemon { pub config: Config, pub store: Arc<Store>, pub puller: Puller, pub events: Events, pub image_gate: tokio::sync::RwLock<()>, /* containers + network added in Tasks 4/5 */ }`, `pub type AppState = Arc<Daemon>`.
  - `pub struct Events` with `pub fn emit(&self, r#type: EventType, action: &str, id: &str, attrs: BTreeMap<String,String>)` and `pub fn subscribe(&self) -> broadcast::Receiver<Event>` (capacity 256).
  - `sys.rs`: `pub fn parse_kernel_version(release: &str) -> Option<(u32, u32)>`, `pub fn check_kernel() -> Result<(), String>` (uname via `libc::uname`; requires ≥ (5,12)), `pub fn private_dir(path: &Path) -> io::Result<()>` (create_dir_all + chmod 0700), `pub fn secure_socket(path: &Path) -> io::Result<()>` (chmod 0660 and chown root:`tug` via `libc::getgrnam` when the group exists), `pub fn random_hex_id() -> io::Result<String>` (64 hex from `libc::getrandom`).
  - `error.rs`: `pub struct ApiErr(pub ApiError)` with `impl IntoResponse` (status from `code.http_status()`, JSON body) and `From<ApiError>`, `From<ImageError>`, `From<RuntimeError>`. `pub fn runtime_error(e: &RuntimeError) -> ApiError`: `NotRunning`→conflict("container is not running"). `InvalidSpec`/`InvalidRequest`→invalid. `Setup(s)`→invalid + `exit_code(s.exit_code())`. Others→internal.
  - `api::router(state: AppState) -> axum::Router`. Routes in this task: `GET /v1/version`, `GET /v1/info`, `GET /v1/events`, `POST /v1/images/pull`, `GET /v1/images`, `GET /v1/images/{reference}` (the path segment may contain `/` and `:` — use a wildcard `/v1/images/{*reference}`; dispatch `prune` via a separate `POST /v1/images/prune` registered before it), `DELETE /v1/images/{*reference}?force=`, `POST /v1/images/prune`.

**Behaviour**
- `main`: parse flags. Init `tracing_subscriber` (env filter `TUGD_LOG`, default `info`). Require euid 0 (exit 1 with a message otherwise). `check_kernel()` (exit 1 on failure). Require cgroup v2 (`/sys/fs/cgroup/cgroup.controllers` exists). Check that the shim binary exists. `private_dir(root)` and `private_dir(root/containers)`. `Store::open(root)` (`StoreLocked` → "another tugd is running", exit 1). Create the socket parent 0755. Remove a stale socket file only after the store lock is held. Bind `tokio::net::UnixListener`, `secure_socket`. Build `Daemon`. Run recovery (Task 5). `axum::serve(listener, router).with_graceful_shutdown(SIGTERM|SIGINT)`. On exit remove the socket. Containers keep running. Build the runtime with `tokio::runtime::Builder::new_current_thread().enable_all()`.
- `GET /events`: NDJSON (`application/x-ndjson`), one `Event` per line, from `subscribe()`. A lagged receiver skips the lost events and continues. The stream ends when the client disconnects.
- `POST /images/pull` (body `PullRequest`): `Reference::parse` → invalid on error. Hold `image_gate.read()`. Spawn the pull on a task with an unbounded channel. The response body is NDJSON of every `PullProgress`. On failure the final line is `PullProgress::Error { message }`, still with HTTP 200 (headers are already sent). Before streaming starts, invalid references return a normal 400. On success emit event `image pull` with id = image ID and attrs `{name: familiar}`. The pull continues if the client disconnects.
- `GET /images` → `Vec<ImageSummary>` (`id` = `sha256:<hex>`, `repo_tags` = familiar forms or `["<none>:<none>"]`).
- `GET /images/{ref}` → `tug_image::Image` as JSON (derive `Serialize` on `Image` in Task 1 if it isn't already).
- `DELETE /images/{ref}?force=` holds `image_gate.write()`. Task 4 adds an "image in use" check hook: `Daemon::containers_using(image_id) -> (any: bool, running: bool)`. Until Task 4 the hook returns `(false, false)`. In use and `!force` → conflict("image is being used by container <short>"). In use by a running container → conflict even with force. Then `remove_image`, then `gc(&daemon.in_use_chains())` (an empty set until Task 4), off-thread. Emits `image delete`. Returns `ImageDeleteResponse`.
- `POST /images/prune` holds `image_gate.write()`, then `prune_dangling` + `gc(in_use)` → `PruneResponse { deleted, space_reclaimed: gc.bytes_freed }`.
- Every Store call runs in `spawn_blocking`.
- `contrib/tugd.service`: `ExecStart=/usr/local/bin/tugd`, `KillMode=process`, `Delegate=yes`, `Restart=on-failure`, `LimitNOFILE=1048576`.

**Tests** (non-root, router via `tower::ServiceExt::oneshot` against a `Daemon` built on a tempdir root by a test-only `Daemon::for_tests(root) -> AppState` that skips the root/kernel checks):
- `sys::tests::parses_kernel_versions` (`"6.18.33.2-microsoft-standard-WSL2"`→(6,18), `"5.4.0-150-generic"`→(5,4), `"garbage"`→None).
- `sys::tests::random_ids_are_64_hex_and_distinct`.
- `error::tests::runtime_errors_map_to_codes` (NotRunning→409, Setup(not_found)→400 with exit_code 127).
- `api::images::tests::list_shows_none_tag_for_dangling` (populate the store with `put_image` + `put_blob` directly).
- `api::images::tests::inspect_missing_is_404_json`.
- `api::images::tests::pull_invalid_reference_is_400`.
- `api::images::tests::progress_stream_ends_with_error_line_on_failure` (unit-test the helper that turns `(UnboundedReceiver<PullProgress>, JoinHandle<Result<..>>)` into NDJSON lines).
- `events::tests::subscriber_receives_emitted_event`.
- `api::tests::version_reports_api_v1`.

**Commit:** `feat(tugd): daemon skeleton, socket, error mapping, events, image endpoints`

---

### Task 4: Container model — IDs, names, config merge, persistence, create/list/inspect/rm

**Files:** Create `crates/tugd/src/container/{mod.rs,config.rs}`, `crates/tugd/src/api/containers.rs`. Modify `daemon.rs` (add `containers: ContainerStore`, implement `containers_using`, `in_use_chains`) and `api/mod.rs`.

**Interfaces**
- Consumes: `Store::get_image(&self, name: &str) -> Result<Image>` (Task 1), `Store::get_blob(&self, d: &Digest) -> Result<Vec<u8>>`, `tug_image::oci::{ImageConfigFile, ContainerConfig}` (fields `user, env, entrypoint, cmd, working_dir, stop_signal: Option<..>`), `tug_runtime::environ::merge_env(base: &[String], overrides: &[String]) -> Vec<String>`, `tug_runtime::spec::DEFAULT_PATH`, `tug_runtime::cgroup::cpu_max(cpus: f64) -> Result<String>` (validation only), `tug_runtime::overlay::{is_mounted(target: &Path) -> Result<bool>, unmount(target: &Path) -> Result<()>}`, `tug_runtime::cgroup::Cgroup::{open(path), remove(&self) -> Result<()>}`, `sys::random_hex_id`, `Events::emit`, API types from Task 2.
- Produces:
  - `config.rs`: `#[derive(Serialize, Deserialize, Clone)] pub struct StoredConfig { pub id: String, pub name: String, pub created: u64, pub image: String /* as requested */, pub image_id: Digest, pub chain_ids: Vec<Digest> /* snapshot, bottom→top */, pub args: Vec<String>, pub env: Vec<String>, pub cwd: String, pub user: String, pub tty: bool, pub stdin: bool, pub mounts: Vec<MountSpec>, pub limits: tug_runtime::cgroup::Limits, pub network: NetworkSetting, pub hostname: String, pub stop_signal: Option<String>, pub auto_remove: bool, pub request: ContainerCreate }`. `pub fn merge(id: &str, name: &str, req: &ContainerCreate, image: &Image, cfg: &ImageConfigFile) -> Result<StoredConfig, ApiError>`.
  - `#[derive(Serialize, Deserialize, Clone, Default)] pub struct StoredState { pub state: ContainerState, pub shim_pid: Option<i32>, pub log_offset: u64 }`.
  - `mod.rs`: `pub struct Container { pub config: StoredConfig, pub dir: PathBuf, pub lock: tokio::sync::Mutex<()>, state: std::sync::Mutex<StoredState>, exited: tokio::sync::watch::Sender<u64> /* bumps on every exit */ }` with `pub fn state(&self) -> StoredState`, `pub fn update_state(&self, f: impl FnOnce(&mut StoredState)) -> io::Result<()>` (mutates, then atomically writes `state.json`: temp + fsync + rename), `pub fn subscribe_exit(&self) -> watch::Receiver<u64>`, `pub fn summary(&self) -> ContainerSummary`, `pub fn inspect(&self) -> ContainerInspect`, `pub fn short_id(&self) -> &str`.
  - `pub struct ContainerStore { root: PathBuf, map: std::sync::RwLock<BTreeMap<String, Arc<Container>>> }` with `pub fn load(root: &Path) -> io::Result<Self>` (reads every `containers/<id>/config.json`+`state.json`, skips and logs unreadable dirs), `pub fn resolve(&self, key: &str) -> Result<Arc<Container>, ApiError>`, `pub fn insert(&self, c: StoredConfig) -> Result<Arc<Container>, ApiError>`, `pub fn remove(&self, id: &str)`, `pub fn list(&self) -> Vec<Arc<Container>>`, `pub fn name_taken(&self, name: &str) -> bool`.
  - `pub fn random_name(taken: impl Fn(&str) -> bool) -> String` and `pub fn validate_name(name: &str) -> Result<(), ApiError>`.
  - `pub async fn remove_container(d: &AppState, c: &Arc<Container>, force: bool) -> Result<(), ApiError>` (lifecycle-aware; Task 5 adds the kill path).
  - Routes: `POST /v1/containers`, `GET /v1/containers?all=`, `GET /v1/containers/{id}`, `DELETE /v1/containers/{id}?force=`, `POST /v1/containers/prune`.

**Behaviour**
- `resolve`: exact ID, then exact name (an optional leading `/` is stripped), then a unique ID prefix (any length ≥1 of hex). Several prefix hits → conflict("multiple containers match …"). None → not_found("no such container: …").
- `validate_name`: `^[a-zA-Z0-9][a-zA-Z0-9_.-]*$`, ≤ 128 chars → else invalid. Taken → conflict.
- `random_name`: `adjective_noun` from two embedded lists (≥ 24 words each). On a collision, retry up to 10 times, then append `_<n>`.
- `merge` (Docker semantics):
  - entrypoint = `req.entrypoint` if `Some` (an empty vec clears it), else the image entrypoint.
  - cmd = `req.cmd` if `Some(non-empty)`. When `req.entrypoint` is `Some`, the image cmd is dropped (Docker resets Cmd when `--entrypoint` is given). Otherwise the image cmd is used.
  - args = entrypoint ++ cmd. Empty → invalid("no command specified").
  - env = `merge_env(image env, req.env)`. Add `PATH=DEFAULT_PATH` if absent. `HOSTNAME` is added by the runtime.
  - cwd = `req.working_dir` or the image `working_dir` or `/`. Must be absolute → else invalid.
  - user = `req.user` or the image user or `""`.
  - hostname = `req.hostname` or `id[..12]`. In host mode the hostname is the host's (`/proc/sys/kernel/hostname`, trimmed).
  - mounts: `source` must be an absolute existing host path and `destination` an absolute container path. Otherwise invalid ("named volumes are not supported" for non-absolute sources).
  - limits: `memory_bytes = req.memory` (must be ≥ 6 MiB if set, else invalid). `cpus` is validated with `cpu_max` (error → invalid). `pids = req.pids_limit`.
  - stop_signal from the image config.
- `POST /containers`: holds `image_gate.read()`. `get_image(req.image)` (NotFound → 404 with message `no such image: <ref>`; the CLI uses this to auto-pull). Read and parse the config blob. Generate the ID. Resolve or validate the name. `merge`. Create `containers/<id>/` 0700 with `logs/` inside. Write `config.json` and `state.json` (status created). Insert. Emit `container create`. → 201 `CreateResponse`. On any failure after mkdir, remove the dir.
- `GET /containers?all=false` → running only. `all=true` → everything. Sorted newest first.
- `DELETE /containers/{id}?force=`: takes `c.lock`. Running and `!force` → conflict("cannot remove running container …; stop it or use force"). Task 5's path for running+force: kill SIGKILL and await exit. Then: if `merged/` is mounted → `overlay::unmount`, then `is_mounted` must be false (else internal and nothing is deleted). Remove the cgroup (`Cgroup::open(cgroup_parent/id).remove()`, ignoring NotFound). `network.teardown(id)` (Task 5). `remove_dir_all(dir)`. `store.remove(id)`. Emit `container destroy`. → 204. The filesystem work runs in `spawn_blocking`.
- `POST /containers/prune`: removes every non-running container (created/exited/dead) → `PruneResponse` (space = 0 is acceptable; the field is reserved).
- `Daemon::containers_using(image_id)` scans the store. `Daemon::in_use_chains()` is the union of every container's `chain_ids`.

**Tests** (non-root): `container::config::tests::cmd_overrides_image_cmd_keeps_entrypoint`. `…::entrypoint_override_drops_image_cmd`. `…::empty_entrypoint_clears_it`. `…::no_command_is_invalid`. `…::env_override_and_default_path`. `…::relative_workdir_is_invalid`. `…::relative_volume_source_is_invalid`. `…::bad_cpus_is_invalid`. `container::tests::resolve_by_id_prefix_name_and_ambiguity`. `container::tests::random_names_avoid_taken`. `container::tests::validate_name_rules`. `container::tests::store_load_roundtrips_config_and_state` (insert, drop, `load` again). `api::containers::tests::create_then_list_all_and_inspect` (store image put directly with a config blob; `all=false` excludes it). `api::containers::tests::create_with_duplicate_name_is_409`. `api::containers::tests::create_unknown_image_is_404`. `api::containers::tests::rm_created_container_deletes_dir`. `api::images::tests::rmi_in_use_is_conflict_without_force`.

**Commit:** `feat(tugd): container store, config merge, create/list/inspect/rm`

---

### Task 5: Lifecycle — prepare, start, monitor, stop/kill/restart/wait, shim cgroup, recovery

**Files:** Create `crates/tugd/src/container/lifecycle.rs`, `crates/tugd/src/network.rs`. Modify `container/mod.rs`, `api/containers.rs`, `daemon.rs` (add `network: Arc<dyn Network>`), `main.rs` (call recovery).

**Interfaces**
- Consumes: `tug_runtime::overlay::mount_overlay(lowers_top_first: &[PathBuf], upper: &Path, work: &Path, target: &Path) -> Result<()>`, `overlay::{unmount, is_mounted}`, `Cgroup::create(parent: &Path, id: &str, limits: &Limits) -> Result<Self>`, `Cgroup::{open, path, remove}`, `Store::layer_dir(&self, chain_id: &Digest) -> PathBuf`, `RuntimeSpec { id, state_dir, rootfs, cgroup, hostname, process: ProcessSpec { args, env, cwd, user, tty, stdin }, mounts: Vec<BindMount { source, destination, readonly }>, network: NetworkMode, cleanup: Cleanup }`, `RuntimeSpec::validate(&self) -> Result<()>`, `proto::launch_shim(shim_bin: &Path, spec: &RuntimeSpec) -> Result<StartReply>`, `StartReply::{Started { pid, shim_pid, started_at }, Failed { error, setup: Option<SetupError> }}`, `SetupError::exit_code(&self) -> i32`, `ShimClient::{connect(path: &Path) -> Result<Self>, set_timeout(&self, Option<Duration>) -> Result<()>, request(&mut self, req: &Request) -> Result<(Response, Vec<OwnedFd>)>}`, `Request::{Kill { signal }, Wait, State}`, `Response::{Ok, Exited { exit }, Error { message, setup }}`, `proto::{encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>>, decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<Option<(T, usize)>>, read_exit_file(path: &Path) -> Result<Option<ExitStatus>>}`, `ExitStatus { code, signal, oom_killed, finished_at }`, `spec::{socket_path, exit_path, log_path}(state_dir: &Path) -> PathBuf`, `logfmt::decode_header(h: &[u8; HEADER_LEN]) -> io::Result<(Stream, u64, usize)>`, `logfmt::HEADER_LEN`.
- Produces:
  - `network.rs`: `pub struct PreparedNetwork { pub mode: NetworkMode, pub hosts_extra: Vec<String> /* "ip name" lines */, pub use_host_files: bool }`. `pub trait Network: Send + Sync { fn prepare(&self, id: &str, setting: &NetworkSetting) -> Result<PreparedNetwork, ApiError>; fn teardown(&self, id: &str); fn reconcile(&self, running: &HashSet<String>); }`. `pub struct BasicNetwork;` (None → `NetworkMode::None`, Host → `NetworkMode::Host` + `use_host_files`; teardown/reconcile are no-ops). Called from `spawn_blocking`.
  - `lifecycle.rs`: `pub async fn start(d: &AppState, c: &Arc<Container>) -> Result<(), ApiError>`, `pub async fn stop(d: &AppState, c: &Arc<Container>, timeout: Duration) -> Result<(), ApiError>`, `pub async fn kill(d: &AppState, c: &Arc<Container>, signal: i32) -> Result<(), ApiError>`, `pub async fn wait_exit(c: &Arc<Container>) -> WaitResponse`, `pub async fn recover(d: &AppState)`, `pub fn parse_signal(s: &str) -> Result<i32, ApiError>`, `pub fn render_hosts(hostname: &str, extra: &[String]) -> String`, `pub fn render_resolv_conf(host_resolv: &str) -> String`, `pub fn log_resume_offset(path: &Path) -> io::Result<u64>`.
  - Routes: `POST /v1/containers/{id}/start`, `/stop?t=` (default 10), `/kill?signal=` (default `KILL`), `/restart?t=`, `/wait`.

**Behaviour**
- **start** (holds `c.lock`): running → conflict("already running"). A live `shim.sock` (connect succeeds) → conflict. Then, in order, each step registering its undo:
  1. `log_offset = log_resume_offset(log_path)`.
  2. Overlay: lowers = `chain_ids.iter().rev().map(|c| store.layer_dir(c))`, `upper/`, `work/` created 0700, target `merged/`. If already mounted (a stale mount from a crash), unmount first.
  3. Cgroup: if `cgroup_parent/id` exists, `Cgroup::open(..).remove()` it first. `Cgroup::create(&cgroup_parent, id, &limits)`.
  4. `network.prepare(id, &setting)`.
  5. Files in the state dir (never in `merged/`): `hostname` (hostname + "\n"), `hosts` (host's `/etc/hosts` when `use_host_files`, else `render_hosts`), `resolv.conf` (host mode: a copy of `/etc/resolv.conf`; otherwise `render_resolv_conf` of `/run/systemd/resolve/resolv.conf` if it exists, else of `/etc/resolv.conf`). Bind them as `BindMount`s to `/etc/hostname`, `/etc/hosts`, `/etc/resolv.conf` (not readonly), followed by the user volumes.
  6. Build `RuntimeSpec` (cleanup default) and `validate()` (error → invalid). `launch_shim(&config.shim, &spec)` via `spawn_blocking`.
  - `Started`: write `shim_pid` into `<shim_cgroup>/cgroup.procs` (mkdir 0755 if missing; warn on failure). `update_state`: running, pid, started_at, shim_pid, log_offset, clear exit fields. Spawn the monitor. Emit `container start`.
  - `Failed { setup, error }`: the shim has removed only its socket. Undo network → cgroup → overlay. `update_state` exited with `exit_code = setup.exit_code()` or 125 and `error`. Return invalid(error) `.with_exit_code(..)` when `setup` is Some, else internal.
  - `launch_shim` `Err` (timeout or bad reply): if the socket is reachable, Kill(SIGKILL) + Wait through it. Then `Cgroup::remove`, unmount, network teardown, state dead. Return internal.
- **monitor** (one tokio task per running container): connect a `tokio::net::UnixStream` to `shim.sock`, write `encode_frame(&Request::Wait)`, read until `decode_frame::<Response>` yields a value.
  - `Exited { exit }`: record it.
  - Connect refused, EOF or decode error: `read_exit_file(exit_path)`. If it's `Some` → record it. Else → dead: Cgroup remove (kills orphans), unmount if mounted, error "shim exited without exit status".
  - Recording: `update_state`(exited/dead, finished_at, exit_code, signal, oom_killed, pid=None), `network.teardown(id)`, emit `container die` with attrs `{exitCode}`, bump the `exited` watch. If `auto_remove`, call `remove_container(force=false)`.
- **kill**: not running → conflict. `ShimClient` (5 s timeout) `Kill { signal }`. `Response::Error` whose message is NotRunning's text → conflict, otherwise internal. Signals are parsed by `parse_signal`: a number, `SIGTERM`, or `TERM` for the standard set (HUP INT QUIT KILL USR1 USR2 TERM STOP CONT WINCH, case-insensitive), else invalid.
- **stop** (holds `c.lock`): not running → Ok (no-op). Signal = `stop_signal` parsed or SIGTERM. Emit `container stop`. Kill(sig). Wait up to `t` on `subscribe_exit()` for a change. On timeout Kill(SIGKILL) and wait up to 10 s more (internal error if it still hasn't exited). Kill returning conflict because the container already exited counts as success.
- **restart**: stop, then start, under one lock acquisition (implement `start_locked`/`stop_locked` inner fns taking the guard).
- **wait**: if exited/dead → return the current exit at once. Otherwise await the next `exited` watch bump → `WaitResponse { status_code, oom_killed, signal }`. Created containers wait for their next exit.
- `remove_container(force=true)` on a running container: `kill(SIGKILL)` then await exit (10 s), before the Task 4 cleanup.
- **recover** (startup, before serving): for each container whose state says running: socket connect OK → keep running and spawn a monitor. Else, if `exit.json` exists → record the exit as above (no auto_remove race: call it after the loop). Else → dead with cleanup (Cgroup remove, unmount, teardown). Created/exited/dead stay as they are. Then remove the `auto_remove` containers that are now exited/dead. Finally `network.reconcile(&running_ids)`.
- `log_resume_offset`: walk headers from 0 (`decode_header` + skip `len`) and return the end of the last complete record (0 if the file is missing).
- `render_hosts`: `127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n` + extra lines + `127.0.1.1\t<hostname>\n`.
- `render_resolv_conf`: drop `nameserver` lines pointing at 127.0.0.0/8 or ::1. If none remain, append `nameserver 8.8.8.8` and `nameserver 8.8.4.4`. Keep `search`/`options`.

Sketch (monitor read loop):
```rust
async fn wait_on_shim(sock: &Path) -> Option<ExitStatus> {
    let mut s = tokio::net::UnixStream::connect(sock).await.ok()?;
    s.write_all(&proto::encode_frame(&Request::Wait).ok()?).await.ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Ok(Some((resp, _))) = proto::decode_frame::<Response>(&buf) {
            return match resp { Response::Exited { exit } => Some(exit), _ => None };
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 { return None; }
        buf.extend_from_slice(&chunk[..n]);
    }
}
// caller: wait_on_shim(..).await.or_else(|| proto::read_exit_file(&exit_path).ok().flatten())
```

**Tests** (non-root): `lifecycle::tests::parse_signal_names_numbers_and_rejects_junk`. `…::render_hosts_has_localhost_and_hostname`. `…::resolv_conf_drops_loopback_and_falls_back`. `…::resolv_conf_keeps_search_options_and_real_servers`. `…::log_resume_offset_ignores_torn_tail` (two records + 5 garbage bytes → offset = end of record 2; missing file → 0). `…::wait_on_shim_reads_exited_from_fake_socket` (a tokio `UnixListener` in a tempdir answers one `Exited` frame). `…::wait_on_shim_eof_returns_none`. `api::containers::tests::stop_on_created_is_noop_and_kill_is_conflict`. Root behaviour is covered in Task 9.

**Commit:** `feat(tugd): container lifecycle, shim monitor, stop escalation, recovery, network hook`

---

### Task 6: Logs, stats, system df/info counts

**Files:** Create `crates/tugd/src/logs.rs`, `crates/tugd/src/api/streams.rs` (logs + stats parts). Modify `crates/tugd/src/sys.rs` (inotify), `api/mod.rs`.

**Interfaces**
- Consumes: `logfmt::{decode(buf: &[u8]) -> io::Result<Option<(Record, usize)>>, Record { stream: Stream, ts_nanos: u64, data: Vec<u8> }, Stream::{Stdout, Stderr, Exit}}`, `Cgroup::stats` + `memory_inactive_file` (Task 2), `tug_api::stream::{encode_frame, STDOUT, STDERR, CONTENT_TYPE}`, `Container::{state, subscribe_exit}`.
- Produces:
  - `logs.rs`: `pub struct LogOptions { pub follow: bool, pub tail: Option<usize>, pub timestamps: bool, pub stdout: bool, pub stderr: bool, pub from_offset: Option<u64> }`. `pub fn read_records(buf: &[u8]) -> (Vec<Record>, usize /* consumed */)`. `pub fn tail_lines(records: &[Record], n: usize) -> Vec<Record>` (keeps the last n lines across both streams, splitting records at `\n`). `pub struct LineStamper` with `pub fn stamp(&mut self, rec: &Record, out: &mut Vec<u8>)` (prefixes `rfc3339_nanos(ts) + " "` at each line start, tracking line-start per stream). `pub fn rfc3339_nanos(ts_nanos: u64) -> String` (`2026-12-04T10:00:00.123456789Z`, civil-from-days, no chrono). `pub struct LogFollower` with `pub fn open(dir: &Path, log: &Path, offset: u64) -> io::Result<Self>` and `pub async fn next_chunk(&mut self, exited: &mut watch::Receiver<u64>, done: impl Fn() -> bool) -> io::Result<Option<Vec<Record>>>` (`None` = finished).
  - `sys.rs`: `pub struct Inotify` with `pub fn watch_dir(dir: &Path) -> io::Result<Self>` (`IN_MODIFY|IN_CREATE|IN_CLOSE_WRITE`, `IN_NONBLOCK|IN_CLOEXEC`) and `pub async fn changed(&self) -> io::Result<()>` (tokio `AsyncFd`, drains the events).
  - Routes: `GET /v1/containers/{id}/logs?follow=&tail=&timestamps=&stdout=&stderr=` (stdout/stderr default true; `tail` is a number or `all`), `GET /v1/containers/{id}/stats?stream=` (default true), `GET /v1/system/df`. `/v1/info` now fills container counts.

**Behaviour**
- Logs body: `Content-Type: application/vnd.tug.stream`, framed with `tug_api::stream::encode_frame` (stdout/stderr only; Exit records in the log, if any, are skipped). Read the whole file (`spawn_blocking`), apply the stream filter, `tail`, and timestamps. With `follow`, continue through a `LogFollower` from the consumed offset until the container is not running and the file has no new data. Without `follow`, end after the snapshot. A missing log file gives an empty body.
- `LogFollower::next_chunk`: read any new bytes from the open file (keep a partial-record buffer). If there are records, return them. Else, if `done()` (container not running) → read once more and return `None` if still empty. Else `select!` on `inotify.changed()`, `exited.changed()`, and a 1 s tick (a safety net against missed events).
- Stats (`stream=true`): NDJSON `StatsSample` once per second. `stream=false`: one JSON sample. `memory_usage = memory_current.saturating_sub(memory_inactive_file)`. `cpu_percent = Δcpu_usage_usec / Δwall_usec * 100` (0 for the first streamed sample; for the one-shot, take two samples 100 ms apart). Not running → conflict. A streaming read error (cgroup gone after exit) ends the stream.
- `system/df`: images_size = sum of `Image.size` over the distinct images. layers = number of `layers/` entries. containers_size = recursive size of each `upper/` (`spawn_blocking`; symlinks not followed).

Sketch (civil-from-days):
```rust
fn civil(days: i64) -> (i64, u32, u32) { // Howard Hinnant
    let z = days + 719_468; let era = z.div_euclid(146_097); let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
```

**Tests** (non-root): `logs::tests::rfc3339_known_instants` (0 → `1970-01-01T00:00:00.000000000Z`; 1_733_306_400_123_456_789 → `2024-12-04T10:00:00.123456789Z`). `logs::tests::tail_counts_lines_across_streams_and_split_records`. `logs::tests::stamper_prefixes_each_line_once_across_partial_records`. `logs::tests::read_records_stops_at_partial_tail`. `logs::tests::follower_yields_appended_records_then_finishes` (tempdir file, append from a task, `done` flips after the second append). `api::streams::tests::logs_endpoint_frames_and_filters_stderr` (write a `container.log` with `logfmt::encode` into a created container's dir; request `stdout=false`; decode with `FrameDecoder`). `api::streams::tests::stats_on_created_is_conflict`.

**Commit:** `feat(tugd): logs with tail/timestamps/follow, stats streaming, system df`

---

### Task 7: Attach and exec over HTTP upgrade; resize

**Files:** Modify `crates/tugd/src/api/streams.rs`, `api/mod.rs`, `container/lifecycle.rs` (attach exit frame hook).

**Interfaces**
- Consumes: `hyper::upgrade::on(&mut Request<Body>) -> OnUpgrade`, `hyper_util::rt::TokioIo`, `ShimClient::request` with `Request::Attach` → `(Response::Attached, vec![fd])`, `Request::Exec { spec: ExecSpec }` → `(Response::ExecStarted { exec_id, pid }, vec![fd])`, `Request::Resize { rows, cols }`, `Request::ResizeExec { exec_id, rows, cols }`, `ExecSpec { args, env, cwd: Option<String>, user: Option<String>, tty, stdin }`, `ExecSpec::validate`, `logfmt::decode` + `Record::exit_code(&self) -> Option<i32>`, `LogFollower` (Task 6), `tug_api::stream::{encode_frame, encode_exit, UPGRADE_PROTO}`, `ExecCreate`, `ExecStarted`.
- Produces routes: `POST /v1/containers/{id}/attach?stdin=&logs=` (upgrade), `POST /v1/containers/{id}/resize?h=&w=`, `POST /v1/containers/{id}/exec` (body `ExecCreate`; upgrade, or JSON `ExecStarted` when `detach`), `POST /v1/containers/{id}/exec/{exec_id}/resize?h=&w=`. Helper `pub fn upgrade_response() -> Response` (101, `Connection: Upgrade`, `Upgrade: tug-stream`).
- The request must carry `Connection: Upgrade` + `Upgrade: tug-stream`, else 400 invalid.

**Behaviour**
- **attach**: the container must be running or exited (exited + `logs=true` replays the last run and then sends the exit frame; created → conflict "container not started"). Validate everything and acquire the resources before returning 101: when `stdin=true` and `config.stdin`, get the shim attach fd (blocking client in `spawn_blocking`) → `tokio::net::UnixStream::from_std` (set nonblocking). Snapshot the `exited` receiver and `log_offset`. After the upgrade, run three concurrent parts and finish when output is done:
  - *output*: `LogFollower::open(.., from = logs ? log_offset : current EOF)`, writing each stdout/stderr record as a frame to the upgraded connection until the follower finishes (the container exited and the log drained). Then write `encode_exit(state.exit_code.unwrap_or(-1))` and shut down the write side.
  - *stdin*: copy client bytes → shim attach socket. On client EOF → `shutdown(Write)` on the shim socket (closes container stdin).
  - *drain*: read and discard the shim attach socket's output (Plan 2: a slow attach client is dropped).
  - The upgraded connection closing early cancels the parts. The container keeps running.
- **resize**: running and `tty` → `Request::Resize`. Not a tty → invalid. h/w must be 1..=u16::MAX.
- **exec**: running, else conflict. Build `ExecSpec` from `ExecCreate` (`cwd: working_dir`, `user`) and `validate()` → invalid. Shim `Exec` via `spawn_blocking`. `Response::Error { setup: Some(e) }` → invalid with `exit_code(e.exit_code())`. Other errors → internal.
  - `detach`: drop the fd at once (Plan 2: non-TTY stdin is closed, output discarded, the process keeps running) → 201 JSON `ExecStarted`.
  - Else upgrade. *output*: read the exec socket, `logfmt::decode` records. Stdout/stderr → frames. An Exit record (stream 3, `exit_code()`) → `encode_exit(code)`, shut down, done. Socket EOF with no Exit record → close without an exit frame (the client reports unknown status). *stdin*: client bytes → exec socket, client EOF → `shutdown(Write)`.
- **exec resize**: `Request::ResizeExec { exec_id, rows: h, cols: w }`. Shim error → not_found("no such exec").
- Bridging uses `tokio::io::split` on `TokioIo<Upgraded>`. Frame writes use `write_all`. No unbounded buffering: read 32 KiB at a time.

Sketch (exec output pump):
```rust
let mut buf = Vec::with_capacity(64 * 1024); let mut chunk = vec![0u8; 32 * 1024]; let mut out = Vec::new();
loop {
    while let Some((rec, used)) = logfmt::decode(&buf)? {
        buf.drain(..used); out.clear();
        if let Some(code) = rec.exit_code() { stream::encode_exit(code, &mut out); w.write_all(&out).await?; w.shutdown().await?; return Ok(()); }
        let s = if rec.stream == logfmt::Stream::Stderr { stream::STDERR } else { stream::STDOUT };
        stream::encode_frame(s, &rec.data, &mut out); w.write_all(&out).await?;
    }
    let n = sock_r.read(&mut chunk).await?; if n == 0 { return Ok(()); } // no exit record: unknown status
    buf.extend_from_slice(&chunk[..n]);
}
```

**Tests** (non-root; a fake shim is a tokio `UnixListener` in a tempdir that answers framed `Request`s and passes a socketpair end with `proto::send_frame(sock, frame, &[fd])` from a blocking thread):
- `api::streams::tests::exec_bridges_output_and_exit_frame`: the fake shim writes `logfmt::encode(Stdout, "hi")` + `encode_exit(3)` to the exec socket. The test drives the upgrade with `hyper::client::conn::http1` over a `tokio::io::duplex`, serving the router with `hyper::server::conn::http1::Builder::serve_connection(..).with_upgrades()`. It asserts the frames `Stdout("hi")`, `Exit(3)`.
- `…::exec_eof_without_exit_record_closes_without_exit_frame`.
- `…::exec_setup_error_maps_to_exit_code_127`.
- `…::exec_requires_upgrade_headers`.
- `…::attach_created_container_is_conflict`.
- `…::resize_non_tty_is_invalid`.

(To make the fake shim reachable, containers in these tests are inserted with state running and a `shim.sock` in their dir. The handlers only use the socket path.)

**Commit:** `feat(tugd): attach and exec streams over HTTP upgrade, tty resize`

---

### Task 8: `tug` CLI — client library and non-streaming commands

**Files:** Create `crates/tug/{Cargo.toml, src/lib.rs, src/client.rs, src/format.rs, src/main.rs}`. Add the workspace dep `tug = { path = "crates/tug" }`. Deps: `tug-api, hyper, hyper-util, http-body-util, bytes, tokio (rt, macros, net, io-util, io-std, signal, time, sync), futures, serde, serde_json, clap, libc`.

**Interfaces**
- Consumes: the tug-api types (Tasks 1–2), `ApiError`, `PullProgress`, `ImageSummary`, `tug_api::stream::FrameDecoder`.
- Produces (`tug::client`):
  - `pub fn socket_path() -> PathBuf` (`TUG_HOST`, with `unix://` stripped; default `/run/tug/tug.sock`).
  - `pub enum ClientError { Connect(PathBuf, io::Error), Api(ApiError), Http(String), Decode(String) }` (thiserror) with `pub fn exit_code(&self, engine: bool) -> i32` (`Api` with `exit_code` → that code; otherwise 125 if `engine` else 1).
  - `pub struct Client { path: PathBuf }` with `pub fn new(path: PathBuf) -> Self`, `pub async fn get<T: DeserializeOwned>(&self, path_q: &str) -> Result<T, ClientError>`, `pub async fn post<B: Serialize, T: DeserializeOwned>(&self, path_q: &str, body: Option<&B>) -> Result<T, ClientError>` (204/empty body → `T = ()` via a `serde_json::from_slice(b"null")` fallback), `pub async fn delete<T: DeserializeOwned>(&self, path_q: &str) -> Result<T, ClientError>`, `pub async fn stream_lines(&self, method: Method, path_q: &str, body: Option<Vec<u8>>) -> Result<impl Stream<Item = Result<Bytes, ClientError>>, ClientError>` (raw chunked body for NDJSON / framed logs), `pub async fn upgrade(&self, path_q: &str, body: Option<Vec<u8>>) -> Result<TokioIo<Upgraded>, ClientError>`.
  - `tug::format`: `pub fn parse_memory(s: &str) -> Result<u64, String>` (`512m`, `1g`, `1024k`, `1048576`, `b` suffix; case-insensitive; binary units), `pub fn human_size(bytes: u64) -> String` (`7.8MB` style as Docker, base 1000), `pub fn human_ago(ns: u64, now_ns: u64) -> String` (`3 seconds ago`, `About a minute ago`, `5 minutes ago`, `2 hours ago`, `3 days ago`), `pub fn status_text(s: &ContainerState, now_ns: u64) -> String` (`Created`, `Up 5 minutes`, `Exited (3) 2 seconds ago`, `Dead`), `pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String` (columns padded with 3 spaces, as Docker), `pub fn short_id(id: &str) -> &str` (12 chars; `sha256:` stripped).
- Commands (clap derive, `#[command(name = "tug")]`): `pull IMAGE`, `images [-q] [--format json]`, `rmi [-f] IMAGE...`, `create <run flags> IMAGE [CMD...]`, `start ID...`, `stop [-t N] ID...`, `restart [-t N] ID...`, `kill [-s SIG] ID...`, `rm [-f] ID...`, `ps [-a] [-q] [--format json]`, `logs [-f] [--tail N] [-t] ID`, `inspect ID...` (tries a container, then an image; prints a JSON array), `stats [--no-stream] ID`, `wait ID...`, `version`. Task 9 adds `run`, `exec`. A shared `#[derive(Args)] struct CreateFlags { -e/--env (repeat), -v/--volume (repeat), --name, --entrypoint, -w/--workdir, -u/--user, -m/--memory, --cpus, --pids-limit, --network (none|host), -h/--hostname, --rm, -i/--interactive, -t/--tty }` with `fn to_request(&self, image: String, cmd: Vec<String>) -> Result<ContainerCreate, String>`. Trailing args: `#[arg(trailing_var_arg = true, allow_hyphen_values = true)]`.

**Behaviour**
- HTTP: one `tokio::net::UnixStream` per request, `hyper::client::conn::http1::handshake(TokioIo::new(stream))`, spawn the connection future (`.with_upgrades()` on upgrade requests). Request URI path `/v1/...`, `Host: tug`. A non-2xx body is parsed as `ApiError` (fallback `Http(status + text)`). A connect failure → `Connect` with the message "cannot connect to the tug daemon at <path>: is tugd running?".
- `-e KEY` without `=` takes the value from the CLI's environment (skipped if unset). `-v host:ctr[:ro|:rw]`: host is made absolute against cwd. Anything else → client error. `--entrypoint ""` → `Some(vec![])`. `--entrypoint "a b"` → `Some(vec!["a b"])` (not split, as Docker). `--memory` via `parse_memory`. `--network` accepts only `none|host` in Plan 3.
- `pull`: prints one line per layer status change to stdout (`<short digest>: Downloading 12.3MB/40MB` is rewritten in place only when stdout is a tty, otherwise only `Pull complete`/`Already exists` lines), then `Digest: …` / `Status: Downloaded …`. An `Error` line → stderr, exit 1.
- `create` without the image locally (404 whose message starts with `no such image`): print `Unable to find image '<ref>' locally` to stderr, pull (progress to stderr), retry once. Print the ID.
- Multi-target commands (`start/stop/kill/rm/rmi/wait`) print each name/ID on success, keep going on error (printed to stderr), and exit 1 if any failed. `wait` prints status codes.
- `logs`: decode frames, stdout→stdout, stderr→stderr. `-f` streams until the body ends.
- `stats`: a table refreshed per sample (on a tty, clear the screen with `\x1b[2J\x1b[H`). `--no-stream` prints one.
- Exit codes: `main` returns `ExitCode`. Clap usage errors use clap's exit (2). Client errors 1. Engine errors in `create` 125.

**Tests** (non-root): `format::tests::parse_memory_units_and_errors`. `format::tests::human_ago_buckets`. `format::tests::status_text_variants`. `format::tests::table_aligns_columns`. `main` tests (in `src/main.rs` `mod tests`, via `Cli::try_parse_from`): `run_flags_parse_trailing_command_with_hyphens` (`tug create alpine ls -la`). `env_without_value_reads_environment`. `volume_spec_parsing_and_ro`. `empty_entrypoint_clears`. `network_rejects_bridge_for_now`. `client::tests::socket_path_honours_tug_host_unix_prefix`. `client::tests::api_error_exit_code_mapping`. `client::tests::get_against_fake_server` (an axum router served on a tempdir `UnixListener`; `Client::get` returns the JSON; 404 maps to `ClientError::Api` with code NotFound).

**Commit:** `feat(tug): CLI client library and image/container management commands`

---

### Task 9: `run`/`exec`/`-it` streams, exit codes, root integration suite

**Files:** Create `crates/tug/src/{run.rs,tty.rs}`. Modify `crates/tug/src/main.rs`. Modify `crates/tug-runtime/src/testing.rs` (add `fixture_image`). Create `crates/tugd/tests/support/mod.rs`, `crates/tugd/tests/root_daemon.rs`. Modify `crates/tugd/Cargo.toml` (dev-deps `tug`, `tug-runtime` with `test-support`, `tug-image`).

**Interfaces**
- Consumes: `Client::{post, upgrade, get}` (Task 8), `FrameDecoder`/`Frame` (Task 2), routes from Tasks 5–7, `tug_runtime::testing::{image_layers(store: &Store) -> io::Result<Vec<PathBuf>>, unique_id(tag: &str) -> String, TEST_CGROUP_PARENT}`, private `testing::commit`, `Store::{put_blob, put_image}`, `ImageConfigFile`, `ImageRecord { reference, manifest_digest, config_digest, chain_ids, size, created }`.
- Produces:
  - `tty.rs`: `pub struct RawMode` (`fn enable(fd: RawFd) -> io::Result<Self>` via `libc::tcgetattr`/`cfmakeraw`/`tcsetattr`, restored on `Drop`), `pub fn window_size(fd: RawFd) -> Option<(u16, u16)>` (`TIOCGWINSZ`, rows/cols), `pub fn is_tty(fd: RawFd) -> bool`.
  - `run.rs`: `pub async fn pump(io: TokioIo<Upgraded>, stdin: bool) -> Result<Option<i32>, ClientError>` (frames → stdout/stderr; returns the exit code, or `None` if the stream ended without an exit frame; when `stdin`, copies tokio stdin → connection and half-closes on EOF). `pub async fn forward_resize(client: Client, resize_path: String)` (initial resize, then one per SIGWINCH).
  - `testing::fixture_image(store: &Store, reference: &str) -> io::Result<ImageRecord>`: commits the fixture layers, writes a config blob (`ImageConfigFile { architecture: host, os: "linux", config: ContainerConfig { env: Some(["PATH=/bin"]), cmd: Some(["sh"]), .. }, rootfs: RootFs { kind: "layers", diff_ids: <chain ids bottom→top> } }`) and a manifest-placeholder blob, `put_image`, returns the record (`chain_ids` bottom→top = `[bin, etc]`).
  - CLI: `run <CreateFlags> [-d] IMAGE [CMD...]`, `exec [-i] [-t] [-d] [-e ..] [-w ..] [-u ..] ID CMD...`.

**Behaviour**
- **run**: `create` (with auto-pull, as in Task 8) → `-d`: `start`, print the ID, exit 0. Otherwise:
  - (1) `-t` with stdin a tty → `RawMode::enable(0)`.
  - (2) `POST start` (an error with `exit_code` → print it, exit with that code (126/127). Other errors → 125. When `--rm` and start failed, `DELETE ?force=true` the container).
  - (3) `upgrade("/containers/{id}/attach?logs=true&stdin={i}")`.
  - (4) with `-t`, spawn `forward_resize(…/resize)`.
  - (5) `pump`. Exit code = the exit frame. No exit frame → `POST wait` and use `status_code`. If that fails → 125.
  - Restore the terminal before printing errors or exiting (the guard drops before `std::process::exit`).
- **exec**: body `ExecCreate`. `-d` → POST returns `ExecStarted`, exit 0. Else upgrade `/containers/{id}/exec`, with `-t`: raw mode + `forward_resize(…/exec/{exec_id}/resize)`. The exec_id comes from the response header `X-Tug-Exec-Id`, which Task 7's handler must set on the 101 response (add it there if missing). Exit code = the exit frame. A setup error (400 with `exit_code`) → that code. No exit frame → stderr "exec ended without exit status", 125.
- `-i` without a tty: stdin is piped and EOF half-closes. Without `-i`: stdin is not read.
- Terminal restore also runs on Ctrl-C paths: in raw mode Ctrl-C is a byte sent to the container, so there's no signal handling beyond SIGWINCH.

**Root test harness** (`crates/tugd/tests/support/mod.rs`, `#![cfg(feature = "root-tests")]`): `pub struct Daemon { pub root: TempDir, pub socket: PathBuf, child: std::process::Child, pub client: tug::client::Client }`.
- `Daemon::start()`: tempdir root. `Store::open(root)` → `fixture_image(&store, "tug-test/fixture:latest")` → drop the store. Spawn `env!("CARGO_BIN_EXE_tugd")` with `--root <root> --socket <root>/tug.sock --shim <dir of CARGO_BIN_EXE_tugd>/tug-shim --cgroup-parent /sys/fs/cgroup/tug-test --shim-cgroup /sys/fs/cgroup/tug-test-shims`. Poll the socket up to 5 s.
- `restart(&mut self)`: SIGKILL tugd, respawn with the same root.
- `Drop`: force-remove all containers via the API, kill tugd.
- Tests use a `#[tokio::test(flavor = "current_thread")]` runtime and the `Client` API directly (create/start/attach/pump-like helper `run_capture(&Daemon, ContainerCreate) -> (stdout, stderr, code)` built on `Client::upgrade` + `FrameDecoder`).

**Root tests** (`crates/tugd/tests/root_daemon.rs`, all root-only):
- `run_captures_output_and_exit_code`: `sh -c 'echo out; echo err >&2; exit 3'` → "out\n", "err\n", 3.
- `pid1_and_hostname`: `sh -c 'echo $$; cat /etc/hostname'` → "1" and the short ID.
- `memory_limit_oom_kills`: `-m 16m`, `dd if=/dev/zero of=/dev/shm/f bs=1M count=64` → wait gives `oom_killed: true`.
- `command_not_found_is_127`: start returns 400 with `exit_code: 127`, and inspect shows exited 127.
- `exec_runs_inside_and_returns_code`: running `sleep 100`, exec `sh -c 'echo $$; exit 5'` → output ≠ "1", exit frame 5.
- `stdin_roundtrip_with_interactive`: `-i cat`, send "abc", half-close → "abc", code 0.
- `tty_mode_sees_a_terminal`: `-t sh -c 'test -t 1 && echo yes'` → output contains "yes".
- `logs_follow_streams_until_exit`: `sh -c 'echo a; sleep 1; echo b'` started detached, `logs?follow=true` collects "a\nb\n" and ends.
- `stop_escalates_to_sigkill`: `sh -c 'trap "" TERM; sleep 100'`, `stop?t=1` → exit 137 within 5 s.
- `container_survives_daemon_restart`: run `sleep 100` detached, `restart()` the daemon → ps shows running with the same pid, then stop → exited.
- `dead_detected_after_shim_killed_during_downtime`: run `sleep 100`, SIGKILL tugd, SIGKILL the shim (`shim_pid` from `state.json`), restart → status dead, cgroup dir gone, `merged/` unmounted.
- `auto_remove_cleans_up_state_dir`: `--rm` `true` → after wait, inspect 404 and `containers/<id>` gone.
- `rmi_conflicts_while_container_exists`: create (not started) → `DELETE /images/tug-test/fixture:latest` → 409.
- `stats_reports_memory_and_pids`: running `sleep 100`, `stats?stream=false` → `pids ≥ 1`, `memory_usage > 0`.
- `restart_preserves_logs_and_appends`: `sh -c 'echo run'`, start twice (start-after-exit) → logs contain "run" twice.
- `#[ignore] pulls_busybox_from_docker_hub_and_runs`: `POST /images/pull busybox:1.36`, run `busybox echo ok`.

**End-of-plan verification (controller, once):**
1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets --features tugd/root-tests,tug-runtime/root-tests,tug-shim/root-tests,tug-image/root-tests -- -D warnings`
3. `cargo test --workspace`
4. Root suite. Build the shim into the same target dir first, so it sits next to `tugd`:
   `sudo -S -p '' -E env "PATH=$PATH" CARGO_TARGET_DIR=target/root sh -c 'cargo build -p tug-shim && cargo test -p tugd --features tugd/root-tests' < "$TUG_SUDO_FILE"`
   (Plan 2's root suites for tug-runtime/tug-shim/tug-image should run in the same session if they haven't been run as real root yet.)

**Tests** (non-root, in this task): `tty::tests::is_tty_false_for_pipe`. `run::tests::pump_writes_frames_and_returns_exit` (`tokio::io::duplex` standing in for the upgraded IO; make `pump` generic over `AsyncRead + AsyncWrite + Unpin` with injectable writers for stdout/stderr). `run::tests::pump_without_exit_frame_returns_none`. `main::tests::exec_flags_parse`.

**Commit:** `feat(tug): run/exec with attach streams and tty; tugd root integration suite`

---

## Spec coverage (§1, §2 GC, §3, §5, §6)

| Spec requirement | Task |
|---|---|
| `tugd`: tokio current-thread, HTTP over `/run/tug/tug.sock` 0660 group `tug`, `/v1` prefix | 3 |
| State as plain files under `/var/lib/tug`, rebuilt on startup | 4 (store load), 5 (recover) |
| `/version /info /system/df` | 3, 6 |
| `/events` NDJSON, actions create/start/die/stop/destroy/pull/delete | 3 (bus), 4, 5 (emit sites) |
| `/images/pull` NDJSON progress, `GET /images`, `GET|DELETE /images/{ref}`, `/images/prune` | 3 |
| `rmi` conflict unless `-f` and not running; dangling prune; layer GC with container refcounts | 1, 3, 4 |
| create: 64-hex ID, 12-char short, random `adjective_noun`, unique names, config merge, persisted config/state | 4 |
| start: overlay, cgroup (memory/cpu/pids), netns hook, hostname/hosts/resolv.conf, shim launch, `running` | 5 |
| start cleans up in reverse on partial failure | 5 |
| stop: SIGTERM/StopSignal, grace `-t` (10 s), SIGKILL; kill via the shim (`pidfd_send_signal`) | 5 |
| restart = stop + start | 5 |
| wait | 5 |
| Daemon restart recovery: live socket → running; exit.json → exited; else dead | 5 |
| Logs: `--tail`, stream filter, timestamps, `-f` via inotify until exit | 6 |
| Stats from cgroup, streamed 1/s (veth counters: Plan 4) | 6 |
| attach (HTTP upgrade) with `[stream:u8][len:u32]` framing and exit control frame | 2, 7 |
| exec over an upgraded stream, exit code to the client, `-d` | 7, 9 |
| `/containers/prune` | 4 |
| Errors `{code,message}` 404/409/400/500; lookup by ID/prefix/name; ambiguous → conflict | 2, 3, 4 |
| CLI: clap, Docker-like flags/tables, `--format json`, `-it` raw + SIGWINCH, `run` = create+start+attach+wait(+rm), exit codes 1/125/126/127, `TUG_HOST` | 8, 9 |
| Kernel ≥ 5.12 checked at startup | 3 |
| Network modes `none`/`host`; Plan 4 hook for netns | 5 |
| Unit tests: ID/name resolution, config merge, stream framing, CLI parsing, log codec use | 2, 4, 6, 8 |
| Integration (root): PID 1, hostname, OOM, exec, `logs -f`, survives daemon restart, `--rm`, `rmi` conflict | 9 (`-p` reachability: Plan 4) |

## Carry-forward mapping (binding obligations)

| Obligation (source) | Where |
|---|---|
| P1: ID-keyed index + tag map, `<none>` images | 1 |
| P1: locking inside tug-image (index mutex, per-chain single-flight, `flock` on `<root>/lock`) | 1 (+ daemon `image_gate`, 3) |
| P1: sync fs work off the async runtime | 1 (pull), 3 (Store calls in `spawn_blocking`) |
| P1: registry host validation; NoMatchingPlatform/UnsupportedMediaType → 4xx; https realm for creds; stray `.tmp*` sweep | 1 |
| P1: credentials loading from auth.json | 1 (`load_credentials`), 3 (`--auth-file`) |
| P1: container config snapshots full `chain_ids` | 4 (`StoredConfig.chain_ids`), used by gc `in_use` 3/4 |
| P2: launch_shim/ShimClient from spawn_blocking; client unusable after error; one Wait per running container | 5 (decision 3: async Wait over `encode_frame`/`decode_frame`, allowed by Plan 2 decision 1) |
| P2: per-container lock across start/stop/rm; no shim launch while a live `shim.sock` exists | 4, 5 |
| P2: prepare order overlay → cgroup → netns → files as BindMounts; Failed/launch-error cleanup paths | 5 |
| P2: recovery rules incl. dead → kill+remove cgroup, unmount | 5 |
| P2: restart/start-after-exit recreates cgroup + overlay; log appended | 5, test in 9 |
| P2: stop escalation; Kill after exit → NotRunning handling | 5 |
| P2: run output without losing early output; one attach per container with fan-out | 7 (log-follow design, decision 1; one shim attach per HTTP attach for stdin — multi-client stdin fan-out deferred, see below) |
| P2: read attach/exec streams promptly; EOF w/o Exit = unknown; Wait for signal/oom | 7, 9 |
| P2: logs via `logfmt::decode` on own buffer; split lines for timestamps | 6 |
| P2: stats via `Cgroup::stats`, memory minus inactive_file, validate `--cpus` at API | 2, 4, 6 |
| P2: shim cgroup / KillMode=process; tugd not subreaper; oom_score_adj; default ulimits decided | 5 (decision 4), 3 (unit file), decision 8 |
| P2: kernel ≥ 5.12 check; shim next to tugd; 0700 dirs | 3 |
| P2: overlay lowers from snapshotted chain (rev); `StartReply::Failed { setup }` → 126/127 | 5, 9 |
| P2: logfmt → HTTP framing for attach/exec/logs | 6, 7 |
| P2: leave `RuntimeSpec.cleanup` default | 5 |
| P2: `rm` unmounts and verifies before `remove_dir_all` | 4 |
| P2: on EOF/refused while waiting read `exit.json` before declaring dead | 5 |
| P2: `exec -d` drops the exec socket | 7 |
| P2: shim SIGTERM disposition vs systemd stop | 3 (`KillMode=process` in `contrib/tugd.service`) |
| P2: `no_new_privs` always set | No change needed. It's a documented deviation; nothing to implement |

## Self-review

- **Placeholders:** none. Code is intentionally not pre-written (lean format). Every task names its files, the exact consumed signatures (copied from `539b13a`), the produced public items, the behaviour including errors/locking/cleanup, named tests and a commit message.
- **Cross-task names checked:** `Image`, `RemoveOutcome`, `prune_dangling`, `StoreLocked`, `load_credentials` (1) are used in 3/4. `ApiError::with_exit_code`, `stream::{encode_frame, encode_exit, FrameDecoder, Frame}`, `ContainerCreate`, `NetworkSetting`, `StatsSample`, `memory_inactive_file` (2) are used in 4–9. `Daemon`, `AppState`, `Events::emit`, `image_gate` (3) are used in 4–7. `StoredConfig`, `Container::{update_state, subscribe_exit}`, `ContainerStore::resolve`, `remove_container` (4) are used in 5–7. `Network`, `lifecycle::{start, stop, kill, wait_exit, recover, log_resume_offset}` (5) are used in 6/7/9. `LogFollower` (6) is used in 7. `Client`, `ClientError::exit_code`, `CreateFlags` (8) are used in 9.
- **Risk notes for implementers:** check `logfmt::Record`'s real field names before use. axum 0.8 wildcard routes are `{*rest}`. `axum::serve` supports upgrades with `UnixListener` in 0.8. If a version mismatch blocks that, serve each accepted stream with `hyper_util::server::conn::auto` or `hyper::server::conn::http1::Builder::serve_connection(..).with_upgrades()` via `hyper_util::service::TowerToHyperService`.
- **Not verified:** nothing in this plan was compiled (by design). The first compile happens in each task.

## Out of scope / carried forward

- **Plan 4 (networking):** `bridge` mode (a `NetworkSetting::Bridge` variant, a `Network` impl returning `NetworkMode::Netns("/run/tug/netns/<id>")` + hosts entries, `teardown`, startup `reconcile`), `-p` port publishing and its root test, veth counters in stats. Default `--network` becomes `bridge`.
- **Multi-client attach stdin fan-out:** each HTTP attach with `stdin=true` opens its own shim attach socket (the shim supports several). Two concurrent `-i` attachers would both feed stdin, and the first EOF closes container stdin for everyone (Plan 2 semantics). One-attach-with-fan-out is deferred, since `run` is the only v1 attacher.
- **Detach keys (Ctrl-P Ctrl-Q), `tug attach` command, `start -a`, `login`, `image prune` CLI, `container prune` CLI, `system df` CLI:** the API endpoints exist where listed. Those CLI verbs can be added later.
- **Log rotation** (unbounded `container.log`), **seccomp**, **userns remap**, **`/dev/console` for TTYs:** v1 non-goals or deferred per spec/Plan 2.
- **Default rlimits for containers:** inherited from tugd (systemd sets `LimitNOFILE=1048576`). There's no per-container `--ulimit` in v1.
- **Static musl shim / shim RSS measurement:** Plan 5.

## Execution notes (carry-forward)

- **Status:** all 9 tasks are implemented and reviewed. Workspace tests, clippy (including the root-tests features) and fmt are clean. **The root suites for Plans 2 and 3 have not run since Plan 3 landed**, because the sudo secret expired. Run them first:
  `sudo -S -p '' -E env "PATH=$PATH" CARGO_TARGET_DIR=target/root sh -c 'cargo build -p tug-shim && cargo test -p tugd --features tugd/root-tests' < "$TUG_SUDO_FILE"`
  plus the Plan 2 command for tug-runtime, tug-shim and tug-image.
- **Deviations from this plan:**
  - An attached `run --rm` removes the container client-side after reading the exit, which avoids the auto-remove-before-attach race. Detached `--rm` stays daemon-side. A proper fix would be an atomic start+attach endpoint.
  - The shim liveness probe treats only ENOENT and ECONNREFUSED as "gone"; any other connect error retries.
  - The log follower falls back to 1 s polling when inotify is unavailable.
  - Exec shim requests time out after 15 s, longer than the shim's 10 s setup bound.
  - The CLI restores raw mode on SIGTERM, SIGHUP and SIGQUIT.
- **Open for later:**
  - `logs --tail` still reads the whole log into memory. Read backward from EOF instead.
  - Restart of a `--rm` container.
  - Orphaned shim if `state.json` fails after launch.
  - Idle attach sessions are kept until the next write.
  - `wait` on a container whose start failed in prepare returns the lost-exit code (255).
  - The rest of the minor items are listed in `.superpowers/sdd/minor.md`.
