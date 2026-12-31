# tug Plan 14: Device cgroup filter

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax.
>
> **Lean plan, as the user prefers:** it fixes the design, interfaces, behaviour and tests, with code only where the logic is tricky. Implementers follow `.superpowers/sdd/fast-mode.md`, except that `cargo fmt` is always `cargo fmt -p <crate>`: write code and tests together, compile only the touched crates, once, at the end of the task. The source is the truth for existing signatures.

**Goal:** every container's cgroup gets a BPF device filter with Docker's default device rules, attached before the container's first process is cloned into it. With the filter in place, tug restores `CAP_MKNOD`, so the default capability set is Docker's `0xa80425fb`.

**Why:** `crates/tug-runtime/src/caps.rs` drops `CAP_MKNOD` from Docker's defaults because tug has no device cgroup. Without one, container root with `CAP_MKNOD` could `mknod` a host block device on the container's `/dev` tmpfs (which is not `nodev`) and open it. Docker keeps `CAP_MKNOD` and relies on runc's cgroup v2 device filter: a `BPF_PROG_TYPE_CGROUP_DEVICE` program attached to the container's cgroup with `BPF_CGROUP_DEVICE`. Images and tools that `mknod` during setup, such as some package post-install scripts, fail under tug today. This is the second half of the security work that Plan 9 (seccomp) started.

## Design

### The rules

The effective rule set Docker gives a non-privileged container comes from two places, applied in this order:
1. moby's `DefaultLinuxSpec` (`daemon/pkg/oci/defaults.go`, moby master, checked 2026-12-31):
   - deny all `rwm`;
   - allow `c 1:5`, `c 1:3`, `c 1:9`, `c 1:8`, `c 5:0` and `c 5:1`, each `rwm`;
   - deny `c 10:229 rwm` (fuse).
2. runc's `AllowedDevices` (`libcontainer/specconv/spec_linux.go`, runc main, checked 2026-12-31), which `CreateCgroupConfig` appends after the spec's rules:
   - `c *:* m` and `b *:* m`;
   - `c 1:3`, `1:8`, `1:7`, `5:0`, `1:5` and `1:9`, each `rwm`;
   - `c 136:* rwm` (`/dev/pts/*`);
   - `c 5:2 rwm` (`/dev/ptmx`);
   - `c 10:200 rwm` (`/dev/net/tun`, kept for backward compatibility).

Folded together, that's an allowlist after a default deny. The `10:229` deny only removes an earlier allow that never existed, so it changes nothing; `mknod` of `10:229` is still allowed by `c *:* m`, as in Docker.

**tug's list, `devices::DEFAULT_RULES`, 12 rules. Everything else is denied:**

| Type | Major:minor | Access | Device |
|---|---|---|---|
| c | `*:*` | m | create any char node |
| b | `*:*` | m | create any block node |
| c | 1:3 | rwm | /dev/null |
| c | 1:5 | rwm | /dev/zero |
| c | 1:7 | rwm | /dev/full |
| c | 1:8 | rwm | /dev/random |
| c | 1:9 | rwm | /dev/urandom |
| c | 5:0 | rwm | /dev/tty |
| c | 5:1 | rwm | /dev/console |
| c | 5:2 | rwm | /dev/ptmx |
| c | `136:*` | rwm | /dev/pts/N |
| c | 10:200 | rwm | /dev/net/tun |

Checked against tug's own `/dev`:
- `setup::DEVICES` (null 1:3, zero 1:5, full 1:7, random 1:8, urandom 1:9, tty 5:0) is all `rwm`-allowed, and the setup child's `mknod` of each is allowed by `c *:* m`. The child is already in the container's cgroup when it does that (`CLONE_INTO_CGROUP`), so this matters.
- `/dev/ptmx` is a symlink to `pts/ptmx`, the container's own devpts instance (5:2).
- Slaves of that instance are 136:N.
- The TTY of `-t` containers and execs comes from the host's devpts (see the v1 design's deviations). The shim opens it before the child exists, and device cgroups check only `open`, so the already-open fds work whatever their number. Reopening one through `/proc/self/fd/0` is checked: 136:N works, and see Open items for hosts with more than 256 ptys.
- tug has no `/dev/console` (no 5:1 node), but the rule is Docker's and stays.

**The rootfs and every bind mount are `nodev`** (`root_spawn.rs` asserts the rootfs case). A device node there can't be opened whatever the filter says, and the open fails with **EACCES**. Only the `/dev` tmpfs allows device nodes, so the tests must `mknod` in `/dev`, not `/tmp`. A filter denial is **EPERM** ("Operation not permitted"), which tells the two apart.

### The program (`crates/tug-runtime/src/devices/mod.rs`, new, `pub mod devices`)

