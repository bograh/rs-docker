# tug Plan 16: the `tug build` layer cache

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax.
>
> **Lean plan, as the user prefers:** it fixes the design, interfaces, behaviour and tests, with code only where the logic is tricky. Implementers follow `.superpowers/sdd/fast-mode.md`, except that `cargo fmt` is always `cargo fmt -p <crate>`: write code and tests together, compile only the touched crates, once, at the end of the task. The source is the truth for existing signatures.

**Goal:** make `tug build` fast on a rebuild. Every step whose inputs haven't changed is taken from a persistent layer cache instead of being run again, and the output says so in the classic builder's words:

```
Step 3/6 : COPY go.mod go.sum ./
 ---> Using cache
 ---> 4f1c0a9e2b7d
```

- What invalidates a step follows BuildKit (decision 56):
  - a changed parent state (ENV, WORKDIR, USER, SHELL and the rest);
  - ARG values that RUN sees, which includes `--build-arg` values that are used;
  - COPY/ADD content, mode, uid/gid and xattrs (not mtime);
  - the `--chown`/`--chmod` flags;
  - what `.dockerignore` lets into the context;
  - the base image's ID.
- `--no-cache` runs every step, and its results replace the entries they collide with.
- The cache survives daemon restarts and crashes. It is safe alongside parallel builds, `rmi` and `image prune`.
- It is bounded by size (`--build-cache-max`, LRU), and `tug builder prune` empties it.
- **Optional (Task 6):** like BuildKit, build only the stages the target needs.

ADD of URLs, ONBUILD triggers, heredocs and the rest of Plan 15's open items stay for later.

**Why:** today every `tug build` runs every step: an edit to one source file re-runs `apk add` and the dependency download. The Plan 15 design kept the slot for this: each step is `(StageState, Instruction) -> StageState`, intermediate states are defined by `(config bytes, chain_ids)`, and `BuildRequest.no_cache` is already on the wire.

## Design

### Where the cache sits

```
driver, per step:                                  BuildCache (Daemon.build_cache)
  parent = state.cache_parent()                     in memory: key → Entry, source memo
  (metadata: apply first, result = config digest)   on disk:   <root>/builder/cache.json
  COPY/ADD: match sources, source digest                       <root>/builder/configs/<config hex>
  key = step_key(parent, created_by, op)
  !no_cache && lookup(key) ──hit──▶ lease the chains, restore (bytes, id, chain_ids)
        │                            print " ---> Using cache"
       miss
        ▼
  run the step as in Plan 15 (RUN / COPY / WORKDIR / metadata)
  finish(state)  → record(key, state, new layer)      (in memory, config file written)
  … build ends (success, error or cancel) → flush()  (cache.json, atomically) → cleanup → Done/Error
  then, in the background: enforce_limit()  (LRU eviction + gc, only when over the limit)
```

**Every instruction is cached, metadata included.** A step that runs again gets a fresh `created` time, so a new config ID, so every later key misses. Classic caches `ENV` steps for the same reason. FROM isn't a cached step: it resolves the base, and the base's ID goes into the first key through `cache_parent`.

### Cache keys (exact)

A key is the SHA-256 of a canonical byte string. Every field is written as `<name> <decimal byte length>:<bytes>\n`. A list is `<name># <count>\n` followed by one field per item. The length prefixes make the encoding injective, so no text inside a field (a newline in a `created_by`, say) can forge another field. `tug_image::digest::Hasher` does the hashing; the encoder never materializes the string.

**The common header, in this order:**

| field | value |
|---|---|
| `v` | `tug build cache v1` |
| `op` | `meta`, `workdir`, `run`, `copy` or `add` |
| `parent` | `StageState::config_digest()` **before** the step: `Digest::of(serde_json::to_vec(&state.config))` |
| `chain` | the top chain ID of the state before the step, or empty |
| `cmd_set` | `0` or `1` |
| `created_by` | the step's history `created_by`, exactly as Plan 15 computes it |

**Why `parent` is the digest of the in-memory config, not `state.id`.** They are equal after any step (`finish_step` serializes exactly that config), but not right after FROM:
- `from_image` drops the stale keys, moves `OnBuild` out of the config, and adds a missing PATH, all without changing `bytes` or `id`;
- `from_stage` moves the parent stage's `OnBuild` out, also keeping the ID.

With `state.id`, `FROM a` + `LABEL x=1` would collide with stage `a`'s own continuation `LABEL x=1`, and would get a config with `OnBuild` still in it. The config digest is a pure function of the base's bytes, so a changed base ID still invalidates.

**Why `chain` and `cmd_set`.** The config doesn't determine the chain IDs: the test fixture's chain IDs aren't derived from its diff IDs. And `cmd_set` changes what ENTRYPOINT does: `CMD x` then `ENTRYPOINT e` within one stage keeps Cmd, but a stage `FROM` that state, then `ENTRYPOINT e`, clears it. Both start from the same config.

**Per op, after the header:**

- **`meta`** (ENV, LABEL, ARG, USER, CMD, ENTRYPOINT, SHELL, EXPOSE, VOLUME, STOPSIGNAL, HEALTHCHECK, ONBUILD, MAINTAINER):
  - `result`: `config_digest()` **after** `apply_metadata` and before the history entry is pushed.
  - `created_by` isn't injective: `LABEL a="b c=d"` and `LABEL a=b c=d` both print `LABEL a=b c=d`, and `VOLUME ["/a b"]` and `VOLUME /a b` both print `VOLUME [/a b]`. The result digest is exact, and costs one serialization.
  - The ARG scope isn't in the config. ARG values reach later steps only through their expanded text (in their `created_by`, or in `result`) or through RUN's env (below), so they are covered there.
- **`workdir`:** `result` as for `meta` (the new `WorkingDir`). The `mkdir -p` and the owner it uses (USER, in the config) follow from `parent`, `chain` and `result`.
- **`run`:**
  - `argv#`: the argv, `state.run_args(cmd)`. The exec form `["a b"]` and `["a","b"]` join to the same `created_by`.
  - `env#`: the state env as it is ordered (`StageScope` exposes it; add `StageScope::env()` if it has no accessor). That is the config Env plus every declared ARG with its value, the last write winning.
  - **Predefined proxy args that weren't declared are left out,** as BuildKit and classic both do, so `--build-arg http_proxy=…` never invalidates a RUN. Any other `--build-arg` reaches a RUN only through a declared ARG, so a used one invalidates and an unused one doesn't.
  - `network`: `none` or `bridge`, the RUN network that `plan` resolved. BuildKit's exec op includes its network mode.
  - User, working directory and shell are in the config, so `parent` covers them.
- **`copy` / `add`:**
  - `sources#`: the expanded sources;
  - `dest`: the expanded destination;
  - `from`: `0`, or `1` for any `--from`. Only `--from` copies xattrs; the source's identity is in `source`;
  - `chown`: the expanded spec, or empty. Names are resolved in the destination's `/etc/passwd`, which `chain` covers;
  - `chmod`: 4-digit octal, or empty;
  - `source`: the **source digest** (below).

  `--link` changes nothing, so it isn't in the key. The destination's existing directories (the "is it a directory" predicate) follow from `chain`.

