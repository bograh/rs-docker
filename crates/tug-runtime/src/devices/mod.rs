//! The device cgroup filter: Docker's default device rules, compiled to a hand-assembled eBPF
//! `BPF_PROG_TYPE_CGROUP_DEVICE` program and attached to a container's cgroup (v2) with
//! `BPF_CGROUP_DEVICE`. It is what makes keeping `CAP_MKNOD` safe: container root may create
//! any device node, but may open only the devices below.
//!
//! The rules ([`DEFAULT_RULES`]) are what a non-privileged Docker container gets, folded from
//! two sources, both checked 2026-12-31:
//! - moby's `DefaultLinuxSpec` (`daemon/pkg/oci/defaults.go`): deny all, allow `c 1:5`, `1:3`,
//!   `1:9`, `1:8`, `5:0`, `5:1` (`rwm`), deny `c 10:229` (fuse);
//! - runc's `AllowedDevices` (`libcontainer/specconv/spec_linux.go`), appended after the spec's
//!   rules: `c *:* m`, `b *:* m`, `c 1:3`, `1:8`, `1:7`, `5:0`, `1:5`, `1:9`, `136:*`, `5:2`,
//!   `10:200` (`rwm`).
//!
//! Folded, that is an allowlist after a default deny (the `10:229` deny only removes an allow
//! that never existed). Everything not listed is denied.
//!
//! The program is attached with flags 0 (`BPF_F_ALLOW_NONE`), not runc's `BPF_F_ALLOW_MULTI`:
//! nothing else attaches to a tug container's cgroup, a second attach replaces the program
//! (so attaching is idempotent), detaching needs no program fd, and no descendant cgroup can
//! attach a program of its own. Programs that ancestors attached with `BPF_F_ALLOW_MULTI`
//! still run too; a device is allowed only if every program allows it.
//!
//! The container's rootfs and every bind mount are `nodev`, so only nodes on the `/dev` tmpfs
//! ever reach the filter. Opening a node elsewhere fails with EACCES; a filter denial is EPERM.
//!
//! The generator is modelled on runc's (`opencontainers/cgroups`, `devices/devicefilter.go`);
//! the unit tests run its output through a small interpreter and against a reference evaluator.
use std::ffi::CStr;
use std::fs;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `struct bpf_insn` from `<linux/bpf.h>`. `regs` holds the `dst_reg:4` and `src_reg:4`
/// bitfields; build it with [`regs`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub code: u8,
    pub regs: u8,
    pub off: i16,
    pub imm: i32,
}

const _: () = assert!(size_of::<Insn>() == 8);

/// The `regs` byte of an instruction: `dst_reg` is the first bitfield, so it takes the low
/// nibble on little-endian targets and the high nibble on big-endian ones.
#[cfg(target_endian = "little")]
const fn regs(dst: u8, src: u8) -> u8 {
    (dst & 0xf) | ((src & 0xf) << 4)
}

/// The `regs` byte of an instruction (big-endian bitfield order; untested, see the plan).
#[cfg(target_endian = "big")]
const fn regs(dst: u8, src: u8) -> u8 {
    ((dst & 0xf) << 4) | (src & 0xf)
}

// Opcodes (`<linux/bpf_common.h>`, `<linux/bpf.h>`): class | op | source.
/// `BPF_LDX | BPF_MEM | BPF_W`: `dst = *(u32 *)(src + off)`.
const LDX_W: u8 = 0x61;
/// `BPF_ALU | BPF_AND | BPF_K`: `dst = (u32)dst & imm`.
const AND32_K: u8 = 0x54;
/// `BPF_ALU | BPF_RSH | BPF_K`: `dst = (u32)dst >> imm`.
const RSH32_K: u8 = 0x74;
/// `BPF_ALU | BPF_MOV | BPF_K`: `dst = (u32)imm`.
const MOV32_K: u8 = 0xb4;
/// `BPF_ALU | BPF_MOV | BPF_X`: `dst = (u32)src`.
const MOV32_X: u8 = 0xbc;
/// `BPF_JMP | BPF_JNE | BPF_K`: `if dst != (i64)imm: pc += off`.
const JNE_K: u8 = 0x55;
/// `BPF_JMP | BPF_JNE | BPF_X`: `if dst != src: pc += off`.
const JNE_X: u8 = 0x5d;
/// `BPF_JMP | BPF_EXIT`: return r0.
const EXIT: u8 = 0x95;

// Registers. r1 holds the context pointer on entry; r0 is the return value.
const R0: u8 = 0;
const R1: u8 = 1;
const R2: u8 = 2;
const R3: u8 = 3;
const R4: u8 = 4;
const R5: u8 = 5;

/// Offsets in `struct bpf_cgroup_dev_ctx { u32 access_type; u32 major; u32 minor; }`.
const OFF_ACCESS_TYPE: i16 = 0;
const OFF_MAJOR: i16 = 4;
const OFF_MINOR: i16 = 8;

