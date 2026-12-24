# rsd

A Docker-like container engine and CLI written in Rust. It provides real Linux isolation
(namespaces, `pivot_root`, cgroup v2, overlayfs) and is built for fast container startup and a
small memory footprint.

| | rsd | Docker 29 |
|---|---:|---:|
| `run --rm alpine true`, p50 | 304 ms | 1844 ms |
| idle daemon RSS | 10 MiB | 234 MiB |
| engine RSS per running container | 1.3 MiB | 11.3 MiB |

These numbers come from one WSL2 machine. See [bench/results-2026-12-24.md](bench/results-2026-12-24.md).

## Components

| Crate | What it is |
|---|---|
| `rsd` | CLI (`pull`, `images`, `rmi`, `create`, `run`, `exec`, `start`, `stop`, `restart`, `kill`, `rm`, `ps`, `logs`, `inspect`, `stats`, `wait`, `version`) |
| `rsdd` | Daemon: a REST API over a unix socket (`/run/rsd/rsd.sock`) |
| `rsd-shim` | A small per-container supervisor; containers outlive daemon restarts |
| `rsd-runtime` | Namespaces, mounts, cgroups, and process setup |
| `rsd-image` | OCI/Docker registry client, layer store, and overlay unpacking |
| `rsd-net` | Bridge networking: a hand-rolled rtnetlink client, IPAM, and nftables rules |
| `rsd-api` | Wire types shared by the CLI and daemon |
| `rsd-bench` | Benchmark harness comparing against Docker |

## Requirements

- Linux with cgroup v2 and overlayfs.
- Root for the daemon.
- `nft` (nftables) for bridge networking. Without it, containers fall back to `--network none`.
- Rust 1.88+ to build.

## Install

    contrib/install.sh --add-user "$USER"

This builds release binaries and installs them to `/usr/local/bin`. It also creates an `rsd`
group that may use the socket, adds you to it, and starts the `rsdd` systemd service. Log in
again, or run `newgrp rsd`, after being added to the group.

To run the daemon by hand instead:

    cargo build --release -p rsd -p rsdd && cargo build --profile shim -p rsd-shim
    sudo target/release/rsdd --shim "$PWD/target/shim/rsd-shim"

## Usage

    rsd pull alpine
    rsd run --rm -it alpine sh
    rsd run -d --name web -p 8080:80 nginx
    curl localhost:8080
    rsd ps
    rsd logs -f web
    rsd exec -it web sh
    rsd stats web
    rsd rm -f web

Set `RSD_HOST=unix:///path/to.sock` to talk to a daemon on a non-default socket.

### Networking

- **Default:** `bridge`. Each container gets an address on `rsd0` (172.29.0.0/16) with NAT for outbound traffic.
- **`-p [ip:]host:container[/udp]`:** publishes a port. The port is reachable from localhost, the host's addresses, and other containers.
- **Other modes:** `--network host` and `--network none` are also supported.
- **Docker on the same host:** rsd adds two accept rules for its bridge to Docker's `DOCKER-USER` chain, so Docker's `FORWARD` drop policy does not block it.

## Development

    cargo test --workspace                 # unit tests, no root needed
    cargo clippy --workspace --all-targets -- -D warnings

Root integration suites run in a separate target dir, because root owns those build files:

    sudo -E env "PATH=$PATH" CARGO_TARGET_DIR=target/root sh -c \
      'cargo build -p rsd-shim && cargo test -p rsd-runtime -p rsd-shim -p rsd-image -p rsd-net -p rsdd \
         --features rsd-runtime/root-tests,rsd-shim/root-tests,rsd-image/root-tests,rsd-net/root-tests,rsdd/root-tests'

The design is in `docs/superpowers/specs/`, and the implementation plans and their execution notes
are in `docs/superpowers/plans/`.

## Not yet

`build` (Dockerfiles), a TUI, a desktop app, log rotation, seccomp, user-namespace remapping,
`--ulimit`, and the `attach`/`login`/`prune`/`system df` CLI verbs.
