//! Checks on the assembled filter program.

use super::*;

/// The kernel's limit on a classic BPF program's length.
const BPF_MAXINSNS: usize = 4096;

#[test]
fn every_jump_stays_within_the_program() {
    let filter = build_filter();
    assert!(
        filter.len() <= BPF_MAXINSNS,
        "the filter must fit a classic BPF program"
    );
    let last = filter.last().expect("the filter is not empty");
    assert_eq!(
        last.code,
        (libc::BPF_RET | libc::BPF_K) as u16,
        "every path ends in a return"
    );
    for (index, instruction) in filter.iter().enumerate() {
        if instruction.code & 0x07 != libc::BPF_JMP as u16 {
            continue;
        }
        for jump in [instruction.jt, instruction.jf] {
            let target = index + 1 + jump as usize;
            assert!(
                target < filter.len(),
                "instruction {index} jumps to {target}, past the program's {}",
                filter.len()
            );
        }
    }
}

#[test]
fn pidfd_getfd_is_denied_and_not_brokered() {
    assert!(DENIED.iter().any(|&(number, _)| number == SYS_PIDFD_GETFD));
    assert!(brokered_syscall(SYS_PIDFD_GETFD).is_none());
}

#[test]
fn every_listed_syscall_is_before_the_first_unreviewed_one() {
    // Anything from `FIRST_UNREVIEWED_SYSCALL` on is answered with `ENOSYS`
    // by the range check at the top of the program, never by an entry.
    let reviewed = |number: i64| number < i64::from(FIRST_UNREVIEWED_SYSCALL);
    assert!(brokered_entries().all(|&(number, _, _)| reviewed(number)));
    assert!(DENIED.iter().all(|&(number, _)| reviewed(number)));
}
