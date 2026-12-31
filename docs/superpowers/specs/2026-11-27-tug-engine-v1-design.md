# tug Engine v1 — Design

**Date:** 2026-11-27
**Status:** Approved (pending written-spec review)

## Goal

A Docker-like container engine and CLI written in Rust, with real Linux isolation, optimized for **container startup latency** and **memory footprint**, while staying balanced on image pull speed and disk usage. Docker on the same machine is the benchmark baseline.

### v1 targets

| Metric | Target |
|---|---|
| `tug run --rm alpine true` (image local) | ≥5× faster than `docker run`; CLI→execve < 50 ms |
| Idle daemon RSS | < 10 MB |
| Per-container overhead (shim RSS) | < 1 MB |
| Cold `pull` | parallel, streamed decompression; no slower than Docker |

## Roadmap

| Phase | Sub-project | Spec |
|---|---|---|
| 1 | **Engine v1** — daemon, shim, CLI, images, containers, bridge networking | this document |
| 2 | **TUI** (`tug tui`, ratatui) — reuses `tug-api` | separate spec |
| 3 | **`tug build`** — Dockerfile builds | separate spec; compatibility notes below |
| 4 | **Desktop app** (Tauri) | separate spec |

v1 includes `GET /v1/events` and streaming stats specifically so Phases 2 and 4 need no daemon changes.

## Scope

### In v1
- **Images:** `pull`, `images`, `rmi`, `inspect`, `image prune`
- **Containers:** `run` (`-d`, `-i`, `-t`, `--rm`, `--name`, `-e`, `-p`, `-v`, `-m`, `--cpus`, `--pids-limit`, `--entrypoint`, `-w`, `--network`, `--hostname`), `create`, `start`, `stop`, `kill`, `restart`, `rm [-f]`, `ps [-a]`, `logs [-f] [--tail] [-t]`, `exec [-i] [-t]`, `inspect`, `stats`, `container prune`
- **System:** `version`, `info`, `system df`
- **Volumes:** bind mounts only (`-v /host:/ctr[:ro]`)
- **Networking:** `bridge` (default), `host`, `none`; port publishing

### Out of v1 (explicit non-goals)
`build`, `push`, `commit`, `save/load`, `cp`, named volumes, user-defined networks / container DNS, seccomp, user-namespace remapping, rootless mode, Windows/macOS hosts, Docker Engine API compatibility, `--restart` policies, healthchecks.

## 1. Architecture

### Workspace

```
tug/                    (Cargo workspace)
├── crates/
│   ├── tug-api/       shared request/response types, IDs, error codes (serde only)
│   ├── tug/           CLI binary — clap; HTTP over unix socket
│   ├── tugd/          daemon binary — tokio (current-thread) + hyper; owns state
│   ├── tug-shim/      per-container shim — sync, single-threaded, poll() loop, static musl
│   ├── tug-runtime/   Linux primitives: clone3/namespaces, mounts, pivot_root,
│   │                  cgroup v2, capabilities, pidfd
│   ├── tug-image/     OCI distribution client, content store, layer unpack
│   └── tug-net/       bridge, veth, netns, IPAM, nftables NAT/DNAT
└── bench/             benchmark harness vs Docker
```

### Process model

```
tug (CLI) ──HTTP/JSON over /run/tug/tug.sock──▶ tugd (daemon, root)
                                                 │ spawns, shim double-forks & detaches
                                                 ▼
                                    tug-shim (1 per container)
                                                 │ clone3(NEW{PID,NS,UTS,IPC,CGROUP} | INTO_CGROUP) + setns(net)
                                                 ▼
                                       container process (PID 1 in its ns)
```

- The **daemon prepares** (rootfs mount, cgroup, netns) and hands the shim a config over an fd. The **shim launches** the container so the container is the shim's child and survives daemon restarts.
- The shim has no async runtime; it is a `poll()` loop over pidfd, stdio pipes/pty, and a control socket.
- State is plain files under `/var/lib/tug/`; no database. The daemon rebuilds in-memory state on startup.