It is hand-assembled eBPF, modelled on runc's generator (`opencontainers/cgroups`, `devices/devicefilter.go`). There's no libbpf, the same way seccomp is hand-compiled.

**Context.** `struct bpf_cgroup_dev_ctx { u32 access_type; u32 major; u32 minor; }`:
- the low 16 bits of `access_type` are the type: `BPF_DEVCG_DEV_BLOCK = 1`, `BPF_DEVCG_DEV_CHAR = 2`;
- the high 16 bits are the access: `BPF_DEVCG_ACC_MKNOD = 1`, `READ = 2`, `WRITE = 4`.

The return value in r0 decides: 1 allows, 0 denies.

**Instruction encoding.** `#[repr(C)] pub struct Insn { pub code: u8, pub regs: u8, pub off: i16, pub imm: i32 }` is the kernel's `struct bpf_insn`. Add a const assertion that it is 8 bytes. The `regs` byte holds two 4-bit bitfields:
- little-endian: `dst | src << 4`;
- big-endian: `dst << 4 | src`.

Write one `const fn regs(dst, src) -> u8` with a `cfg(target_endian)` for each. Only little-endian is ever built and tested; see Open items.

Opcodes used. These are the only ones the interpreter accepts:

| Name | `code` | Meaning |
|---|---|---|
| `LDX_W` | `0x61` | `dst = *(u32 *)(src + off)` |
| `AND32_K` | `0x54` | `dst = (u32)dst & imm` |
| `RSH32_K` | `0x74` | `dst = (u32)dst >> imm` |
| `MOV32_K` | `0xb4` | `dst = (u32)imm` |
| `MOV32_X` | `0xbc` | `dst = (u32)src` |
| `JNE_K` | `0x55` | `if dst != (i64)imm: pc += off` |
| `JNE_X` | `0x5d` | `if dst != src: pc += off` |
| `EXIT` | `0x95` | return r0 |

32-bit ALU ops zero the upper half, so the 64-bit `JNE` compares are exact. `BPF_JMP32` is not used. Jump targets are `pc + 1 + off`.

**Generated program.** `pub fn compile(rules: &[Rule]) -> io::Result<Vec<Insn>>`:

```text
prologue:
  r2 = *(u32 *)(r1 + 0);  r2 &= 0xffff        // type
  r3 = *(u32 *)(r1 + 0);  r3 >>= 16           // access
  r4 = *(u32 *)(r1 + 4)                       // major
  r5 = *(u32 *)(r1 + 8)                       // minor
per rule (every jump goes to the first instruction of the next rule's block):
  if r2 != TYPE goto next
  if access != rwm:  r1 = r3;  r1 &= ACCESS;  if r1 != r3 goto next     // (req & allowed) == req
  if major is set:   if r4 != MAJOR goto next
  if minor is set:   if r5 != MINOR goto next
  r0 = 1; exit
epilogue:
  r0 = 0; exit
```

- r1, the context pointer, is reused as a scratch register after the four loads, as runc does.
- An access of 0 is possible (`inode_permission` with only `MAY_EXEC`). It matches any rule of the right type, as in runc.
- `compile` returns `InvalidInput` for a major above `0xfff` or a minor above `0xf_ffff`. Those are the kernel's limits, and the check keeps `imm` positive.
- The default program is **69 instructions**: 6 prologue, 2 × 6 for the wildcards, 9 × 5 for exact devices, 4 for `136:*`, and 2 epilogue. A test asserts that count, so a change in shape is noticed.

**Types:**

```rust
pub enum DevType { Char, Block }                       // Copy, Eq, Debug
pub const ACC_MKNOD: u32 = 1; pub const ACC_READ: u32 = 2; pub const ACC_WRITE: u32 = 4;
pub const ACC_RWM: u32 = 7;
pub struct Rule { pub dev: DevType, pub major: Option<u32>, pub minor: Option<u32>, pub access: u32 }  // None = *
pub const DEFAULT_RULES: [Rule; 12] = [...];           // the table above, in that order
pub fn default_program() -> io::Result<Vec<Insn>>;     // compile(&DEFAULT_RULES)
```

### Loading and attaching

These are raw `libc::syscall(libc::SYS_bpf, cmd, &attr, size_of_val(&attr) as u32)` calls. libc 0.2.191 has `SYS_bpf` but no bpf constants or attr types, so the module defines them privately:
- **Commands:** `BPF_PROG_LOAD = 5`, `BPF_PROG_ATTACH = 8`, `BPF_PROG_DETACH = 9`.
- **Program type:** `BPF_PROG_TYPE_CGROUP_DEVICE = 15`.
- **Attach type:** `BPF_CGROUP_DEVICE = 6`.

