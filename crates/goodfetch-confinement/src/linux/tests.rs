use std::collections::BTreeMap;

use goodfetch_protocol::plugin::NetworkLevel;
use rstest::rstest;
use seccompiler::{BpfProgram, SeccompAction, SeccompFilter, SeccompRule, TargetArch};

use super::{condition, number, programs};
use crate::seccomp::{self, Call, Rule, Verdict};

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_ALU_AND_K: u16 = 0x54;
const BPF_JMP_JA: u16 = 0x05;
const BPF_JMP_JEQ_K: u16 = 0x15;
const BPF_JMP_JGT_K: u16 = 0x25;
const BPF_JMP_JGE_K: u16 = 0x35;
const BPF_RET_K: u16 = 0x06;

const AUDIT_ARCH_X86_64: u32 = 0x003e | 0x8000_0000 | 0x4000_0000;
const AUDIT_ARCH_AARCH64: u32 = 0x00b7 | 0x8000_0000 | 0x4000_0000;
const AUDIT_ARCH_I386: u32 = 0x0003 | 0x4000_0000;
const AUDIT_ARCH_ARM: u32 = 0x0028 | 0x4000_0000;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;
const SYS_PRLIMIT64_AARCH64: i64 = 261;

/// Encodes `struct seccomp_data` in little-endian layout (64 bytes).
fn seccomp_data_bytes(nr: u32, arch: u32, args: [u64; 6]) -> [u8; 64] {
    let mut data = [0_u8; 64];
    data[0..4].copy_from_slice(&nr.to_le_bytes());
    data[4..8].copy_from_slice(&arch.to_le_bytes());
    for (index, arg) in args.into_iter().enumerate() {
        let start = 16 + index * 8;
        data[start..start + 8].copy_from_slice(&arg.to_le_bytes());
    }
    data
}

/// Evaluates one compiled cBPF program emitted by `seccompiler` against a
/// synthetic `seccomp_data` buffer, returning its raw `SECCOMP_RET_*` verdict.
fn eval_bpf(program: &BpfProgram, data: &[u8; 64]) -> u32 {
    let mut acc = 0_u32;
    let mut pc = 0_usize;
    while pc < program.len() {
        let insn = &program[pc];
        pc += 1;
        match insn.code {
            BPF_LD_W_ABS => {
                let offset = usize::try_from(insn.k).expect("offset fits usize");
                let bytes: [u8; 4] = data[offset..offset + 4]
                    .try_into()
                    .expect("4-byte aligned word inside seccomp_data");
                acc = u32::from_le_bytes(bytes);
            }
            BPF_ALU_AND_K => acc &= insn.k,
            BPF_JMP_JA => pc += usize::try_from(insn.k).expect("jump offset fits usize"),
            BPF_JMP_JEQ_K => pc += usize::from(if acc == insn.k { insn.jt } else { insn.jf }),
            BPF_JMP_JGT_K => pc += usize::from(if acc > insn.k { insn.jt } else { insn.jf }),
            BPF_JMP_JGE_K => pc += usize::from(if acc >= insn.k { insn.jt } else { insn.jf }),
            BPF_RET_K => return insn.k,
            other => panic!("unexpected BPF opcode {other:#x} at pc {}", pc - 1),
        }
    }
    panic!("BPF program fell off the end without returning");
}

/// Evaluates a stacked list of seccomp filters using Linux's precedence rule:
/// `SECCOMP_RET_KILL_PROCESS` (`0x8000_0000`, `i32::MIN`) beats every other
/// action, then lower action values win (`KILL_THREAD` < `TRAP` < `ERRNO` <
/// `ALLOW`), and on ties the newest filter wins.
fn eval_stack(stack: &[BpfProgram], data: &[u8; 64]) -> u32 {
    let mut winning = u32::from(SeccompAction::Allow);
    for program in stack {
        let result = eval_bpf(program, data);
        let result_rank = (result & libc::SECCOMP_RET_ACTION_FULL).cast_signed();
        let winning_rank = (winning & libc::SECCOMP_RET_ACTION_FULL).cast_signed();
        if result_rank <= winning_rank {
            winning = result;
        }
    }
    winning
}

fn host_audit_arch() -> u32 {
    match std::env::consts::ARCH {
        "x86_64" => AUDIT_ARCH_X86_64,
        "aarch64" => AUDIT_ARCH_AARCH64,
        other => panic!("unexpected Linux test arch `{other}`"),
    }
}