## 2. Images (`tug-image`)

### Pull
- Reference normalization as Docker: `nginx` → `docker.io/library/nginx:latest`; supports `@sha256:` digests.
- OCI distribution API; anonymous bearer-token flow for Docker Hub; optional credentials from `~/.config/tug/auth.json` (format only; `login` command deferred).
- Resolve manifest list / OCI index to host platform (`linux/<arch>`); accept Docker v2 schema 2 and OCI manifests.
- Layers fetched in parallel (default concurrency 4). Each layer is streamed: HTTP body → SHA-256 verifier → gzip/zstd decoder → tar extractor (blocking thread), written to a temp dir and atomically renamed on digest match.
- Layers already present (by chain ID) are skipped.
- Progress is streamed to the client as NDJSON.

### Storage layout (`/var/lib/tug/`)
```
blobs/sha256/<digest>        manifests and image configs (small blobs only)
layers/<chain-id>/diff/      unpacked layer; whiteouts converted to overlay format
layers/<chain-id>/meta.json  diff-id, size, parent chain-id
images/index.json            reference → manifest digest
containers/<id>/             config.json, state.json, exit.json, upper/, work/, merged/,
                             logs/, shim.sock, hostname, hosts, resolv.conf
network/ipam.json            allocated IPs
```
- Compressed layer tarballs are **not retained** after unpacking (disk saving; `push/save` will need re-tar later — accepted).
- Whiteouts: `.wh.<name>` → 0:0 char device; `.wh..wh..opq` → `trusted.overlay.opaque=y` xattr.

### Rootfs
overlayfs: `lowerdir` = image layer dirs (top-first), per-container `upperdir`/`workdir`, mounted at `merged/`.

### Garbage collection
Layers are refcounted by images referencing them and by existing containers. `rmi` fails with `conflict` if a container uses the image (unless `-f` and the container is not running). `image prune` removes dangling images; layers at refcount 0 are deleted.

## 3. Containers (`tug-runtime`, `tug-shim`, `tugd`)

### States
`created → running → exited`; also `dead` (shim vanished without exit record). `restart` = stop + start.

### create
1. Resolve image; generate 64-hex ID (12-char short form) and name (`--name` or random `adjective_noun`; must be unique).
2. Merge config: image Entrypoint/Cmd/Env/WorkingDir/ExposedPorts ← CLI overrides.
3. Persist `config.json`; state `created`.

### start (hot path)
1. Daemon: mount overlay; create cgroup `/sys/fs/cgroup/tug/<id>` with `memory.max`, `cpu.max`, `pids.max`; set up netns + veth (§4); write hostname/hosts/resolv.conf.
2. Daemon spawns `tug-shim` with the runtime config on an fd. Shim double-forks to detach, sets `PR_SET_CHILD_SUBREAPER`.
3. Shim: `clone3(CLONE_NEWPID|CLONE_NEWNS|CLONE_NEWUTS|CLONE_NEWIPC|CLONE_NEWCGROUP|CLONE_INTO_CGROUP|CLONE_PIDFD)`; child `setns`es into the prepared netns.
4. Child: make mounts private; mount `/proc`, tmpfs `/dev` with `null, zero, full, random, urandom, tty` + `/dev/pts` (newinstance), `/dev/shm`, `/dev/mqueue`, `/sys` (ro); bind volumes and hostname/hosts/resolv.conf; `pivot_root`; unmount old root; set hostname; mask `/proc/kcore`, `/proc/keys`, `/proc/timer_list`, etc.; drop to Docker's default capability set; `no_new_privs`; set uid/gid from image `User` (numeric or resolved from container `/etc/passwd`); `chdir`; `execve`.
5. Child→shim sync pipe reports exec success or a serialized error; shim reports PID (or error) to daemon; state `running`.

