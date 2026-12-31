use super::*;

// --- A small eBPF interpreter for exactly the opcodes `compile` may emit. ---
//
// It is deliberately stricter than "what the generator happens to do": it models the kernel
// verifier's rules for these instructions (reserved fields zero, no arithmetic on or copies of
// the context pointer, no reads of uninitialised registers, forward in-range jumps only, a
// return value of 0 or 1 for a cgroup device program), and decodes opcodes and registers from
// the eBPF spec rather than from the generator's constants.

/// A register's contents.
#[derive(Debug, Clone, Copy)]
enum Val {
    Uninit,
    /// The `struct bpf_cgroup_dev_ctx *` passed in r1.
    Ctx,
    Scalar(u64),
}

/// `dst_reg` and `src_reg` from the `regs` byte (`dst_reg:4` is the first bitfield).
fn decode_regs(b: u8) -> (usize, usize) {
    if cfg!(target_endian = "little") {
        ((b & 0xf) as usize, (b >> 4) as usize)
    } else {
        ((b >> 4) as usize, (b & 0xf) as usize)
    }
}

fn scalar(r: &[Val; 11], i: usize, pc: usize) -> Result<u64, String> {
    match r[i] {
        Val::Scalar(v) => Ok(v),
        Val::Ctx => Err(format!("pc {pc}: r{i} is the context pointer, not a scalar")),
        Val::Uninit => Err(format!("pc {pc}: r{i} is read uninitialised")),
    }
}

/// Run `prog` on `{ access_type: dev | access << 16, major, minor }`; the program's return value.
fn run(prog: &[Insn], dev: u32, major: u32, minor: u32, access: u32) -> Result<u32, String> {
    let ctx = [dev | (access << 16), major, minor];
    let mut r = [Val::Uninit; 11];
    r[1] = Val::Ctx;
    let mut pc = 0usize;
    let mut steps = 0usize;
    loop {
        if steps >= prog.len() {
            return Err(format!("more steps than the {} instructions", prog.len()));
        }
        steps += 1;
        let Some(&i) = prog.get(pc) else {
            return Err(format!("fell off the end at pc {pc}"));
        };
        let (dst, src) = decode_regs(i.regs);
        if dst > 10 || src > 10 {
            return Err(format!("pc {pc}: bad register in {i:?}"));
        }
        let reserved = |ok: bool| if ok { Ok(()) } else { Err(format!("pc {pc}: reserved fields set in {i:?}")) };
        // A write to r10 (the read-only frame pointer) is refused by the verifier.
        let writable = || if dst == 10 { Err(format!("pc {pc}: write to r10")) } else { Ok(()) };
        let mut jump = false;
        match i.code {
            // BPF_LDX | BPF_MEM | BPF_W
            0x61 => {
                reserved(i.imm == 0)?;
                writable()?;
                if !matches!(r[src], Val::Ctx) {
                    return Err(format!("pc {pc}: load from r{src}, which is not the context"));
                }
                let field = match i.off {
                    0 => ctx[0],
                    4 => ctx[1],
                    8 => ctx[2],
                    off => return Err(format!("pc {pc}: context offset {off}")),
                };
                r[dst] = Val::Scalar(u64::from(field));
            }
            // BPF_ALU | BPF_AND | BPF_K
            0x54 => {
                reserved(src == 0 && i.off == 0)?;
                writable()?;
                let v = scalar(&r, dst, pc)? as u32;
                r[dst] = Val::Scalar(u64::from(v & i.imm as u32));
            }
            // BPF_ALU | BPF_RSH | BPF_K
            0x74 => {
                reserved(src == 0 && i.off == 0)?;
                writable()?;
                if !(0..32).contains(&i.imm) {
                    return Err(format!("pc {pc}: shift by {}", i.imm));
                }
                let v = scalar(&r, dst, pc)? as u32;
                r[dst] = Val::Scalar(u64::from(v >> i.imm));
            }
            // BPF_ALU | BPF_MOV | BPF_K
            0xb4 => {
                reserved(src == 0 && i.off == 0)?;
                writable()?;
                r[dst] = Val::Scalar(u64::from(i.imm as u32));
            }
            // BPF_ALU | BPF_MOV | BPF_X
            0xbc => {
                reserved(i.imm == 0 && i.off == 0)?;
                writable()?;
                let v = scalar(&r, src, pc)? as u32;
                r[dst] = Val::Scalar(u64::from(v));
            }
            // BPF_JMP | BPF_JNE | BPF_K: a 64-bit compare with the sign-extended immediate.
            0x55 => {
                reserved(src == 0)?;
                jump = scalar(&r, dst, pc)? != i.imm as i64 as u64;
            }
            // BPF_JMP | BPF_JNE | BPF_X
            0x5d => {
                reserved(i.imm == 0)?;
                jump = scalar(&r, dst, pc)? != scalar(&r, src, pc)?;
            }
            // BPF_JMP | BPF_EXIT
            0x95 => {
                reserved(dst == 0 && src == 0 && i.off == 0 && i.imm == 0)?;
                return match scalar(&r, 0, pc)? {
                    v @ (0 | 1) => Ok(v as u32),
                    v => Err(format!("pc {pc}: return value {v} is not 0 or 1")),
                };
            }
            code => return Err(format!("pc {pc}: unknown opcode {code:#04x}")),
        }
        if matches!(i.code, 0x55 | 0x5d) {
            if i.off < 0 {
                return Err(format!("pc {pc}: backward jump {}", i.off));
            }
            let target = pc + 1 + i.off as usize;
            if target >= prog.len() {
                return Err(format!("pc {pc}: jump to {target}, past the end"));
            }
            if jump {
                pc = target;
                continue;
            }
        }
        pc += 1;
    }
}