#[rstest]
#[case::own_process_zero(0_u64, u32::from(SeccompAction::Allow))]
#[case::pid_one(1_u64, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::other_process_pid(12345_u64, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::u32_max_negative_pid(u64::from(u32::MAX), u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::upper_32_bit_only(1_u64 << 32, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::upper_32_bit_with_target_pid((1_u64 << 32) | 0x3039, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::sign_bit_only(1_u64 << 63, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::sign_extended_upper_with_zero_low(0xffff_ffff_0000_0000_u64, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::sign_extended_negative_one(u64::MAX, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
fn compiled_bpf_enforces_64bit_zero_pid_for_prlimit64(#[case] pid_arg: u64, #[case] expected: u32) {
    let nr = u32::try_from(number(Call::Prlimit64).expect("Linux has prlimit64")).unwrap();
    let data = seccomp_data_bytes(nr, host_audit_arch(), [pid_arg, 0, 0, 0, 0, 0]);

    for level in [
        NetworkLevel::None,
        NetworkLevel::ProxyTcp,
        NetworkLevel::Direct,
    ] {
        let stack = programs(&seccomp::rules(level)).unwrap();
        assert_eq!(
            eval_stack(&stack, &data),
            expected,
            "{level:?} with prlimit64 arg0={pid_arg:#018x}"
        );
    }
}

#[test]
fn compiled_bpf_rejects_compat_arch_and_x32_syscall_numbers_for_prlimit64() {
    let stack = programs(&seccomp::rules(NetworkLevel::None)).unwrap();
    let nr = u32::try_from(number(Call::Prlimit64).expect("Linux has prlimit64")).unwrap();
    let eperm = u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs()));

    // A compat 32-bit audit architecture is killed by seccompiler's arch prologue.
    let compat_arch = if cfg!(target_arch = "x86_64") {
        AUDIT_ARCH_I386
    } else {
        AUDIT_ARCH_ARM
    };
    let compat_data = seccomp_data_bytes(nr, compat_arch, [0, 0, 0, 0, 0, 0]);
    assert_eq!(
        eval_stack(&stack, &compat_data),
        libc::SECCOMP_RET_KILL_PROCESS
    );

    // On x86_64, x32 syscalls set bit 30 in `nr` under AUDIT_ARCH_X86_64 and
    // must never match the native `prlimit64` allow rule.
    if cfg!(target_arch = "x86_64") {
        let x32_data = seccomp_data_bytes(nr | X32_SYSCALL_BIT, AUDIT_ARCH_X86_64, [0; 6]);
        assert_eq!(eval_stack(&stack, &x32_data), eperm);
    }
}

fn prlimit64_stack_for_arch(
    rules: &[Rule],
    arch: TargetArch,
    sys_prlimit64: i64,
) -> Vec<BpfProgram> {
    let eperm = SeccompAction::Errno(libc::EPERM.unsigned_abs());
    let filters = [
        (Verdict::Refuse, eperm.clone(), SeccompAction::Allow),
        (Verdict::Allow, SeccompAction::Allow, eperm),
    ];
    let mut stack = Vec::new();
    for (verdict, on_match, otherwise) in filters {
        let mut chain: Option<Vec<SeccompRule>> = None;
        for rule in rules
            .iter()
            .filter(|rule| rule.call == Call::Prlimit64 && rule.verdict == verdict)
        {
            match (rule.when, &mut chain) {
                (None, _) => chain = Some(Vec::new()),
                (Some(_), Some(existing)) if existing.is_empty() => {}
                (Some(when), Some(existing)) => {
                    existing.push(SeccompRule::new(vec![condition(when).unwrap()]).unwrap());
                }
                (Some(when), None) => {
                    chain = Some(vec![
                        SeccompRule::new(vec![condition(when).unwrap()]).unwrap(),
                    ]);
                }
            }
        }
        let Some(chain) = chain else {
            continue;
        };
        let filter = SeccompFilter::new(
            BTreeMap::from([(sys_prlimit64, chain)]),
            otherwise,
            on_match,
            arch,
        )
        .unwrap();
        stack.push(BpfProgram::try_from(filter).unwrap());
    }
    stack
}

#[rstest]
#[case::own_process_zero(0_u64, u32::from(SeccompAction::Allow))]
#[case::other_process_pid(42_u64, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::upper_32_bit_only(1_u64 << 32, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::upper_32_bit_with_target_pid((1_u64 << 32) | 0x002a, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
#[case::sign_extended_negative_one(u64::MAX, u32::from(SeccompAction::Errno(libc::EPERM.unsigned_abs())))]
fn aarch64_prlimit64_rules_enforce_64bit_zero_and_kill_compat_arm(
    #[case] pid_arg: u64,
    #[case] expected: u32,
) {
    let stack = prlimit64_stack_for_arch(
        &seccomp::rules(NetworkLevel::None),
        TargetArch::aarch64,
        SYS_PRLIMIT64_AARCH64,
    );

    let nr = u32::try_from(SYS_PRLIMIT64_AARCH64).unwrap();
    let aarch64_data = seccomp_data_bytes(nr, AUDIT_ARCH_AARCH64, [pid_arg, 0, 0, 0, 0, 0]);
    assert_eq!(eval_stack(&stack, &aarch64_data), expected);

    let compat_arm_data = seccomp_data_bytes(nr, AUDIT_ARCH_ARM, [0; 6]);
    assert_eq!(
        eval_stack(&stack, &compat_arm_data),
        libc::SECCOMP_RET_KILL_PROCESS
    );
}
