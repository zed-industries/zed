//! Compile and install the syscall classifier as a classic BPF filter.
//!
//! The architecture check precedes lookup because syscall numbers are ABI-specific.
//! Unclassified numbers, including gaps, return `ENOSYS`.

use std::io;
use std::os::fd::{FromRawFd as _, OwnedFd, RawFd};

use super::{ClassificationPolicy, ClassificationVerdict, Predicate, TABLE};
use crate::sys::cvt;

const SECCOMP_FILTER_FLAG_NEW_LISTENER: libc::c_ulong = 1 << 3;
const SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV: libc::c_ulong = 1 << 5;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
const NOTIFY: u32 = 0x7fc0_0000; // SECCOMP_RET_USER_NOTIF

#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xc000_003e;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xc000_00b7;
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

fn errno(code: i32) -> u32 {
    libc::SECCOMP_RET_ERRNO | (code as u32 & libc::SECCOMP_RET_DATA)
}

fn verdict(value: ClassificationVerdict) -> u32 {
    match value {
        ClassificationVerdict::Unsupervised => ALLOW,
        ClassificationVerdict::Supervised(_) => NOTIFY,
        ClassificationVerdict::Denied(error) => errno(error),
        ClassificationVerdict::Unknown => errno(libc::ENOSYS),
    }
}

fn statement(code: u32, k: u32) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

fn jump(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

// Classic BPF opcodes. The filter is a tiny program over one register (the
// accumulator); each opcode ORs together an instruction class, an operand
// size and an addressing mode.

/// `A = *(u32 *)(seccomp_data + k)`: load a 32-bit field of the syscall.
const LOAD_OPCODE: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
/// `if A == k` jump `jt` instructions forward, else `jf`.
const JUMP_EQUAL_OPCODE: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
/// `if A & k != 0` jump `jt`, else `jf`.
const JUMP_ANY_BITS_OPCODE: u32 = libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K;
/// `A &= k`.
const AND_OPCODE: u32 = libc::BPF_ALU | libc::BPF_AND | libc::BPF_K;
/// Stop and return `k`: the seccomp verdict (allow, errno, notify, kill).
const RETURN_OPCODE: u32 = libc::BPF_RET | libc::BPF_K;

// Field offsets in `struct seccomp_data` (the program's input).
const NR_OFFSET: u32 = 0;
const ARCH_OFFSET: u32 = 4;

/// Offset of the low 32 bits of argument `index` in `seccomp_data` (both
/// supported architectures are little-endian).
fn argument_offset(index: usize) -> u32 {
    16 + 8 * index as u32
}

fn compile_policy(policy: ClassificationPolicy) -> anyhow::Result<Vec<libc::sock_filter>> {
    let condition = match policy {
        ClassificationPolicy::Verdict(value) => {
            return Ok(vec![statement(RETURN_OPCODE, verdict(value))]);
        }
        ClassificationPolicy::Conditional(condition) => condition,
    };
    // Both branches end in a return. A conditional jump has only one byte
    // of reach; reject an oversized branch rather than wrapping the offset.
    let matched = compile_policy(condition.matched)?;
    let otherwise = compile_policy(condition.otherwise)?;
    let mut program = match condition.predicate {
        Predicate::In { arg, mask, values } => {
            let mut program = vec![statement(LOAD_OPCODE, argument_offset(arg))];
            if mask != u32::MAX {
                program.push(statement(AND_OPCODE, mask));
            }
            let count = values.len();
            for (index, value) in values.iter().enumerate() {
                // Jump over the remaining comparisons and `otherwise`.
                let skip = count - index - 1 + otherwise.len();
                program.push(jump(JUMP_EQUAL_OPCODE, *value, skip.try_into()?, 0));
            }
            program.extend(otherwise);
            program.extend(matched);
            return Ok(program);
        }
        Predicate::HasBits { arg, mask } => vec![
            statement(LOAD_OPCODE, argument_offset(arg)),
            jump(JUMP_ANY_BITS_OPCODE, mask, 0, matched.len().try_into()?),
        ],
        Predicate::NonNull { arg } => vec![
            statement(LOAD_OPCODE, argument_offset(arg)),
            jump(JUMP_EQUAL_OPCODE, 0, 0, 2),
            statement(LOAD_OPCODE, argument_offset(arg) + 4),
            jump(JUMP_EQUAL_OPCODE, 0, matched.len().try_into()?, 0),
        ],
    };
    program.extend(matched);
    program.extend(otherwise);
    Ok(program)
}

pub(crate) fn build_filter() -> anyhow::Result<Vec<libc::sock_filter>> {
    let mut program = vec![
        statement(LOAD_OPCODE, ARCH_OFFSET),
        jump(JUMP_EQUAL_OPCODE, AUDIT_ARCH, 1, 0),
        statement(RETURN_OPCODE, SECCOMP_RET_KILL_PROCESS),
        statement(LOAD_OPCODE, NR_OFFSET),
    ];
    #[cfg(target_arch = "x86_64")]
    program.extend([
        jump(JUMP_ANY_BITS_OPCODE, X32_SYSCALL_BIT, 0, 1),
        statement(RETURN_OPCODE, SECCOMP_RET_KILL_PROCESS),
    ]);
    // Keep supervised and argument-dependent calls ahead of the long list
    // of unconditional allows, which Linux can cache by syscall number.
    let mut unconditional = Vec::new();
    for (number, &policy) in TABLE.policies().iter().enumerate() {
        let number = number as u32;
        if let ClassificationPolicy::Verdict(ClassificationVerdict::Unknown) = policy {
            continue;
        }
        if let ClassificationPolicy::Verdict(ClassificationVerdict::Unsupervised) = policy {
            unconditional.push(jump(JUMP_EQUAL_OPCODE, number, 0, 1));
            unconditional.push(statement(RETURN_OPCODE, ALLOW));
            continue;
        }
        // Every compiled branch ends in a return, so the accumulator (the
        // syscall number) is intact on the fall-through path.
        let body = compile_policy(policy)?;
        program.push(jump(JUMP_EQUAL_OPCODE, number, 0, body.len().try_into()?));
        program.extend(body);
    }
    program.extend(unconditional);
    program.push(statement(RETURN_OPCODE, errno(libc::ENOSYS)));
    Ok(program)
}

/// Install `filter` on the calling thread and return the listener fd. Called
/// after `fork`, before `exec`.
pub(crate) fn install(filter: &[libc::sock_filter]) -> io::Result<OwnedFd> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: plain prctl.
    cvt(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })?;
    let install = |flags: libc::c_ulong| {
        // SAFETY: `program` points at `filter`, which outlives the call.
        unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                flags,
                &program as *const libc::sock_fprog,
            )
        }
    };
    // WAIT_KILLABLE_RECV (5.19): once the supervisor has picked up a
    // notification, only a fatal signal can interrupt it. Otherwise a signal
    // (e.g. Go's SIGURG preemption) arriving while we perform a mkdir or
    // rename, or while a prompt is open, makes the target retry it.
    let mut listener =
        install(SECCOMP_FILTER_FLAG_NEW_LISTENER | SECCOMP_FILTER_FLAG_WAIT_KILLABLE_RECV);
    if listener < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
        listener = install(SECCOMP_FILTER_FLAG_NEW_LISTENER);
    }
    if listener < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a freshly returned descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(listener as RawFd) })
}

#[cfg(test)]
mod tests;
