# tug Plan 8: Log Rotation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax.
>
> **Lean plan, as the user prefers:** it fixes the design, interfaces, behaviour and tests, with code only where the logic is tricky. Implementers follow `.superpowers/sdd/fast-mode.md`: write code and tests together, compile only the touched crates, once, at the end of the task. The source is the truth for existing signatures.

**Goal:** a container's log never grows without limit. Each container keeps at most `max-file` files of at most `max-size` bytes, as Docker's `--log-opt max-size=… --log-opt max-file=…` does, with a default limit set by the daemon.

**Why now:** the shim appends to `logs/container.log` forever (`crates/tug-shim/src/log.rs`). A chatty container fills the disk.

## Design

### Files and logical offsets

Every offset the daemon uses (`log_offset` in the container state, `from_offset` in `LogOptions`, the follower's position, the end returned by `read_tail` and the snapshot reader) is a **logical offset**: the number of record bytes the container has written to its log since it was created, across all files. Today's single file is the special case where the logical offset equals the file offset. Containers created before this plan keep working unchanged.

The log directory `<state>/logs/` holds:

- `container.log`, the **current segment**, the only one the shim writes. Same path as today.
- zero or more **old segments** named `container.log.<start>`, where `<start>` is the logical offset of the segment's first byte, as 20 decimal digits with leading zeros. Old segments are never written again.

The **base** of the current segment, meaning its logical start, is the end of the newest old segment: `start + file length`. With no old segments, it is 0.

### Rotation, in the shim

Before appending record `r`, if the limit is on, the current segment is non-empty, and `len + r.len() > max_size`:

1. `fsync` the current file. Then `rename("container.log", "container.log.<base>")`, where `<base>` is the base of the current segment, which the shim tracks.
2. Open a new `container.log`, created exclusively, mode 0640. The new base is the old base plus the old length.
3. Delete the oldest old segments until at most `max_files - 1` remain.
4. Append `r` to the new file.

A single record larger than `max_size` goes alone into a segment, so a segment exceeds the limit only by that record (records are at most 1 MiB).

**Crash safety.** A crash between 1 and 2 leaves no `container.log`. The next `LogFile::open` (shim restart) or reader treats it as empty with base equal to the end of the newest old segment, which is correct. A crash after 2 but before 3 leaves one extra old segment, which the next rotation deletes. Because `max_files >= 2` is enforced, step 3 never deletes the segment just renamed, so the base is always recoverable. That's why `max-file=1` is refused, where Docker accepts it.

**Failure.** If the rename or the open fails, report it the way append errors are reported today, through the same rate-limited path, and keep appending to the current file. Rotation is retried on the next record. A delete failure is only reported. Logging must never stop because rotation failed.

### Limits

- New API type in `tug-api`: `pub struct LogConfig { pub max_size: u64, pub max_files: u32 }`, with `max_size == 0` meaning no limit. The field is `ContainerCreate.log: Option<LogConfig>`, with serde default and `skip_serializing_if = "Option::is_none"`.
- New daemon flags in `tugd`: `--log-max-size <SIZE>` (default `10m`, `0` turns rotation off) and `--log-max-files <N>` (default `5`). They are stored in `daemon::Config` as `log_defaults: LogConfig`.
- On create, the daemon fills a missing `log` with its defaults and **stores the filled value** in the container's config. A later change of daemon defaults therefore doesn't affect existing containers, and `inspect` shows the real limit.
- Validation, returning 400 with a clear message:
  - `max_size` is either 0 or between 64 KiB and 1 TiB.
  - `max_files` is between 2 and 100.
- `RuntimeSpec` gains `#[serde(default)] pub log: LogLimits { pub max_size: u64, pub max_files: u32 }`, with the default meaning no limit, so older spec files still load. `LogLimits` lives in `tug-runtime`, because `tug-runtime` doesn't depend on `tug-api`. The daemon converts one to the other.
- Containers created before this plan have no `log` in their config. They run with no limit, as before. Don't backfill them.

### Reading, in the daemon

All reading of the log goes through a new module, `tugd::logs::segments`, which `logs.rs` uses:

```rust
pub struct Segment { pub start: u64, pub path: PathBuf, pub current: bool }
/// Old segments by start, then the current one (if the file exists or old segments exist).
/// Old names that don't parse are ignored. The current segment's start is the base.
pub fn list(dir: &Path) -> io::Result<Vec<Segment>>;
```

- **`log_resume_offset(path, from)`** returns the logical end: the base plus the valid prefix of the current file, scanned from `max(from, base) - base`. `path` stays the path of `container.log`, so callers don't change.
- **`SnapshotReader::open(path, offset)`** reads from logical `offset` to the logical end at open time, across segments in order. If `offset` falls before the oldest kept segment, it starts at the oldest segment's start, with no error: those lines were rotated away. Each segment is opened once and read to its length at open. If a segment vanishes between listing and opening (`NotFound`), the reader skips to the next one. `end()` stays the logical offset after the last complete record.
- **`read_tail(path, n, wants)`** pushes records from every segment, oldest first, through the existing `TailWindow`. Memory stays bounded by the window. The time is bounded by the total kept size, which the limit bounds.
- **`LogFollower`** tracks a logical offset. When it reaches EOF on its open file and that file is no longer `container.log` (compare `st_dev`/`st_ino` of the fd with `stat(container.log)`, where `NotFound` counts as different), it first reads its fd to the end, then switches to the segment that holds its logical offset. That is the next old segment if two rotations happened before it looked, otherwise the new current file. If the segment holding its offset was deleted, it jumps to the oldest kept segment's start. A partial record across a rotation can't happen, because rotation happens only between records. The existing inotify watch on the directory already wakes it on create and rename, and the polling fallback still works. `seek_to` takes a logical offset.
- Byte-for-byte, the output of `logs`, `logs -f`, `logs --tail`, `attach` and `run` is unchanged for a log that never rotated.

### CLI

`tug create` and `tug run` gain `--log-opt <KEY=VALUE>`, which can be repeated. The keys are:

- `max-size`, parsed with `tug_api::size::parse_log_size` (`parse_memory`, but a size that is not zero and rounds to 0 is an error). `0` turns rotation off.
- `max-file`, a number.

Any other key fails with `unknown log option "<key>" (want max-size or max-file)`, exit code 125. `--log-opt` errors exit 125, as Docker's do, while tug's other flag errors exit 1 (a bad `-m`, `-p` or `-v` value) or 2 (a command-line usage error). If only one key is given, the client sends only that one, and the daemon fills the missing field from its defaults. That needs `LogConfig`'s fields to be optional on the wire, so make the request type `LogOptions { max_size: Option<u64>, max_files: Option<u32> }` (serde default). The stored config always has both filled.

## Global constraints

- Edition 2024, `rust-version = "1.88"`, rustfmt max_width 120, clean under `clippy -D warnings`.
- No `unwrap()`/`expect()` on paths that can fail at run time, outside tests. Every `unsafe` block has a `// SAFETY:` comment. No blocking file calls on the tokio runtime outside `blocking`/`spawn_blocking`.
- Existing commands keep their exact output and exit codes. Existing containers and state files keep working.
- **Shared checkout.** Another session commits release and installer work (README.md, install.sh, install.ps1, .github/). The tree also has uncommitted rustfmt drift from the rename. Never run `cargo fmt --all`; use `cargo fmt -p <crate>` for your crates only, and commit only files you changed, with explicit paths. Never touch web/ or bench/.
- Work and commit on `main`. Don't push.

## Tasks

**Order:** Task 1 comes first. Tasks 2 and 3 can then run at the same time (different files). Task 4 comes last.

### Task 1: Segments and rotation in the shim

**Files:** `crates/tug-runtime/src/{spec.rs, logfmt.rs or a new logseg.rs}`, `crates/tug-shim/src/{log.rs, shim.rs}`.

- `tug-runtime`:
  - `LogLimits` (serde, `Default` = no limit) and `RuntimeSpec.log`.
  - `pub fn segment_name(start: u64) -> String`, which gives `container.log.00000000000000001234`.
  - `pub fn parse_segment_name(&str) -> Option<u64>`, strict: exactly 20 digits.
  - Unit tests for both, including round trip and rejects.
- `tug-shim`:
  - `LogFile` gains the limits and the current base. `LogFile::open(path, limits)` computes the base from the old segments in the directory, as in the design, and keeps its torn-tail repair.
  - Rotation follows the design steps, with failure handling as described: the append's all-or-nothing guarantee still holds within the new file.
  - The shim passes `spec.log`.
- **Tests** (tempdir, no root):
  - `rotates_at_max_size_and_keeps_max_files`: write many records with `max_size` = 4 KiB and `max_files` = 3. Exactly 3 files exist. The names are consecutive logical starts. The concatenated contents of the kept segments equal the tail of what was written.
  - `oversized_record_gets_its_own_segment`
  - `reopen_after_crash_between_rename_and_create`: with only old segments present, `open` gives base = end of the newest and creates `container.log` on the next append.
  - `rotation_failure_keeps_logging`: make the directory read-only, or inject the failure through the `Truncate`-style trait if it's simpler. Records still land in the current file, and the error is reported once.
  - `no_limit_never_rotates`
- Commands: `cargo test -p tug-runtime --lib` and `cargo test -p tug-shim --lib --tests`. Root-only shim tests must still compile: `cargo check -p tug-shim --tests --features root-tests`.
- Commit: `feat(shim): rotate container logs`.

### Task 2: Reading across segments in the daemon

**Files:** `crates/tugd/src/logs.rs` (and a `logs/segments.rs` submodule if it helps), `crates/tugd/src/container/lifecycle.rs` (`log_resume_offset`), `crates/tugd/src/api/streams.rs` only if a signature must change.

- Behaviour is exactly as in the design's "Reading, in the daemon" section.
- **Tests** (tempdir; build segments by hand with `logfmt::encode`, and use the shim's naming helper from `tug-runtime`):
  - `list_orders_segments_and_ignores_junk`
  - `resume_offset_is_logical`: with no old segments it equals today's result. With old segments it adds the base. With a missing `container.log` it is the end of the newest old segment.
  - `snapshot_across_segments_matches_concatenation`, for every start offset in a sample (inside, at boundaries, before the oldest kept, past the end).
  - `snapshot_skips_a_segment_deleted_after_listing`
  - `tail_across_segments_matches_reference`: reuse the existing reference tail on the concatenated records.
  - `follower_survives_rotation`: write, rotate by hand (rename and create), write more, rotate twice quickly, and delete the middle segment in one variant. The follower yields every surviving record exactly once, in order, and its offset is logical. Run it both with inotify and with the polling fallback, if the follower can be built without inotify in tests.
- Existing logs, attach and streams tests pass unchanged.
- Command: `cargo test -p tugd --lib --tests`.
- Commit: `feat(tugd): read container logs across rotated segments`.

### Task 3: Limits in the API, daemon and CLI

**Files:** `crates/tug-api/src/container.rs`, `crates/tugd/src/{daemon.rs, main.rs, container/config.rs}`, and wherever the `RuntimeSpec` is built, `crates/tug/src/main.rs`.

- Implement the "Limits" and "CLI" sections of the design. That covers:
  - the wire type with optional fields
  - the stored config with both fields filled
  - the daemon flags and their defaults
  - validation messages
  - `RuntimeSpec.log` set from the stored config (no `log` stored → no limit)
- **Tests:**
  - `tug-api`: serde round trip; old JSON without `log` still parses.
  - `tugd` config: defaults filled, partial options filled, and each validation error is a 400 with its message. A stored config without `log` gives an unlimited spec.
  - `tug` CLI: `--log-opt max-size=1m --log-opt max-file=4` builds the request. An unknown key, a bad size or a bad number fails with 125 and the message.
- Commands: `cargo test -p tug-api --lib`, `cargo test -p tugd --lib --tests`, `cargo test -p tug --lib --tests` (or `--bins --tests`, as the crate has no lib), and `cargo check -p tugd --tests --features root-tests`.
- Commit: `feat: --log-opt max-size and max-file`.

### Task 4: End-to-end check and docs

**Files:** `crates/tugd/tests/root_daemon.rs` (one new root test), README.md (one feature bullet only; the other session also edits this file, so change nothing else), this plan (execution notes).

- Root test `log_rotation_end_to_end`, behind `root-tests`, written and compile-checked only. The controller runs root suites when the user is back.
  - Run `sh -c 'i=0; while [ $i -lt 20000 ]; do echo line-$i; i=$((i+1)); done'` with `--log-opt max-size=64k --log-opt max-file=3`.
  - After it exits, the log directory holds exactly 3 files.
  - `logs` returns a contiguous run of lines ending in `line-19999`, with no gaps or duplicates.
  - `logs --tail 5` returns the last 5 lines.
  - A `logs -f` started before the run sees a contiguous run of lines across rotations.
- README: add `Limit the size of container logs with --log-opt max-size and max-file (10 MB × 5 by default).` to the feature list.
- Execution notes in this plan.
- Commit: `docs: log rotation`.

## Open items to note at the end
- The daemon default is 10 MiB × 5 = 50 MiB per container. Docker's json-file driver has no limit by default; its local driver uses 20 MB × 5. Recorded as a decision; easy to change.
- `max-file=1` is refused (design: crash safety).

---

## Execution notes (2026-12-29)

**Status:** All four tasks are done and reviewed. The root test `log_rotation_end_to_end` passed in the 2026-12-31 root run (WSL 2).

**Commits:** 6094047 (plan), 36bbdd1 (shim), 96c2c03 (readers), 48c744a (limits and CLI), 2952aa3 (root test).

**Verification:** workspace fmt, clippy (every root-tests feature) and `cargo test --workspace` pass.

**Deviations:**
- If creating the new segment fails, the shim renames the old file back. If that also fails, it keeps appending to the newest old segment. The readers and the follower were checked to handle that segment growing.
- `parse_memory` moved to `tug_api::size`, so tugd can parse `--log-max-size`. `tug_client::format` re-exports it.
- Readers open `container.log` while listing and list again if it was rotated meanwhile.
- The daemon flags can also be set with `TUGD_LOG_MAX_SIZE` and `TUGD_LOG_MAX_FILES`.
- The root test's loop pauses briefly, so the follow attaches before pruning starts.
- The design said `--log-opt` errors exit 125 "like other bad flags". In fact `-m`, `-p` and `-v` errors exit 1. `--log-opt` keeps 125.

**Open minor items:** these are in `.superpowers/sdd/progress.md` under P8. They include:
- Fixed after the final review: a fractional `max-size` such as `0.5` truncated to 0, which means no limit.
- One fsync per record while a rename keeps failing.
- No directory fsync after rotation.
- More directory scans on the runtime in the follower.
