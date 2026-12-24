# rsd Plan 4 — Networking Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.
>
> **Lean plan: interfaces + behaviour, code not pre-written or pre-compiled. Implementers follow `.superpowers/sdd/fast-mode.md`.** Each task lists exact files, the existing signatures it consumes (copied from the code at commit `d3d2e07`), the public items it produces, behaviour requirements, the tests to write, and short sketches only where the logic is tricky. Implementers write the code and tests together and compile once per task, for that crate only (`cargo test -p <crate> --lib --tests`). The root suite runs once, at the end of the plan (Task 6).

**Goal:** Add bridge networking to `rsd`: a new `rsd-net` crate (bridge `rsd0`, veth pairs, bind-mounted netns, persistent IPAM, nftables NAT and port publishing) behind the `Network` trait from Plan 3, a `BridgeNetwork` implementation in `rsdd`, `--network bridge` (default when available) and `-p/--publish` in the API and CLI, ports and IP in `ps`/`inspect`, and veth counters in `stats`.

**Architecture:** `rsd-net` is a synchronous library with no async runtime. A tiny hand-written rtnetlink client (about 350 lines over `libc`) creates the bridge and veth pairs, assigns addresses and routes, and enters a container netns by opening its netlink socket inside it from a short-lived dedicated thread. NAT and port rules go through the `nft` binary (`nft -f -`, `nft -j list`) into a private table. State lives under `<root>/network/` (`ipam.json`, `lock`, `netns/<id>` bind mounts). `BridgeNetwork` (in `rsdd`) maps `Network::prepare/teardown/reconcile` onto `rsd_net::BridgeNet::{attach, detach, reconcile}`, wrapping `BasicNetwork` for `none`/`host`. All calls already run from `spawn_blocking` (Plan 3).

**Tech Stack:** Rust 2024, `libc` (netlink sockets, `setns`, `unshare`, `mount`, `flock`), `serde`/`serde_json` (IPAM file, `nft -j` output), `thiserror`, `tracing`. No new third-party crates. External binary: `nft` (nftables ≥ 0.9.3; the dev box has 1.0.9).

**Spec:** `docs/superpowers/specs/2026-11-27-rsd-engine-v1-design.md` §4 (networking), §3 (start step 1, recovery), §5 (CLI). Plan 3's "Out of scope / carried forward" lists what lands here: `NetworkSetting::Bridge`, a `Network` impl returning `NetworkMode::Netns(path)` with hosts entries, `teardown`, startup `reconcile`, `-p`, veth counters in stats, default `--network` becoming `bridge`.

## Plan sequence (Engine v1)

| # | Plan | Delivers | Status |
|---|---|---|---|
| 1 | Workspace & images | `rsd-api`, `rsd-image` | done |
| 2 | Runtime & shim | `rsd-runtime`, `rsd-shim` | done |
| 3 | Daemon & CLI | `rsdd`, `rsd` | done |
| **4** | **Networking** (this plan) | `rsd-net`, bridge mode, `-p` | ready |
| 5 | Benchmarks | `bench/` | after Plan 4 |

## Global Constraints

