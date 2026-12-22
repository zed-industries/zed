//! Checks on the assembled filter program.

use super::*;
use crate::syscall_classifier::{SupervisorHandler, classify};

/// The kernel's limit on a classic BPF program's length.
const BPF_MAXINSNS: usize = 4096;

#[test]
fn every_jump_stays_within_the_program() {
    let filter = build_filter().expect("compiling filter");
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
fn explicit_denials_are_distinct_from_unclassified_numbers() {
    let classify_number = |number| classify(number, &[0; 6]);
    assert_eq!(
        classify_number(libc::SYS_pidfd_getfd as i32),
        ClassificationVerdict::Denied(libc::EPERM)
    );
    assert_eq!(
        classify_number(libc::SYS_clone3 as i32),
        ClassificationVerdict::Denied(libc::ENOSYS)
    );
    assert_eq!(classify_number(-1), ClassificationVerdict::Unknown);
    assert_eq!(classify_number(i32::MAX), ClassificationVerdict::Unknown);
}

#[test]
fn filter_and_supervisor_agree() {
    let filter = build_filter().expect("compiling filter");
    for number in 0..=1024 {
        for args in [[0; 6], [u64::MAX; 6], [1 << 32; 6]] {
            assert_eq!(
                evaluate(&filter, number, args),
                verdict(classify(number as i32, &args)),
                "syscall {number}, args {args:?}"
            );
        }
    }
}

#[test]
fn register_checks_still_select_the_verdict() {
    use ClassificationVerdict::{Denied, Supervised, Unsupervised};
    let filter = build_filter().expect("compiling filter");
    let run = |number, first, second, third| {
        let args = [first, second, third, 0, 0, 0];
        let result = classify(number as i32, &args);
        assert_eq!(evaluate(&filter, number, args), verdict(result));
        result
    };
    assert_eq!(
        run(libc::SYS_openat, 0, 0, 0),
        Supervised(SupervisorHandler::OpenAt)
    );
    assert_eq!(
        run(libc::SYS_openat, 0, 0, libc::O_PATH as u64),
        Unsupervised
    );
    assert_eq!(
        run(libc::SYS_utimensat, 0, 0, 0),
        Supervised(SupervisorHandler::UtimensAt)
    );
    assert_eq!(
        run(libc::SYS_utimensat, 0, 1 << 32, 0),
        Supervised(SupervisorHandler::UtimensAt)
    );
    for number in [libc::SYS_clone, libc::SYS_unshare] {
        assert_eq!(run(number, 0, 0, 0), Unsupervised);
        assert_eq!(
            run(number, libc::CLONE_NEWUSER as u64, 0, 0),
            Denied(libc::EPERM)
        );
    }
    let unix = libc::AF_UNIX as u64;
    let datagram = (libc::SOCK_DGRAM | libc::SOCK_CLOEXEC) as u64;
    for number in [libc::SYS_socket, libc::SYS_socketpair] {
        assert_eq!(run(number, unix, libc::SOCK_STREAM as u64, 0), Unsupervised);
        assert_eq!(run(number, unix, datagram, 0), Denied(libc::EPERM));
    }
}

// Interpret the emitted classic BPF without installing a filter on the test runner.
fn evaluate(filter: &[libc::sock_filter], number: i64, args: [u64; 6]) -> u32 {
    let mut accumulator = 0;
    let mut instructions = filter.iter();
    while let Some(instruction) = instructions.next() {
        let operand = instruction.k;
        match u32::from(instruction.code) {
            LOAD_OPCODE => {
                accumulator = match operand {
                    ARCH_OFFSET => AUDIT_ARCH,
                    NR_OFFSET => number as u32,
                    16..=60 => {
                        let offset = operand - 16;
                        (args[(offset / 8) as usize] >> (8 * (offset % 8))) as u32
                    }
                    _ => panic!("unexpected load at {operand}"),
                };
            }
            AND_OPCODE => accumulator &= operand,
            opcode @ (JUMP_EQUAL_OPCODE | JUMP_ANY_BITS_OPCODE) => {
                let matched = if opcode == JUMP_EQUAL_OPCODE {
                    accumulator == operand
                } else {
                    accumulator & operand != 0
                };
                let skip = if matched {
                    instruction.jt
                } else {
                    instruction.jf
                };
                for _ in 0..skip {
                    instructions.next().expect("jump past end of filter");
                }
            }
            RETURN_OPCODE => return operand,
            opcode => panic!("unexpected opcode {opcode}"),
        }
    }
    panic!("filter didn't return a verdict");
}
