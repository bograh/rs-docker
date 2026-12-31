//! Docker's default seccomp profile, evaluated at run time and compiled to a classic BPF filter.
//!
//! `docker-default.json` is a verbatim copy of `seccomp/default.json` from
//! <https://github.com/moby/profiles> at commit `9ee3204f0d0cfa19ca2c6a7b0fcf5a2b353954ae`
//! (2026-11-10), licensed Apache-2.0. Don't edit it: update it by copying a newer file.
//!
//! [`Profile::evaluate`] keeps the entries that apply to an [`Env`] (Docker's rules):
//! `includes.arches`/`excludes.arches` against the native arch's Docker name (`amd64`,
//! `arm64`), `includes.caps` (all present) / `excludes.caps` (none present) against the
//! container's capability names, and `minKernel` against the running kernel's `major.minor`.
//! Syscall names the native arch doesn't have are skipped, as libseccomp does. Rules for one
//! syscall are tried in file order; the first whose argument conditions all hold decides.
//!
//! Differences from Docker:
//! - Only the native architecture is allowed. Docker also lets 32-bit `x86`/`x32` (or `arm`)
//!   binaries run on a 64-bit host; tug refuses every system call from another ABI with EPERM.
//! - Only `SCMP_ACT_ALLOW`/`SCMP_ACT_ERRNO` and `SCMP_CMP_EQ`/`SCMP_CMP_LT`/`SCMP_CMP_MASKED_EQ`,
//!   which is all the default profile uses. Anything else is an error.
//!
//! The compiled program checks `seccomp_data.arch`, refuses x32 numbers on x86_64, then finds
//! the syscall with a balanced binary search over ranges of numbers, so a call costs about ten
//! comparisons. A syscall with argument rules gets a leaf that compares both 32-bit halves of
//! each 64-bit argument.
mod syscalls;

use std::collections::BTreeMap;
use std::io;

use serde::Deserialize;

pub use self::syscalls::syscall_number;

use crate::caps;

/// Docker's default profile, embedded at build time.
pub const DOCKER_DEFAULT_JSON: &str = include_str!("docker-default.json");

/// `AUDIT_ARCH_X86_64` from `<linux/audit.h>` (`EM_X86_64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
/// `AUDIT_ARCH_AARCH64` from `<linux/audit.h>` (`EM_AARCH64 | __AUDIT_ARCH_64BIT | __AUDIT_ARCH_LE`).
const AUDIT_ARCH_AARCH64: u32 = 0xC000_00B7;
/// `__X32_SYSCALL_BIT`: x32 binaries use x86_64's `AUDIT_ARCH` with this bit set in `nr`.
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// Offsets in `struct seccomp_data { int nr; __u32 arch; __u64 instruction_pointer; __u64 args[6]; }`.
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARGS: u32 = 16;

/// Largest errno `SECCOMP_RET_ERRNO` can carry (`MAX_ERRNO`).
const MAX_ERRNO: u32 = 4095;

/// Capability names by number, as Docker's profile spells them.
const CAP_NAMES: [&str; 41] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

#[derive(Debug, thiserror::Error)]
pub enum SeccompError {
    #[error("parse seccomp profile: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("unsupported seccomp action {0:?}")]
    UnsupportedAction(String),
    #[error("unsupported seccomp operator {0:?}")]
    UnsupportedOperator(String),
    #[error("seccomp argument index {0} is out of range")]
    ArgIndex(u32),
    #[error("seccomp errno {0} is out of range")]
    Errno(u32),
    #[error("invalid kernel version {0:?} in seccomp profile")]
    KernelVersion(String),
    #[error("cannot read the running kernel's version")]
    UnknownKernel,
    #[error("seccomp is not supported on this architecture")]
    UnsupportedArch,
    #[error("seccomp program has {0} instructions, more than the kernel's limit of 4096")]
    TooLong(usize),
}

type Result<T, E = SeccompError> = std::result::Result<T, E>;

/// An architecture tug can filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// The architecture tug was built for, if it is supported.
    pub fn native() -> Option<Arch> {
        if cfg!(all(target_arch = "x86_64", target_pointer_width = "64")) {
            Some(Arch::X86_64)
        } else if cfg!(all(target_arch = "aarch64", target_pointer_width = "64", target_endian = "little")) {
            Some(Arch::Aarch64)
        } else {
            None
        }
    }

    /// The `AUDIT_ARCH_*` value the kernel puts in `seccomp_data.arch`.
    pub fn audit_arch(self) -> u32 {
        match self {
            Arch::X86_64 => AUDIT_ARCH_X86_64,
            Arch::Aarch64 => AUDIT_ARCH_AARCH64,
        }
    }

    /// The name Docker's profile uses in `includes.arches`/`excludes.arches`.
    pub fn docker_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "amd64",
            Arch::Aarch64 => "arm64",
        }
    }
}