- Linux only, Edition 2024, `rust-version = "1.88"`. No std APIs stabilized after 1.88 (use `libc::flock`, not `File::lock`).
- **Never touch tables or chains that rsd did not create.** Docker's `ip filter`/`ip nat`/`ip6 …` tables exist on the dev box. rsd only ever runs `nft` commands that name its own table (default `rsd`, configurable) and only lists/deletes by that table name. No `flush ruleset`, no `iptables`.
- No process spawning except the `nft` binary. Link, address, route, netns and sysctl work is in-process.
- `Network` methods may block and are called from `spawn_blocking`. `teardown` is idempotent and best-effort (logs and continues on each step's failure; never panics). `prepare` that fails leaves partial state that `teardown(id)` removes.
- Defaults (spec §4): bridge `rsd0`, subnet `172.29.0.0/16`, gateway `172.29.0.1`, containers from `172.29.0.2`. All of them are `NetConfig` fields, overridable by `rsdd` flags, so the root tests can use isolated names and never collide with a real rsd install.
- Everything lives under `<root>/network/` (root = rsdd `--root`, default `/var/lib/rsd`): `ipam.json`, `lock`, `netns/<id>`. This deviates from spec §4 (`/run/rsd/netns/<id>`): keeping it under the daemon root makes tests hermetic (a temp root) and lets `reconcile` find leftovers from a different `--root`. A reboot leaves empty, unmounted files, which `reconcile` removes.
- IPv4 only. TCP/UDP only. Containers share one bridge network (no user-defined networks).
- API stays backwards compatible: every new field has `#[serde(default)]`.
- Root tests are gated behind `rsd-net/root-tests` and `rsdd/root-tests`, hermetic (no internet, no pulls). Root tests that listen or connect use isolated names (bridge `rsdt0`, subnet `172.31.250.0/24`, nft table `rsd_test`) and never need `ip`, `docker` or the internet.
- No `unwrap()`/`expect()` on fallible paths in library/daemon code (tests may unwrap). Every `unsafe` block has a `// SAFETY:` comment.
- **Fast mode:** per task, compile only the touched crate(s) once (`cargo test -p <crate> --lib --tests`) and run `cargo fmt --all`. Workspace tests, clippy (`-D warnings`) and the root suite run once at the end (Task 6).
- Other agents commit in the same tree: stage explicit paths only; never `git add -A`.

---

## Design decisions (binding)

1. **Hand-rolled rtnetlink over `libc`, not the `rtnetlink`/`netlink-packet-route` crates.** The crates are async (tokio + futures + a `netlink-proto` task per connection) and drag in roughly twenty dependencies, while every `Network` call here is blocking and runs in `spawn_blocking`. rsd needs exactly eleven operations (see Task 1). Each is one request with a handful of attributes, and the wire format is stable ABI. The hand-written client is ~350 lines, adds no dependencies, builds fast and keeps the "small binaries" goal. Missing `libc` constants (e.g. `VETH_INFO_PEER = 1`) are defined locally in `netlink.rs`.
2. **nftables via the `nft` binary, not nftables netlink.** Deviates from spec §4's "no process spawning". The nf_tables netlink protocol (batched transactions, expression trees) is several times the size of everything else in `rsd-net` combined, whereas `nft -f -` takes a text batch that is atomic and `nft -j list table` gives machine-readable handles. `rsd-net` makes the `nft` path a `NetConfig` field (default `nft`, resolved via `PATH`; the daemon's availability probe runs `nft --version`). Rules are never parsed from text: only the JSON listing and exit status are read.
3. **Own table `table ip <name>` (default `rsd`, family `ip`, not `inet`)**. v1 is IPv4 only and `dnat to a.b.c.d:p` needs an `ip` table. Base chains: `prerouting` (nat, hook prerouting, priority -100), `output` (nat, hook output, -100), `postrouting` (nat, hook postrouting, 100), `forward` (filter, hook forward, priority 0, policy accept). Static rules are added once, together with the table, in one atomic batch. "Table exists" (`nft list table ip <t>` exit 0) means the setup is done. Per-port rules are added individually and tagged with `comment "rsd:<container id>"`, which `detach`/`reconcile` find through `nft -j list table`, deleting by handle.
4. **Localhost publishing** (`curl 127.0.0.1:<hostport>` from the host): the `output` chain DNATs locally generated traffic to the container, `net.ipv4.conf.<bridge>.route_localnet=1` lets the kernel route 127.0.0.0/8-sourced packets out of the bridge, and `postrouting` masquerades `ip saddr 127.0.0.0/8 oifname "<bridge>"` so replies come back. Published-port DNAT in `prerouting` matches `fib daddr type local`, so it covers the host's own addresses (and the bridge gateway) but not forwarded traffic.
5. **Known limitation (documented in the CLI help and `docs`, not fixed):** on hosts running Docker, Docker's `FORWARD` policy is `drop`, and an accept in rsd's own table cannot override a drop in another table. Container-to-internet traffic through rsd0 is therefore dropped on such hosts until the user allows `rsd0` in Docker's `DOCKER-USER`. rsd will not modify Docker's tables. Published ports from the host and container↔gateway traffic are unaffected (locally generated and local-destined packets do not use `FORWARD`), which is what the hermetic tests exercise. The root tests that need external connectivity are not written.
6. **IPAM as a lease map, not a bitmap.** `network/ipam.json` = `{"subnet": "172.29.0.0/16", "leases": {"<id>": "172.29.0.2"}}`. The spec says bitmap, but a map keyed by container ID makes allocation idempotent per ID, makes reconcile trivial (diff keys against running IDs) and the size is irrelevant at /16. Allocation is lowest-free-first starting at `.2`, ending at the broadcast−1; exhausted → `NetError::Exhausted`. Every mutation takes `flock(LOCK_EX)` on `network/lock` and rewrites the file atomically (tmp + fsync + rename). If `subnet` in the file differs from the config, the file is rejected with a clear error rather than silently re-addressed.
7. **Netns create/enter via a dedicated thread.** `unshare(CLONE_NEWNET)` and `setns` affect only the calling thread, so both run on a fresh `std::thread` that exits afterwards (never on a tokio blocking-pool thread, which would be reused in the wrong netns). Creation: thread unshares, bind-mounts `/proc/thread-self/ns/net` onto an empty file `network/netns/<id>`, exits (the mount keeps the netns alive). Entering for configuration: a netlink socket is *created* inside the namespace by such a thread and returned. A socket stays in the netns it was created in, so the main code then uses it from any thread with no further `setns`.
8. **veth layout.** Host end `rsd<7 hex>` (first 7 hex chars of the container ID; for non-hex IDs, e.g. in unit tests, 7 hex digits of an FNV-1a hash of the ID). The peer is created straight inside the container netns and named `eth0` by putting `IFLA_NET_NS_FD` + `IFLA_IFNAME=eth0` in the peer attributes of the `RTM_NEWLINK`, so no temporary peer name or rename is needed. Collision (EEXIST for another ID's name) → `NetError::Netlink`, surfaced as an internal error; vanishingly unlikely with 28 bits and ≤ 65k leases.
9. **Default network resolution.** `ContainerCreate.network` becomes `Option<NetworkSetting>` (`None` = "daemon default"). The daemon resolves it at create time with `Network::default_setting()`: `Bridge` when `BridgeNet::available()` (nft runnable and `CAP_NET_ADMIN`-capable netlink socket open succeeds) else `None`. The resolved value is what is stored in `config.json`, `inspect` and used on start, so a container never changes mode later. An explicit `--network bridge` on a host without bridge support fails at create with a clear message; this is the spec's "clear error at first bridged start", moved earlier.
10. **`/etc/hosts` in bridge mode** lists localhost, the container's own `ip<TAB>hostname` and no `127.0.1.1` line. `resolv.conf` keeps Plan 3's `render_resolv_conf` (it already drops 127.0.0.0/8 and `::1` nameservers, so systemd-resolved's stub falls through to `/run/systemd/resolve/resolv.conf`, else `8.8.8.8`/`8.8.4.4`).

---

## File Structure

```
Cargo.toml                                    + workspace dep: rsd-net = { path = "crates/rsd-net" }
crates/rsd-net/Cargo.toml                     NEW: libc, serde, serde_json, thiserror, tracing, rsd-api; features: root-tests; dev: tempfile
crates/rsd-net/src/lib.rs                     NEW: NetConfig, NetError, BridgeNet, veth_name, re-exports
crates/rsd-net/src/netlink.rs                 NEW: rtnetlink client (Task 1)
crates/rsd-net/src/netns.rs                   NEW: create/destroy/run_in (Task 1)
crates/rsd-net/src/ipam.rs                    NEW: lease map + flock (Task 2)
crates/rsd-net/src/nft.rs                     NEW: table setup, port rules, list/delete by tag (Task 2)
crates/rsd-net/src/bridge.rs                  NEW: BridgeNet attach/detach/reconcile/available (Task 3)
crates/rsd-net/tests/root_net.rs              NEW: root-tests (Task 3, run in Task 6)
crates/rsd-api/src/container.rs               + Protocol, PortMapping (+FromStr/Display), NetworkSetting::Bridge, ContainerCreate.ports/.network: Option, ContainerState.ip_address, ContainerSummary.ports, ContainerInspect.ports, StatsSample.net_*_bytes (Task 4)
crates/rsd/src/main.rs                        NetworkArg::Bridge, -p/--publish, PORTS in ps, stats NET I/O, inspect (Task 4/5)
crates/rsdd/Cargo.toml                        + rsd-net
crates/rsdd/src/network.rs                    Network trait: ports param, default_setting, PreparedNetwork.ip; BridgeNetwork (Task 5)
crates/rsdd/src/daemon.rs                     Config.net: NetConfig; default network resolution
crates/rsdd/src/main.rs                       flags --bridge-name/--bridge-subnet/--nft-table; BridgeNetwork wiring
crates/rsdd/src/container/{config,lifecycle,mod}.rs   ports in StoredConfig; validation; hosts rendering; ip in state; teardown clears ip
crates/rsdd/src/api/{containers,streams}.rs   summaries/inspect with ports+ip; stats net counters
crates/rsd-runtime/src/testing.rs             fixture gains `nc` (Task 6)
crates/rsdd/tests/support/mod.rs              net-aware Daemon args; helpers (Task 6)
crates/rsdd/tests/root_net.rs                 NEW: bridge integration tests (Task 6)
```

---

### Task 1: `rsd-net` crate skeleton, netlink client, netns helpers

**Files:** Create `crates/rsd-net/Cargo.toml`, `src/{lib.rs,netlink.rs,netns.rs}`. Modify root `Cargo.toml` (workspace dep `rsd-net`; `members = ["crates/*"]` already picks the crate up).

**Interfaces**
- Consumes: `libc` (`socket`, `bind`, `send`, `recv`, `sockaddr_nl`, `nlmsghdr`, `ifinfomsg`, `ifaddrmsg`, `rtmsg`, `NLM_F_*`, `RTM_*`, `IFLA_*`, `IFA_*`, `RTA_*`, `setns`, `unshare`, `mount`, `umount2`, `CLONE_NEWNET`, `MNT_DETACH`).
- Produces:
  - `lib.rs`: `pub struct NetConfig { pub dir: PathBuf /* <root>/network */, pub bridge: String, pub subnet: Subnet, pub nft_table: String, pub nft_bin: PathBuf }` with `NetConfig::new(dir: PathBuf) -> Self` (defaults above) and `netns_path(&self, id: &str) -> PathBuf` (`dir/netns/<id>`). `pub struct Subnet { pub network: Ipv4Addr, pub prefix: u8 }` with `FromStr` (`"172.29.0.0/16"`; prefix 8..=29; host bits must be zero), `Display`, `gateway(&self) -> Ipv4Addr` (network + 1), `contains(&self, ip: Ipv4Addr) -> bool`, `first_host/last_host(&self) -> Ipv4Addr` (`.2` and broadcast−1). `pub enum NetError { Unavailable(String), Exhausted, PortInUse(String), Netlink { op: &'static str, errno: i32 }, Nft(String), Io { context: String, source: io::Error }, Invalid(String) }` (`thiserror`, `Display` readable on its own). `pub fn veth_name(id: &str) -> String` (decision 8).
  - `netlink.rs`: `pub struct Netlink` (owns the socket fd and a sequence counter), with
    - `Netlink::open() -> Result<Self, NetError>` (`AF_NETLINK`/`NETLINK_ROUTE`, `SOCK_CLOEXEC`, bound, 3 s `SO_RCVTIMEO`).
    - `Netlink::open_in(netns: &Path) -> Result<Self, NetError>` (decision 7: thread that `setns`es, opens, returns the socket; joins the thread).
    - `link_index(&mut self, name: &str) -> Result<Option<u32>, NetError>` (`RTM_GETLINK` by name; `ENODEV` → `None`).
    - `add_bridge(&mut self, name: &str) -> Result<(), NetError>` (`IFLA_LINKINFO{IFLA_INFO_KIND="bridge"}`; `EEXIST` is Ok).
    - `add_veth(&mut self, host: &str, peer: &str, peer_netns: BorrowedFd<'_>) -> Result<(), NetError>`.
    - `set_master(&mut self, index: u32, master: u32) -> Result<(), NetError>`, `set_up(&mut self, index: u32) -> Result<(), NetError>`.
    - `add_addr4(&mut self, index: u32, addr: Ipv4Addr, prefix: u8) -> Result<(), NetError>` (`EEXIST` is Ok).
    - `add_default_route4(&mut self, gateway: Ipv4Addr) -> Result<(), NetError>` (`RTM_NEWROUTE`, table main, scope universe, `RTA_GATEWAY`; `EEXIST` is Ok).
    - `del_link(&mut self, index: u32) -> Result<(), NetError>` (`ENODEV` is Ok).
    - `links_with_master(&mut self, master: u32) -> Result<Vec<(u32, String)>, NetError>` (`RTM_GETLINK` dump, filtered on `IFLA_MASTER`).
  - `netns.rs`: `pub fn create(path: &Path) -> Result<(), NetError>`, `pub fn destroy(path: &Path)` (idempotent: `umount2(MNT_DETACH)` until `EINVAL`/`ENOENT`, then `unlink`; logs, never errors), `pub fn is_mounted(path: &Path) -> bool` (compares `st_dev`/`st_ino` of the file against `/proc/self/ns/net`'s fs: use `statfs.f_type == NSFS_MAGIC (0x6e736673)`), `pub fn run_in<T: Send + 'static>(path: &Path, f: impl FnOnce() -> T + Send + 'static) -> Result<T, NetError>` (dedicated thread: `setns`, run `f`, return; used by tests to bind listeners inside a netns).

**Behaviour**
- Requests are built into a `Vec<u8>` with a small helper (`MsgBuilder`: `header(type, flags)`, `push_struct`, `attr(type, bytes)`, `nest_start(type) -> usize`/`nest_end(pos)`, 4-byte alignment padding, final length patched). Every mutation sets `NLM_F_REQUEST | NLM_F_ACK` (+ `NLM_F_CREATE | NLM_F_EXCL` for `New*`). The reply loop reads datagrams until the `NLMSG_ERROR` for our `seq`: `error == 0` is the ACK, negative is `-errno` → `NetError::Netlink { op, errno }`. Dump replies read until `NLMSG_DONE`. A truncated, short or foreign-`seq` message is skipped, never indexed unchecked.
- `add_veth`: `RTM_NEWLINK` with `IFLA_IFNAME=host`, `IFLA_LINKINFO { IFLA_INFO_KIND="veth", IFLA_INFO_DATA { VETH_INFO_PEER { ifinfomsg, IFLA_IFNAME=peer, IFLA_NET_NS_FD=fd } } }`. The peer ends up directly in the target netns. `VETH_INFO_PEER` is 1.
- `set_master` is `RTM_NEWLINK` (`NLM_F_ACK` only) with `ifi_index` and `IFLA_MASTER`; `set_up` sets `ifi_flags = ifi_change = IFF_UP`.
- `open_in` and `run_in` return `NetError::Io` with the path on `open(netns)`/`setns` failure. The helper threads are named `rsd-netns`.
- `create`: `mkdir -p` the parent (0700), create the empty target file (0444, `O_EXCL`, `EEXIST` → first `destroy` it, then retry once), then the thread described in decision 7; on any failure remove the file. The caller never sees a half-mounted path.
- `destroy` on a path that does not exist is a no-op.

**Tests** (non-root, in the crate): `lib::tests::subnet_parses_and_derives_gateway_and_hosts` (`/16` and `/24`; `172.29.0.5/16` rejected for host bits; `/31`, `/7` and `abc` rejected). `…::subnet_contains`. `…::veth_name_uses_first_seven_hex_chars` (64-hex ID → `rsd` + 7 chars; ≤ 15 bytes) and `…::veth_name_hashes_non_hex_ids_stably` (same ID → same name, different IDs differ, always `[0-9a-f]{7}` after `rsd`). `netlink::tests::msg_builder_pads_and_patches_lengths` (nested attrs: lengths include padding, total length patched, every attribute 4-byte aligned). `…::parse_error_reply_maps_errno` (feed a synthetic `NLMSG_ERROR` buffer with `-17` → `Netlink{errno:17}`; `0` → Ok; a short buffer → `Err`, no panic). `…::parse_link_dump_extracts_name_and_master` (synthetic dump bytes). `netns::tests::destroy_missing_path_is_noop`. Root-only behaviour (create bridge, move veth, netns mount) is exercised in Task 3's root tests.

**Commit:** `feat(rsd-net): rtnetlink client and netns helpers`

---

### Task 2: `rsd-net` — IPAM and nftables

**Files:** Create `crates/rsd-net/src/{ipam.rs,nft.rs}`. Modify `lib.rs` (`mod ipam; mod nft;`).

**Interfaces**
- Consumes: Task 1's `NetConfig`, `Subnet`, `NetError`; `rsd_api::container::{PortMapping, Protocol}` (Task 4 produces them. Until then, order the work so Task 4's type definitions land first, or take `PortMapping`/`Protocol` from a local copy that Task 4 replaces. Preferred: implement Task 4's `rsd-api` part first, it is a 60-line change).
- Produces:
  - `ipam.rs`: `pub struct Ipam { path: PathBuf, lock_path: PathBuf, subnet: Subnet }`. `Ipam::new(cfg: &NetConfig) -> Self`. `allocate(&self, id: &str) -> Result<Ipv4Addr, NetError>` (idempotent per `id`), `release(&self, id: &str) -> Result<(), NetError>` (idempotent), `lease(&self, id: &str) -> Result<Option<Ipv4Addr>, NetError>`, `leases(&self) -> Result<BTreeMap<String, Ipv4Addr>, NetError>`.
  - `nft.rs`: `pub struct Nft { bin: PathBuf, table: String, bridge: String, subnet: Subnet }`. `Nft::new(cfg: &NetConfig) -> Self`. `available(&self) -> bool` (`nft --version` exits 0). `table_exists(&self) -> Result<bool, NetError>`. `ensure_table(&self) -> Result<(), NetError>` (decision 3: if the table exists → Ok, otherwise one atomic `nft -f -` batch). `add_ports(&self, id: &str, ip: Ipv4Addr, ports: &[PortMapping]) -> Result<(), NetError>` (one atomic batch for all the container's ports; on failure nothing is added). `delete_container(&self, id: &str) -> Result<(), NetError>` (delete every rule whose comment is `rsd:<id>`; no table or no rules → Ok). `tagged_containers(&self) -> Result<BTreeSet<String>, NetError>` (IDs found in `rsd:` comments). `reserved_ports(&self) -> Result<Vec<(Protocol, Option<Ipv4Addr>, u16)>, NetError>` (from the rules, for the conflict check). `delete_table(&self) -> Result<(), NetError>` (only the rsd table, for tests/`system` cleanup).
  - `pub(crate) fn render_port_rules(id: &str, ip: Ipv4Addr, ports: &[PortMapping]) -> String` and `pub(crate) fn render_base_ruleset(cfg: …) -> String` (pure, unit-tested).

**Behaviour**
- **ipam**: every call takes `flock(LOCK_EX)` on `network/lock` (created 0600, `O_CLOEXEC`), reads `ipam.json` (missing → empty, `subnet` = config), mutates, writes via tmp + fsync + rename in the same dir, unlocks (RAII guard). `allocate`: existing lease for `id` → return it. Otherwise the lowest address in `first_host..=last_host` not leased. Exhausted → `NetError::Exhausted`. A file whose `subnet` differs from the config → `NetError::Invalid("ipam.json is for subnet X, configured Y")`. Unparseable file → `Invalid` (not silently reset: leases may be live).
- **Base ruleset** (rendered text, `table ip <t>`; `<b>` = bridge, `<s>` = subnet CIDR):
  ```
  add table ip <t>
  add chain ip <t> prerouting  { type nat    hook prerouting  priority -100; policy accept; }
  add chain ip <t> output      { type nat    hook output      priority -100; policy accept; }
  add chain ip <t> postrouting { type nat    hook postrouting priority 100;  policy accept; }
  add chain ip <t> forward     { type filter hook forward     priority 0;    policy accept; }
  add rule ip <t> postrouting ip saddr <s> oifname != "<b>" masquerade
  add rule ip <t> postrouting ip saddr 127.0.0.0/8 oifname "<b>" masquerade
  add rule ip <t> forward iifname "<b>" accept
  add rule ip <t> forward oifname "<b>" accept
  ```
- **Port rules** (per mapping, in both `prerouting` and `output`; `H` = host port, `C` = container port, `P` = `tcp`|`udp`, `hostip` optional):
  ```
  add rule ip <t> prerouting [ip daddr <hostip>] fib daddr type local <P> dport H dnat to <cip>:C comment "rsd:<id>"
  add rule ip <t> output     [ip daddr <hostip>] fib daddr type local <P> dport H dnat to <cip>:C comment "rsd:<id>"
  ```
  (`fib daddr type local` is omitted when `hostip` is given: `ip daddr` already pins it, and a non-local `hostip` is the user's own problem.) The comment string is the only thing identifying ownership. Container IDs are validated to `[0-9a-zA-Z_.-]{1,64}` by `render_port_rules` (`Invalid` otherwise) so they can't break out of the quoted comment.
- **Delete by tag**: `nft -j list table ip <t>` → parse with `serde_json::Value` (`nftables[].rule{ chain, handle, comment }`) → one batch `delete rule ip <t> <chain> handle <n>` per match. Table missing (`nft` exit 1 with "No such file") → Ok, nothing to delete. All `nft` invocations capture stderr; non-zero exit → `NetError::Nft(stderr trimmed)`. The child gets `stdin` piped, is waited with a 10 s deadline (kill on timeout → `Nft("timed out")`), and runs with `LC_ALL=C`.
- **reserved_ports** parses the same JSON (`match` expressions with `payload tcp/udp dport` + `dnat` statements: or, simpler and more robust, re-reads each rule's `comment` + the `expr` right-hand `dport` `match.right` and `daddr` `match.right`). Implementer's choice; the unit test pins the contract on a fixture JSON blob.

Sketch (extract rule handles from `nft -j` output):
```rust
fn tagged_handles(json: &serde_json::Value, tag: &str) -> Vec<(String, u64)> {
    json["nftables"].as_array().into_iter().flatten()
        .filter_map(|o| o.get("rule"))
        .filter(|r| r["comment"].as_str() == Some(tag))
        .filter_map(|r| Some((r["chain"].as_str()?.to_string(), r["handle"].as_u64()?)))
        .collect()
}
```

**Tests** (non-root): `ipam::tests::allocates_lowest_free_from_dot_two`. `…::allocate_is_idempotent_per_id`. `…::release_frees_and_is_idempotent`. `…::exhaustion_on_a_slash_29` (6 hosts → 7th is `Exhausted`). `…::persists_across_instances_and_rejects_subnet_change`. `…::corrupt_file_is_an_error_not_a_reset`. `…::concurrent_allocations_never_collide` (8 threads × 8 ids, each its own `Ipam` instance, all addresses distinct; uses real `flock` and a tempdir, no root needed). `nft::tests::base_ruleset_text_is_exact` (golden string for a known config). `…::port_rules_cover_tcp_udp_and_hostip` (golden). `…::port_rules_reject_hostile_ids`. `…::tagged_handles_picks_only_matching_comments` (fixture JSON with another table's-style rules and two tagged rules). `…::reserved_ports_from_fixture_json`. `…::nft_missing_binary_reports_unavailable` (`bin = "/nonexistent/nft"` → `available() == false`, `ensure_table` → `Unavailable`). Real `nft` execution is covered by Task 3's root tests.

**Commit:** `feat(rsd-net): lease-map IPAM and nftables table, NAT and port rules`

---

### Task 3: `rsd-net` — `BridgeNet` (host setup, attach, detach, reconcile) and root tests

**Files:** Create `crates/rsd-net/src/bridge.rs`, `crates/rsd-net/tests/root_net.rs`. Modify `lib.rs` (`pub use bridge::{BridgeNet, Attached};`), `Cargo.toml` (`[features] root-tests = []`).

**Interfaces**
- Consumes: Tasks 1–2 (`Netlink`, `netns::{create,destroy,is_mounted,run_in}`, `Ipam`, `Nft`, `NetConfig`, `veth_name`), `rsd_api::container::PortMapping`.
- Produces:
  - `pub struct Attached { pub ip: Ipv4Addr, pub gateway: Ipv4Addr, pub netns: PathBuf, pub veth: String }`.
  - `pub struct BridgeNet { cfg: NetConfig, … }` (`Send + Sync`; internally a `Mutex<bool>` "host ready" cache and the Ipam/Nft handles).
  - `BridgeNet::new(cfg: NetConfig) -> Self`.
  - `BridgeNet::available(&self) -> bool`: nft runnable and `Netlink::open()` succeeds and `RTM_GETLINK lo` works (proves netlink and, with an effective-UID-0 check, the privilege; no changes are made).
  - `BridgeNet::attach(&self, id: &str, ports: &[PortMapping]) -> Result<Attached, NetError>`.
  - `BridgeNet::detach(&self, id: &str)` (idempotent, best-effort, logs failures).
  - `BridgeNet::reconcile(&self, running: &HashSet<String>)`.
  - `BridgeNet::address(&self, id: &str) -> Option<Ipv4Addr>`.
  - `BridgeNet::config(&self) -> &NetConfig`.

**Behaviour**
- **ensure_host** (lazy, idempotent, cached after the first success; on any error the cache stays unset so the next attach retries): (1) bridge: `link_index(bridge)`; if missing `add_bridge`; always `add_addr4(gateway, prefix)` (EEXIST OK) and `set_up`. (2) sysctls: write `1` to `/proc/sys/net/ipv4/ip_forward` if it reads `0` (log at info; never reset on shutdown) and `1` to `/proc/sys/net/ipv4/conf/<bridge>/route_localnet`. (3) `Nft::ensure_table`. If `nft` is missing or the bridge can't be created: `NetError::Unavailable("bridge networking needs nft and CAP_NET_ADMIN: <cause>")`.
- **attach(id, ports)** under a process-wide `Mutex` (attach/detach/reconcile are serialized; the per-container lock in the daemon already orders one ID, this orders IPAM + netlink across IDs):
  1. Validate `ports`: unique `(proto, hostip, hostport)` among themselves; each host port free: not in `Nft::reserved_ports()` (conflict if protocol equal and hostips overlap: equal, or either is `None`) and a trial `bind()` succeeds (`TcpListener`/`UdpSocket` on `hostip.unwrap_or(0.0.0.0):port`, dropped immediately; `AddrInUse` → `NetError::PortInUse("port 8080/tcp is already allocated")`).
  2. `ensure_host()`.
  3. `ip = ipam.allocate(id)`.
  4. Clean leftovers for this ID from a crashed earlier run: `netns::destroy(path)`; delete a stale host veth (`link_index(veth_name)` → `del_link`); `nft.delete_container(id)`.
  5. `netns::create(path)`.
  6. Host netlink: open the netns file (`File::open`), `add_veth(host, "eth0", ns_fd)`, `index = link_index(host)`, `set_master(index, bridge_idx)`, `set_up(index)`.
  7. In-namespace netlink (`Netlink::open_in(path)`): `lo` up; `eth0` index; `add_addr4(eth0, ip, prefix)`; `set_up(eth0)`; `add_default_route4(gateway)`.
  8. `nft.add_ports(id, ip, ports)` if `ports` is non-empty.
  9. Return `Attached`.
  On any error return it (the daemon calls `teardown(id)` → `detach`). Do not unwind inside `attach` (single cleanup path).
- **detach(id)** (each step independent, errors logged at warn): delete the host veth if present (the netns peer disappears with it); `nft.delete_container(id)`; `netns::destroy`; `ipam.release(id)`. Safe when nothing exists, including a missing `network/` dir and a missing bridge (no ensure_host call, no side effects).
- **reconcile(running)**: (1) for each IPAM lease whose ID ∉ `running` → `detach(id)`. (2) For each file in `network/netns/` whose name ∉ `running` → `netns::destroy`. (3) For each tagged ID from `nft.tagged_containers()` ∉ `running` → `nft.delete_container`. (4) If the bridge exists: every link enslaved to it whose name is not `veth_name(id)` of a remaining lease → `del_link`. Every step tolerates a missing bridge/table/dir. For `running` IDs that already have leases nothing is touched (their network stays up across a daemon restart). Never creates the bridge or table.
- `address(id)` = `ipam.lease(id).ok().flatten()`.

**Root tests** (`crates/rsd-net/tests/root_net.rs`, `#![cfg(feature = "root-tests")]`; each uses a unique name set through a `fixture()` helper: tempdir `dir`, bridge `rsdt<pid%1000>`-style unique ≤ 15 bytes, subnet `172.31.250.0/24`, table `rsd_test_<pid>`; `Drop` runs `detach` for every ID it attached, deletes the test bridge via `Netlink` and the test table. Tests serialize on a static `Mutex` as they share the subnet):
- `attach_creates_bridge_veth_netns_and_address`: after `attach("a1")`: bridge link exists with `172.31.250.1`; host veth exists with master = bridge; netns file is an nsfs mount; inside the ns (`netns::run_in` + `Netlink::open()` there) `eth0` exists, `lo` and `eth0` are up, and a UDP/TCP connect to the gateway from inside the netns reaches a listener bound on the gateway address in the host ns (proves the default route/ARP path); `Attached.ip == 172.31.250.2`; `ipam.json` holds the lease.
- `second_attach_gets_next_ip_and_is_isolated_from_first`: ids `a1`, `a2` → `.2`, `.3`; a TCP server in `a1`'s netns (via `run_in`, thread kept alive until the test ends) is reachable from `a2`'s netns at `.2` (bridge L2 works).
- `detach_removes_everything`: after `detach("a1")`: veth gone, netns file gone, lease gone, no `rsd:a1` rules; a second `detach("a1")` is a no-op; the bridge remains (it is shared).
- `published_port_reachable_from_host_localhost_and_gateway`: `attach("p1", [8080→80/tcp])` (use a free host port picked by binding port 0 first and reusing the number); a `TcpListener` on `:80` inside p1's netns replies `"pong"`; the host connects to `127.0.0.1:<hp>` and to the gateway IP `:<hp>` and reads `"pong"`. After `detach` the host port refuses connections.
- `udp_published_port_roundtrips`: same for a UDP echo.
- `port_conflict_is_detected_before_any_state_changes`: bind a host listener on `<hp>`, `attach("c1", [hp→80])` → `PortInUse`, no lease, no veth, no netns for `c1`. A second attach for another ID publishing a port already used by a live `p1` mapping → `PortInUse` through the nft check.
- `reconcile_removes_orphans_keeps_running`: attach `r1`, `r2`, plant a stray veth `rsdzzz0001` enslaved to the bridge and a stray netns file; `reconcile({"r1"})` → `r2` gone (veth, netns, lease, rules), `r1` fully intact (its in-ns `eth0` still up), stray veth and netns file gone.
- `foreign_nft_tables_are_untouched`: create a sentinel table `ip rsd_test_sentinel_<pid>` with one chain via `nft`, run attach/detach/reconcile/`delete_table`, assert the sentinel is identical (`nft list table` output byte-for-byte) and then delete it. (Never reads or writes Docker's tables.)
- `attach_is_idempotent_for_same_id`: a second `attach("a1")` after the first (simulating a start after a crash) returns the same IP and leaves exactly one veth and one set of rules.

**Commit:** `feat(rsd-net): BridgeNet attach/detach/reconcile with lazy host setup`

---

### Task 4: `rsd-api` and CLI — `bridge`, `-p`, ports and IP in the types

**Files:** Modify `crates/rsd-api/src/container.rs` (+ its tests), `crates/rsd/src/main.rs` (+ its tests). Other crates that construct these structs (`rsdd` tests, `crates/rsdd/tests/support/mod.rs`) are fixed in Task 5/6; `cargo check -p rsd` only.

**Interfaces**
- Consumes (current): `pub enum NetworkSetting { None (#[default]), Host }` (snake_case); `ContainerCreate { image, name, cmd, entrypoint, env, working_dir, user, tty, stdin, mounts, memory, cpus, pids_limit, network: NetworkSetting, hostname, auto_remove }`; `ContainerState { status, pid, started_at, finished_at, exit_code, signal, oom_killed, error }`; `ContainerSummary { id, name, image, image_id, command, created, state }`; `ContainerInspect { …, network: NetworkSetting }`; `StatsSample { read_at, cpu_percent, cpu_usage_usec, memory_usage, memory_limit, pids, io_read_bytes, io_write_bytes }`; CLI `NetworkArg { None, Host }` (clap `ValueEnum`), `CreateFlags::to_request(&self, image: String, cmd: Vec<String>) -> Result<ContainerCreate, String>`, `ps()` table headers `CONTAINER ID IMAGE COMMAND CREATED STATUS NAMES`.
- Produces:
  - `pub enum Protocol { Tcp, Udp }` (snake_case serde, `Default = Tcp`, `Display` = `tcp`/`udp`).
  - `pub struct PortMapping { pub host_ip: Option<String>, pub host_port: u16, pub container_port: u16, pub protocol: Protocol }` with `host_ip`/`protocol` `#[serde(default)]`, `impl FromStr for PortMapping` (`[hostip:]hostport:ctrport[/tcp|udp]`; `hostip` must be a valid IPv4 literal; ports 1..=65535; anything else → `Err(String)` with the offending input and the accepted syntax) and `impl Display` (`0.0.0.0:8080->80/tcp`, or `127.0.0.1:8080->80/tcp`).
  - `NetworkSetting::Bridge` (snake_case `"bridge"`). `NetworkSetting::default()` stays `None`.
  - `ContainerCreate.network: Option<NetworkSetting>` (`#[serde(default)]`, `None` = daemon default) and `pub ports: Vec<PortMapping>` (`#[serde(default)]`).
  - `ContainerState.ip_address: Option<String>` (`#[serde(default)]`), `ContainerSummary.ports: Vec<PortMapping>`, `ContainerInspect.ports: Vec<PortMapping>` (`#[serde(default)]`), `StatsSample.net_rx_bytes: u64` and `net_tx_bytes: u64` (`#[serde(default)]`, container's point of view).
  - CLI: `NetworkArg::Bridge`; `CreateFlags.publish: Vec<String>` (`-p, --publish`, repeatable); `to_request` maps `network: None → None` (daemon default), explicit values to `Some(..)` and parses each `-p` into `ports` (error text as in `FromStr`, prefixed `invalid publish "…": `).
  - `ps` prints a `PORTS` column between `STATUS` and `NAMES` (`0.0.0.0:8080->80/tcp, 127.0.0.1:53->53/udp`; empty when none). `inspect` prints the full JSON as before (ports and `state.ip_address` come for free). The `stats` table gets a `NET I/O` column (`rx / tx` via the existing size formatter) if `rsd stats` has a table (Plan 3, Task 8); otherwise only the JSON/`StatsSample` changes.

**Behaviour**
- `-p 8080:80` → `0.0.0.0` implied (`host_ip: None`). `-p 127.0.0.1:8080:80/udp` → `Some("127.0.0.1")`. `-p 80` (no host port) is an error in v1 ("random host ports are not supported, use host:container").
- Help text for `--network`: `bridge (default when available), host, none`.
- The old CLI test `network_rejects_bridge_for_now` is replaced (see tests).

**Tests** (non-root): `rsd-api container::tests::network_setting_bridge_serializes_snake_case`, `…::create_without_network_is_none_and_ports_default_empty` (old JSON without `network`/`ports` still parses; this replaces the `network_setting_defaults…` assertion on `ContainerCreate`; keep an assertion that `NetworkSetting::default() == None`). `…::port_mapping_parses_all_forms` (`8080:80`, `8080:80/udp`, `127.0.0.1:8080:80/tcp`). `…::port_mapping_rejects_bad_input` (`80`, `0:80`, `70000:80`, `a:b`, `1.2.3:80:80`, `8080:80/sctp`, IPv6 literal, empty). `…::port_mapping_display_round_trips`. `…::old_state_json_without_ip_parses`. `rsd main::tests::network_bridge_accepted`, `…::publish_flags_parse_into_ports`, `…::publish_invalid_is_client_error`, `…::default_network_is_left_to_the_daemon` (no `--network` → `req.network == None`; `--network none` → `Some(None)`), `…::ps_ports_column_formats` (pure formatting fn). Existing `main::tests` asserting `req.network == NetworkSetting::None` are updated to `Some(NetworkSetting::None)` / `None` as appropriate.

**Commit:** `feat(rsd-api,rsd): bridge network setting, -p/--publish, ports and ip in listings`

---

### Task 5: `rsdd` — `BridgeNetwork`, default resolution, hosts, ports in `ps`/`inspect`, veth stats

**Files:** Modify `crates/rsdd/Cargo.toml` (`rsd-net.workspace = true`), `src/network.rs`, `src/daemon.rs`, `src/main.rs`, `src/container/{config.rs,lifecycle.rs,mod.rs}`, `src/api/{containers.rs,streams.rs}`. Other agents have uncommitted edits in `api/containers.rs`, `container/{config,lifecycle,mod}.rs`: re-read each file before editing and stage only the hunks of this task.

**Interfaces**
- Consumes (current, `network.rs`): `pub struct PreparedNetwork { pub mode: NetworkMode, pub hosts_extra: Vec<String>, pub use_host_files: bool }`; `pub trait Network: Send + Sync { fn prepare(&self, id: &str, setting: &NetworkSetting) -> Result<PreparedNetwork, ApiError>; fn teardown(&self, id: &str); fn reconcile(&self, running: &HashSet<String>); }`; `pub struct BasicNetwork;`. `lifecycle.rs`: `fn prepare(d: &Daemon, c: &Container, undo: &mut Undo) -> Result<RuntimeSpec, ApiError>` (calls `d.network.prepare(c.id(), &c.config.network)?` at step 3); `fn write_files(dir: &Path, hostname: &str, net: &PreparedNetwork) -> Result<Vec<BindMount>, ApiError>`; `pub fn render_hosts(hostname: &str, extra: &[String]) -> String`; `pub fn render_resolv_conf(host_resolv: &str) -> String`; `recover(d)` ends with `d.network.reconcile(&running)`. `Daemon::new(config: Config, store: Arc<Store>?, …, network: Arc<dyn Network>)` (see `daemon.rs:69`); `Config { root, socket, shim, cgroup_parent, shim_cgroup, auth_file }`. `config.rs`: `StoredConfig { …, network: NetworkSetting, hostname: String, … }` built by the merge function from `ContainerCreate` (hostname choice `match req.network { Host => host_hostname()…, None => … }`). `rsdd main.rs`: `Flags` (clap) + `Arc::new(BasicNetwork)` at line ~142. `NetworkMode::Netns(PathBuf)` (absolute path required by `RuntimeSpec::validate`). `rsd_net::{BridgeNet, Attached, NetConfig, Subnet, NetError, veth_name}` (Tasks 1–3).
- Produces:
  - `PreparedNetwork` gains `pub ip: Option<std::net::Ipv4Addr>` (`None` for none/host).
  - Trait: `fn prepare(&self, id: &str, setting: &NetworkSetting, ports: &[PortMapping]) -> Result<PreparedNetwork, ApiError>`; new provided method `fn default_setting(&self) -> NetworkSetting { NetworkSetting::None }`; new provided `fn stats(&self, id: &str) -> Option<(u64, u64)> { None }` (container-view `rx, tx` bytes). `BasicNetwork::prepare` returns `ApiError::invalid("bridge networking is not enabled in this daemon")` for `Bridge`.
  - `pub struct BridgeNetwork { net: BridgeNet, basic: BasicNetwork, available: bool }` with `BridgeNetwork::new(cfg: NetConfig) -> Self` (probes `BridgeNet::available()` once and logs which default it picked). `impl Network`: `Bridge → net.attach` → `PreparedNetwork { mode: NetworkMode::Netns(a.netns), hosts_extra: vec![format!("{}\t{hostname}", a.ip)] …}`. The hostname is not known to `prepare` (it receives only the ID), so `hosts_extra` carries `"{ip}\t{short_id}"`, and `lifecycle::prepare` overrides the name part to the container's configured hostname (see Behaviour). Other settings delegate to `basic`. `teardown` → `net.detach(id)` (always, for every mode: it is a no-op without leases). `reconcile` → `net.reconcile(running)`. `default_setting` → `Bridge` if `available` else `None`. `stats` reads `/sys/class/net/<veth_name(id)>/statistics/{tx_bytes,rx_bytes}` in the *host* namespace (host rx = container tx, so swap), `None` when missing.
  - `Config.net: rsd_net::NetConfig` (built from `root/network` and the new flags in `main.rs`).
  - Flags: `--bridge-name` (`RSDD_BRIDGE`, default `rsd0`), `--bridge-subnet` (`RSDD_BRIDGE_SUBNET`, default `172.29.0.0/16`, parsed with `Subnet::from_str`, error → startup failure message), `--nft-table` (`RSDD_NFT_TABLE`, default `rsd`).
  - `StoredConfig.ports: Vec<PortMapping>` (`#[serde(default)]`).

**Behaviour**
- **create (config.rs merge):** the resolved network is `req.network.unwrap_or_else(|| d.network.default_setting())` (pass the default into the merge function as a parameter; unit tests inject it). Validate: `ports` non-empty requires resolved `Bridge` (invalid: "port publishing (-p) requires --network bridge"); each mapping has non-zero ports; host IPs parse as IPv4; no two mappings share `(protocol, host_ip, host_port)`. Hostname for `Bridge` follows `None`: `--hostname` or the 12-char short ID. `StoredConfig.network` stores the resolved value; the stored `request` keeps what was sent.
- **start (lifecycle::prepare step 3):** `d.network.prepare(c.id(), &c.config.network, &c.config.ports)`. `undo.network = true` before the call, as now. For bridge, after a successful prepare: `update_state(ip_address = net.ip)` is applied together with the running state in the existing `Started` handler (put `ip` in the function's return or a local; do not write state twice). `write_files` for `Bridge`: `hosts` = `render_hosts(hostname, extra)` where the entry is rebuilt as `"{ip}\t{hostname}"` from `net.ip` (so `hosts_extra` from the trait is only informative); resolv.conf as Plan 3.
- **`render_hosts`:** when `extra` is empty emit the `127.0.1.1\t<hostname>` line as before. When `extra` is non-empty emit the localhost lines + `extra` and **no** `127.0.1.1` line. (Update Plan 3's golden test accordingly.)
- **exit/teardown:** `record_exit` already tears the network down before persisting state. Additionally clear `ip_address` in the same `update_state`. `remove_container`, the failed-start undo and `recover` use `teardown`/`reconcile` unchanged. `recover` passes the running set it already computes.
- **ps / inspect:** `ContainerSummary.ports`/`ContainerInspect.ports` = stored ports (shown regardless of state, like Docker's `Ports` only while running: show only while `running`, empty otherwise; inspect always shows the configured ones). `ContainerInspect.network` = resolved setting; `state.ip_address` as stored.
- **stats:** `StatsSample.net_rx_bytes/net_tx_bytes` from `d.network.stats(id)` (0 when `None`), read in `spawn_blocking` only if the container's network is `Bridge`.
- **API errors:** map `NetError`: `PortInUse` → `ApiError::conflict`; `Unavailable` → `ApiError::invalid` (with the library's message and the hint "use --network none or host"); `Exhausted` → conflict("no free addresses in <subnet>"); others → internal with context. Use `ApiError` constructors that already exist (`invalid`, `conflict`, and the internal helper in `error.rs`).
- Auto-remove containers' teardown path is unchanged (it goes through `record_exit` → `teardown`).

**Tests** (non-root): `network::tests::basic_rejects_bridge`. `…::basic_network_modes` (updated for the new `ports` parameter and `PreparedNetwork.ip`). `…::bridge_network_unavailable_defaults_to_none` (`BridgeNetwork` built over a `NetConfig` with `nft_bin = "/nonexistent"` → `default_setting() == None`; explicit `Bridge` prepare → invalid with the hint text). `…::net_error_mapping` (each `NetError` variant → `ErrorCode`). `container::config::tests::ports_require_bridge`, `…::duplicate_ports_rejected`, `…::none_network_resolves_to_daemon_default` (inject `Bridge`/`None`), `…::explicit_network_overrides_default`, `…::bridge_hostname_is_short_id`. `container::lifecycle::tests::render_hosts_with_container_ip_omits_loopback_alias` and the updated `render_hosts_has_localhost_and_hostname`. `…::write_files_bridge_uses_container_ip` (tempdir; `PreparedNetwork` with `ip = 172.29.0.9` → `hosts` contains `172.29.0.9\tmyhost`). `api::containers::tests::summary_shows_ports_only_while_running`. `main::tests::flags_parse_bridge_options` (defaults and overrides; bad subnet rejected). `streams::tests::stats_sample_includes_net_counters_from_hook` (a fake `Network` whose `stats` returns `Some((5, 7))`).

**Commit:** `feat(rsdd): BridgeNetwork, default network resolution, ports and ip in listings, veth stats`

---

### Task 6: Root integration tests and end-of-plan verification

**Files:** Modify `crates/rsd-runtime/src/testing.rs` (fixture gains `nc`), `crates/rsdd/tests/support/mod.rs`, `crates/rsdd/Cargo.toml` (feature `root-tests = ["rsd-runtime/test-support", "rsd-net/root-tests"]`). Create `crates/rsdd/tests/root_net.rs`. (`crates/rsd-net/tests/root_net.rs` was written in Task 3.)

**Interfaces**
- Consumes: `rsd_runtime::testing::{BINARIES: [&str; 6], BIN_LAYER = "rsd-test-layer-bin-v2", fixture_image(store: &Store, reference: &str) -> io::Result<ImageRecord>}`; `support::{Daemon::{start, restart, container_dir, shim_pid}, req(cmd: &[&str]) -> ContainerCreate, run_capture, is_mounted}` and the `Daemon` methods the existing tests call (`create(&ContainerCreate) -> String`, `start_container(&id)`, `wait(&id)`, `attach_capture(&id, stdin) -> (stdout, stderr, code)`, `client.get::<ContainerInspect>`); the spawn args in `Daemon::spawn` (`--root --socket --shim --cgroup-parent --shim-cgroup`); Plan 4 Tasks 1–5.
- Produces:
  - `BINARIES` gains `"nc"` (7 entries; `BIN_LAYER` bumped to `…-bin-v3` so cached layers rebuild). The fixture has no listener tool today: the host's `nc` (`/usr/bin/nc`, resolved through `host_binary`, libs copied by the existing `ldd` logic) is the listener/prober **inside** the container. The tests avoid depending on which nc flavour is installed: the listener command is `sh -c 'nc -l -p 8080 || nc -l 8080'` (traditional nc needs `-p`, OpenBSD nc rejects `-l -p`; whichever fails exits at once), and the prober is `nc -z -w 2 <ip> <port>` (both flavours support `-z`/`-w`). If `host_binary("nc")` fails, `fixture_image` returns the `NotFound` error with the text "nc is required for the networking root tests (apt install netcat-openbsd)". Everything else stays hermetic: no DNS, no internet.
  - `support::Daemon::start()` passes `--bridge-name rsdt0 --bridge-subnet 172.31.251.0/24 --nft-table rsd_test_daemon` (constants `TEST_BRIDGE`, `TEST_SUBNET`, `TEST_NFT_TABLE`). `Daemon::drop` additionally deletes the test table (`nft delete table ip rsd_test_daemon`, ignoring errors) and the test bridge link after the existing container cleanup. Helper `support::req()` sets `network = Some(NetworkSetting::None)` so the pre-existing root suite stays on `none` regardless of the default; new `support::req_net(cmd, ports: Vec<PortMapping>) -> ContainerCreate` sets `Some(Bridge)` + ports. Helper `support::free_port() -> u16` (bind `127.0.0.1:0`, read, drop), `support::inspect(&Daemon, &str) -> ContainerInspect`, `support::host_nft_table(name) -> String` (`nft list table ip <name>`, empty when missing), `support::link_exists(name) -> bool` (via `rsd_net::netlink::Netlink`, re-export it `#[doc(hidden)] pub mod netlink` from `rsd-net`).

**Root tests** (`crates/rsdd/tests/root_net.rs`, `#![cfg(feature = "root-tests")]`, all root-only, each `Daemon::start()` with its own temp root; they serialize on a static `Mutex` because they share the bridge/table names):
- `bridge_container_gets_ip_and_gateway_route`: `req_net(["sh","-c","sleep 100"])`, start; inspect → `state.ip_address` ∈ `172.31.251.0/24`, `network == Bridge`; exec `nc -z -w 2 172.31.251.1 <p>` against a host-side `TcpListener` bound on the gateway address `172.31.251.1:<free port>` → exit 0 (container reaches the bridge gateway). The listener thread accepts one connection.
- `host_reaches_container_ip_directly`: container runs the `nc` listener on 8080; the host connects to `<ip>:8080`, writes `hello\n`, closes; `logs` contains `hello`.
- `published_port_reachable_from_host`: `-p <hp>:8080`, listener container as above; the host connects to `127.0.0.1:<hp>` and writes `via-localhost\n`; logs contain it. Repeat once through the gateway address (`172.31.251.1:<hp>`). `ps` JSON shows the mapping for the running container; `inspect.ports` has it; after stop `ps` shows none (but inspect keeps them).
- `published_port_conflict_is_409`: a host `TcpListener` on `<hp>`; create with `-p <hp>:80` then start → `conflict` and the container ends `exited`/`created` with no veth, lease or nft rule left (checks below). A second container publishing the same port as a *running* one → conflict from the nft check.
- `etc_hosts_and_resolv_conf_in_bridge_mode`: `cat /etc/hosts /etc/resolv.conf` → hosts contains `<ip>\t<short id>` and `localhost`, no `127.0.1.1`; resolv.conf has at least one `nameserver` line and none in `127.0.0.0/8`.
- `stop_leaves_no_veth_nft_rules_or_lease`: start 3 bridge containers with ports; record their veth names (`rsd_net::veth_name(id)`), stop and `rm` them one by one; after each stop assert that container's veth is gone (`link_exists == false`), no `rsd:<id>` comment in `host_nft_table(TEST_NFT_TABLE)`, its lease is gone from `<root>/network/ipam.json`, its `network/netns/<id>` file is gone; after the last, the table has no `rsd:` rules at all, `ipam.json` leases are `{}`, and `network/netns/` is empty. The bridge itself remains (shared).
- `auto_remove_bridge_container_releases_network`: `--rm` + `true` → after `wait`, same leak checks as above.
- `failed_start_does_not_leak_network`: `command_not_found` in bridge mode (exit 127): after the 400, no veth/lease/netns/rules for the ID.
- `daemon_restart_keeps_running_bridge_container_and_reconciles_orphans`: start `A` (listener, published port) and `B` (sleep); SIGKILL rsdd; kill B's shim *and* its process tree (`dead` after restart, as in Plan 3's `dead_detected_after_shim_killed_during_downtime`); `restart()` → A still running, still reachable via its published port with the same IP; B's veth, lease, netns file and rules are gone (reconcile ran after recovery); A's are intact.
- `foreign_nft_tables_untouched_by_daemon`: before `Daemon::start()` snapshot `nft list tables` (only names) and, for every table that exists at that point *and is not ours*, the `list table` text; run a full create/start/stop cycle with ports; compare: identical (this covers Docker's tables when present, with no assumptions about them). Only table `rsd_test_daemon` may appear or change.
- `none_and_host_modes_still_work_with_bridge_daemon`: `--network none` container sees only `lo` (`cat /proc/net/dev` contains no `eth0`); host mode is unchanged (`cat /etc/hostname` equals the host's). `NetworkSetting` `None` default when the request omits the field resolves to `bridge` on a daemon with bridge support (`inspect.network == Bridge`).
- `explicit_bridge_without_nft_is_clear_error` (non-root-capable, still behind the feature since it spawns a daemon): `Daemon::start_with_env([("PATH", "/nonexistent")])`-style: the daemon's probe fails → `create` with `network: Some(Bridge)` → 400 `invalid`, message mentions `nft`; `create` with `network: None` resolves to `none` and runs. (`Daemon::start_with_path_env(&str)` is the only new harness option; `shim` is given by absolute path so it still launches.)

**End-of-plan verification (controller, once):**
1. `cargo fmt --all --check`
2. `cargo clippy --workspace --all-targets --features rsdd/root-tests,rsd-runtime/root-tests,rsd-shim/root-tests,rsd-image/root-tests,rsd-net/root-tests -- -D warnings`
3. `cargo test --workspace`
4. Root suite, with the shim built into the same target dir first:
   `sudo -S -p '' -E env "PATH=$PATH" CARGO_TARGET_DIR=target/root sh -c 'cargo build -p rsd-shim && cargo test -p rsd-net --features root-tests -- --test-threads=1 && cargo test -p rsdd --features rsdd/root-tests -- --test-threads=1' < "$RSD_SUDO_FILE"`
   (`--test-threads=1`: the net suites share bridge/table names.)
5. After the run, confirm nothing leaked on the host: `ip -br link` shows no `rsdt*`/`rsd*` veths or bridges, `sudo nft list tables` shows no `rsd_test*` tables, and Docker's tables are byte-identical to a snapshot taken before step 4.

**Commit:** `test(rsdd,rsd-net): bridge networking root integration suite; fixture gains nc`

---

## Spec coverage (§4, plus §3 start/recovery hooks)

| Spec item | Where |
|---|---|
| Bridge `rsd0`, `172.29.0.1/16`, up; `ip_forward=1` | Task 3 `ensure_host`, defaults in Task 1 |
| nft table, postrouting masquerade, prerouting+output DNAT, forward accept, `route_localnet` | Task 2 rules, Task 3 sysctls |
| Lazy, idempotent host setup; clear error when unavailable | Task 3 (`ensure_host`, `available`), Task 5 (default resolution + errors) |
| Per container: netns, veth `rsd<7hex>` ↔ `eth0`, IPAM, `lo`/`eth0`/default route | Tasks 1–3 |
| resolv.conf (systemd-resolved upstream, fallback 8.8.8.8), hosts, hostname | Task 5 (Plan 3's renderers + hosts change) |
| `-p [hostip:]hostport:ctrport[/tcp\|udp]`, tag by container ID, conflict check (rules + trial bind) | Tasks 2–4 |
| Modes `host`, `none` | unchanged (Task 5 delegates to `BasicNetwork`) |
| Teardown on stop; reconcile at daemon start | Task 3 (`detach`, `reconcile`), Task 5 wiring, Task 6 tests |
| veth counters in stats (§3 Stats) | Task 5 |
| Deviations | netlink for nft → `nft` binary (decision 2); IPAM lease map (6); state under `<root>/network` (Global Constraints); `ip` table not `inet` (3); `network` default resolved at create (9) |

## Carry-forward mapping (binding obligations from Plan 3)

| Plan 3 item | Task |
|---|---|
| `NetworkSetting::Bridge` | 4 |
| `Network` impl returning `NetworkMode::Netns(path)` + hosts entries | 5 |
| `teardown`, startup `reconcile` | 3, 5 |
| `-p` port publishing and its root test | 2–4, 6 |
| veth counters in stats | 5 |
| Default `--network` becomes `bridge` | 4, 5 (decision 9) |

## Self-review

- Every `Network` caller (lifecycle `prepare`, `record_exit`, failed-start undo, `remove_container`, `recover`) already calls `teardown`/`reconcile` idempotently, so no new teardown call sites are needed. Task 5 only changes the `prepare` signature at its single call site.
- The one risk to watch: serializing `BridgeNet` calls behind a process-wide mutex means a slow `nft` call (10 s timeout) delays other container starts. Acceptable for v1.
- `route_localnet` is global to the bridge interface and weakens martian filtering on `rsd0` only.
- Both `rsd-net` crate tests and `rsdd` tests build their own bridge/table names; a failed run can leave `rsdt*` links or `rsd_test*` tables behind. The Drop guards and the step-5 check in Task 6 are the cleanup path.

## Out of scope / carried forward

- **IPv6** (addresses, ip6 tables, `-p [::]:…`), **SCTP**, random host ports (`-p 80`, `-P`/`EXPOSE` publishing from `ExposedPorts`), port ranges.
- **User-defined networks**, `rsd network` subcommands, container-to-container name resolution, `--link`, `--add-host`, `--dns`, `--ip`, `--mac-address`, per-container MTU.
- **Docker coexistence for outbound traffic** (decision 5): rsd does not edit Docker's `DOCKER-USER`/forward policy. Users on Docker hosts allow `rsd0` themselves.
- **Hairpin NAT** (a container reaching another container via the host's published port), **`--network container:<id>`**.
- **Live rule repair** if someone deletes the rsd table or bridge while containers run (the next `attach` re-creates the table/bridge, existing containers are not re-wired).
- **Benchmarks** (container-start latency including network setup): Plan 5.

## Execution notes (carry-forward)

- **Status:** all 6 tasks are implemented and reviewed. Workspace tests, clippy (all root-tests features, including `rsd-net/root-tests`) and fmt are clean. **The root suites (`rsd-net`, `rsdd`) have not run**, because no sudo secret was available:
  `sudo -S -p '' -E env "PATH=$PATH" CARGO_TARGET_DIR=target/root sh -c 'cargo build -p rsd-shim && cargo test -p rsd-net --features rsd-net/root-tests && cargo test -p rsdd --features rsdd/root-tests' < "$RSD_SUDO_FILE"`
  After the run, check the host for leaks: `ip link | grep -E 'rsdt|rsdzzz'`, `nft list tables | grep rsd_test`, `iptables -S DOCKER-USER | grep rsdt`.
- **Deviations from this plan:**
  - **Docker coexistence (`rsd_net::docker`):** when the `DOCKER-USER` chain exists, rsd inserts `-i <bridge> -j ACCEPT` and `-o <bridge> --ctstate RELATED,ESTABLISHED,DNAT -j ACCEPT`. Docker's FORWARD DROP (with `br_netfilter`) otherwise breaks container egress, container-to-container traffic and external access to published ports. Test cleanup revokes them.
  - **nft base ruleset:** gains a `guard` chain at prerouting priority -300 that drops bridge → 127.0.0.0/8, which closes the exposure `route_localnet` would open, plus a hairpin masquerade (`ct status dnat`). `route_localnet` is enabled only after the table exists.
  - **Validation:** `ContainerCreate.network` is skipped when `None`, for compatibility with older daemons. `PortMapping` is validated in rsdd at create time.
  - **NLMSG_DONE:** a negative errno in its payload is treated as a dump failure.
- **Open for later (see `.superpowers/sdd/minor.md`):**
  - `ensure_table` doesn't upgrade an existing table, so ruleset changes need `nft delete table ip rsd`.
  - Overlapping wildcard and specific host-port bindings pass create but fail at start.
  - An unassigned `host_ip` returns 500 instead of 400.
  - `NLM_F_DUMP_INTR` is not retried.
  - The root-test robustness items.
