use std::ptr;

use super::*;

// --- A small classic-BPF interpreter, for the instructions `compile` emits. ---

const LD_W_ABS: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
const ALU_AND_K: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
const RET_K: u32 = libc::BPF_RET | libc::BPF_K;
const JA: u32 = libc::BPF_JMP | libc::BPF_JA;
const JEQ_K: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
const JGT_K: u32 = libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K;
const JGE_K: u32 = libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K;
const JSET_K: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;

const EPERM_RET: u32 = libc::SECCOMP_RET_ERRNO | libc::EPERM as u32;

struct Outcome {
    ret: u32,
    /// Conditional jumps taken before the first argument load (or the return): the arch
    /// check, the x32 check and the binary search.
    search_cmps: usize,
}

fn interpret(prog: &[libc::sock_filter], arch: u32, nr: u32, args: [u64; 6]) -> Outcome {
    let mut data = [0u8; 64];
    data[0..4].copy_from_slice(&nr.to_le_bytes());
    data[4..8].copy_from_slice(&arch.to_le_bytes());
    for (i, a) in args.iter().enumerate() {
        data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_le_bytes());
    }
    let (mut acc, mut pc, mut cmps, mut in_leaf) = (0u32, 0usize, 0usize, false);
    for _ in 0..100_000 {
        let ins = prog.get(pc).unwrap_or_else(|| panic!("ran off the end at {pc}"));
        let cond = match u32::from(ins.code) {
            LD_W_ABS => {
                let off = ins.k as usize;
                assert!(off.is_multiple_of(4) && off + 4 <= data.len(), "bad load offset {off}");
                acc = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
                in_leaf |= off >= 16;
                pc += 1;
                continue;
            }
            ALU_AND_K => {
                acc &= ins.k;
                pc += 1;
                continue;
            }
            RET_K => return Outcome { ret: ins.k, search_cmps: cmps },
            JA => {
                pc += 1 + ins.k as usize;
                continue;
            }
            JEQ_K => acc == ins.k,
            JGT_K => acc > ins.k,
            JGE_K => acc >= ins.k,
            JSET_K => acc & ins.k != 0,
            other => panic!("unexpected opcode {other:#x} at {pc}"),
        };
        if !in_leaf {
            cmps += 1;
        }
        pc += 1 + usize::from(if cond { ins.jt } else { ins.jf });
    }
    panic!("no return after 100000 steps");
}

/// What `rules` should decide, straight from their meaning.
fn reference(rules: &Ruleset, nr: u32, args: [u64; 6]) -> u32 {
    let holds = |c: &ArgCmp| {
        let a = args[usize::from(c.index)];
        match c.op {
            CmpOp::Eq(v) => a == v,
            CmpOp::Lt(v) => a < v,
            CmpOp::MaskedEq { mask, value } => a & mask == value,
        }
    };
    rules
        .syscalls
        .get(&nr)
        .and_then(|rs| rs.iter().find(|r| r.args.iter().all(holds)))
        .map_or(rules.default, |r| r.action)
        .ret()
}

// --- Running a filter in a forked child. ---