### Shim steady state
- **pidfd** readable → `waitid`, write `exit.json` (code, signal, finished_at), notify daemon if connected, clean up socket, exit.
- **stdout/stderr pipes** → append to `logs/container.log` as records: `[stream:u8][ts_nanos:u64][len:u32][bytes]`.
- **TTY mode:** shim owns the pty master; output logged as stdout.
- **Control socket** `shim.sock` (length-prefixed JSON): `kill(signal)`, `resize(rows, cols)`, `attach` (passes stream fds via SCM_RIGHTS), `exec(spec)`, `state`.
- Reaps orphaned descendants as subreaper.

### exec
Daemon → shim `exec`; shim forks, `setns` into the container's pid/mnt/uts/ipc/net/cgroup namespaces, applies caps/no_new_privs/uid, execs. Own pipes or pty, streamed over the upgraded HTTP connection. Exit code returned to the client.

### stop / kill
`stop`: SIGTERM (or image `StopSignal`), wait grace (default 10 s, `-t`), then SIGKILL. Signals sent via `pidfd_send_signal`.

### Daemon restart recovery
For each `containers/<id>`: live `shim.sock` → reconnect, `running`; `exit.json` present → `exited`; else → `dead`. Then reconcile networking (§4).

### Logs
`logs` reads `container.log`, filters by `--tail` and stream, optional timestamps; `-f` tails via inotify until container exit.

### Stats
From cgroup `memory.current`, `memory.max`, `cpu.stat`, `io.stat`, `pids.current`, and veth counters. `stats` streams one sample per second.

### Security (v1)
Namespaces, capability drop, `no_new_privs`, read-only `/sys`, masked/readonly proc paths. **Known gaps:** no seccomp, no userns remap.

**Deviations (v1):** the rootfs and all bind mounts are `nodev` (only the runtime-populated tmpfs `/dev` allows device nodes). `CAP_MKNOD` was dropped from Docker's default capability set until the cgroup-v2 device BPF filter of Plan 14 (2026-12-31); it is now dropped only on hosts where tugd's probe finds no cgroup BPF support. Minimum kernel 5.12 (`mount_setattr`, detached `open_tree`/`move_mount` binds, `clone3` + `CLONE_INTO_CGROUP`, pidfds); the daemon checks it at startup. TTY containers get their pty from the host's devpts (the shim owns the master) rather than the container's own `/dev/pts` instance, so the slave is not visible under the container's `/dev/pts` and there is no `/dev/console`.

## 4. Networking (`tug-net`)

### Host setup (lazy, idempotent)
- Bridge `tug0`, `172.29.0.1/16`, up; `net.ipv4.ip_forward=1`.
- nftables table `inet tug`: `postrouting` masquerade for `172.29.0.0/16` not leaving via `tug0`; `prerouting` + `output` DNAT for published ports (so host `localhost:port` works; sets `route_localnet` on `tug0` side as needed); `forward` accept to/from `tug0`.
- All via netlink (rtnetlink + nftables netlink); no process spawning.
- If nftables/bridge unavailable: clear error at first bridged start.

### Per container (bridge mode)
1. netns at `/run/tug/netns/<id>` (bind-mounted).
2. veth `tug<7 hex>` ↔ `eth0`; host end on `tug0`, peer moved into netns.
3. IPAM: next free IP in bitmap `network/ipam.json` under a file lock.
4. In netns: `lo` up, `eth0` IP + up, default route via `172.29.0.1`.
5. `/etc/resolv.conf` from host (if host uses `127.0.0.53`, use systemd-resolved upstream list from `/run/systemd/resolve/resolv.conf`; fallback `8.8.8.8`), `/etc/hosts`, `/etc/hostname`.
6. `-p [hostip:]hostport:ctrport[/tcp|udp]` → DNAT rules tagged by container ID (nft rule comment). Conflict check: existing tug rules + trial `bind()` on host port.

### Modes
`host`: no netns. `none`: netns with `lo` only.

### Teardown / reconcile
On stop: delete veth, tagged rules, netns mount, IPAM entry. On daemon start: remove orphaned veths/rules/netns not belonging to a running container.