Nothing else goes in. The daemon's own settings (seccomp, device filter, log limits) don't change the result.

**`source_memo_key(chain, add, sources)`** = SHA-256 of the fields `v` = `tug build source v1`, `chain`, `op` (`copy`/`add`) and `sources#`. It keys the persistent memo of `--from` source digests (see "Hashing COPY sources").

### Source digests (COPY and ADD)

A digest of exactly what the copy reads, in the order the copy reads it. It is written into a hasher through the same field encoding as keys, starting with `v` = `tug build source v1`. Then, for each match of `match_sources` (sources in order, each source's matches sorted, as now):
- `match` = `m.path`, `dir` = `0|1`, `archive` = `0|1`;
- then the match's **top entry**, resolved exactly as `fsops::copy_into` resolves it: `open_in_root_with(root, path, O_PATH)` and `fstat`, so top-level symlinks are followed in-root. Its relative path is empty.

**Each entry:**
- `path` (relative to the match, `/`-joined);
- `type`: `d`, `f`, `l`, `p` (FIFO), or `o` (device or socket, which the copy skips);
- `mode` (`st_mode & 0o7777`, octal), `uid`, `gid`.
- Then, by type:
  - `f`: `size`, then either `link` = the relative path of the first name of the same `(st_dev, st_ino)` already seen in this match (the copy keeps hard links within one `copy_into` call), or `sha256` = the content digest;
  - `l`: `target` (raw bytes);
  - `d`: `children#`, then each child entry, sorted by name bytes as `Copier::copy_dir` sorts them, recursing. Deeper than `MAX_DEPTH` (128) fails with the copy's error text.
- **xattrs** only when the copy copies them (`--from`), only names that pass `keep_xattr` (`security.capability`, `user.*`), for `f` and `d`, sorted by name: `xattr` = name, `value` = bytes.

**mtime is left out**, as in BuildKit (contenthash zeroes it) and classic (documented: "the last-modified and last-accessed times of the file(s) are not considered"). The consequence is the same as in Docker: after an mtime-only change, a hit gives the image the old mtimes. Not hashing the mtime is what lets a fresh `git clone` or a CI checkout hit at all.

**What this covers from the brief:**
- **Content, mode, uid/gid and xattrs:** fields.
- **`.dockerignore`:** the CLI applies it, so the daemon's context holds only included files. An ignored file's changes are invisible; a newly included file adds a match or a child.
- **ADD archives:** extraction is a function of the archive's bytes (`sha256`) and `--chown` (`chown`).
- **A wildcard that matches nothing:** fewer `match` fields; with none at all, the step still has a stable key.

### Hashing COPY sources: the cost

Hashing must cost less than the work it saves, and it must be done on every COPY, hit or miss: a missed step still records its entry, and the entry's key needs the digest.

- **Context sources:** the walk does an `lstat` per entry and reads each matched regular file **once per build**. Per-build memo: `FileHashes`, `(st_dev, st_ino) → (size, digest)`, held by the `Builder`. The context dir is a plain directory, written once during extraction and read-only afterwards, so the inode key is stable for the build. A file that two COPYs read, in one stage or two (`COPY go.mod` in the builder and the test stage), is hashed once. The memo is used for the context only: overlay mounts can reuse device and inode numbers after a remount.
- **`--from` sources (a stage or an image):** a source's top chain ID identifies its whole filesystem. The persistent memo `source_memo_key(chain, add, sources) → digest` in `cache.json` gives the digest **without mounting or reading anything** when the source stage was itself a cache hit (the common case on a rebuild). Otherwise the source is mounted (as Plan 15 does anyway), matched and hashed, and the memo is recorded. A chain ID always means the same content, so a memo entry is never stale, only unused; the memo is capped at 4096 entries, LRU.
- **A hit** costs one SHA-256 pass over the matched bytes, read from the page cache (the context was just extracted), at roughly 1.5–2 GB/s with SHA-NI (`sha2` detects it at run time). It saves:
  - the overlay mount;
  - the copy, which reads and writes every byte;
  - `sanitize`;
  - `layer::diff_id`, which is a second full SHA-256 pass, over a tar of the upper;
  - `syncfs`;
  - the layer commit.

  So a hit always costs less than the miss it replaces.
- **A miss** costs that one extra hashing pass on top of the copy, the `diff_id` pass and the `syncfs`, so a COPY step on a cold build takes under about 1.5× as long. The hash can't be reused by the copy itself: the copy still has to read and write the bytes, and the layer's `diff_id` covers a tar with mtimes and the destination's whole upper, not the sources.
- **RUN, WORKDIR and metadata keys** cost one config serialization (a few KB). Nothing is read from disk.
- **Rejected alternatives:**
  - Hashing during context extraction: it would hash files no COPY uses, and the `tar` crate's `unpack_in` hides each entry's byte stream.
  - Hashing in the CLI: that would change the wire, and the daemon would trust client-computed cache keys.

### The on-disk format and atomic updates

`<root>/builder/` (mode 0700) holds `cache.json` (0600) and `configs/<config hex>` (0600). A `configs/` file holds the raw config bytes of an entry's state. Its name is the digest of its content, so two entries with the same config share a file.

```json
{
  "version": 1,
  "entries": {
    "<key hex>": {
      "id": "sha256:<config digest>",
      "chain_ids": ["sha256:…", "sha256:…"],
      "layer": "sha256:<chain this step added>",
      "size": 1048576,
      "last_used": 1767225600123456789
    }
  },
  "sources": {
    "<memo key hex>": { "digest": "sha256:…", "last_used": 1767225600123456789 }
  }
}
```

- **Fields:**
  - `layer` is `null` for a step that made no layer;
  - `size` is that layer's `LayerMeta.size`, or 0;
  - `last_used` is in ns (`now_ns()`), and is set both when the entry is recorded and on each hit.
- **Writes:**
  - `record` writes the `configs/` file when it's missing (tmp + rename, no fsync) and adds it to a pending list, then inserts the entry in memory. **A new entry replaces one with the same key.** Two identical builds at once, or a `--no-cache` build, leave the newest result; the replaced entry's layers stay leased to the build that made them, until it ends.
  - `flush` (blocking) holds `save_lock` from the snapshot through the rename, so a slower flush can never overwrite a newer snapshot. It returns at once if nothing changed. Otherwise:
    1. fsync the pending config files, and fsync `configs/`;
    2. snapshot the map;
    3. `container::write_json_atomic(cache.json)`, which does tmp, `sync_all` and rename;
    4. fsync `<root>/builder/`.
  - The order "layer durable (`commit_layer`) → config durable → `cache.json` names it" means an entry on disk never names data that a crash lost.
- **When it is flushed:** once per build, in `api::build::run_build` after `execute` returns, whatever the outcome, **before** `cleanup` and before the final `Done`/`Error` event. A client that has seen `Done` can SIGKILL the daemon and still find the entries. A failed or cancelled build keeps the entries of the steps that finished, as classic keeps their intermediate images. A daemon crash mid-build loses only that build's unflushed entries: their layers are unreferenced and go at the next gc, and their config files at the next open.
- **`BuildCache::open(root, max_bytes)`**, called in `main.rs` before `serve` (and in `Daemon::for_tests`):
  1. create the dir;
  2. remove `cache.json.tmp` and `configs/*.tmp`;
  3. load `cache.json`. If it is missing, start empty. If it doesn't parse, rename it to `cache.json.bad` (replacing an older one), log a warning and start empty. If its `version` isn't 1, start empty; the next flush rewrites it;
  4. remove every `configs/` file that no entry names.

  Entries aren't checked against the store at open: that's done lazily, at lookup.

### Lookup, restore and record

- **`lookup`** runs on a blocking thread holding `image_gate` shared (an owned guard, moved in). It finds the entry, then checks it. A check that fails **removes the entry** (marking the cache dirty) and the step misses. The checks:
  - its `chain_ids` start with the state's `chain_ids` and have at most one more;
  - every chain is in the store (`has_layer`);
  - `configs/<id>` reads, and `Digest::of(bytes) == id`.

  On success it sets `last_used`, **adds the entry's chain IDs to the build's lease** (`build_leases.hold(&gate, build, …)`) and returns `Hit { bytes, id, chain_ids }`.
- **`StageState::restore(bytes, id, chain_ids)`** parses `config` from `bytes` and sets `bytes`, `id`, `chain_ids` and `diff_ids = config.rootfs.diff_ids`. It leaves `scope`, `cmd_set`, `name` and `base_on_build` alone; for a metadata step, `apply_metadata` has already updated them. The cached config carries the original `created` times, so the state ID is the original one and the following keys hit too. **A fully cached rebuild returns the very same image ID**, and the final `record` (Plan 15) re-stores the blob and adds the tags.
- **`record`** runs on a blocking thread holding the gate shared, after `finish`. It writes the config file and inserts the entry, with `size` from `store.layer_meta(layer)` when the step made a layer. The step's layers are already leased (`StepFs::commit`), and the gate keeps a `builder prune` from slipping in between the config write and the insert.

### gc, leases and the image gate

- **Cache entries pin their layers, as BuildKit's cache does.** `Daemon::in_use_chains()` adds `build_cache.chains()`, the union of every entry's `chain_ids`. So `rmi` and `image prune` (which gc under the exclusive gate) never delete a cached layer, base layers included. Config files live under `builder/`, not in the store's `blobs/`, so `Store::gc` and its contract don't change at all.
- **Why pin, not drop entries when their layers go** (the Plan 15 sketch):
  - The layers of a multi-stage build's builder stages are in no image. Every `rmi` runs gc, so under the weak rule any `rmi` of anything would wipe the cache of exactly the builds that benefit most.
  - "Delete the image, rebuild it" is a common loop, and it should hit.
  - BuildKit (decision 56) keeps the build cache apart from images: `docker builder prune`, `docker system df`'s "Build Cache".

  The cost: `tug rmi` alone no longer frees a built image's disk. The size limit and `tug builder prune` do (below). The README says so.
- **Hits are leased** under the gate, before the gate is released, so a `builder prune`, an eviction or an `rmi` + gc after the hit can't take layers the build now stands on. A state restored from a hit is then exactly like one built by the build.
- **The order of locks:** `image_gate` (shared or exclusive), then the cache's map mutex, then `save_lock`. The map mutex is never held across file I/O except inside `flush`'s snapshot, which only clones.
- **Every writer that removes entries** (`builder prune`, eviction) holds the gate **exclusively**, so it never interleaves with a lookup or a record. Removing an entry:
  1. remove it from the map;
  2. `flush`;
  3. delete the config files that no remaining entry names;
  4. `store.gc(&d.in_use_chains())`, which frees the layers.

### The size limit and `tug builder prune`

- **`tugd --build-cache-max <size>`** (env `TUGD_BUILD_CACHE_MAX`, default `10g`, parsed by `tug_api::size::parse_log_size`; `0` means no limit) goes into `Config.build_cache_max`.
- **What counts:** the sizes of the distinct build-made layers (`layer` of some entry) in the union of the remaining entries' `chain_ids`. Base image layers that the cache pins don't count: they belong to pulled images, and they come back when the image is pulled again. This can be computed without the gate or store reads, because sizes are in the entries.
- **`enforce_limit(d)`** is spawned after each build's final event, so it never delays a build's output:
  1. If `layer_bytes() <= max`, return.
  2. Otherwise take the gate exclusively and evict entries by `last_used`, oldest first (ties by key). Keep a refcount per chain over the remaining entries' `chain_ids`; a chain whose count drops to 0 subtracts its size. Stop at `<= max`.
  3. Then flush, delete the config files and gc, as above.

  A parent entry is never used later than its children, so LRU removes parents first. Removing a parent frees nothing until its children go too, and the refcount metric shows exactly that.
- **`tug builder prune [-a|--all] [-f|--force]`** → `POST /v1/build/prune`. The handler takes the gate exclusively, clears every entry and the source memo, then flushes, deletes the config files and gcs.
  - Response: `BuildPruneResponse { deleted: Vec<String> /* "sha256:<key>", sorted */, space_reclaimed: u64 /* gc bytes_freed */ }`.
  - Output, as Docker: `Deleted build cache objects:` and one key per line, a blank line, then `Total reclaimed space: <human_size>`. With nothing deleted, only the last line, which says `0B`.
  - Without `-f`, it prompts `WARNING! This will remove all build cache. Are you sure you want to continue? [y/N] `, reusing `volume.rs`'s `confirmed`.
  - tug has no "dangling" cache records (BuildKit's internal ones), so `-a` is accepted and changes nothing; this is a listed deviation.

### Output

- **A hit:** ` ---> Using cache\n`, then the usual ` ---> <id>\n` (Status events). A RUN hit prints no `Running in` or `Removing intermediate container`.
- The CLI prints Status text verbatim, so its rendering doesn't change. `-q` prints only the ID, as before.
- `--no-cache` prints no ` ---> Using cache`.

### Skipping stages the target doesn't need (Task 6, optional)

BuildKit builds only the target and the stages it depends on; Plan 15 builds every stage up to the target (classic). This is cheap, because every dependency is static:
- **`FROM <name>`:** the image word is expanded with the meta-ARGs only;
- **`COPY/ADD --from`:** `--from` is never expanded (the parser refuses `$`), and `copy::source_of` already resolves a name or an index.

`plan` computes `needed: Vec<bool>`, the target plus the transitive closure of those references, using a throwaway `BuildArgs` built from `req.build_args` and the meta-ARG defaults. **If a meta-ARG or a FROM fails to expand there, every stage up to the target counts as needed**, so the build reports the error at the right step exactly as it does today.
- `total_steps` counts the meta-ARGs plus the needed stages.
- The driver skips stages that aren't needed (printing nothing for them).
- `built` becomes `Vec<Option<StageState>>`, indexed by stage.
- `from()` finds an earlier stage by name among `names[..current]`.
- `copy_step` takes the stage slice and the current index explicitly.
- Build args consumed only in skipped stages are reported as not consumed. Parse errors anywhere still fail the build, as before.

## Global constraints

- Edition 2024, `rust-version = "1.88"`, rustfmt max_width 120, clean under `clippy -D warnings`, including `--features root-tests` where a crate has it.
- No `unwrap()`/`expect()` on paths that can fail at run time, outside tests. Every `unsafe` block has a `// SAFETY:` comment. No blocking file calls on the runtime outside `blocking`/`spawn_blocking`.
- **No new external crates.** Hashing uses `tug_image::digest::{Digest, Hasher}`. The cache uses `serde_json` and the existing `container::write_json_atomic`.
- Existing commands keep their exact output and exit codes, except that `tug build` prints ` ---> Using cache` on hits. Old daemon roots (no `builder/`) start with an empty cache. Pulled images and containers behave exactly as before.
- **Shared checkout.** Another session may commit release and installer work (README.md, install.*, .github/). Never run `cargo fmt --all`; use `cargo fmt -p <crate>`. Commit only files you changed, with explicit paths (`git add <path>…`, never `-A` or `.`). Never touch web/ or bench/.
- Implementers compile and test only their own crates, once, at the end of the task. The controller runs the workspace tests, clippy and the root suites at the end of the plan, with sudo.
- Work and commit on `main`. Don't push.

## Tasks

**Dependencies:**
- 1 and 2 are independent.
- 3 needs nothing but goes after 1 (same crate).
- 4a needs 1 and 3.
- 4b needs 2 and 4a.
- 5 needs 3 (and goes after 4b: same crate).
- 6 needs 4b (it edits `driver.rs` and `copy.rs` after 4a/4b).
- 7 needs everything.

**Waves:** every task but 5's CLI part edits tugd, so they run one at a time: **1, 2, 3, 4a, 4b, 5, 6, 7**. Task 5's tug-api and tug parts could run alongside 6, but splitting them isn't worth a second reviewer.

### Task 1: cache keys and state support

**Files:**
- `crates/tugd/src/build/cachekey.rs` (new, pure) with `cachekey/tests.rs`
- `crates/tugd/src/build/state.rs`
- `crates/tugd/src/build/mod.rs` (`pub mod cachekey;`)
- `crates/tug-dockerfile/src/args.rs` only if `StageScope` has no accessor for its ordered env: add `pub fn env(&self) -> Vec<String>` (`K=V`, in order), with a unit test there.

**Interfaces:**
```rust
// build::cachekey
pub struct Parent { pub config: Digest, pub chain: Option<Digest>, pub cmd_set: bool }
pub enum StepOp<'a> {
    Meta { result: &'a Digest },
    Workdir { result: &'a Digest },
    Run { argv: &'a [String], env: &'a [String], network: &'a str },
    Copy { add: bool, sources: &'a [String], dest: &'a str, from: bool,
           chown: Option<&'a str>, chmod: Option<u32>, source: &'a Digest },
}
pub fn step_key(parent: &Parent, created_by: &str, op: &StepOp<'_>) -> Digest;
pub fn source_memo_key(chain: Option<&Digest>, add: bool, sources: &[String]) -> Digest;
/// The field encoding, shared with the source digest (Task 2).
pub struct Fields(Hasher);
impl Fields {
    pub fn new(version: &str) -> Self;                     // writes the `v` field
    pub fn field(&mut self, name: &str, value: &[u8]);     // "<name> <len>:<value>\n"
    pub fn list(&mut self, name: &str, items: &[String]); // "<name># <n>\n", then each item as `name`
    pub fn finish(self) -> Digest;
}
pub fn network_name(n: NetworkSetting) -> &'static str;   // None → "none", anything else → "bridge"
// state.rs
impl StageState {
    pub fn config_digest(&self) -> Result<Digest, serde_json::Error>;  // Digest::of(to_vec(&self.config))
    pub fn cache_parent(&self) -> Result<Parent, serde_json::Error>;
    pub fn restore(&mut self, bytes: Vec<u8>, id: Digest, chain_ids: Vec<Digest>) -> Result<(), String>;
        // errors if Digest::of(&bytes) != id or the bytes don't parse; leaves scope/cmd_set/name/base_on_build
}
```
The field order and names are exactly those of "Cache keys". Use `0o` octal, 4 digits, for `chmod`.

**Unit tests:**
- **Determinism:** equal inputs give equal keys.
- **Every field matters:** changing any one input changes the key. One case each for `op`, `parent`, `chain` (`None` vs `Some`), `cmd_set`, `created_by`, `result`, `argv`, `env`, `network`, `add`, `sources`, `dest`, `from`, `chown` (`None` vs `Some("1:1")`), `chmod`, and `source`. `chown` `None` and `Some("")` give the same key, by design: both are written as an empty field, and `expand_args` already turns an empty spec into `None`.
- **Injectivity:**
  - argv `["a b"]` vs `["a", "b"]`;
  - env `["A=1 B=2"]` vs `["A=1", "B=2"]`;
  - a `created_by` that contains `"\nop 3:run\n"` doesn't collide with a real field sequence;
  - `sources` `["a in b"]` with `dest` `c` vs `["a"]` with `dest` `b in c`.
- **`config_digest`:**
  - after `finish_step`, it equals `state.id`;
  - after `from_image` of a config with `OnBuild` and `container_config`, it differs from the base ID, and is stable across two calls and two `from_image` calls;
  - `from_stage` of a parent with `ONBUILD` gives a digest different from the parent's.
- **The collision cases the design names:**
  - stage `a` = `FROM base`, `CMD ["x"]`, then `ENTRYPOINT ["e"]`, against stage `b` = `FROM a`, `ENTRYPOINT ["e"]`: the `cache_parent`s differ (`cmd_set`), so the keys differ;
  - `LABEL a="b c=d"` vs `LABEL a=b c=d` give equal `created_by` but different `result`.
- **`restore`:**
  - a state built by two metadata steps, restored onto a fresh state from the same base after `apply_metadata`, gives the same `config`, `bytes`, `id`, `chain_ids` and `diff_ids`, and keeps `scope` and `cmd_set`;
  - mismatched bytes and ID give an error.

**Commands:** `cargo fmt -p tugd` (plus `-p tug-dockerfile` if touched), `cargo test -p tugd --lib` (plus `cargo test -p tug-dockerfile` if touched), `cargo clippy -p tugd --all-targets --features root-tests -- -D warnings`.
**Commit:** `feat(tugd): build cache keys`.

### Task 2: source digests

**Files:**
- `crates/tugd/src/build/srchash.rs` (new) with `srchash/tests.rs`
- `crates/tugd/src/build/fsops.rs`: make `keep_xattr`, `MAX_DEPTH`, `parts`/`join`, `file_type` and `times` (whatever the hasher needs to resolve exactly like `copy_into`) `pub(super)`. No behaviour change.
- `crates/tugd/src/build/mod.rs`

**Interfaces:**
```rust
/// Content digests of the build context's files, by inode, for one build.
#[derive(Debug, Default)]
pub struct FileHashes { /* Mutex<HashMap<(dev_t, ino_t), (u64, Digest)>>, AtomicU64 bytes hashed (for tests) */ }
impl FileHashes { pub fn bytes_hashed(&self) -> u64; }
pub struct HashOpts<'a> { pub xattrs: bool, pub memo: Option<&'a FileHashes> }
/// The source digest of `matches` in `root`, as "Source digests" defines it. Blocking; a cancelled
/// walk fails with `ErrorKind::Interrupted`.
pub fn source_digest(root: BorrowedFd<'_>, matches: &[Match], opts: &HashOpts<'_>, cancel: &AtomicBool)
    -> io::Result<Digest>;
```

**Rules:**
- Resolve with the same fd calls as `copy_into`:
  - the top entry with `open_in_root_with(.., O_PATH)` and `fstat`;
  - directories with `open_in_root` / `open_dir_at`;
  - regular files with `open_regular_in_root` / `open_at(O_RDONLY | O_NOCTTY | O_NONBLOCK)` with a type re-check;
  - children with `lstat_at`.
- Stream file content in 1 MiB chunks into `Hasher`, checking `cancel` per chunk.
- The memo key is `(st_dev, st_ino)` from the `fstat` of the opened file. A memo entry is used only when its size equals `st_size`.
- Hard-link tracking is per match, as `Copier.links` is.
- Use `Fields` from Task 1.

**Unit tests (unprivileged, temp dirs):**
- **Stable:**
  - the same tree gives the same digest;
  - a tree made in another creation order, with the same metadata, gives the same digest;
  - changing every mtime (files, dirs, symlinks) changes nothing.
- **Sensitive** (each changes the digest):
  - one byte of content;
  - a file's mode;
  - a directory's mode;
  - a symlink's target;
  - a renamed file;
  - a new empty file;
  - a new empty directory;
  - a pair of hard links replaced by two separate identical files;
  - `user.x` xattr added, with `xattrs: true` (skip if the filesystem refuses user xattrs);
  - the same xattr with `xattrs: false` changes nothing;
  - `dir`/`archive` flags of a match.
- **uid/gid:** a `chown`ed file changes the digest. Run it only as root, skipping otherwise, as Task 7 of Plan 15 did.
- **Resolution:**
  - a top-level match that is a symlink to a directory digests like the directory itself, when the copy follows it;
  - a symlink inside a matched directory is hashed as a link, not followed;
  - an absolute symlink `/x -> /etc` at the top resolves in-root (it gets the tree's own `etc`, never the host's).
- **Memo:**
  - two `source_digest` calls over the same files with one `FileHashes` hash each file's bytes once (`bytes_hashed` equals the total size after both);
  - a hard-linked pair is read once.
- **Edges:** an empty match list gives a fixed digest; cancel before the walk returns `Interrupted`; nesting deeper than 128 fails with the copy's text.

**Commands:** `cargo fmt -p tugd`, `cargo test -p tugd --lib`, clippy as Task 1.
**Commit:** `feat(tugd): content digests of COPY sources`.

### Task 3: the persistent cache index

**Files:**
- `crates/tugd/src/build/cache.rs` (new) with `cache/tests.rs`
- `crates/tugd/src/build/mod.rs`
- `crates/tugd/src/daemon.rs`:
  - `pub build_cache: Arc<build::cache::BuildCache>`;
  - `Config.build_cache_max: u64`;
  - `Daemon::new` takes the cache;
  - `in_use_chains` adds `build_cache.chains()`;
  - `for_tests_with` opens the cache with `DEFAULT_MAX`.
- `crates/tugd/src/main.rs`: the `--build-cache-max` flag (env `TUGD_BUILD_CACHE_MAX`, default `"10g"`, `value_parser = parse_log_size`, doc `Most bytes of build-made layers the build cache keeps (0: no limit)`); `BuildCache::open` before `serve`.
- Any other `Config { … }` literal (the implementer greps).

**Interfaces:**
```rust
pub const CACHE_DIR: &str = "builder";
pub const DEFAULT_MAX: u64 = 10 << 30;
pub const MAX_SOURCE_MEMOS: usize = 4096;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry { pub id: Digest, pub chain_ids: Vec<Digest>, pub layer: Option<Digest>, pub size: u64, pub last_used: u64 }
pub struct Hit { pub bytes: Vec<u8>, pub id: Digest, pub chain_ids: Vec<Digest> }
pub struct BuildCache { /* dir, max, Mutex<State { file, dirty, pending configs }>, save_lock: Mutex<()> */ }
impl BuildCache {
    pub fn open(root: &Path, max_bytes: u64) -> io::Result<Self>;                         // blocking
    pub fn max_bytes(&self) -> u64;
    /// Blocking; under the gate. Checks, touches, leases (see "Lookup"). A bad entry is removed.
    pub fn lookup(&self, gate: &OwnedRwLockReadGuard<()>, store: &Store, leases: &Leases, build: &str,
                  key: &Digest, parent_chains: &[Digest]) -> Option<Hit>;
    /// Blocking; under the gate. Writes configs/<id> if missing; inserts (replacing).
    pub fn record(&self, gate: &OwnedRwLockReadGuard<()>, key: Digest, bytes: &[u8], id: &Digest,
                  chain_ids: &[Digest], layer: Option<(Digest, u64)>) -> io::Result<()>;
    pub fn source(&self, key: &Digest) -> Option<Digest>;          // touches last_used
    pub fn record_source(&self, key: Digest, digest: Digest);       // trims to MAX_SOURCE_MEMOS at flush, LRU
    pub fn flush(&self) -> io::Result<()>;                          // blocking; see "atomic updates"
    pub fn chains(&self) -> HashSet<Digest>;
    pub fn layer_bytes(&self) -> u64;
    pub fn len(&self) -> usize;
    /// Exclusive gate. Removes entries (LRU) until layer_bytes <= max; flushes; deletes unnamed config files.
    pub fn evict(&self, gate: &RwLockWriteGuard<'_, ()>, max: u64) -> io::Result<Vec<Digest>>;
    /// Exclusive gate. Removes every entry and memo; flushes; deletes every config file. The removed keys, sorted.
    pub fn clear(&self, gate: &RwLockWriteGuard<'_, ()>) -> io::Result<Vec<Digest>>;
}
/// After a build: evict over the limit, then gc. Logs failures; never fails a build.
pub async fn enforce_limit(d: AppState);
```
- The gate guard parameters make "only under the gate" a type rule, as `Leases::hold` does.
- `lookup` and `record` take `&OwnedRwLockReadGuard<()>`, because callers move the owned guard into `spawn_blocking`.
- `enforce_limit`:
  1. return if `max == 0` or `layer_bytes() <= max`;
  2. otherwise take `image_gate.write()`, then `spawn_blocking(evict + store.gc(&in_use_chains()))`, logging the bytes freed.

  `in_use_chains` is computed after `evict` and under the same guard.

**Unit tests:**
- **Round trip:**
  - `record` two entries, then `flush` and `open` again: `lookup` hits with the same bytes, ID and chains;
  - the files are `cache.json` 0600, `builder/` 0700 and `configs/<hex>` 0600.
- **Replacing and touching:** recording a key again replaces its entry; a hit updates `last_used`, and `flush` writes it.
- **Bad entries:**
  - a missing layer (no `has_layer`), a missing config file, a config whose digest doesn't match, and chains that don't extend `parent_chains` (or add two) each miss **and remove the entry**;
  - a good entry is leased: `leases.chains()` contains its chains after the hit.
- **Open:**
  - a corrupt `cache.json` is moved to `cache.json.bad`, and the cache is empty;
  - `version: 2` starts empty;
  - orphan `configs/` files and `*.tmp` files are removed;
  - a missing dir is created.
- **Durability order:** after `record` without `flush`, the reopened cache doesn't have the entry, and `open` removes its config file.
- **Concurrent flushes:** two threads each `record` 50 entries and `flush` after each. The final file has all 100. Hold `save_lock` across the snapshot and the write; the test is the guard.
- **`chains` and gc:** a recorded entry's chains appear in `Daemon::in_use_chains()`. With a store layer recorded in an entry, `POST /v1/images/prune` and `DELETE /v1/images/<an image using it>` keep the layer and the config file (in-process router, `Daemon::for_tests`).
- **Eviction:**
  - entries A (oldest), B and C, where B extends A's chain and C is unrelated, with sizes 10, 20 and 30 (`layer_bytes` 60): `evict(max = 35)` removes A (frees nothing: B still pins A's layer), then B (frees 30), and stops at 30; C stays;
  - `evict(max = 0)` removes everything; a removed entry's config file is gone, and a config file still named by another entry stays.
- **`clear`** returns the sorted keys and leaves an empty file and an empty `configs/`.
- **Source memo:**
  - `record_source` then `source` hits;
  - a flush with more than 4096 memos keeps the 4096 newest;
  - memos survive reopen.
- **`enforce_limit`** on a `Daemon::for_tests` with `max = 1` and one entry over a real committed layer: the entry is gone afterwards, and the layer too (gc), unless an image uses it.

**Commands:** `cargo fmt -p tugd`, `cargo test -p tugd --lib --tests`, `cargo check -p tugd --tests --features root-tests`, clippy as Task 1.
**Commit:** `feat(tugd): persistent build cache index`.

### Task 4a: the driver uses the cache (metadata, WORKDIR, RUN)

**Files:**
- `crates/tugd/src/build/driver.rs` and `driver/tests.rs`
- `crates/tugd/src/api/build.rs`
- `crates/tug-api/src/build.rs`: only the `no_cache` doc comment, which becomes "Run every step; the results still replace cache entries."

**Interfaces / behaviour:**
- `Plan` gains `pub no_cache: bool`, which `plan` sets from `req.no_cache`.
- `Builder` gains `no_cache` and `hashes: Arc<FileHashes>` (for 4b), and two helpers:
  ```rust
  /// None with --no-cache. Under the gate (owned, moved into spawn_blocking): BuildCache::lookup.
  /// On a hit: state.restore(..), then Status " ---> Using cache\n". Returns whether it hit.
  async fn try_cache(&self, key: &Digest, state: &mut StageState) -> Result<bool, RunError>;
  /// After finish(): under the gate, BuildCache::record with the layer this step added (and its size).
  async fn remember(&self, key: Digest, state: &StageState, layer: Option<Digest>) -> Result<(), RunError>;
  ```
  `try_cache` and `remember` are `pub(super)` free functions taking `(d, dir, out, no_cache)`, so `copy.rs` (4b) uses them too.
- **Metadata and WORKDIR**, in `Builder::instruction`:
  1. `parent = state.cache_parent()`;
  2. `apply_metadata` (warnings as now);
  3. `result = state.config_digest()`;
  4. `key = step_key(&parent, &created_by, &StepOp::Meta{..} | Workdir{..})`;
  5. if `try_cache` hits, the step is done (for WORKDIR this skips `workdir_step`);
  6. else, as now (`workdir_step`, then `finish`), then `remember` with the layer `workdir_step` pushed, if any.
- **RUN**, in `Builder::run`:
  1. `parent`, `created_by`, `argv` and `env = state.scope.env()`;
  2. `key` with `network_name(self.network)`;
  3. a hit skips the mount, the container and the commit;
  4. a miss runs as now, then `finish`, then `remember`.
- **A failed `remember` is a warning, not a build failure:** the step's result is still correct. It goes to `tracing::warn!` only, so the build output stays as classic prints it.
- **`api::build::run_build`:** after the `execute` task joins, `spawn_blocking(|| d.build_cache.flush())`, logging an error. Then `remove`, then the final event, as now. After the final event, `tokio::spawn(cache::enforce_limit(d.clone()))`.

**Unit tests** (in-process, metadata-only builds over a `put_image` base, as `driver/tests.rs` does now):
- **A rebuild:**
  - an identical second build prints ` ---> Using cache` before every ` ---> <id>` except FROM's;
  - its stream lines equal the first build's with those lines added;
  - it returns the same image ID.
- **`no_cache`:** no `Using cache`, and a different ID. A third build without it hits and returns the `--no-cache` build's ID (the entries were replaced).
- **Invalidation:** with `ENV A=1`, `LABEL l=1` and `CMD ["x"]`, changing `LABEL l=2` hits the ENV step only.
- **Build args:**
  - `ARG V` and `LABEL v=$V`: `--build-arg V=1` twice hits; `V=2` misses at the LABEL (the ARG step itself hits);
  - an unused `--build-arg X=1` still hits everything and warns.
- **Collisions** through the driver: the ENTRYPOINT/`cmd_set` case and the `FROM <stage with ONBUILD>` + LABEL case each produce the correct config on the second build. Each one-stage build seeds the cache; then the multi-stage build must not take the wrong entry.
- **A stale entry:** delete `builder/configs/*` between two builds. The second build misses every step, rebuilds, and records again.
- **A different base:** a build `FROM base:1`, then `base:1` re-pointed at another config, then the same build: no hits.
- **Flush:** after the stream ends, `<root>/builder/cache.json` lists one entry per non-FROM step.

**Commands:** as Task 3.
**Commit:** `feat(tugd): build steps use the cache`.

### Task 4b: COPY and ADD use the cache

**Files:** `crates/tugd/src/build/copy.rs` and `copy/tests.rs`, plus the `copy_step` call sites in `driver.rs` (passing `no_cache` and `hashes`).

**Behaviour:** `copy_step` becomes:
1. Expand the arguments and compute `created_by` (as now). Take `parent = state.cache_parent()`.
2. Resolve the source (as now: context, scratch, an earlier stage, or an image, which is pulled if missing and leased). **Don't mount yet.**
3. **The source digest:**
   - **Context or scratch:** `match_sources` on `dir.context()` or `dir.empty()` (no mount), then `srchash::source_digest(.., HashOpts { xattrs: false, memo: Some(&hashes) })` on a blocking thread through `cancellable`.
   - **Stage or image:** `memo = source_memo_key(top chain, add, &x.cleaned)`. If `build_cache.source(&memo)` hits, that is the digest, and nothing is mounted or matched. Otherwise mount the source (`mount_source`), `match_sources` on it, `source_digest(.., xattrs: true, memo: None)`, then `record_source(memo, digest)`.
   - The memo is used with `--no-cache` too: it only saves a hash, never a step.
4. `key = step_key(&parent, &created_by, &StepOp::Copy { add, sources: &x.sources, dest: &x.dest, from, chown, chmod, source })`.
5. **A hit:** release the source mount if there is one, `restore`, print `Using cache`, done.
6. **A miss:**
   - mount the source if it isn't mounted yet;
   - match on it if the matches aren't known yet: a memo hit skipped matching, and a source whose matches are now empty or not found fails here as it does today;
   - then do exactly Plan 15's copy, commit and `finish`, then `remember` with the layer.
7. Release the source mount on every path, as now.

**Code facts:**
- `Step::run` currently matches and copies; split it into "match" (returns `Vec<Match>`) and "copy" (takes them), so the digest can sit between them.
- A cancel during hashing returns `RunError::cancelled()` through `io_error`.

**Unit tests (unprivileged):**
- The context-digest helper is a pure function of `(context dir, expanded args, hashes)`; test it without mounts:
  - `COPY a b /d/` in two builds over the same files gives one digest;
  - touching `a`'s mtime keeps it;
  - `chmod a` changes it;
  - a `.dockerignore`d file is simply absent from the context dir: its presence changes the digest, and its absence doesn't.
- `--chown=1:1` vs `--chown=2:2`, and `--chmod=644` vs `--chmod=755`, give different keys with the same digest.
- A memo-key test: equal for equal (chain, sources), different for another chain.

The filesystem paths (mounts) are covered by Task 7's root tests.

**Commands:** as Task 3.
**Commit:** `feat(tugd): COPY and ADD use the cache`.

### Task 5: `tug builder prune`

**Files:**
- `crates/tug-api/src/build.rs`: `BuildPruneResponse { deleted: Vec<String>, space_reclaimed: u64 }`, with a serde test
- `crates/tugd/src/api/build.rs` (handler) and `crates/tugd/src/api/mod.rs` (route `.route("/v1/build/prune", post(build::prune))`, next to `/v1/build`)
- `crates/tug/src/main.rs`: `Command::Builder { #[command(subcommand)] command: builder::BuilderCommand }`
- `crates/tug/src/builder.rs` (new)
- `crates/tug/src/volume.rs`: make `confirmed` `pub(crate)` for reuse (no behaviour change)

**Handler:**
1. `let gate = d.image_gate.write().await;`
2. on a blocking thread: `build_cache.clear(&gate)`, then `store.gc(&d.in_use_chains())`. The guard stays held in the async fn around the awaited blocking call, as `images::prune` does.
3. Respond with the keys as `sha256:<hex>` and `space_reclaimed = gc.bytes_freed`.

**CLI:**
- `tug builder prune [-a|--all] [-f|--force]`. The help for `-a` says `Remove all build cache (tug keeps no dangling cache, so this is the default)`.
- The prompt and output are exactly as in the design.
- Exit 0 on success; on an HTTP error, the usual `Error: …` and exit 1.

**Unit tests:**
- tugd, in-process:
  - with two recorded entries over committed layers that no image uses, prune returns both keys, the layers and `configs/` are gone, and `space_reclaimed` is their size;
  - with an image using one layer, that layer stays;
  - an empty cache gives `deleted: []` and 0.
- tug:
  - clap parsing (`-a`, `-f`, `--all`, `--force`);
  - the prompt text;
  - the output for two keys and for none (`Total reclaimed space: 0B`);
  - against the test socket server the volume tests use: `tug builder prune -f` sends `POST /v1/build/prune` and prints the output.

**Commands:** `cargo fmt -p tug-api -p tugd -p tug`, `cargo test -p tug-api --lib`, `cargo test -p tugd --lib --tests`, `cargo test -p tug --bins --tests`, and clippy for the three crates with `--all-targets` (`--features root-tests` for tugd).
**Commit:** `feat: tug builder prune`.

### Task 6: build only the stages the target needs (optional)

The controller may drop this task if the user prefers to keep classic's behaviour. Nothing else depends on it.

**Files:** `crates/tugd/src/build/driver.rs` and `driver/tests.rs`, `crates/tugd/src/build/copy.rs` (signature).

**Interfaces:**
```rust
pub struct Plan { …, pub needed: Vec<bool> }   // per stage; false after the target
/// The target and every stage it reaches through FROM <stage> or COPY/ADD --from=<stage>, transitively.
/// Uses a throwaway BuildArgs over `build_args` and the meta-ARG defaults; if anything fails to
/// expand, every stage up to the target counts as needed.
fn needed_stages(file: &Dockerfile, target: usize, build_args: &BTreeMap<String, String>) -> Vec<bool>;
pub async fn copy_step(…, stages: &[Option<StageState>], current: usize, names: &[Option<String>], …)
```
**Behaviour:** as in "Skipping stages":
- `total_steps` counts the meta-ARGs plus the needed stages' instructions (FROM included);
- the driver skips the others silently;
- `from()` resolves an earlier stage among `names[..current]` and takes `built[i]`, which must be `Some`; a `None` is an internal error.

**Unit tests:**
- **Counting:** `FROM scratch AS a` / `ENV X=1` / `FROM scratch AS unused` / `ENV Y=1` / `FROM a` / `LABEL l=1` counts 2 + 2 steps, and the stream has no `ENV Y=1` step.
- **Dependencies:**
  - `COPY --from=1` and `COPY --from=named` (any case) make that stage needed, transitively (a needs b needs c);
  - `ARG S=a` / `FROM $S` makes `a` needed;
  - `--build-arg S=b` makes `b` needed instead.
- **Fallback:** a meta-ARG whose default fails to expand marks everything needed, and the build fails at that step with today's text.
- **`--target`:** a stage after the target is never needed. `steps_count_meta_args_and_stages_up_to_the_target` keeps its numbers, because all of its stages are on the chain.
- **Unconsumed args:** an arg consumed only in a skipped stage is reported as not consumed.

**Commands:** as Task 3.
**Commit:** `feat(tugd): build only the stages the target needs`.

### Task 7: root tests and the benchmark, then docs

**Implementer part: root tests**, written and compile-checked; the controller runs them with sudo.

**Support** (`crates/tugd/tests/support/mod.rs`):
- `BuildOpts.no_cache: bool` (default false), passed into `BuildRequest`;
- `Daemon::start_with_env(&[(&str, &str)])`, which passes extra env to tugd (for `TUGD_BUILD_CACHE_MAX`);
- `builder_prune(&self) -> BuildPruneResponse`;
- `cache_entries(&self) -> usize`, which reads `<root>/builder/cache.json`;
- `fn cached_steps(events) -> usize`, which counts ` ---> Using cache` lines.

**Existing tests:** every existing `root_build.rs` test must still pass. Where a test builds the same steps twice and relies on them running (`Running in`, timing or fresh layers), set `no_cache: true` and add a comment saying why.

**New tests in `crates/tugd/tests/root_build.rs`** (`FROM tug-test/fixture`, `--network none` unless noted):
- **`rebuild_hits_every_step`:**
  - The Dockerfile has a builder stage (`WORKDIR /src`, `COPY . .`, `RUN cat a.txt > /artifact`), then a final stage with these steps:
    - `ARG V=1`;
    - `ENV E=$V`;
    - `ADD t.tar.gz /opt/`;
    - `COPY --from=0 /artifact /artifact`;
    - `COPY --chown=1000:1000 --chmod=640 a.txt /a`;
    - `RUN echo x > /x`;
    - `CMD ["cat", "/artifact"]`;
    - plus `-t c:1`.
  - The second build has `cached_steps` equal to every non-FROM step, no `Running in`, and the same image ID. The image runs and prints `a.txt`'s content.
- **`one_file_change_invalidates_from_its_copy`:**
  - Steps: `COPY a /a`, `RUN cat /a > /a2`, `COPY b /b`, `RUN cat /b > /b2`.
  - Change `b`'s content: the first two steps hit, and the last two run (two `Running in` lines, counting each RUN).
  - Then only `set_mtime` on `a`: everything hits.
  - Then change `a`'s mode on the host (0600): everything from `COPY a` misses.
- **`dockerignore_and_flags_are_in_the_key`:**
  - A `.dockerignore` of `ignored*` and `COPY . /ctx`. Changing `ignored.txt` hits.
  - Removing the `.dockerignore` line misses at the COPY, and `/ctx/ignored.txt` is in the new image.
  - `COPY --chown=1:1 f /f` vs `--chown=2:2` misses, and so does `--chmod=600` vs `--chmod=644`.
- **`args_and_env_invalidate_run`:**
  - `ARG MSG` and `RUN echo $MSG > /m`. With `MSG=a`, a rebuild hits; with `MSG=b` the RUN runs, and the image prints `b`.
  - `--build-arg OTHER=1` hits (and warns); `--build-arg http_proxy=http://x` hits.
  - Changing `ENV E=1` to `E=2` before the RUN misses from the ENV on.
- **`base_image_change_invalidates`:**
  - Build `base:1` (`COPY f /f`), then `FROM base:1` and `RUN cat /f > /g`, then the same again: everything hits.
  - Rebuild `base:1` with another `f`, then the child: no hits, and the child prints the new content.
- **`no_cache_runs_everything_and_refreshes`:** build, then `no_cache: true` (no `Using cache`, `Running in` present, a new ID), then a plain build, which hits everything and returns the `--no-cache` build's ID.
- **`cache_survives_a_daemon_crash`:** build, then `restart()` (SIGKILL, then respawn), then the same build: everything hits, and the image runs. This checks the flush-before-Done order.
- **`image_prune_keeps_cached_layers`:**
  - Build a multi-stage `-t p:1` whose builder stage has a RUN layer (not in the final image). Record the builder's chain IDs with a `--target build -t pb:1` build, which hits the same entries, then `rmi pb:1`.
  - Then `rmi p:1` and `image prune`: every built layer dir is still there.
  - A rebuild hits everything, and the image runs.
  - Then `builder_prune`: `space_reclaimed > 0`, `cache_entries() == 0`, and the built layer dirs are gone (the fixture's stay, because its image is tagged).
  - A rebuild has no hits.
- **`cache_hit_while_the_image_is_removed`:**
  - Build `a:1` = `COPY f /f`, `RUN cat /f > /g`.
  - Then start `b` = the same two steps + `RUN sleep 3` + `RUN echo y > /y`, `-t b:1`. After its `Running in` (the sleep), run `rmi a:1`, `image prune` and `builder_prune`.
  - `b` succeeds. Its first two steps hit (`cached_steps == 2`). `b:1` runs `cat /g /y`. Its chain's first built layer equals `a:1`'s former one, and the dir still exists, held by the image.
- **`concurrent_identical_builds`:** two identical builds started together both succeed, and both images run. A third hits everything and returns one of their IDs.
- **`size_limit_evicts`:** `start_with_env(&[("TUGD_BUILD_CACHE_MAX", "1")])`. An untagged build with `RUN dd if=/dev/zero of=/z bs=1M count=2`, then `image prune`. Within 10 s (`eventually`) `cache_entries() == 0` and the RUN's layer dir is gone. A rebuild has no hits.
- **`bench_cold_vs_warm_build`**, `#[ignore]`: the controller's benchmark.
  - The context is 400 files of 32 KiB in `src/` (12.5 MiB) and one 32 MiB `data.bin`.
  - The Dockerfile:
    ```
    FROM tug-test/fixture AS build
    WORKDIR /src
    COPY src/ ./
    RUN dd if=/dev/zero of=/src/gen bs=1M count=16 && sleep 1 && echo built > /artifact
    FROM tug-test/fixture
    ENV APP=bench
    COPY data.bin /data/
    COPY --from=build /artifact /artifact
    RUN echo done > /done
    CMD ["cat", "/artifact"]
    ```
  - Three rounds, each one:
    1. a cold build (`no_cache: true`);
    2. a warm rebuild;
    3. a rebuild after changing one file in `src/`.
  - Print to stderr: `cold X.XXs  warm Y.YYs  one-file Z.ZZs  speedup N.Nx (median of 3)`.
  - Assert that the warm builds hit every step, and that warm < cold.

**Commands:**
- `cargo fmt -p tugd`
- `cargo check -p tugd --tests --features root-tests`
- `cargo clippy -p tugd --all-targets --features root-tests -- -D warnings`

**Commit:** `test: root tests for the build cache`.

**Controller part:**
- Run the root suites with sudo, as for Plan 15 (`target/root`): tugd's `root_build` in full, then the other suites as usual. Run `cargo test --workspace` and the workspace clippy with every root-tests feature.
- **The benchmark:**
  - run `root_build`'s `bench_cold_vs_warm_build` with `--ignored --nocapture`;
  - record its line in the execution notes, with the host and kernel;
  - by hand, on a real image, run the Plan 15 smoke Dockerfile (`FROM alpine`, `RUN apk add --no-cache curl`, `COPY . /src`, `CMD …`) twice with a release tugd, and then once after editing a file in the context. Record the three wall times.
- **README:**
  - replace "There is no build cache yet, so every build runs every step." with one sentence on the cache: rebuilds reuse unchanged steps, `--no-cache` turns that off, and `tug builder prune` frees the space;
  - one more sentence: the cache keeps the layers of removed images until it is pruned or reaches `--build-cache-max` (10 GB by default).
- **Plan 15:** under "Deviations", mark "Every stage up to the target is built" as replaced by Task 6 (if done), and point at this plan.
- **Execution notes:** status, commits, deviations, the root-run host and kernel, and the benchmark and smoke results. Commit: `docs: build cache in the README; plan 16 execution notes`.

## Open items to record at the end

**Not in this plan (later):**
- ADD of remote URLs, ONBUILD trigger execution, heredocs, RUN `--mount` (including `type=cache`), and the rest of Plan 15's list.
- `tug system df` (with a "Build Cache" row) and `tug builder du`.
- `tug builder prune --filter until=…` and `--keep-storage`.
- `--cache-from`/`--cache-to` (exporting and importing the cache).
- A `tug history` that marks cached steps.
- The website's `cli.json`: `tug builder prune` and the cache in `tug build`'s description (web/ is the user's).

**Deviations from Docker, decided here:**
- **Cache pinning:** the cache pins layers like BuildKit's: `rmi`/`image prune` don't free a cached layer. Classic's intermediate images went with `image prune -a`.
- **`tug builder prune`:** tug keeps no internal "dangling" records, so it always removes all cache; `-a` is accepted and changes nothing.
- **The size limit** counts only build-made layers, not pinned base layers. BuildKit counts all its cache records.
- **The cache key:**
  - The network mode is in RUN keys (BuildKit), not in classic's.
  - Undeclared proxy build args are not in keys (both builders).
  - mtime is not in source digests (both builders).
- **Entries:**
  - A `--no-cache` build replaces the entries it collides with.
  - A failed or cancelled build keeps the entries of its finished steps.

**Found while the plan was being carried out:** (fill in)

---

## Execution notes

**Status: not started.**