/// Largest major and minor numbers the kernel has (`MINORBITS` is 20, majors are 12 bits).
const MAX_MAJOR: u32 = 0xfff;
const MAX_MINOR: u32 = 0xf_ffff;

/// A device type, the low 16 bits of `access_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevType {
    /// `BPF_DEVCG_DEV_CHAR`.
    Char,
    /// `BPF_DEVCG_DEV_BLOCK`.
    Block,
}

impl DevType {
    /// The `BPF_DEVCG_DEV_*` value.
    pub const fn bpf(self) -> u32 {
        match self {
            DevType::Block => 1,
            DevType::Char => 2,
        }
    }
}

/// `BPF_DEVCG_ACC_MKNOD`: create a node (the high 16 bits of `access_type`).
pub const ACC_MKNOD: u32 = 1;
/// `BPF_DEVCG_ACC_READ`.
pub const ACC_READ: u32 = 2;
/// `BPF_DEVCG_ACC_WRITE`.
pub const ACC_WRITE: u32 = 4;
/// All three.
pub const ACC_RWM: u32 = ACC_MKNOD | ACC_READ | ACC_WRITE;

/// One allow rule. `None` for `major`/`minor` matches any number. A request is allowed by a
/// rule when the type matches, every requested access bit is in `access`, and the numbers match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub dev: DevType,
    pub major: Option<u32>,
    pub minor: Option<u32>,
    pub access: u32,
}

const fn rule(dev: DevType, major: Option<u32>, minor: Option<u32>, access: u32) -> Rule {
    Rule { dev, major, minor, access }
}

const fn char_rwm(major: u32, minor: u32) -> Rule {
    rule(DevType::Char, Some(major), Some(minor), ACC_RWM)
}

/// Docker's default device rules (see the module doc). Everything else is denied.
pub const DEFAULT_RULES: [Rule; 12] = [
    rule(DevType::Char, None, None, ACC_MKNOD),    // create any char node
    rule(DevType::Block, None, None, ACC_MKNOD),   // create any block node
    char_rwm(1, 3),                                // /dev/null
    char_rwm(1, 5),                                // /dev/zero
    char_rwm(1, 7),                                // /dev/full
    char_rwm(1, 8),                                // /dev/random
    char_rwm(1, 9),                                // /dev/urandom
    char_rwm(5, 0),                                // /dev/tty
    char_rwm(5, 1),                                // /dev/console
    char_rwm(5, 2),                                // /dev/ptmx
    rule(DevType::Char, Some(136), None, ACC_RWM), // /dev/pts/N
    char_rwm(10, 200),                             // /dev/net/tun
];

fn ldx_w(dst: u8, src: u8, off: i16) -> Insn {
    Insn { code: LDX_W, regs: regs(dst, src), off, imm: 0 }
}

fn alu32_k(code: u8, dst: u8, imm: i32) -> Insn {
    Insn { code, regs: regs(dst, 0), off: 0, imm }
}

fn mov32_x(dst: u8, src: u8) -> Insn {
    Insn { code: MOV32_X, regs: regs(dst, src), off: 0, imm: 0 }
}

/// A `JNE_K` whose offset is patched once the block's end is known.
fn jne_k(dst: u8, imm: i32) -> Insn {
    Insn { code: JNE_K, regs: regs(dst, 0), off: 0, imm }
}

fn jne_x(dst: u8, src: u8) -> Insn {
    Insn { code: JNE_X, regs: regs(dst, src), off: 0, imm: 0 }
}