The attr structs are `#[repr(C)]` prefixes of `union bpf_attr`. The kernel accepts a size smaller than its own union and zero-fills the rest.

```rust
#[repr(C)]
struct ProgLoadAttr {            // 48 bytes
    prog_type: u32, insn_cnt: u32, insns: u64, license: u64,
    log_level: u32, log_size: u32, log_buf: u64, kern_version: u32, prog_flags: u32,
}
#[repr(C)]
struct AttachAttr { target_fd: u32, attach_bpf_fd: u32, attach_type: u32, attach_flags: u32, replace_bpf_fd: u32 }
```

**Public API:**

- `pub fn load(prog: &[Insn]) -> io::Result<OwnedFd>`
  - Licence `c"Apache"`, as runc uses. The program calls no helpers, so the kernel doesn't need a GPL-compatible licence. The licence only gates GPL-only helpers.
  - `expected_attach_type` is not needed for this program type, and runc doesn't set it either.
  - Retry `EAGAIN` (a verifier interrupted by a signal) up to 5 times.
  - On any other failure, load once more with `log_level = 1` and a 64 KiB buffer. Return `io::Error::new(first_error.kind(), "<first error>; verifier: <last 5 log lines>")`, so a rejection is debuggable.
  - bpf program fds are created close-on-exec by the kernel.
- `pub fn attach(cgroup: BorrowedFd<'_>, prog: BorrowedFd<'_>) -> io::Result<()>`: `BPF_PROG_ATTACH` with `attach_flags = 0`.
- `pub fn detach(cgroup: BorrowedFd<'_>) -> io::Result<()>`: `BPF_PROG_DETACH` with `attach_bpf_fd = 0`. This is allowed for a non-multi attachment. It exists for the root tests' "filter off" contrast and isn't used in production.
- `pub fn attach_default(cgroup: BorrowedFd<'_>) -> io::Result<()>`: `default_program`, then `load`, then `attach`, then drop the program fd. The attachment holds its own reference, so the program lives as long as the cgroup.
- `pub fn probe(parent: &Path) -> io::Result<()>`; see "Probe and fallback".