/// True if tug can build a filter for the architecture it was built for.
pub fn supported_arch() -> bool {
    Arch::native().is_some()
}

/// True unless the kernel says it lacks seccomp filter mode. Changes no state.
///
/// Only `EINVAL` counts as "unsupported", because the daemon runs containers unconfined when
/// this is false. Any other answer (an LSM or outer sandbox refusing the probe with `EPERM`,
/// say) counts as supported, so a real problem makes container starts fail loudly instead of
/// silently dropping the filter.
pub fn kernel_supports_filters() -> bool {
    let einval = || io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_GET_SECCOMP, 0, 0, 0, 0) } == -1 && einval() {
        // The kernel is built without CONFIG_SECCOMP.
        return false;
    }
    // libseccomp's probe: a null program fails with EFAULT when filters are supported and
    // with EINVAL when they aren't. Nothing is installed either way.
    // SAFETY: the kernel only tries to read the (null) program pointer and fails.
    let r = unsafe {
        libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER as libc::c_ulong, 0 as libc::c_ulong, 0, 0)
    };
    !(r == -1 && einval())
}

/// The running kernel's `major.minor`, from `uname`.
pub fn kernel_version() -> Option<(u32, u32)> {
    // SAFETY: utsname is plain bytes; uname fills it in.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    // SAFETY: uname writes into the struct we own.
    if unsafe { libc::uname(&mut uts) } == -1 {
        return None;
    }
    let release: Vec<u8> = uts.release.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    parse_kernel_version(&String::from_utf8_lossy(&release))
}

/// `"6.18.58.1-microsoft"` -> `(6, 18)`; `"4.8"` -> `(4, 8)`.
fn parse_kernel_version(s: &str) -> Option<(u32, u32)> {
    let mut parts = s.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor))
}

/// The conditions a profile is evaluated against.
#[derive(Debug, Clone)]
pub struct Env {
    pub arch: Arch,
    /// Capability names, such as `CAP_CHOWN`.
    pub caps: Vec<String>,
    /// The kernel's `major.minor`.
    pub kernel: (u32, u32),
}

impl Env {
    /// The native arch, `caps::DEFAULT_CAPS` and the running kernel.
    ///
    /// `DEFAULT_CAPS` includes `CAP_MKNOD`, which containers get only with the device filter.
    /// No entry of `docker-default.json` names `CAP_MKNOD` in `includes` or `excludes`, so the
    /// compiled program is the same with or without it.
    pub fn native() -> Result<Env> {
        let arch = Arch::native().ok_or(SeccompError::UnsupportedArch)?;
        let kernel = kernel_version().ok_or(SeccompError::UnknownKernel)?;
        let caps = caps::DEFAULT_CAPS
            .iter()
            .filter_map(|&c| CAP_NAMES.get(c as usize))
            .map(|name| (*name).to_owned())
            .collect();
        Ok(Env { arch, caps, kernel })
    }
}