fn exit() -> Insn {
    Insn { code: EXIT, regs: 0, off: 0, imm: 0 }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// A rule's number as an immediate: checked against the kernel's limit, so it is positive.
fn number(n: u32, max: u32, what: &str) -> io::Result<i32> {
    if n > max {
        return Err(invalid(format!("device {what} {n} is above the kernel's limit {max}")));
    }
    i32::try_from(n).map_err(|_| invalid(format!("device {what} {n} is out of range")))
}

/// Compile `rules` to a `BPF_PROG_TYPE_CGROUP_DEVICE` program that returns 1 (allow) when any
/// rule matches and 0 (deny) otherwise.
///
/// ```text
/// r2 = type (access_type & 0xffff); r3 = access (access_type >> 16); r4 = major; r5 = minor
/// per rule, every jump going to the next rule's first instruction:
///   if r2 != TYPE goto next
///   if access != rwm: r1 = r3; r1 &= ACCESS; if r1 != r3 goto next    // (req & allowed) == req
///   if major is set: if r4 != MAJOR goto next
///   if minor is set: if r5 != MINOR goto next
///   r0 = 1; exit
/// r0 = 0; exit
/// ```
pub fn compile(rules: &[Rule]) -> io::Result<Vec<Insn>> {
    let mut p = vec![
        ldx_w(R2, R1, OFF_ACCESS_TYPE),
        alu32_k(AND32_K, R2, 0xffff),
        ldx_w(R3, R1, OFF_ACCESS_TYPE),
        alu32_k(RSH32_K, R3, 16),
        ldx_w(R4, R1, OFF_MAJOR),
        ldx_w(R5, R1, OFF_MINOR),
    ];
    // r1 (the context pointer) is free from here on and serves as scratch.
    for r in rules {
        if r.access & !ACC_RWM != 0 {
            return Err(invalid(format!("device access {:#x} has unknown bits", r.access)));
        }
        let mut jumps = Vec::new();
        jumps.push(p.len());
        p.push(jne_k(R2, r.dev.bpf() as i32));
        if r.access != ACC_RWM {
            p.push(mov32_x(R1, R3));
            p.push(alu32_k(AND32_K, R1, r.access as i32));
            jumps.push(p.len());
            p.push(jne_x(R1, R3));
        }
        if let Some(major) = r.major {
            jumps.push(p.len());
            p.push(jne_k(R4, number(major, MAX_MAJOR, "major")?));
        }
        if let Some(minor) = r.minor {
            jumps.push(p.len());
            p.push(jne_k(R5, number(minor, MAX_MINOR, "minor")?));
        }
        p.push(alu32_k(MOV32_K, R0, 1));
        p.push(exit());
        // The next rule (or the epilogue) starts at p.len(); a jump at `j` lands on
        // `j + 1 + off`.
        let next = p.len();
        for j in jumps {
            p[j].off = i16::try_from(next - j - 1).map_err(|_| invalid("device rule block too long".into()))?;
        }
    }
    p.push(alu32_k(MOV32_K, R0, 0));
    p.push(exit());
    Ok(p)
}

/// [`DEFAULT_RULES`], compiled.
pub fn default_program() -> io::Result<Vec<Insn>> {
    compile(&DEFAULT_RULES)
}

// bpf(2) commands, types and attr layouts (`<linux/bpf.h>`); libc has only `SYS_bpf`.
const BPF_PROG_LOAD: libc::c_int = 5;
const BPF_PROG_ATTACH: libc::c_int = 8;
const BPF_PROG_DETACH: libc::c_int = 9;
const BPF_PROG_TYPE_CGROUP_DEVICE: u32 = 15;
const BPF_CGROUP_DEVICE: u32 = 6;

/// The `BPF_PROG_LOAD` prefix of `union bpf_attr`. The kernel zero-fills the rest.
#[repr(C)]
struct ProgLoadAttr {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
}

const _: () = assert!(size_of::<ProgLoadAttr>() == 48);

/// The `BPF_PROG_ATTACH`/`BPF_PROG_DETACH` prefix of `union bpf_attr`.
#[repr(C)]
struct AttachAttr {
    target_fd: u32,
    attach_bpf_fd: u32,
    attach_type: u32,
    attach_flags: u32,
    replace_bpf_fd: u32,
}

const _: () = assert!(size_of::<AttachAttr>() == 20);

/// No helpers are called, so any licence string works; runc uses this one.
const LICENSE: &CStr = c"Apache";
/// Verifier log buffer for a failed load's second attempt.
const LOG_SIZE: usize = 64 * 1024;
/// Retries of a load the verifier abandoned because of a signal.
const EAGAIN_RETRIES: usize = 5;

/// bpf(2) with `attr`; returns the non-negative result.
fn bpf<T>(cmd: libc::c_int, attr: &T) -> io::Result<libc::c_long> {
    // SAFETY: attr is a live, fully initialised #[repr(C)] prefix of `union bpf_attr` of the
    // size passed. Any pointers in it point at memory that outlives the call.
    let r = unsafe { libc::syscall(libc::SYS_bpf, cmd, attr as *const T, size_of::<T>() as libc::c_uint) };
    if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) }
}

fn prog_load(prog: &[Insn], log: Option<&mut [u8]>) -> io::Result<OwnedFd> {
    let insn_cnt =
        u32::try_from(prog.len()).ok().filter(|&n| n > 0).ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let (log_level, log_size, log_buf) = match log {
        Some(buf) => (1, u32::try_from(buf.len()).unwrap_or(u32::MAX), buf.as_mut_ptr() as u64),
        None => (0, 0, 0),
    };
    let attr = ProgLoadAttr {
        prog_type: BPF_PROG_TYPE_CGROUP_DEVICE,
        insn_cnt,
        insns: prog.as_ptr() as u64,
        license: LICENSE.as_ptr() as u64,
        log_level,
        log_size,
        log_buf,
        kern_version: 0,
        prog_flags: 0,
    };
    let fd = bpf(BPF_PROG_LOAD, &attr)?;
    let fd = libc::c_int::try_from(fd).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
    // SAFETY: a successful BPF_PROG_LOAD returns a new fd (close-on-exec) that we now own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The last `n` non-empty lines of a NUL-terminated verifier log.
fn log_tail(log: &[u8], n: usize) -> String {
    let end = log.iter().position(|&b| b == 0).unwrap_or(log.len());
    let text = String::from_utf8_lossy(&log[..end]);
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return "(no log)".into();
    }
    lines[lines.len().saturating_sub(n)..].join(" | ")
}