/// Fork; in the child set no_new_privs, install `prog` and exit with `body`'s result.
/// The child uses raw syscalls only and never allocates.
fn in_child(prog: &[libc::sock_filter], body: fn() -> i32) -> i32 {
    // SAFETY: the child only makes raw syscalls (no allocation, no locks) and then _exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", io::Error::last_os_error());
    if pid == 0 {
        let code = if caps::set_no_new_privs().is_err() {
            200
        } else if install(prog).is_err() {
            201
        } else {
            body()
        };
        // SAFETY: terminate the forked child without running the test harness.
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    // SAFETY: waiting on our own child.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status), "child did not exit normally: status {status:#x}");
    libc::WEXITSTATUS(status)
}

/// The errno of the last failed call.
fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// 0 if a raw syscall returned `r` successfully, else its errno.
fn err_of(r: libc::c_long) -> i32 {
    if r == -1 { errno() } else { 0 }
}

/// Reap `pid` and return true if it exited with status 0.
fn reaped_ok(pid: libc::c_long) -> bool {
    let mut status = 0;
    // SAFETY: waiting on our own child; status is a local.
    let r = unsafe { libc::syscall(libc::SYS_wait4, pid, &mut status as *mut libc::c_int, 0, ptr::null_mut::<u8>()) };
    r == pid && libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
}

/// Plain `clone(flags)` with no new stack: a fork.
fn raw_clone(flags: libc::c_long) -> libc::c_long {
    // SAFETY: without CLONE_VM the child gets a copy of our memory and stack.
    unsafe { libc::syscall(libc::SYS_clone, flags, 0, 0, 0, 0) }
}

const STREAM: libc::c_long = (libc::SOCK_STREAM | libc::SOCK_CLOEXEC) as libc::c_long;

fn ordinary_calls() -> i32 {
    let true_path = c"/bin/true";
    let argv = [true_path.as_ptr(), ptr::null()];
    let envp: [*const libc::c_char; 1] = [ptr::null()];
    // SAFETY: raw syscalls on locals and static C strings; children only _exit or execve.
    unsafe {
        if libc::syscall(libc::SYS_getpid) <= 0 {
            return 1;
        }
        let mut fds = [0 as libc::c_int; 2];
        if libc::syscall(libc::SYS_pipe2, fds.as_mut_ptr(), libc::O_CLOEXEC) != 0 {
            return 2;
        }
        let byte = [7u8];
        if libc::syscall(libc::SYS_write, fds[1], byte.as_ptr(), 1) != 1 {
            return 3;
        }
        let mut got = [0u8];
        if libc::syscall(libc::SYS_read, fds[0], got.as_mut_ptr(), 1) != 1 || got[0] != 7 {
            return 4;
        }
        let fd = libc::syscall(
            libc::SYS_openat,
            libc::AT_FDCWD,
            c"/proc/self/status".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return 5;
        }
        let map = libc::syscall(
            libc::SYS_mmap,
            0,
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        if map == -1 || libc::syscall(libc::SYS_munmap, map, 4096) != 0 {
            return 6;
        }
        let pid = raw_clone(libc::SIGCHLD as libc::c_long);
        if pid == 0 {
            libc::_exit(0);
        }
        if pid < 0 || !reaped_ok(pid) {
            return 7;
        }
        let pid = raw_clone(libc::SIGCHLD as libc::c_long);
        if pid == 0 {
            libc::syscall(libc::SYS_execve, true_path.as_ptr(), argv.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
        if pid < 0 || !reaped_ok(pid) {
            return 8;
        }
        if libc::syscall(libc::SYS_socket, libc::AF_INET as libc::c_long, STREAM, 0 as libc::c_long) < 0 {
            return 9;
        }
        if libc::syscall(libc::SYS_socket, libc::AF_UNIX as libc::c_long, STREAM, 0 as libc::c_long) < 0 {
            return 10;
        }
    }
    0
}

#[test]
fn default_program_allows_ordinary_calls() {
    let prog = default_program().unwrap();
    assert_eq!(in_child(&prog, ordinary_calls), 0);
}

/// `PER_LINUX32_3GB` from `<linux/personality.h>`: `PER_LINUX32 | ADDR_LIMIT_3GB`.
const PER_LINUX32_3GB: libc::c_ulong = 0x0008 | 0x0800_0000;
const AF_VSOCK: libc::c_long = 40;
const KEYCTL_GET_KEYRING_ID: libc::c_long = 0;
const KEY_SPEC_SESSION_KEYRING: libc::c_long = -3;

fn risky_calls() -> i32 {
    // SAFETY: raw syscalls with integer or deliberately invalid pointer arguments; a clone
    // child that somehow got created _exits at once.
    unsafe {
        if err_of(libc::syscall(libc::SYS_unshare, libc::CLONE_NEWUSER as libc::c_long)) != libc::EPERM {
            return 1;
        }
        if err_of(libc::syscall(libc::SYS_unshare, 0 as libc::c_long)) != libc::EPERM {
            return 2;
        }
        // Without the filter the bad fstype pointer would give EFAULT.
        let bad = ptr::dangling::<libc::c_char>();
        if err_of(libc::syscall(libc::SYS_mount, ptr::null::<libc::c_char>(), c"/".as_ptr(), bad, 0, 0)) != libc::EPERM
        {
            return 3;
        }
        if err_of(libc::syscall(libc::SYS_keyctl, KEYCTL_GET_KEYRING_ID, KEY_SPEC_SESSION_KEYRING, 0)) != libc::EPERM {
            return 4;
        }
        if err_of(libc::syscall(libc::SYS_io_uring_setup, 0, ptr::null_mut::<u8>())) != libc::EPERM {
            return 5;
        }
        if err_of(libc::syscall(libc::SYS_socket, AF_VSOCK, libc::SOCK_STREAM as libc::c_long, 0 as libc::c_long))
            != libc::EPERM
        {
            return 6;
        }
        // Without the filter: EINVAL (size 0).
        if err_of(libc::syscall(libc::SYS_clone3, ptr::null_mut::<u8>(), 0)) != libc::ENOSYS {
            return 7;
        }
        // Without the filter: EINVAL (CLONE_NEWNS with CLONE_FS).
        let r = raw_clone((libc::CLONE_NEWNS | libc::CLONE_FS | libc::SIGCHLD) as libc::c_long);
        if r == 0 {
            libc::_exit(0);
        }
        if err_of(r) != libc::EPERM {
            return 8;
        }
        let r = raw_clone((libc::CLONE_NEWUSER | libc::SIGCHLD) as libc::c_long);
        if r == 0 {
            libc::_exit(0);
        }
        if err_of(r) != libc::EPERM {
            return 9;
        }
        if libc::syscall(libc::SYS_personality, 0xffff_ffff as libc::c_ulong) == -1 {
            return 10;
        }
        if err_of(libc::syscall(libc::SYS_personality, PER_LINUX32_3GB)) != libc::EPERM {
            return 11;
        }
        // AF_INET with a high word set: the kernel would truncate it to an int and allow it,
        // the filter compares all 64 bits.
        if err_of(libc::syscall(
            libc::SYS_socket,
            0x1_0000_0002u64,
            libc::SOCK_STREAM as libc::c_long,
            0 as libc::c_long,
        )) != libc::EPERM
        {
            return 12;
        }
        #[cfg(target_arch = "x86_64")]
        if err_of(libc::syscall(libc::SYS_getpid | X32_SYSCALL_BIT as libc::c_long)) != libc::EPERM {
            return 13;
        }
    }
    0
}

#[test]
fn default_program_blocks_risky_calls() {
    let prog = default_program().unwrap();
    assert_eq!(in_child(&prog, risky_calls), 0);
}

const HAND_PROFILE: &str = r#"{
    "defaultAction": "SCMP_ACT_ALLOW",
    "syscalls": [
        {"names": ["getppid"], "action": "SCMP_ACT_ERRNO", "errnoRet": 21,
         "args": [{"index": 0, "value": 17293822569102704895, "valueTwo": 1152921504606846994,
                   "op": "SCMP_CMP_MASKED_EQ"}]},
        {"names": ["getuid"], "action": "SCMP_ACT_ERRNO", "errnoRet": 22,
         "args": [{"index": 2, "value": 21474836480, "op": "SCMP_CMP_LT"}]},
        {"names": ["getgid"], "action": "SCMP_ACT_ERRNO", "errnoRet": 23,
         "args": [{"index": 5, "value": 4294967298, "op": "SCMP_CMP_EQ"}]}
    ]
}"#;

/// (syscall, argument index, value, expected errno or 0).
const HAND_CASES: [(libc::c_long, usize, u64, i32); 19] = [
    // mask 0xF000_0000_0000_00FF, expected 0x1000_0000_0000_0012
    (libc::SYS_getppid, 0, 0x1000_0000_0000_0012, 21),
    (libc::SYS_getppid, 0, 0x1FFF_FFFF_FFFF_FF12, 21),
    (libc::SYS_getppid, 0, 0x2000_0000_0000_0012, 0),
    (libc::SYS_getppid, 0, 0x0000_0000_0000_0012, 0),
    (libc::SYS_getppid, 0, 0x1000_0000_0000_0013, 0),
    // arg2 < 0x5_0000_0000
    (libc::SYS_getuid, 2, 0, 22),
    (libc::SYS_getuid, 2, 0x4_FFFF_FFFF, 22),
    (libc::SYS_getuid, 2, 0x0_FFFF_FFFF, 22),
    (libc::SYS_getuid, 2, 0x5_0000_0000, 0),
    (libc::SYS_getuid, 2, 0x5_0000_0001, 0),
    (libc::SYS_getuid, 2, 0x6_0000_0000, 0),
    (libc::SYS_getuid, 2, 0xFFFF_FFFF_0000_0000, 0),
    // arg5 == 0x1_0000_0002
    (libc::SYS_getgid, 5, 0x1_0000_0002, 23),
    (libc::SYS_getgid, 5, 0x0_0000_0002, 0),
    (libc::SYS_getgid, 5, 0x3_0000_0002, 0),
    (libc::SYS_getgid, 5, 0x1_0000_0003, 0),
    (libc::SYS_getgid, 5, 0, 0),
    // Untouched syscalls take the default action.
    (libc::SYS_getpid, 0, 0x1000_0000_0000_0012, 0),
    (libc::SYS_geteuid, 2, 0, 0),
];

fn hand_cases() -> i32 {
    for (i, &(nr, index, value, want)) in HAND_CASES.iter().enumerate() {
        let mut a = [0u64; 6];
        a[index] = value;
        // SAFETY: these syscalls take no pointer arguments and ignore their registers.
        let r = unsafe { libc::syscall(nr, a[0], a[1], a[2], a[3], a[4], a[5]) };
        if err_of(r) != want {
            return i as i32 + 1;
        }
    }
    0
}

#[test]
fn masked_and_lt_compare_both_halves() {
    let env = Env::native().unwrap();
    let rules = Profile::parse(HAND_PROFILE).unwrap().evaluate(&env).unwrap();
    let prog = compile(&rules, env.arch).unwrap();
    // The interpreter agrees with the reference ...
    for &(nr, index, value, want) in &HAND_CASES {
        let mut args = [0u64; 6];
        args[index] = value;
        let ret = interpret(&prog, env.arch.audit_arch(), nr as u32, args).ret;
        assert_eq!(ret, reference(&rules, nr as u32, args), "nr {nr} arg{index}={value:#x}");
        let expect = if want == 0 { libc::SECCOMP_RET_ALLOW } else { libc::SECCOMP_RET_ERRNO | want as u32 };
        assert_eq!(ret, expect, "nr {nr} arg{index}={value:#x}");
    }
    // ... and so does the kernel.
    let failed = in_child(&prog, hand_cases);
    assert_eq!(failed, 0, "case {:?}", HAND_CASES.get(failed.wrapping_sub(1) as usize));
}

const LONG_NR: u32 = 1001;

/// 350 syscalls, every fifth with argument rules, plus one syscall with 150 rules.
fn synthetic(default: Action) -> Ruleset {
    let mut syscalls = BTreeMap::new();
    for nr in (0..700u32).step_by(2) {
        let rules = if nr % 10 == 0 {
            vec![
                Rule { args: vec![ArgCmp { index: 0, op: CmpOp::Eq(u64::from(nr) * 3) }], action: Action::Allow },
                Rule {
                    args: vec![ArgCmp {
                        index: 1,
                        op: CmpOp::MaskedEq { mask: 0xFF00_0000_0000_00FF, value: 0x0100_0000_0000_0001 },
                    }],
                    action: Action::Errno(7),
                },
                Rule { args: vec![ArgCmp { index: 3, op: CmpOp::Lt(0x2_0000_0000) }], action: Action::Errno(9) },
            ]
        } else {
            vec![Rule { args: vec![], action: Action::Allow }]
        };
        syscalls.insert(nr, rules);
    }
    let long = (0..150u64)
        .map(|i| Rule {
            args: vec![ArgCmp { index: (i % 6) as u8, op: CmpOp::Eq(long_value(i)) }],
            action: Action::Errno(100 + i as u16),
        })
        .collect();
    syscalls.insert(LONG_NR, long);
    Ruleset { default, syscalls }
}

fn long_value(i: u64) -> u64 {
    ((i + 1) << 40) | ((i + 1) * 1000)
}

#[test]
fn long_jumps_are_correct() {
    let rules = synthetic(Action::Errno(1));
    for arch in [Arch::X86_64, Arch::Aarch64] {
        let prog = compile(&rules, arch).unwrap();
        assert!(prog.len() > 1000, "{}", prog.len());
        assert!(prog.iter().any(|i| u32::from(i.code) == JA && i.k > 255), "no long trampolines");
        let audit = arch.audit_arch();
        let check = |nr: u32, args: [u64; 6]| {
            assert_eq!(interpret(&prog, audit, nr, args).ret, reference(&rules, nr, args), "nr {nr} args {args:x?}");
        };
        for nr in 0..1100u32 {
            check(nr, [0; 6]);
            check(nr, [u64::from(nr) * 3, 0, 0, 0, 0, 0]);
            check(nr, [u64::from(nr) * 3 + (1 << 32), 0, 0, 0, 0, 0]);
            check(nr, [0, 0x01AB_CDEF_0123_4501, 0, 0x2_0000_0000, 0, 0]);
            check(nr, [0, 0x02AB_CDEF_0123_4501, 0, 0x1_FFFF_FFFF, 0, 0]);
            check(nr, [0, 0, 0, 0x2_0000_0000, 0, 0]);
        }
        for i in 0..150u64 {
            let mut args = [0u64; 6];
            args[(i % 6) as usize] = long_value(i);
            check(LONG_NR, args);
            args[(i % 6) as usize] = long_value(i) ^ (1 << 40);
            check(LONG_NR, args);
        }
        for nr in [0x3FFF_FFFF, 0x4000_0000, 0x4000_0002, 0x7FFF_FFFF, 0xFFFF_FFFE, u32::MAX] {
            check_or_x32(&prog, arch, nr, &rules);
        }
        // Another ABI is refused whatever the number.
        assert_eq!(interpret(&prog, 0x4000_0003, 2, [0; 6]).ret, EPERM_RET);
    }
    // The kernel accepts a program with trampolines and runs the long leaf correctly.
    let prog = compile(&synthetic(Action::Allow), Arch::native().unwrap()).unwrap();
    assert_eq!(in_child(&prog, long_leaf_calls), 0);
}

fn check_or_x32(prog: &[libc::sock_filter], arch: Arch, nr: u32, rules: &Ruleset) {
    let got = interpret(prog, arch.audit_arch(), nr, [0; 6]).ret;
    if arch == Arch::X86_64 && nr & X32_SYSCALL_BIT != 0 {
        assert_eq!(got, EPERM_RET, "x32 nr {nr:#x}");
    } else {
        assert_eq!(got, reference(rules, nr, [0; 6]), "nr {nr:#x}");
    }
}

fn long_leaf_calls() -> i32 {
    for i in 0..150u64 {
        let mut a = [0u64; 6];
        a[(i % 6) as usize] = long_value(i);
        // SAFETY: syscall 1001 does not exist; the filter answers before the kernel looks.
        let r = unsafe { libc::syscall(LONG_NR as libc::c_long, a[0], a[1], a[2], a[3], a[4], a[5]) };
        if err_of(r) != 100 + i as i32 {
            return 1;
        }
    }
    // No rule matches: allowed, and the kernel has no such syscall.
    // SAFETY: as above.
    let r = unsafe { libc::syscall(LONG_NR as libc::c_long, 0, 0, 0, 0, 0, 0) };
    if err_of(r) != libc::ENOSYS {
        return 2;
    }
    0
}

#[test]
fn program_fits() {
    let prog = default_program().unwrap();
    assert!(prog.len() < 1000, "{} instructions", prog.len());
    let audit = Arch::native().unwrap().audit_arch();
    let max = (0..1024u32)
        .chain([0x3FFF_FFFF, 0x4000_0000, 0x4000_0027, 0x7FFF_FFFF, u32::MAX])
        .map(|nr| interpret(&prog, audit, nr, [0; 6]).search_cmps)
        .max()
        .unwrap();
    assert!(max <= 12, "{max} comparisons");
    eprintln!("default program: {} instructions, at most {max} comparisons before a leaf", prog.len());
}

/// Names in the unconditional allow list that x86_64 doesn't have: 32-bit-only calls
/// (`*32`, `*64` file-offset variants, `*_time64`, `socketcall`/`ipc` multiplexers, old
/// signal and wait calls) and `recv`/`send`, which x86_64 never had.
#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
const ABSENT_ON_X86_64: &[&str] = &[
    "_llseek",
    "_newselect",
    "chown32",
    "clock_adjtime64",
    "clock_getres_time64",
    "clock_gettime64",
    "clock_nanosleep_time64",
    "fadvise64_64",
    "fchown32",
    "fcntl64",
    "fstat64",
    "fstatat64",
    "fstatfs64",
    "ftruncate64",
    "futex_time64",
    "getegid32",
    "geteuid32",
    "getgid32",
    "getgroups32",
    "getresgid32",
    "getresuid32",
    "getuid32",
    "io_pgetevents_time64",
    "ipc",
    "lchown32",
    "lstat64",
    "mmap2",
    "mq_timedreceive_time64",
    "mq_timedsend_time64",
    "ppoll_time64",
    "pselect6_time64",
    "recv",
    "recvmmsg_time64",
    "rt_sigtimedwait_time64",
    "sched_rr_get_interval_time64",
    "semtimedop_time64",
    "send",
    "sendfile64",
    "setfsgid32",
    "setfsuid32",
    "setgid32",
    "setgroups32",
    "setregid32",
    "setresgid32",
    "setresuid32",
    "setreuid32",
    "setuid32",
    "sigprocmask",
    "sigreturn",
    "socketcall",
    "stat64",
    "statfs64",
    "timer_gettime64",
    "timer_settime64",
    "timerfd_gettime64",
    "timerfd_settime64",
    "truncate64",
    "ugetrlimit",
    "utimensat_time64",
    "waitpid",
];

#[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
#[test]
fn names_resolve() {
    let profile = Profile::docker_default().unwrap();
    let syscalls = profile.syscalls.as_deref().unwrap();
    let first = &syscalls[0];
    assert!(first.args.as_deref().unwrap_or_default().is_empty() && first.includes.is_none());
    let mut missing: Vec<&str> =
        first.names.iter().map(String::as_str).filter(|n| syscall_number(n).is_none()).collect();
    missing.sort_unstable();
    let mut expected = ABSENT_ON_X86_64.to_vec();
    expected.sort_unstable();
    assert_eq!(missing, expected);
    // Spot checks against the kernel's syscall_64.tbl.
    assert_eq!(syscall_number("read"), Some(0));
    assert_eq!(syscall_number("clone3"), Some(435));
    assert_eq!(syscall_number("io_pgetevents"), Some(333));
    assert_eq!(syscall_number("removexattrat"), Some(466));
    assert_eq!(syscall_number("no_such_call"), None);
}

#[test]
fn unknown_action_or_operator_is_an_error() {
    let env = Env::native().unwrap();
    let eval = |json: &str| Profile::parse(json).unwrap().evaluate(&env);
    let err = eval(r#"{"defaultAction": "SCMP_ACT_KILL"}"#).unwrap_err();
    assert!(matches!(&err, SeccompError::UnsupportedAction(a) if a == "SCMP_ACT_KILL"), "{err}");
    let err =
        eval(r#"{"defaultAction": "SCMP_ACT_ALLOW", "syscalls": [{"names": ["getpid"], "action": "SCMP_ACT_TRACE"}]}"#)
            .unwrap_err();
    assert!(matches!(&err, SeccompError::UnsupportedAction(a) if a == "SCMP_ACT_TRACE"), "{err}");
    let err = eval(
        r#"{"defaultAction": "SCMP_ACT_ALLOW", "syscalls": [{"names": ["getpid"], "action": "SCMP_ACT_ALLOW",
            "args": [{"index": 0, "value": 1, "op": "SCMP_CMP_NE"}]}]}"#,
    )
    .unwrap_err();
    assert!(matches!(&err, SeccompError::UnsupportedOperator(o) if o == "SCMP_CMP_NE"), "{err}");
    assert_eq!(err.to_string(), "unsupported seccomp operator \"SCMP_CMP_NE\"");
    let err = eval(
        r#"{"defaultAction": "SCMP_ACT_ALLOW", "syscalls": [{"names": ["getpid"], "action": "SCMP_ACT_ALLOW",
            "args": [{"index": 6, "value": 1, "op": "SCMP_CMP_EQ"}]}]}"#,
    )
    .unwrap_err();
    assert!(matches!(err, SeccompError::ArgIndex(6)), "{err}");
    let err = eval(r#"{"defaultAction": "SCMP_ACT_ERRNO", "defaultErrnoRet": 5000}"#).unwrap_err();
    assert!(matches!(err, SeccompError::Errno(5000)), "{err}");
    // An entry that doesn't apply here is never looked at.
    let other = if env.arch == Arch::X86_64 { "arm64" } else { "amd64" };
    let json = format!(
        r#"{{"defaultAction": "SCMP_ACT_ALLOW", "syscalls": [{{"names": ["getpid"], "action": "SCMP_ACT_KILL",
            "includes": {{"arches": ["{other}"]}}}}]}}"#
    );
    assert!(eval(&json).unwrap().syscalls.is_empty());
}