/// What the rules mean, written independently of the program.
fn reference(rules: &[Rule], dev: u32, major: u32, minor: u32, access: u32) -> bool {
    rules.iter().any(|r| {
        let ty = match r.dev {
            DevType::Block => 1,
            DevType::Char => 2,
        };
        ty == dev
            && access & r.access == access
            && r.major.is_none_or(|m| m == major)
            && r.minor.is_none_or(|m| m == minor)
    })
}

const BLK: u32 = 1;
const CHR: u32 = 2;
const R: u32 = 2;
const W: u32 = 4;
const M: u32 = 1;

fn allowed(prog: &[Insn], dev: u32, major: u32, minor: u32, access: u32) -> bool {
    match run(prog, dev, major, minor, access) {
        Ok(v) => v == 1,
        Err(e) => panic!("type {dev} {major}:{minor} access {access}: {e}"),
    }
}

#[test]
fn default_rules_table() {
    let p = default_program().unwrap();
    let allow = [
        (CHR, 1, 3, R | W),
        (CHR, 1, 3, M),
        (CHR, 1, 5, R),
        (CHR, 1, 7, R),
        (CHR, 1, 8, R),
        (CHR, 1, 9, R),
        (CHR, 5, 0, R | W),
        (CHR, 5, 1, R | W),
        (CHR, 5, 2, R | W),
        (CHR, 136, 0, R | W),
        (CHR, 136, 255, R | W),
        (CHR, 10, 200, R | W),
        (CHR, 10, 229, M),
        (BLK, 8, 0, M),
        (CHR, 1, 3, 0),
    ];
    for (dev, major, minor, access) in allow {
        assert!(allowed(&p, dev, major, minor, access), "should allow type {dev} {major}:{minor} access {access}");
    }
    let deny = [
        (BLK, 8, 0, R),
        (BLK, 8, 0, W),
        (BLK, 8, 0, R | M),
        (CHR, 10, 229, R),
        (CHR, 1, 1, R),
        (CHR, 1, 4, R),
        (CHR, 3, 1, R),
        (BLK, 1, 3, R),
        (CHR, 137, 0, R),
        (CHR, 4, 0, W),
        (0, 1, 3, R),
        (3, 1, 3, R),
    ];
    for (dev, major, minor, access) in deny {
        assert!(!allowed(&p, dev, major, minor, access), "should deny type {dev} {major}:{minor} access {access}");
    }
}

fn check_against_reference(rules: &[Rule]) {
    let p = compile(rules).unwrap();
    let majors = [0, 1, 3, 4, 5, 7, 8, 10, 136, 137, 0xfff];
    let minors = [0, 1, 2, 3, 5, 7, 8, 9, 200, 229, 255, 0xf_ffff];
    for dev in [BLK, CHR] {
        for major in majors {
            for minor in minors {
                for access in 0..=7 {
                    assert_eq!(
                        allowed(&p, dev, major, minor, access),
                        reference(rules, dev, major, minor, access),
                        "rules {rules:?}: type {dev} {major}:{minor} access {access}"
                    );
                }
            }
        }
    }
}