**Why flags 0 (`BPF_F_ALLOW_NONE`), not runc's `BPF_F_ALLOW_MULTI`:**
- runc uses MULTI to coexist with programs that systemd attaches to the same cgroup. Nothing else attaches to a tug container's cgroup.
- With flags 0, the cgroup has exactly one program. **No descendant cgroup can attach anything**: the kernel's `hierarchy_allows_attach` refuses when an ancestor has a non-multi, non-override program.
- Attaching again with the same flags replaces the program, so a second `spawn` into the same cgroup is idempotent.
- `detach` needs no program fd.
- **Ancestors still count.** If a parent cgroup has `ALLOW_MULTI` programs (systemd's `DevicePolicy`, or the runc filter when tug runs inside a Docker container), they run too, and a device is allowed only if every program allows it.
- If an ancestor has a non-overridable program, the attach fails with EPERM. The probe then reports the host as unsupported.

### Where and when it is attached

**In `process::spawn`, before `clone3`.** Right after `let cgroup = open_dir(&spec.cgroup)?;` add:

```rust
if spec.device_filter {
    devices::attach_default(cgroup.as_fd()).ctx(format!("attach device filter to {}", spec.cgroup.display()))?;
}
```

- The container's first process is born inside the cgroup by `CLONE_INTO_CGROUP`, so the filter is in force from its first instruction. That covers the setup child's own `mknod`s and opens, and the `--init` fork.
- This is earlier than "before the child is released to exec", and it needs no extra synchronisation.
- Attaching in tugd right after `Cgroup::create` was rejected:
  - Putting the attach next to the clone keeps "`device_filter` is true" and "the filter is attached" in one function, in the same process that grants `CAP_MKNOD`.
  - The tug-runtime and tug-shim root tests get the filter without tugd.
- **A failed attach fails the start** (`RuntimeError::Io`). The probe said it works, and the filter is a security boundary. Never fall back to starting without it, since the spec would still grant `CAP_MKNOD`.

**Execs** (`process::exec_in`) attach nothing. They are cloned into the same cgroup with `CLONE_INTO_CGROUP`, and the program stays attached for the cgroup's lifetime. They get `CAP_MKNOD` from the same `spec.device_filter`.

**Nested cgroups can't escape it:**
- The container has its own cgroup namespace rooted at its cgroup, and `/sys/fs/cgroup` is mounted read-only.
- It lacks `CAP_SYS_ADMIN`, and seccomp blocks `bpf`.
- Even a child cgroup would inherit the program (effective programs include the ancestors'), and couldn't attach its own (flags 0, see above).
- Moving to a cgroup outside its subtree needs write access to `cgroup.procs` of a common ancestor outside the namespace.

**Shims are not affected.** tugd moves each shim into `--shim-cgroup` (`/sys/fs/cgroup/tug-shims`), a sibling of the container parent, never into a container's cgroup. The shim's own opens (`openpty` on the host `/dev/ptmx`, `/dev/null` for stdio) are not filtered.

### Capabilities

- `caps::DEFAULT_CAPS` becomes Docker's 14, with `CAP_MKNOD` added. Its doc explains that `CAP_MKNOD` is only granted together with the device filter.
- `pub fn default_mask(device_filter: bool) -> u64` returns the full mask (`0xa80425fb`) when `device_filter` is true. When it is false, it clears bit 27 (`0xa00425fb`).
- `setup::drop_privileges(user: &ExecUser, device_filter: bool)` uses `caps::default_mask(device_filter)` for the bounding, permitted and effective sets.
  - `init_container` and `init_exec` both pass `spec.device_filter`.
  - The source-text test `drop_privileges_stays_undumpable_after_switching_ids` searches for `"pub(crate) fn drop_privileges("`, which still matches.
- The seccomp profile is evaluated against `DEFAULT_CAPS` (`seccomp::Env::native`), which now includes `CAP_MKNOD`. No entry in `docker-default.json` has `CAP_MKNOD` in `includes` or `excludes` (checked), so the compiled program is identical either way. Note this in the `Env::native` doc comment, and don't change the code.

### The spec field

`RuntimeSpec` gains:

```rust
/// Attach the device cgroup filter (Docker's default device rules) to `cgroup` before the
/// container starts, and keep CAP_MKNOD. Absent in older specs: no filter and no CAP_MKNOD.
#[serde(default)]
pub device_filter: bool,
```

- It is named `device_filter`, not `devices`, so `devices` stays free for a future `--device` list.
- **Old specs mean `false`,** which is exactly today's behaviour.
- tugd writes a fresh spec on every start, so every container started by the new tugd gets the filter. A container that a running old shim started keeps its old spec, so its execs keep the old caps. That's consistent.

### Probe and fallback

- `devices::probe(parent: &Path) -> io::Result<()>`:
  1. `fs::create_dir_all(parent)`.
  2. Create the scratch cgroup `parent/tug-device-probe-<pid>`. The pid keeps two daemons from racing.
  3. Open it with `O_DIRECTORY` and run `attach_default` on it.
  4. `rmdir` the scratch cgroup **whatever happened**. An empty cgroup can be removed with a program attached; the kernel releases the program with it.
  5. Return the first error, with context. If attaching failed and the `rmdir` also failed, report the attach error.

  This checks all three steps the real start needs: program type support (`CONFIG_CGROUP_BPF`, verifier), permission (LSMs, nested setups), and attach in this hierarchy (ancestor programs).
- tugd `run` (`crates/tugd/src/main.rs`), next to the seccomp probe:

  ```rust
  config.device_filter_supported = match devices::probe(&config.cgroup_parent) {
      Ok(()) => true,
      Err(e) => {
          tracing::warn!("device cgroup filters are not supported here ({e}); containers run without CAP_MKNOD");
          false
      }
  };
  ```

- **Any probe error counts as "unsupported", unlike seccomp's EINVAL-only rule.** Seccomp's fallback is unconfined, which is less safe, so a refused probe must not silently select it. Here the fallback is today's behaviour, no filter and **no `CAP_MKNOD`**, which is safe. It only loses `mknod` inside containers. Possible causes include `ENOSYS` (no `CONFIG_BPF_SYSCALL`), `EINVAL` (no `CONFIG_CGROUP_BPF`), `EPERM`/`EACCES` (LSM, user namespace) and `EPERM` from a locked ancestor.
- `MIN_KERNEL` is 5.12, which is above 4.15 (the program type) and 5.11 (memcg accounting of bpf memory, so `RLIMIT_MEMLOCK` doesn't matter). No `setrlimit` is needed.
- `Config` gains `pub device_filter_supported: bool`, documented like `seccomp_supported`. `into_config` sets `false` (before the probe, assume no filter: the safe side), `run` sets the probed value, and `for_tests_with` sets `true`.
- `lifecycle::prepare` sets `device_filter: d.config.device_filter_supported`.
- There's no per-container option. Docker has no switch for its default device rules short of `--privileged`, which tug doesn't have.

### Scope (checked)

- `--privileged`, `--cap-add` and `--cap-drop` don't exist: no such flags in `crates/tug/src/main.rs` or fields in `crates/tug-api/src/container.rs`.
- `--device` and `--device-cgroup-rule` are out of scope. They need host device lookup, node creation in `/dev` and extra rules in the program. `compile` takes a rule slice, so the program side is ready; see Open items.
- `GET /v1/info` (`SystemInfo`) exists, but no CLI command shows it. Don't add a field.

## Global constraints

- Edition 2024, `rust-version = "1.88"`, rustfmt max_width 120, clean under `clippy -D warnings` (including `--features root-tests` where a crate has it).
- No `unwrap()`/`expect()` on paths that can fail at run time, outside tests. Every `unsafe` block has a `// SAFETY:` comment.
- No new crate dependencies. `libc` is enough; don't add libbpf, aya or a bpf crate.
- Behaviour on hosts without filter support stays exactly as today. Old spec files load unchanged. Don't edit `docker-default.json`.
- **Shared checkout.** Another session may commit release and installer work (README.md, install.*, .github/). Never run `cargo fmt --all`; use `cargo fmt -p <crate>`. Commit only files you changed, with explicit paths (`git add <path>…`, never `-A` or `.`). Never touch web/ or bench/.
- Implementers compile and test only their own crates, once, at the end of the task. The controller runs the workspace tests, clippy and the root suites at the end of the plan, with sudo.
- Work and commit on `main`. Don't push.

## Tasks

**Order:** 1, then 2, then 3.

### Task 1: Program generator, interpreter tests, bpf syscalls

**Files:**
- `crates/tug-runtime/src/devices/mod.rs` (new)
- `crates/tug-runtime/src/devices/tests.rs` (new; `#[cfg(test)] mod tests;` in `mod.rs`, as `seccomp/` does)
- `crates/tug-runtime/src/lib.rs`: add `pub mod devices;`

**Interfaces (all public in `tug_runtime::devices`):**
- `Insn`, `DevType`, `Rule`, `ACC_*`, `DEFAULT_RULES`
- `compile`, `default_program`, `load`, `attach`, `detach`, `attach_default`, `probe`

All of them are as specified in the design. The module doc comment states:
- the rule list and its two sources (moby `daemon/pkg/oci/defaults.go`, runc `libcontainer/specconv/spec_linux.go`, both checked 2026-12-31);
- the flags-0 decision;
- that the rootfs is `nodev`, so only `/dev` nodes ever reach the filter.

**Unit tests** (`cargo test -p tug-runtime --lib`, unprivileged). `tests.rs` contains a **small eBPF interpreter** for exactly the opcodes in the design table:
- 64-bit registers r0–r10; r1 starts as "the context"; r0 starts uninitialised.
- `LDX_W` is valid only when the source register still holds the context pointer (track a flag per register; any write clears it) and `off` is 0, 4 or 8. It reads the context `[access_type, major, minor]`.
- ALU32 ops zero the upper 32 bits. `JNE_K` compares with `imm as i64 as u64`.
- Errors (returned as `Err(String)`, and they fail the test):
  - an unknown opcode;
  - a backward or out-of-range jump;
  - falling off the end;
  - `EXIT` with r0 uninitialised;
  - more steps than instructions.
- `fn run(prog: &[Insn], dev: u32, major: u32, minor: u32, access: u32) -> Result<u32, String>`, where `access_type = dev | access << 16`.

Tests:
- `default_rules_table`: through the interpreter on `default_program()`:
  - **allowed:**
    - `c 1:3` with `READ|WRITE` and with `MKNOD`;
    - `c 1:5`, `1:7`, `1:8` and `1:9` with `READ`;
    - `c 5:0`, `5:1` and `5:2` with `READ|WRITE`;
    - `c 136:0` and `c 136:255` with `READ|WRITE`;
    - `c 10:200` with `READ|WRITE`;
    - `c 10:229` with `MKNOD`;
    - `b 8:0` with `MKNOD`;
    - `c 1:3` with access 0.
  - **denied:**
    - `b 8:0` with `READ`, with `WRITE`, and with `READ|MKNOD`;
    - `c 10:229` with `READ`;
    - `c 1:1` and `c 1:4` with `READ`;
    - `c 3:1` with `READ` (major and minor swapped);
    - `b 1:3` with `READ` (wrong type);
    - `c 137:0` with `READ`;
    - `c 4:0` with `WRITE`;
    - type 0 and type 3 with `READ`.
- `program_matches_a_reference_evaluator`:
  - Compare the interpreter with `fn reference(rules, dev, major, minor, access) -> bool` (any rule with the same type, `access & rule.access == access`, and matching major and minor, where `None` matches anything).
  - Grid: types {1, 2}, majors {0, 1, 3, 4, 5, 7, 8, 10, 136, 137, 0xfff}, minors {0, 1, 2, 3, 5, 7, 8, 9, 200, 229, 255, 0xf_ffff}, access 0..=7.
  - Run it for `DEFAULT_RULES` and for a hand-written list that covers every shape: a type-only wildcard with each single access bit, major-only, minor-only, both, and an empty list (denies everything).
- `default_program_shape`:
  - 69 instructions;
  - the last two are `MOV32_K r0, 0` and `EXIT`;
  - every jump is forward and lands inside the program;
  - `size_of::<Insn>() == 8`;
  - on little-endian, `regs(1, 3) == 0x31`.
- `compile_rejects_out_of_range_numbers`: major `0x1000` and minor `0x10_0000` give `InvalidInput`.
- `load_without_privilege_fails_cleanly`:
  - Skip when `geteuid() == 0`.
  - `load(&default_program()?)` returns `Err` (EPERM), and the error text contains a verifier note or the errno text, without panicking.
- `probe_cleans_up_its_scratch_dir`:
  - On a `tempfile::tempdir()` as `parent`, `probe` returns `Err`. Unprivileged the load fails; as root the attach fails with EBADF, because the scratch dir is not a cgroup.
  - Afterwards the tempdir has no entries.

**Commands:**
- `cargo fmt -p tug-runtime`
- `cargo test -p tug-runtime --lib`
- `cargo clippy -p tug-runtime --all-targets -- -D warnings`

**Commit:** `feat(runtime): device cgroup BPF filter with Docker's default rules`.

### Task 2: Wiring: spec, attach at spawn, caps, probe in tugd

**Files:**
- `crates/tug-runtime/src/spec.rs`: `RuntimeSpec.device_filter`; `sample()` sets it to `true`; `optional_fields_default` asserts `!s.device_filter`.
- `crates/tug-runtime/src/process.rs`:
  - the attach in `spawn`, as shown in the design;
  - the `spawn` doc comment gets a paragraph on the filter;
  - the `exec_in` doc comment says the exec is covered by the container cgroup's filter.
- `crates/tug-runtime/src/caps.rs`: `DEFAULT_CAPS` (14 entries, `CAP_MKNOD` restored); `default_mask(device_filter: bool)`; docs; tests.
- `crates/tug-runtime/src/setup.rs`: `drop_privileges(user, device_filter)` and its two callers.
- `crates/tug-runtime/src/seccomp/mod.rs`: the doc comment of `Env::native` only (see Capabilities).
- `crates/tug-runtime/src/testing.rs`: `device_filter: true` in `prepare_with_layers`. Root tests run as root on cgroup v2, so they exercise the filter by default, as they do seccomp.
- `crates/tug-shim/src/shim.rs`: the test `RuntimeSpec` literal (~line 829) gets `device_filter: false`.
- `crates/tugd/src/daemon.rs`: `Config.device_filter_supported`, set to `true` in `for_tests_with`.
- `crates/tugd/src/main.rs`: `into_config` sets it to `false`; `run` probes it as in the design.
- `crates/tugd/src/container/lifecycle.rs`: `prepare` sets `device_filter: d.config.device_filter_supported`.
- Existing root tests whose assertions change, so they stay true. Only the assertions change, and they are compile-checked here:
  - `crates/tug-runtime/tests/root_spawn.rs`:
    - In `isolates_pid_uts_mounts_caps_and_network`, `CapEff`, `CapPrm` and `CapBnd` become `00000000a80425fb`. Update the comment.
    - `cannot_create_device_nodes` becomes `without_the_device_filter_there_is_no_mknod`: it sets `c.spec.device_filter = false` before `run`, with the same assertions (`denied`, no bit 27 in `CapBnd`).
  - `crates/tug-runtime/tests/root_exec.rs` (~lines 227 and 230): `CapBnd` and root's `CapEff` become `00000000a80425fb`. The `app` user's `CapEff` stays all zeros.

**Unit tests:**
- `caps.rs`: replace `default_mask_is_docker_minus_mknod` with `default_mask_is_dockers_with_the_device_filter`:
  - `default_mask(true) == 0xa804_25fb`;
  - `default_mask(false) == 0xa004_25fb`;
  - `DEFAULT_CAPS.len() == 14`.
- `spec.rs`: as listed in Files.
- No tugd unit test is needed: the value is passed through. The root tests in Task 3 cover it end to end.

**Commands:**
- `cargo fmt -p tug-runtime -p tug-shim -p tugd`
- `cargo test -p tug-runtime --lib`
- `cargo test -p tug-shim --bins --tests`
- `cargo test -p tugd --lib --tests`
- `cargo check -p tug-runtime -p tug-shim -p tugd --tests --features root-tests`
- `cargo clippy -p tug-runtime -p tug-shim -p tugd --all-targets --features root-tests -- -D warnings`

**Commit:** `feat: attach the device filter and restore CAP_MKNOD`.

### Task 3: Root tests, then docs

**Implementer part: root tests.** Written and compile-checked; the controller runs them with sudo.

The fixture image has only `sh cat sleep id dd mknod nc true unshare` (`testing::BINARIES`): no grep, `test` and `read` are shell builtins, and `/dev` is writable by container root. **Always `mknod` in `/dev`**, never `/tmp`: the rootfs is `nodev`, and an open there fails with EACCES regardless of the filter. A filter denial shows in `dd`'s stderr as `Operation not permitted`. Use `count=0`, so `dd` opens its input without reading host data. `7:0` (loop0) is used as "a block device". Whether it exists on the host doesn't matter: without a filter, the open gives success or `ENXIO`, never `EPERM`.

**`crates/tug-runtime/tests/root_devices.rs`** (new, `#![cfg(feature = "root-tests")]`, `mod support;`). Copy the `Ctr` helper from `root_seccomp.rs`; specs come with `device_filter: true` from `testing`.
- `probe_succeeds_and_leaves_nothing`:
  - `devices::probe(Path::new(testing::TEST_CGROUP_PARENT))` is `Ok`.
  - No `tug-device-probe-*` entry is left in the parent.
- `attach_is_idempotent_and_detach_removes_it`:
  - On a `Ctr`'s cgroup (opened `O_DIRECTORY`): `attach_default` twice is `Ok`.
  - `detach` is `Ok`; a second `detach` is `Err`.
- `block_devices_can_be_made_but_not_opened`:
  - Init process: `sh -c 'mknod /dev/blk b 7 0 && echo made; dd if=/dev/blk of=/dev/null count=0 2>&1; mknod /dev/fuse2 c 10 229 && echo made; dd if=/dev/fuse2 of=/dev/null count=0 2>&1; true'`.
  - stdout has `made` twice, and `Operation not permitted` twice.
- `allowed_devices_work`: `sh -c 'echo x >/dev/null && dd if=/dev/zero of=/dev/null count=1 && dd if=/dev/urandom of=/dev/null count=1 && dd if=/dev/random of=/dev/null bs=1 count=1 && dd if=/dev/full of=/dev/null count=1 && echo ok'` exits 0 with `ok`.
- `pty_works_under_the_filter`:
  - `c.spec.process.tty = true`.
  - Run `sh -c 'test -t 0 && echo tty; echo devtty >/dev/tty; exec 3<>/dev/ptmx && echo ptmx; exec 4</proc/self/fd/0 && echo reopen'`.
  - Read the output with `read_pty`. It contains `tty`, `devtty`, `ptmx` and `reopen`.
  - The last two cover 5:2 and the host pty slave's 136:N. That needs fewer than 256 ptys on the host; note it in a comment.
- `exec_is_filtered_and_detaching_shows_the_difference`. In `in_child`:
  1. `spawn` `sleep 30`.
  2. `exec_in` the block-device script above: `made` and `Operation not permitted`.
  3. `exec_in` `while read k v; do [ "$k" = CapBnd: ] && echo $v; done < /proc/self/status`, which gives `00000000a80425fb`.
  4. Open `spec.cgroup` and `devices::detach` it.
  5. `exec_in` `dd if=/dev/blk of=/dev/null count=0 2>&1; dd if=/dev/fuse2 of=/dev/null count=0 2>&1; true`. The output does **not** contain `Operation not permitted`. This proves the test tells the two cases apart.
  6. SIGKILL and wait on the init.

  Return all outcomes as JSON, as `root_seccomp.rs::exec_is_filtered_too` does.
- `start_fails_when_the_filter_cannot_be_attached`. `spec.validate()` (`check_cgroup`) only accepts canonical paths at least two levels under `/sys/fs/cgroup` whose leaf is the id, so a tempdir won't do. Use a locked ancestor instead:
  1. Take a `Ctr`.
  2. Create `TEST_CGROUP_PARENT/lock-<unique>` with `fs::create_dir`, and `attach_default` to it with flags 0.
  3. Create `lock-<unique>/<id>` and set `spec.cgroup` to it.
  4. The kernel refuses attaching below a non-multi program, so `spawn` returns `Err` whose text contains `attach device filter` (EPERM), and no process was started (`cgroup.procs` of the leaf is empty).
  5. Clean up both directories, leaf first, in a drop guard.

**`crates/tugd/tests/root_daemon.rs`**, which needs a host where the probe passes (`CONFIG_CGROUP_BPF`; true on the WSL 2 6.18 kernel used for root runs):
- `containers_get_mknod_but_not_host_devices`:
  - `run_capture(req(&["sh", "-c", SCRIPT]))`, where `SCRIPT` prints the `CapBnd` value through the `read` loop, then runs the `/dev/blk` mknod and `dd` lines from above.
  - Output has `00000000a80425fb`, `made` and `Operation not permitted`; exit 0.
- `exec_gets_the_same_device_rules`: `start_sleeper`, then `exec_capture` of the same script, with the same assertions.
- `tty_containers_still_work`: `req` with `tty = true` and `sh -c 'echo x >/dev/tty && exec 3<>/dev/ptmx && echo pty-ok'`. The output contains `pty-ok`.

**Commands:**
- `cargo fmt -p tug-runtime -p tugd`
- `cargo check -p tug-runtime -p tugd --tests --features root-tests`
- `cargo clippy -p tug-runtime -p tugd --all-targets --features root-tests -- -D warnings`

**Commit:** `test: root tests for the device filter`.

**Controller part:**
- Run the root suites with sudo: tug-runtime, tug-shim and tugd at least. The `CapBnd`/`CapEff` changes touch tests in all three.
- Run `cargo test --workspace` and the workspace clippy with every root-tests feature.
- README: add one bullet after the `--init` bullet: `Let containers use only Docker's default devices, such as /dev/null and terminals, so container root can create device nodes, as in Docker, without being able to open host disks.` Remove nothing else.
- The v1 design spec (`docs/superpowers/specs/2026-11-27-tug-engine-v1-design.md`, line 147) still lists the `CAP_MKNOD` deviation. Decide whether to amend it to "only on hosts without cgroup BPF", and record the decision in the execution notes.
- Execution notes in this plan: status, commits, the measured program length, deviations, and the root-run host and kernel.

## Open items to record at the end

- `--device`, `--device-cgroup-rule` and `--privileged` aren't supported. `compile` already takes a rule slice; `--device` also needs host `stat`, `mknod` in the container's `/dev` and rules appended after `DEFAULT_RULES`.
- `--cap-add`/`--cap-drop` don't exist. When they do:
  - `--cap-add MKNOD` must be refused on hosts where the probe failed;
  - the seccomp profile should be evaluated with the container's caps (Plan 9's open item).
- The host's pty slaves are 136:N only up to 256 open ptys. Beyond that, majors 137–143 are denied, as with runc's `136:*`. Only reopening a TTY through `/proc/self/fd` is affected, because the shim opens the TTY before the child enters the cgroup.
- `10:200` (tun) is allowed, as in Docker, but containers lack `CAP_NET_ADMIN`, so `TUNSETIFF` still fails.
- The tty slave is not 5:1, and there is no `/dev/console` node (v1 deviation). The 5:1 rule is kept for parity.
- `exec_in` doesn't check (`BPF_PROG_QUERY`) that the program is still attached before granting `CAP_MKNOD`. Only host root can detach it.
- Big-endian targets compile, but the `regs` encoding there is untested. tug supports only x86_64 and little-endian aarch64.
- `/v1/info` doesn't report whether the filter is active. On an unsupported host, only the daemon log's warning shows it.

---

## Execution notes

**Status (2026-12-31):** Tasks 1–3 are done and reviewed (two Opus reviews, both approved). The root suites ran on WSL 2, kernel 6.18.58: tug-runtime, tug-shim, tug-image, tug-net and tugd all pass with the filter on, including the 7 tests in `root_devices.rs` and the 3 new tugd tests.

**Commits:**
- e41fc9b (plan)
- 674e9e4 (generator, interpreter, syscalls)
- 59f5a9b (wiring, caps)
- e215ea8 (root tests)
- this docs commit

**Program:** the default rules compile to 69 instructions. Before any wiring, the controller loaded and attached it to a scratch cgroup in the real kernel. /dev/sda (8:0) and /dev/kmsg (1:11) gave EPERM, null, zero, urandom and ptmx opened, and mknod of a block device worked.

**Verification:** `cargo fmt --all --check`, clippy with every root-tests feature at `-D warnings`, and `cargo test --workspace` (577 passed) are clean.

**Deviations:**
- `seccomp/tests.rs::default_profile_contents` asserted that the default caps exclude CAP_MKNOD; it now asserts that CAP_MKNOD is present.
- `load` and `probe` errors keep the raw errno.
- `probe_succeeds_and_leaves_nothing` holds a `Ctr` while probing, so a parallel test's teardown can't remove the shared parent cgroup mid-probe.

**Decision:** the v1 design spec's CAP_MKNOD deviation is amended to "only on hosts without cgroup BPF support".

**Also open:**
- The tug-runtime and tug-shim root suites set `device_filter = true` unconditionally. On a host without `CONFIG_CGROUP_BPF` they fail rather than skip.
- Nothing tests that the compiled seccomp program is the same with and without CAP_MKNOD; only a comment says so.