## 5. API, CLI, errors

### API (`/run/tug/tug.sock`, `0660`, group `tug`; prefix `/v1`)
```
GET    /version  /info  /system/df
GET    /events                                  streaming NDJSON
POST   /images/pull                             streaming NDJSON progress
GET    /images          GET|DELETE /images/{ref}   POST /images/prune
POST   /containers                              create
GET    /containers?all=  GET|DELETE /containers/{id}?force=
POST   /containers/{id}/start|stop|kill|restart|wait
GET    /containers/{id}/logs?follow=&tail=&timestamps=
GET    /containers/{id}/stats?stream=
POST   /containers/{id}/attach                  HTTP upgrade → raw stream
POST   /containers/{id}/exec                    HTTP upgrade → raw stream
POST   /containers/prune
```
- Non-TTY upgraded streams use a frame header `[stream:u8][len:u32]` to multiplex stdout/stderr and carry the exit code in a final control frame; TTY streams are raw bytes with resize sent as an out-of-band request.
- Errors: `{"code": "not_found"|"conflict"|"invalid"|"internal", "message": "..."}` with 404/409/400/500.
- Container lookup: full ID, unique ID prefix, or name; ambiguous prefix → `conflict`.

### Events
`{type: container|image, action: create|start|die|stop|destroy|pull|delete, id, time, attrs}`. In-memory broadcast channel; not persisted.

### CLI (`tug`)
clap derive; flags and table output mirror Docker; `--format json` on listings. `-it` sets raw mode and forwards SIGWINCH. `run` = create + start + attach (unless `-d`) + wait + remove (if `--rm`); exit code = container exit code. Client errors exit 1; daemon errors exit 125; as in Docker, command-not-found in the container exits 127 and not-executable exits 126. Socket path overridable by `TUG_HOST`.

### Error handling
Request failures are isolated. `start` cleans up in reverse (netns → cgroup → overlay mount) on partial failure. Shim death without `exit.json` → `dead`. Logging via `tracing`.

## 6. Testing

- **Unit:** reference parsing, config merge, IPAM, log record codec, whiteout conversion, stream framing, CLI parsing, ID/name resolution.
- **Integration** (`cargo test --features root-tests`, under sudo): daemon on temp root dir; tests with `alpine`/`busybox`: PID 1 isolation, hostname, memory limit → OOM kill, `-p` reachable via HTTP, `exec`, `logs -f`, container survives daemon restart, `--rm` cleanup, `rmi` conflict.
- **Registry fixture:** local OCI layout served by an in-test HTTP server, so CI doesn't depend on Docker Hub. One opt-in test pulls from Docker Hub.

## 7. Benchmarks (`bench/`)

Rust harness, same scenarios against `tug` and `docker`, Markdown table output:
- `run --rm alpine true` latency p50/p95 (100 runs)
- Idle daemon RSS; RSS per running container (50× `sleep`)
- Cold pull time (nginx, python)
- Disk usage after pull
- `logs` throughput

## 8. Phase 3 (`build`) compatibility notes

Dockerfile parse → each `RUN` executes as a container over the current layer stack; its `upper/` is snapshotted into a new `layers/<chain-id>/diff`. Cache key = parent chain ID + hash(instruction, args, and for `COPY`/`ADD` the context file hashes). `ENV/WORKDIR/CMD/ENTRYPOINT/...` modify image config only. v1's layer store, overlay rootfs, and runtime are designed to be reused unchanged.

_Amended 2026-12-31:_ `tug build` shipped in Plan 15 (`docs/superpowers/plans/2026-12-31-tug-15-build.md`). Two things differ from this note. Each step's overlay sits on an init layer, which keeps `/proc`, `/dev` and `/etc/hosts` out of the committed layers, and COPY, ADD and WORKDIR snapshot `upper/` the same way RUN does. Built images also have no manifest until push exists. The cache key above is still the plan for Plan 16.