#[test]
fn program_matches_a_reference_evaluator() {
    check_against_reference(&DEFAULT_RULES);
    let every_shape = [
        rule(DevType::Block, None, None, ACC_MKNOD),
        rule(DevType::Block, None, None, ACC_READ),
        rule(DevType::Char, None, None, ACC_WRITE),
        rule(DevType::Char, Some(5), None, ACC_READ | ACC_WRITE),
        rule(DevType::Block, None, Some(9), ACC_RWM),
        rule(DevType::Char, Some(1), Some(3), ACC_READ),
        rule(DevType::Block, Some(0xfff), Some(0xf_ffff), ACC_MKNOD | ACC_WRITE),
        rule(DevType::Char, Some(0), Some(0), 0),
    ];
    check_against_reference(&every_shape);
    // Each shape on its own, so one rule can't mask another's mistake.
    for r in every_shape {
        check_against_reference(&[r]);
    }
    check_against_reference(&[]);
    // The empty list denies everything, including access 0.
    let empty = compile(&[]).unwrap();
    assert_eq!(empty.len(), 8);
    assert_eq!(run(&empty, CHR, 1, 3, 0), Ok(0));
}

#[test]
fn default_program_shape() {
    let p = default_program().unwrap();
    assert_eq!(p.len(), 69);
    assert_eq!(p[67], Insn { code: 0xb4, regs: regs(0, 0), off: 0, imm: 0 });
    assert_eq!(p[68], Insn { code: 0x95, regs: 0, off: 0, imm: 0 });
    for (pc, i) in p.iter().enumerate() {
        if matches!(i.code, 0x55 | 0x5d) {
            assert!(i.off > 0, "pc {pc}: jump offset {}", i.off);
            assert!(pc + 1 + (i.off as usize) < p.len(), "pc {pc}: jump past the end");
        }
    }
    // The prologue reads the three context fields at their uapi offsets, from r1.
    assert_eq!(p[0], Insn { code: 0x61, regs: regs(2, 1), off: 0, imm: 0 });
    assert_eq!(p[1], Insn { code: 0x54, regs: regs(2, 0), off: 0, imm: 0xffff });
    assert_eq!(p[2], Insn { code: 0x61, regs: regs(3, 1), off: 0, imm: 0 });
    assert_eq!(p[3], Insn { code: 0x74, regs: regs(3, 0), off: 0, imm: 16 });
    assert_eq!(p[4], Insn { code: 0x61, regs: regs(4, 1), off: 4, imm: 0 });
    assert_eq!(p[5], Insn { code: 0x61, regs: regs(5, 1), off: 8, imm: 0 });
    assert_eq!(size_of::<Insn>(), 8);
    if cfg!(target_endian = "little") {
        assert_eq!(regs(1, 3), 0x31);
    }
}

#[test]
fn compile_rejects_out_of_range_numbers() {
    let cases = [
        rule(DevType::Char, Some(0x1000), None, ACC_RWM),
        rule(DevType::Char, None, Some(0x10_0000), ACC_RWM),
        rule(DevType::Char, Some(u32::MAX), Some(0), ACC_RWM),
        rule(DevType::Char, Some(1), Some(3), 8),
    ];
    for r in cases {
        let e = compile(&[r]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{r:?}: {e}");
    }
    // The limits themselves are fine.
    compile(&[rule(DevType::Char, Some(0xfff), Some(0xf_ffff), ACC_RWM)]).unwrap();
}

fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[test]
fn load_without_privilege_fails_cleanly() {
    if is_root() {
        eprintln!("skipped: running as root");
        return;
    }
    let e = load(&default_program().unwrap()).unwrap_err();
    let s = e.to_string();
    assert!(s.contains("verifier") || s.contains("not permitted"), "{s}");
    assert_eq!(errno(&e), Some(libc::EPERM), "the raw errno is kept: {e:?}");
}

/// The raw errno of an error from this module, looking through the added context.
fn errno(e: &io::Error) -> Option<i32> {
    e.raw_os_error().or_else(|| e.get_ref()?.downcast_ref::<Context>().and_then(|c| errno(&c.source)))
}

#[test]
fn probe_cleans_up_its_scratch_dir() {
    let dir = tempfile::tempdir().unwrap();
    // Unprivileged, the load fails; as root, the attach fails with EBADF (not a cgroup).
    let e = probe(dir.path()).unwrap_err();
    assert!(!e.to_string().is_empty());
    assert!(errno(&e).is_some(), "the raw errno is kept: {e:?}");
    let left: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}