/// A seccomp profile in Docker's JSON format.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    default_action: String,
    #[serde(default)]
    default_errno_ret: Option<u32>,
    #[serde(default)]
    syscalls: Option<Vec<SyscallEntry>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyscallEntry {
    names: Vec<String>,
    action: String,
    #[serde(default)]
    errno_ret: Option<u32>,
    #[serde(default)]
    args: Option<Vec<JsonArg>>,
    #[serde(default)]
    includes: Option<JsonFilter>,
    #[serde(default)]
    excludes: Option<JsonFilter>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonArg {
    index: u32,
    value: u64,
    #[serde(default)]
    value_two: u64,
    op: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonFilter {
    #[serde(default)]
    caps: Option<Vec<String>>,
    #[serde(default)]
    arches: Option<Vec<String>>,
    #[serde(default)]
    min_kernel: Option<String>,
}

impl Profile {
    pub fn parse(json: &str) -> Result<Profile> {
        Ok(serde_json::from_str(json)?)
    }

    /// The embedded copy of Docker's default profile.
    pub fn docker_default() -> Result<Profile> {
        Profile::parse(DOCKER_DEFAULT_JSON)
    }

    /// The rules that apply to `env`, by syscall number. Unsupported actions or operators in
    /// an entry that applies are errors.
    pub fn evaluate(&self, env: &Env) -> Result<Ruleset> {
        if Arch::native() != Some(env.arch) {
            return Err(SeccompError::UnsupportedArch);
        }
        let default = Action::parse(&self.default_action, self.default_errno_ret)?;
        let mut syscalls: BTreeMap<u32, Vec<Rule>> = BTreeMap::new();
        for entry in self.syscalls.iter().flatten() {
            if !entry.applies(env)? {
                continue;
            }
            let action = Action::parse(&entry.action, entry.errno_ret)?;
            let args = entry.args.iter().flatten().map(ArgCmp::parse).collect::<Result<Vec<_>>>()?;
            for nr in entry.names.iter().filter_map(|name| syscall_number(name)) {
                syscalls.entry(nr).or_default().push(Rule { args: args.clone(), action });
            }
        }
        Ok(Ruleset { default, syscalls })
    }
}

impl SyscallEntry {
    fn applies(&self, env: &Env) -> Result<bool> {
        let arch = env.arch.docker_name();
        let has_cap = |c: &String| env.caps.contains(c);
        let kernel_at_least = |v: &String| -> Result<bool> {
            let min = parse_kernel_version(v).ok_or_else(|| SeccompError::KernelVersion(v.clone()))?;
            Ok(env.kernel >= min)
        };
        if let Some(ex) = &self.excludes {
            if ex.arches.iter().flatten().any(|a| a == arch) || ex.caps.iter().flatten().any(has_cap) {
                return Ok(false);
            }
            if let Some(v) = &ex.min_kernel
                && kernel_at_least(v)?
            {
                return Ok(false);
            }
        }
        if let Some(inc) = &self.includes {
            if let Some(arches) = &inc.arches
                && !arches.is_empty()
                && !arches.iter().any(|a| a == arch)
            {
                return Ok(false);
            }
            if !inc.caps.iter().flatten().all(has_cap) {
                return Ok(false);
            }
            if let Some(v) = &inc.min_kernel
                && !kernel_at_least(v)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// What the filter does with a system call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    /// Fail the call with this errno without running it.
    Errno(u16),
}

impl Action {
    fn parse(name: &str, errno: Option<u32>) -> Result<Action> {
        match name {
            "SCMP_ACT_ALLOW" => Ok(Action::Allow),
            "SCMP_ACT_ERRNO" => {
                let e = errno.unwrap_or(libc::EPERM as u32);
                if e > MAX_ERRNO {
                    return Err(SeccompError::Errno(e));
                }
                Ok(Action::Errno(e as u16))
            }
            other => Err(SeccompError::UnsupportedAction(other.to_owned())),
        }
    }

    /// The `SECCOMP_RET_*` value.
    fn ret(self) -> u32 {
        match self {
            Action::Allow => libc::SECCOMP_RET_ALLOW,
            Action::Errno(e) => libc::SECCOMP_RET_ERRNO | (u32::from(e) & libc::SECCOMP_RET_DATA),
        }
    }
}

/// A comparison on one 64-bit syscall argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgCmp {
    /// The argument, 0 to 5.
    pub index: u8,
    pub op: CmpOp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmpOp {
    /// `arg == value`
    Eq(u64),
    /// `arg < value`, unsigned.
    Lt(u64),
    /// `arg & mask == value`
    MaskedEq { mask: u64, value: u64 },
}

impl ArgCmp {
    fn parse(arg: &JsonArg) -> Result<ArgCmp> {
        let index = u8::try_from(arg.index).ok().filter(|&i| i < 6).ok_or(SeccompError::ArgIndex(arg.index))?;
        let op = match arg.op.as_str() {
            "SCMP_CMP_EQ" => CmpOp::Eq(arg.value),
            "SCMP_CMP_LT" => CmpOp::Lt(arg.value),
            // libseccomp's MASKED_EQ: `value` is the mask, `valueTwo` the expected result.
            "SCMP_CMP_MASKED_EQ" => CmpOp::MaskedEq { mask: arg.value, value: arg.value_two },
            other => return Err(SeccompError::UnsupportedOperator(other.to_owned())),
        };
        Ok(ArgCmp { index, op })
    }
}

/// One rule: if every argument comparison holds, `action` decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub args: Vec<ArgCmp>,
    pub action: Action,
}

/// An evaluated profile: the rules for each syscall number, and the action for the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ruleset {
    pub default: Action,
    pub syscalls: BTreeMap<u32, Vec<Rule>>,
}

/// Docker's default profile for the native arch, `caps::DEFAULT_CAPS` and the running
/// kernel, compiled.
pub fn default_program() -> Result<Vec<libc::sock_filter>> {
    let env = Env::native()?;
    let rules = Profile::docker_default()?.evaluate(&env)?;
    compile(&rules, env.arch)
}

/// Install `prog` as a seccomp filter on the calling thread. Requires `no_new_privs` (or
/// CAP_SYS_ADMIN). Doesn't allocate, so it is safe between fork and exec.
pub fn install(prog: &[libc::sock_filter]) -> io::Result<()> {
    let len = u16::try_from(prog.len())
        .ok()
        .filter(|&n| n > 0 && i32::from(n) <= libc::BPF_MAXINSNS)
        .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let fprog = libc::sock_fprog { len, filter: prog.as_ptr().cast_mut() };
    // SAFETY: fprog points at `len` valid instructions that outlive the call; the kernel only
    // reads (copies) them.
    let r = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0 as libc::c_uint,
            &fprog as *const libc::sock_fprog,
        )
    };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() != Some(libc::ENOSYS) {
        return Err(e);
    }
    // Kernels before 3.17 have no seccomp(2).
    // SAFETY: as above.
    let r = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &fprog as *const libc::sock_fprog as libc::c_ulong,
            0,
            0,
        )
    };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// What a range of syscall numbers leads to.