fn docker_rules(caps: &[&str], kernel: (u32, u32)) -> Ruleset {
    let env = Env { arch: Arch::native().unwrap(), caps: caps.iter().map(|c| (*c).to_owned()).collect(), kernel };
    Profile::docker_default().unwrap().evaluate(&env).unwrap()
}

fn nr(name: &str) -> u32 {
    syscall_number(name).unwrap()
}

#[test]
fn default_profile_contents() {
    let env = Env::native().unwrap();
    assert!(env.caps.iter().any(|c| c == "CAP_SYS_CHROOT"));
    assert!(env.caps.iter().any(|c| c == "CAP_MKNOD"), "CAP_MKNOD is back with the device filter");
    assert!(!env.caps.iter().any(|c| c == "CAP_SYS_ADMIN"));
    let caps: Vec<&str> = env.caps.iter().map(String::as_str).collect();
    let rules = docker_rules(&caps, (6, 1));
    let allow = vec![Rule { args: vec![], action: Action::Allow }];
    assert_eq!(rules.default, Action::Errno(1));
    assert_eq!(rules.syscalls[&nr("read")], allow);
    assert_eq!(rules.syscalls[&nr("chroot")], allow);
    assert_eq!(rules.syscalls[&nr("ptrace")], allow);
    assert_eq!(rules.syscalls[&nr("clone3")], vec![Rule { args: vec![], action: Action::Errno(38) }]);
    let clone_mask = CmpOp::MaskedEq { mask: 0x7E02_0000, value: 0 };
    assert_eq!(
        rules.syscalls[&nr("clone")],
        vec![Rule { args: vec![ArgCmp { index: 0, op: clone_mask }], action: Action::Allow }]
    );
    // keyctl and io_uring_* aren't named in the profile at all.
    let blocked = [
        libc::SYS_unshare,
        libc::SYS_mount,
        libc::SYS_keyctl,
        libc::SYS_io_uring_setup,
        libc::SYS_bpf,
        libc::SYS_setns,
        libc::SYS_open_by_handle_at,
        libc::SYS_reboot,
    ];
    for b in blocked {
        assert!(!rules.syscalls.contains_key(&(b as u32)), "{b}");
    }
    assert_eq!(rules.syscalls[&nr("socket")].len(), 30);
    // minKernel 4.8 gates ptrace.
    assert!(!docker_rules(&caps, (4, 4)).syscalls.contains_key(&nr("ptrace")));
    // CAP_SYS_ADMIN allows clone and clone3 outright (the include entry comes first).
    let admin = docker_rules(&["CAP_SYS_ADMIN"], (6, 1));
    assert_eq!(admin.syscalls[&nr("clone")], allow);
    assert_eq!(admin.syscalls[&nr("clone3")], allow);
    assert_eq!(admin.syscalls[&nr("mount")], allow);
}

#[test]
fn kernel_versions_parse() {
    assert_eq!(parse_kernel_version("6.18.58.1-microsoft-standard-WSL2"), Some((6, 18)));
    assert_eq!(parse_kernel_version("4.8"), Some((4, 8)));
    assert_eq!(parse_kernel_version("5"), Some((5, 0)));
    assert_eq!(parse_kernel_version("x"), None);
    assert!(kernel_version().is_some_and(|v| v >= (3, 17)));
}

#[test]
fn host_supports_filters() {
    assert!(supported_arch());
    assert!(kernel_supports_filters());
}

#[test]
fn install_rejects_bad_lengths() {
    assert_eq!(install(&[]).unwrap_err().raw_os_error(), Some(libc::EINVAL));
    let big = vec![libc::sock_filter { code: RET_K as u16, jt: 0, jf: 0, k: libc::SECCOMP_RET_ALLOW }; 4097];
    assert_eq!(install(&big).unwrap_err().raw_os_error(), Some(libc::EINVAL));
}