/// Load `prog` as a `BPF_PROG_TYPE_CGROUP_DEVICE` program. Needs CAP_BPF or CAP_SYS_ADMIN.
/// A rejected program's error carries the tail of the verifier log.
pub fn load(prog: &[Insn]) -> io::Result<OwnedFd> {
    let mut tries = 0;
    let first = loop {
        match prog_load(prog, None) {
            Ok(fd) => return Ok(fd),
            Err(e) if e.raw_os_error() == Some(libc::EAGAIN) && tries < EAGAIN_RETRIES => tries += 1,
            Err(e) => break e,
        }
    };
    let mut log = vec![0u8; LOG_SIZE];
    // A second load with the log on, only to explain the first failure; its result is
    // used only if it unexpectedly succeeds.
    if let Ok(fd) = prog_load(prog, Some(log.as_mut_slice())) {
        return Ok(fd);
    }
    let msg = format!("{first}; verifier: {}", log_tail(&log, 5));
    Err(Context::wrap(first, msg))
}

/// Attach `prog` to the cgroup `cgroup` as its device filter, with flags 0: it replaces a
/// program attached the same way, and no descendant cgroup can attach one of its own.
pub fn attach(cgroup: BorrowedFd<'_>, prog: BorrowedFd<'_>) -> io::Result<()> {
    let attr = AttachAttr {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: prog.as_raw_fd() as u32,
        attach_type: BPF_CGROUP_DEVICE,
        attach_flags: 0,
        replace_bpf_fd: 0,
    };
    bpf(BPF_PROG_ATTACH, &attr).map(drop)
}

/// Detach the device filter from `cgroup`. `attach_bpf_fd` is passed as 0: a non-multi
/// attachment (flags 0, as `attach` makes) is detached without naming the program. Only the
/// root tests use it, for a "filter off" contrast.
pub fn detach(cgroup: BorrowedFd<'_>) -> io::Result<()> {
    let attr = AttachAttr {
        target_fd: cgroup.as_raw_fd() as u32,
        attach_bpf_fd: 0,
        attach_type: BPF_CGROUP_DEVICE,
        attach_flags: 0,
        replace_bpf_fd: 0,
    };
    bpf(BPF_PROG_DETACH, &attr).map(drop)
}

/// Compile, load and attach the default filter to `cgroup`. The program fd is closed on
/// return; the attachment holds its own reference, so the program lives as long as the cgroup.
pub fn attach_default(cgroup: BorrowedFd<'_>) -> io::Result<()> {
    let prog = load(&default_program()?)?;
    attach(cgroup, prog.as_fd())
}

/// An io::Error with a message, that keeps the original (and its raw errno) as its `source`.
#[derive(Debug)]
struct Context {
    msg: String,
    source: io::Error,
}

impl Context {
    /// `source`'s kind, with `msg` (which should already include `source`'s text) as the text.
    fn wrap(source: io::Error, msg: String) -> io::Error {
        io::Error::new(source.kind(), Context { msg, source })
    }
}

impl std::fmt::Display for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Context {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn with_context(e: io::Error, context: impl std::fmt::Display) -> io::Error {
    let msg = format!("{context}: {e}");
    Context::wrap(e, msg)
}

/// Check that the default filter can be loaded and attached below `parent` (a cgroup v2
/// directory, created if missing), on a scratch cgroup that is removed again whatever happens.
pub fn probe(parent: &Path) -> io::Result<()> {
    fs::create_dir_all(parent).map_err(|e| with_context(e, format!("create {}", parent.display())))?;
    let scratch = parent.join(format!("tug-device-probe-{}", std::process::id()));
    match fs::create_dir(&scratch) {
        Ok(()) => {}
        // Left behind by a crashed earlier run with the same pid; reuse it.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(with_context(e, format!("create {}", scratch.display()))),
    }
    let attached = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY)
        .open(&scratch)
        .map_err(|e| with_context(e, format!("open {}", scratch.display())))
        .and_then(|dir| {
            attach_default(dir.as_fd())
                .map_err(|e| with_context(e, format!("attach device filter to {}", scratch.display())))
        });
    let removed = fs::remove_dir(&scratch).map_err(|e| with_context(e, format!("remove {}", scratch.display())));
    attached.and(removed)
}

#[cfg(test)]
mod tests;