#[derive(Debug, Clone, Copy)]
enum Body<'a> {
    Plain(Action),
    Args(&'a [Rule]),
}

/// The body for one syscall: rules after the first unconditional one can never decide.
fn body(rules: &[Rule]) -> Option<Body<'_>> {
    match rules.iter().position(|r| r.args.is_empty()) {
        Some(0) => Some(Body::Plain(rules[0].action)),
        Some(i) => Some(Body::Args(&rules[..=i])),
        None if rules.is_empty() => None,
        None => Some(Body::Args(rules)),
    }
}

/// Append a range starting at `start`, unless it continues a range with the same plain action.
fn push_range<'a>(ranges: &mut Vec<(u32, Body<'a>)>, start: u32, b: Body<'a>) {
    if let (Some((_, Body::Plain(prev))), Body::Plain(a)) = (ranges.last(), b)
        && *prev == a
    {
        return;
    }
    ranges.push((start, b));
}

/// Compile `rules` to a classic BPF program for `arch`.
pub fn compile(rules: &Ruleset, arch: Arch) -> Result<Vec<libc::sock_filter>> {
    // Partition [0, 2^32) into ranges by start; neighbours with the same plain action merge.
    let mut ranges: Vec<(u32, Body<'_>)> = Vec::new();
    let mut next: u64 = 0;
    for (&nr, rs) in &rules.syscalls {
        let Some(b) = body(rs) else { continue };
        if u64::from(nr) > next {
            push_range(&mut ranges, next as u32, Body::Plain(rules.default));
        }
        push_range(&mut ranges, nr, b);
        next = u64::from(nr) + 1;
    }
    if next <= u64::from(u32::MAX) {
        push_range(&mut ranges, next as u32, Body::Plain(rules.default));
    }

    // Emitted back to front, so every jump target already exists.
    let mut a = Asm::default();
    let entry = search(&mut a, &ranges, rules.default);
    if arch == Arch::X86_64 {
        let deny = a.ret(Action::Errno(libc::EPERM as u16).ret());
        a.jump(libc::BPF_JSET, X32_SYSCALL_BIT, deny, entry);
    }
    // Loading `nr` falls through into the x32 check or the search.
    let load_nr = a.load(OFF_NR);
    let deny = a.ret(Action::Errno(libc::EPERM as u16).ret());
    a.jump(libc::BPF_JEQ, arch.audit_arch(), load_nr, deny);
    a.load(OFF_ARCH);

    let prog = a.finish();
    if prog.len() > libc::BPF_MAXINSNS as usize {
        return Err(SeccompError::TooLong(prog.len()));
    }
    Ok(prog)
}

/// Binary search on `nr` (in the accumulator) over `ranges`; returns the entry label.
fn search(a: &mut Asm, ranges: &[(u32, Body<'_>)], default: Action) -> Label {
    if let [(_, b)] = ranges {
        return match *b {
            Body::Plain(action) => a.ret(action.ret()),
            Body::Args(rules) => arg_leaf(a, rules, default),
        };
    }
    let mid = ranges.len() / 2;
    let right = search(a, &ranges[mid..], default);
    let left = search(a, &ranges[..mid], default);
    a.jump(libc::BPF_JGE, ranges[mid].0, right, left)
}

/// The rules for one syscall, tried in order, then `default`.
fn arg_leaf(a: &mut Asm, rules: &[Rule], default: Action) -> Label {
    let mut next = a.ret(default.ret());
    for rule in rules.iter().rev() {
        let mut ok = a.ret(rule.action.ret());
        for cmp in rule.args.iter().rev() {
            ok = arg_cmp(a, cmp, ok, next);
        }
        next = ok;
    }
    next
}

/// Code that goes to `ok` if `cmp` holds and to `fail` if not; returns its entry label.
/// Arguments are little endian: the low word at `16 + 8*i`, the high word 4 bytes after.
fn arg_cmp(a: &mut Asm, cmp: &ArgCmp, ok: Label, fail: Label) -> Label {
    let lo_off = OFF_ARGS + 8 * u32::from(cmp.index);
    let hi_off = lo_off + 4;
    match cmp.op {
        CmpOp::Eq(v) => {
            a.jump(libc::BPF_JEQ, lo(v), ok, fail);
            let low = a.load(lo_off);
            a.jump(libc::BPF_JEQ, hi(v), low, fail);
            a.load(hi_off)
        }
        CmpOp::MaskedEq { mask, value } => {
            a.jump(libc::BPF_JEQ, lo(value), ok, fail);
            a.and(lo(mask));
            let low = a.load(lo_off);
            a.jump(libc::BPF_JEQ, hi(value), low, fail);
            a.and(hi(mask));
            a.load(hi_off)
        }
        CmpOp::Lt(v) => {
            // hi < vh, or hi == vh and lo < vl.
            a.jump(libc::BPF_JGE, lo(v), fail, ok);
            let low = a.load(lo_off);
            let equal = a.jump(libc::BPF_JEQ, hi(v), low, ok);
            a.jump(libc::BPF_JGT, hi(v), fail, equal);
            a.load(hi_off)
        }
    }
}

fn lo(v: u64) -> u32 {
    v as u32
}

fn hi(v: u64) -> u32 {
    (v >> 32) as u32
}

/// An instruction, counted from the end of the program.
type Label = usize;

/// A BPF assembler that emits back to front. Jumps only go forward, so a jump's targets
/// are always emitted before it and its offsets are known. A target more than 255
/// instructions away is reached through a `JA` trampoline (32-bit offset) emitted right
/// after the jump; nothing falls through into a trampoline, because a conditional jump
/// always jumps.
#[derive(Default)]
struct Asm {
    rev: Vec<libc::sock_filter>,
}

impl Asm {
    fn push(&mut self, code: u32, k: u32, jt: u8, jf: u8) -> Label {
        self.rev.push(libc::sock_filter { code: code as u16, jt, jf, k });
        self.rev.len() - 1
    }

    /// The jump offset to `target` from an instruction emitted next.
    fn dist(&self, target: Label) -> usize {
        self.rev.len() - 1 - target
    }

    fn load(&mut self, offset: u32) -> Label {
        self.push(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, offset, 0, 0)
    }

    fn and(&mut self, k: u32) -> Label {
        self.push(libc::BPF_ALU | libc::BPF_AND | libc::BPF_K, k, 0, 0)
    }

    fn ret(&mut self, k: u32) -> Label {
        self.push(libc::BPF_RET | libc::BPF_K, k, 0, 0)
    }

    fn ja(&mut self, target: Label) -> Label {
        let d = self.dist(target) as u32;
        self.push(libc::BPF_JMP | libc::BPF_JA, d, 0, 0)
    }

    /// `if A <op> k goto t else goto f`.
    fn jump(&mut self, op: u32, k: u32, mut t: Label, mut f: Label) -> Label {
        loop {
            if self.dist(t) > 255 {
                t = self.ja(t);
            } else if self.dist(f) > 255 {
                f = self.ja(f);
            } else {
                break;
            }
        }
        let (jt, jf) = (self.dist(t) as u8, self.dist(f) as u8);
        self.push(libc::BPF_JMP | op | libc::BPF_K, k, jt, jf)
    }

    fn finish(mut self) -> Vec<libc::sock_filter> {
        self.rev.reverse();
        self.rev
    }
}

#[cfg(test)]
mod tests;
