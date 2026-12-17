//! # Classification of syscalls
//!
//! This module is responsible for classifying incoming syscalls into groups,
//! depending on the risk they present to the sandbox.
//!
//! This module, in effect, functions as a glorified
//! `HashMap<(SyscallNumber, Arguments), ClassificationVerdict>`, where
//! [`ClassificationVerdict`] is an enum that maps roughly 1-to-1 to the
//! possible results of the seccomp BPF filter.
//!
//! ## `ClassificationVerdict` and `ClassificationPolicy`
//!
//! These verdicts are:
//! - [`ClassificationVerdict::Supervised`] - The kernel notifies the supervisor
//!   process, which dynamically checks the syscall against the sandbox policy.
//! - [`ClassificationVerdict::Unsupervised`] - The syscall is allowed to run normally.
//! - [`ClassificationVerdict::Denied`] - We've explicitly decided to refuse this
//!   invocation. The kernel returns the specified error without notifying the supervisor.
//! - [`ClassificationVerdict::Unknown`] - This syscall hasn't been explicitly
//!   categorized. To fail closed, we also deny these syscalls, with `ENOSYS`.
//!
//! Note that **the arguments to a syscall may influence the classification**.
//! For example, `open(path, O_RDWR)` needs to be `Supervised`, but
//! `open(path, O_PATH)` can be `Unsupervised` because it doesn't grant access
//! to the file's contents.
//!
//! This is the purpose of the [`ClassificationPolicy`] type. There are two
//! kinds of policies:
//! - [`ClassificationPolicy::Verdict`] - Unconditionally produce the given verdict.
//! - [`ClassificationPolicy::Conditional`] - Use a [`Predicate`] to choose
//!   between two policies. Predicates are small programs that can be compiled
//!   to BPF. Unlike the supervisor, which runs arbitrary userspace code,
//!   seccomp BPF programs are extremely limited and cannot, for example,
//!   dereference a pointer.
//!
//! ## Justifying a classification
//!
//! When constructing [`TABLE`], the APIs for adding entries take a
//! `justification: &str`. We check at compile time that it isn't empty, but
//! don't use it at runtime. Its purpose is to put pressure on the developer
//! to document *why* they believe a syscall belongs in a particular bucket.
//! Only group syscalls if the same justification covers every member.
//!
//! ### Justifying a `Denied`
//!
//! Some syscalls are inherently dangerous and should always be denied. While
//! the supervisor *could* intercept these syscalls and simply always deny them,
//! this adds unnecessary overhead. Instead, we deny them directly in the
//! seccomp filter and avoid user notifications altogether.
//!
//! For example, `ptrace` allows a debugger to inspect and modify another
//! process's state. The sandbox doesn't grant that authority, so there's no
//! policy decision to make at runtime. We always return `EPERM`.
//!
//! ### Justifying an `Unsupervised`
//!
//! There are three broad reasons why a syscall may be allowed to run unsupervised:
//!
//! #### A. It relies on a previously obtained resource
//!
//! Some syscalls perform potentially forbidden operations, but need a
//! prerequisite that the caller would not have been able to obtain without
//! permission. A good example of this is `read`.
//!
//! `read` allows reading from any regular file for which you have a readable
//! file descriptor. Naively, this could read a file that the sandbox blocks
//! read access to. However, the sandbox assumes that it only grants readable
//! descriptors for files the caller is allowed to read. The kernel checks
//! that the descriptor is readable, so having it acts as "proof of permission"
//! for that operation. The supervisor doesn't need to be involved again.
//!
//! #### B. It doesn't access a protected resource
//!
//! Some syscalls simply don't have the ability to access resources that the
//! sandbox cares about. For example, `getpid` returns the caller's process ID.
//! It never performs file or network I/O, connects to sockets, or reads
//! environment variables. Since it cannot access a protected resource, it
//! can run unsupervised.
//!
//! #### C. An existing kernel feature isolates the resource
//!
//! For example, `msgget` can look up a System V message queue by key.
//! The helper creates a private IPC namespace for each execution, so the
//! kernel looks up the key in that namespace, not in the host's. Even if a
//! host queue has the same key, the caller won't obtain that queue.
//!
//! This justification depends on a specific isolation guarantee that must
//! hold throughout the execution. "The kernel would probably reject it"
//! isn't a justification.
//!
//! ### Justifying a `Supervised`
//!
//! A syscall needs supervision when:
//! - It has the potential to access resources that the sandbox protects
//!   (i.e. it should sometimes be denied).
//! - It has the potential to access resources that the sandbox grants access
//!   to (i.e. it should sometimes be allowed).
//! - Seccomp BPF is insufficient to determine whether a particular invocation is safe.
//!
//! For example, `open` meets these criteria:
//! - `open("/secret", O_RDONLY)` could issue a readable descriptor for a
//!   file the caller isn't allowed to read.
//! - The same call with a different path might be explicitly permitted.
//! - Seccomp BPF can't dereference the first argument (the path), so it
//!   can't inspect the path to decide whether to allow or deny the operation.
//!
//! ## What invariants does the sandbox try to uphold?
//!
//! The `read` example relies on one such invariant: the sandbox must not
//! issue a new readable file descriptor for a file the policy denies read
//! access to. Changing the policy doesn't revoke previously granted access.
//!
//! See `crates/sandbox_linux/REFERENCE.md` for the sandbox guarantees and
//! [`crate::SandboxPolicy`] for the policy API.

pub(crate) mod seccomp;

use ClassificationPolicy::Verdict;
use ClassificationVerdict::{Denied, Supervised, Unknown, Unsupervised};
use table::Table;

/// Whether a particular invocation needs a supervisor decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClassificationVerdict {
    Supervised(SupervisorHandler),
    Unsupervised,
    Denied(i32),
    Unknown,
}

pub(crate) fn classify(number: i32, args: &[u64; 6]) -> ClassificationVerdict {
    policy_for_syscall(number).evaluate(args)
}

fn policy_for_syscall(number: i32) -> ClassificationPolicy {
    TABLE
        .policies()
        .get(number as usize)
        .copied()
        .unwrap_or(Verdict(Unknown))
}

#[derive(Clone, Copy)]
enum ClassificationPolicy {
    Verdict(ClassificationVerdict),
    Conditional(&'static Conditional),
}

struct Conditional {
    predicate: Predicate,
    matched: ClassificationPolicy,
    otherwise: ClassificationPolicy,
}

/// Only register values are available to the filter. Flags and socket
/// arguments use the low word; a pointer check needs both words.
#[derive(Clone, Copy)]
enum Predicate {
    In {
        arg: usize,
        mask: u32,
        values: &'static [u32],
    },
    HasBits {
        arg: usize,
        mask: u32,
    },
    NonNull {
        arg: usize,
    },
}

impl ClassificationPolicy {
    fn evaluate(self, args: &[u64; 6]) -> ClassificationVerdict {
        match self {
            Verdict(verdict) => verdict,
            ClassificationPolicy::Conditional(condition) => {
                let matches = match condition.predicate {
                    Predicate::In { arg, mask, values } => {
                        values.contains(&(args[arg] as u32 & mask))
                    }
                    Predicate::HasBits { arg, mask } => args[arg] as u32 & mask != 0,
                    Predicate::NonNull { arg } => args[arg] != 0,
                };
                if matches {
                    condition.matched.evaluate(args)
                } else {
                    condition.otherwise.evaluate(args)
                }
            }
        }
    }
}

/// [`Table`] has its own module to keep its storage and raw insertion private.
/// Conditional policies are supplied at construction. After that, callers
/// can only add entries via `unsupervised`, `supervised` or `denied`, so
/// each declaration names its verdict and must supply a justification.
mod table {
    use super::{
        ClassificationPolicy, Conditional, Denied, Supervised, SupervisorHandler, Unknown,
        Unsupervised, Verdict,
    };

    // Storage capacity, not a policy boundary. Out-of-bounds declarations fail
    // at compile time; holes and out-of-bounds queries are both unclassified.
    const CAPACITY: usize = 512;

    pub(super) struct Table {
        entries: [ClassificationPolicy; CAPACITY],
    }

    impl Table {
        pub(super) const fn with_conditionals(
            mut calls: &[(i64, &'static Conditional, &str)],
        ) -> Self {
            let mut table = Self {
                entries: [Verdict(Unknown); CAPACITY],
            };
            while let [(number, conditional, justification), rest @ ..] = calls {
                table.insert(
                    *number,
                    ClassificationPolicy::Conditional(conditional),
                    justification,
                );
                calls = rest;
            }
            table
        }

        pub(super) fn policies(&self) -> &[ClassificationPolicy] {
            &self.entries
        }

        const fn insert(&mut self, number: i64, policy: ClassificationPolicy, justification: &str) {
            assert!(
                !justification.trim_ascii().is_empty(),
                "missing syscall justification"
            );
            let slot = &mut self.entries[number as usize];
            assert!(
                matches!(slot, Verdict(Unknown)),
                "duplicate syscall classification"
            );
            *slot = policy;
        }

        pub(super) const fn unsupervised(&mut self, justification: &str, mut numbers: &[i64]) {
            while let [number, rest @ ..] = numbers {
                self.insert(*number, Verdict(Unsupervised), justification);
                numbers = rest;
            }
        }

        pub(super) const fn supervised(
            &mut self,
            justification: &str,
            mut calls: &[(i64, SupervisorHandler)],
        ) {
            while let [(number, handler), rest @ ..] = calls {
                self.insert(*number, Verdict(Supervised(*handler)), justification);
                calls = rest;
            }
        }

        pub(super) const fn denied(
            &mut self,
            justification: &str,
            error: i32,
            mut numbers: &[i64],
        ) {
            while let [number, rest @ ..] = numbers {
                self.insert(*number, Verdict(Denied(error)), justification);
                numbers = rest;
            }
        }
    }
}

// Syscalls added after the per-arch tables were unified share one number.
const SYS_PIDFD_OPEN: i64 = 434;
const SYS_CLONE3: i64 = 435;
const SYS_OPENAT2: i64 = 437;
const SYS_PIDFD_GETFD: i64 = 438;
const SYS_FACCESSAT2: i64 = 439;
const SYS_PROCESS_MADVISE: i64 = 440;
const SYS_FCHMODAT2: i64 = 452;

/// The syscalls the supervisor handles. Other path mutations rely on the
/// read-only mounts. TODO: supervise every write-capable path syscall.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupervisorHandler {
    OpenAt,
    #[cfg(target_arch = "x86_64")]
    Open,
    #[cfg(target_arch = "x86_64")]
    Creat,
    MkdirAt,
    #[cfg(target_arch = "x86_64")]
    Mkdir,
    UnlinkAt,
    #[cfg(target_arch = "x86_64")]
    Unlink,
    #[cfg(target_arch = "x86_64")]
    Rmdir,
    #[cfg(target_arch = "x86_64")]
    RenameAt,
    RenameAt2,
    #[cfg(target_arch = "x86_64")]
    Rename,
    LinkAt,
    #[cfg(target_arch = "x86_64")]
    Link,
    SymlinkAt,
    #[cfg(target_arch = "x86_64")]
    Symlink,
    FchmodAt,
    #[cfg(target_arch = "x86_64")]
    Chmod,
    Truncate,
    FaccessAt,
    FaccessAt2,
    #[cfg(target_arch = "x86_64")]
    Access,
    UtimensAt,
    #[cfg(target_arch = "x86_64")]
    Utime,
    #[cfg(target_arch = "x86_64")]
    Utimes,
    #[cfg(target_arch = "x86_64")]
    FutimesAt,
    Kill,
    Tkill,
    Tgkill,
    RtSigqueueinfo,
    RtTgsigqueueinfo,
    PidfdOpen,
    Prlimit64,
    SchedSetaffinity,
    SchedSetscheduler,
    SchedSetparam,
    SchedSetattr,
    Setpriority,
    IoprioSet,
    Connect,
    Bind,
    SendTo,
    SendMsg,
    SendMmsg,
}

const fn opens_contents(arg: usize, handler: SupervisorHandler) -> Conditional {
    Conditional {
        predicate: Predicate::HasBits {
            arg,
            mask: libc::O_PATH as u32,
        },
        matched: Verdict(Unsupervised),
        otherwise: Verdict(Supervised(handler)),
    }
}

const fn checks_access(arg: usize, handler: SupervisorHandler) -> Conditional {
    Conditional {
        predicate: Predicate::HasBits {
            arg,
            mask: (libc::R_OK | libc::W_OK) as u32,
        },
        matched: Verdict(Supervised(handler)),
        otherwise: Verdict(Unsupervised),
    }
}

const UNIX_ONLY: Conditional = Conditional {
    predicate: Predicate::In {
        arg: 0,
        mask: u32::MAX,
        values: &[libc::AF_UNIX as u32],
    },
    // Stream and seqpacket Unix sockets reach a path through supervised
    // connect. Datagram destinations would require inspecting each send.
    matched: ClassificationPolicy::Conditional(&Conditional {
        predicate: Predicate::In {
            arg: 1,
            mask: 0xf, // Socket type without SOCK_NONBLOCK / SOCK_CLOEXEC.
            values: &[libc::SOCK_DGRAM as u32],
        },
        matched: Verdict(Denied(libc::EPERM)),
        otherwise: Verdict(Unsupervised),
    }),
    otherwise: Verdict(Denied(libc::EPERM)),
};

const SOCKET: Conditional = Conditional {
    // Ping sockets: every address is local in the sandbox, so every ping
    // would get an answer.
    predicate: Predicate::In {
        arg: 2,
        mask: u32::MAX,
        values: &[libc::IPPROTO_ICMP as u32, libc::IPPROTO_ICMPV6 as u32],
    },
    matched: Verdict(Denied(libc::EACCES)),
    otherwise: ClassificationPolicy::Conditional(&Conditional {
        predicate: Predicate::In {
            arg: 0,
            mask: u32::MAX,
            values: &[
                libc::AF_INET as u32,
                libc::AF_INET6 as u32,
                libc::AF_NETLINK as u32,
            ],
        },
        matched: Verdict(Unsupervised),
        otherwise: ClassificationPolicy::Conditional(&UNIX_ONLY),
    }),
};

static TABLE: Table = {
    use SupervisorHandler::*;
    let open_reason = "Opening file contents requires a path decision; O_PATH grants no contents.";
    let access_reason = "Read and write probes require the same permissions as opens.";
    const SEND_TO: Conditional = Conditional {
        predicate: Predicate::NonNull { arg: 4 },
        matched: Verdict(Supervised(SendTo)),
        otherwise: Verdict(Unsupervised),
    };
    // The pre-exec child must send the listener before anyone can receive
    // notifications. This receive-only flag marks that send. Skipping a
    // listener hint never bypasses the relay's actual flow decision.
    const SEND_MSG: Conditional = Conditional {
        predicate: Predicate::HasBits {
            arg: 2,
            mask: libc::MSG_CMSG_CLOEXEC as u32,
        },
        matched: Verdict(Unsupervised),
        otherwise: Verdict(Supervised(SendMsg)),
    };
    const NEW_USER_NAMESPACE: Conditional = Conditional {
        predicate: Predicate::HasBits {
            arg: 0,
            mask: libc::CLONE_NEWUSER as u32,
        },
        matched: Verdict(Denied(libc::EPERM)),
        otherwise: Verdict(Unsupervised),
    };
    let namespace_reason =
        "The helper's mount restrictions require prohibiting nested user namespaces.";
    let mut table = Table::with_conditionals(&[
        (libc::SYS_openat, &opens_contents(2, OpenAt), open_reason),
        (
            libc::SYS_sendmsg,
            &SEND_MSG,
            "Prepare UDP listeners except during listener handoff.",
        ),
        #[cfg(target_arch = "x86_64")]
        (libc::SYS_open, &opens_contents(1, Open), open_reason),
        (
            libc::SYS_faccessat,
            &checks_access(2, FaccessAt),
            access_reason,
        ),
        (SYS_FACCESSAT2, &checks_access(2, FaccessAt2), access_reason),
        #[cfg(target_arch = "x86_64")]
        (libc::SYS_access, &checks_access(1, Access), access_reason),
        (
            libc::SYS_sendto,
            &SEND_TO,
            "Explicit datagram destinations may need a UDP listener before delivery.",
        ),
        (
            libc::SYS_socket,
            &SOCKET,
            "Restrict socket creation to namespace-local traffic and types with supervised destinations.",
        ),
        (
            libc::SYS_socketpair,
            &UNIX_ONLY,
            "Local pairs must obey the same Unix socket type restrictions as socket.",
        ),
        (libc::SYS_unshare, &NEW_USER_NAMESPACE, namespace_reason),
        (libc::SYS_clone, &NEW_USER_NAMESPACE, namespace_reason),
    ]);
    table.supervised(
        "Changing a file or directory entry requires write permission on the affected paths.",
        &[
            (libc::SYS_mkdirat, MkdirAt),
            (libc::SYS_unlinkat, UnlinkAt),
            (libc::SYS_renameat2, RenameAt2),
            (libc::SYS_linkat, LinkAt),
            (libc::SYS_symlinkat, SymlinkAt),
            (libc::SYS_fchmodat, FchmodAt),
            (libc::SYS_utimensat, UtimensAt),
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_utime, Utime),
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_utimes, Utimes),
            #[cfg(target_arch = "x86_64")]
            (libc::SYS_futimesat, FutimesAt),
            (libc::SYS_truncate, Truncate),
        ],
    );
    table.supervised(
        "The supervisor checks that the targeted process belongs to this execution.",
        &[
            (libc::SYS_kill, Kill),
            (libc::SYS_tkill, Tkill),
            (libc::SYS_tgkill, Tgkill),
            (libc::SYS_rt_sigqueueinfo, RtSigqueueinfo),
            (libc::SYS_rt_tgsigqueueinfo, RtTgsigqueueinfo),
            (SYS_PIDFD_OPEN, PidfdOpen),
            (libc::SYS_prlimit64, Prlimit64),
            (libc::SYS_sched_setaffinity, SchedSetaffinity),
            (libc::SYS_sched_setscheduler, SchedSetscheduler),
            (libc::SYS_sched_setparam, SchedSetparam),
            (libc::SYS_sched_setattr, SchedSetattr),
            (libc::SYS_setpriority, Setpriority),
            (libc::SYS_ioprio_set, IoprioSet),
        ],
    );
    table.supervised(
        "The destination or local socket path needs a policy decision.",
        &[(libc::SYS_connect, Connect), (libc::SYS_bind, Bind)],
    );
    #[cfg(target_arch = "x86_64")]
    table.supervised(
        "Legacy path mutations need the same write checks as their *at counterparts.",
        &[
            (libc::SYS_creat, Creat),
            (libc::SYS_mkdir, Mkdir),
            (libc::SYS_unlink, Unlink),
            (libc::SYS_rmdir, Rmdir),
            (libc::SYS_renameat, RenameAt),
            (libc::SYS_rename, Rename),
            (libc::SYS_link, Link),
            (libc::SYS_symlink, Symlink),
            (libc::SYS_chmod, Chmod),
        ],
    );

    // Numbers not exposed by libc on all supported targets come from Linux 6.12.
    table.unsupervised(
        "The kernel enforces the access mode of the previously granted descriptor.",
        &[
            libc::SYS_read,
            libc::SYS_write,
            libc::SYS_readv,
            libc::SYS_writev,
            libc::SYS_pread64,
            libc::SYS_pwrite64,
            libc::SYS_preadv,
            libc::SYS_pwritev,
            libc::SYS_preadv2,
            libc::SYS_pwritev2,
            libc::SYS_lseek,
            libc::SYS_ftruncate,
            libc::SYS_fallocate,
        ],
    );
    table.unsupervised(
        "Flushes or schedules existing I/O without opening a file or granting access to contents.",
        &[
            libc::SYS_fsync,
            libc::SYS_fdatasync,
            libc::SYS_sync_file_range,
            libc::SYS_syncfs,
            libc::SYS_sync,
            libc::SYS_readahead,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_fadvise64,
            #[cfg(target_arch = "aarch64")]
            223, // fadvise64
        ],
    );
    table.unsupervised(
        "Transfers use existing endpoints rather than opening paths.",
        &[
            libc::SYS_copy_file_range,
            libc::SYS_splice,
            libc::SYS_tee,
            libc::SYS_vmsplice,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_sendfile,
            #[cfg(target_arch = "aarch64")]
            71, // sendfile
        ],
    );
    table.unsupervised(
        "Native asynchronous I/O submits work on existing file descriptors.",
        &[
            libc::SYS_io_setup,
            libc::SYS_io_destroy,
            libc::SYS_io_submit,
            libc::SYS_io_cancel,
            libc::SYS_io_getevents,
            #[cfg(target_arch = "x86_64")]
            333, // io_pgetevents
            #[cfg(target_arch = "aarch64")]
            292, // io_pgetevents
        ],
    );
    table.unsupervised(
        "Closing or duplicating an fd does not expand its access mode.",
        &[
            libc::SYS_close,
            436, // close_range
            libc::SYS_dup,
            libc::SYS_dup3,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_dup2,
        ],
    );
    table.unsupervised(
        "Descriptor control and locking rely on the kernel's checks for the already opened object.",
        &[libc::SYS_fcntl, libc::SYS_ioctl, libc::SYS_flock],
    );
    table.unsupervised(
        "Anonymous pipes, event counters and readiness checks do not acquire access by path.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_poll,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_pipe,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_select,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_epoll_create,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_epoll_wait,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_eventfd,
            libc::SYS_pipe2,
            libc::SYS_eventfd2,
            libc::SYS_epoll_create1,
            libc::SYS_epoll_ctl,
            libc::SYS_epoll_pwait,
            441, // epoll_pwait2
            libc::SYS_pselect6,
            libc::SYS_ppoll,
        ],
    );
    table.unsupervised(
        "Read rules cover file contents, not names, metadata or directory navigation.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_stat,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_lstat,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_getdents,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_readlink,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_inotify_init,
            libc::SYS_getcwd,
            libc::SYS_chdir,
            libc::SYS_fchdir,
            libc::SYS_getdents64,
            libc::SYS_readlinkat,
            libc::SYS_fstat,
            libc::SYS_newfstatat,
            libc::SYS_statx,
            libc::SYS_statfs,
            libc::SYS_fstatfs,
            libc::SYS_getxattr,
            libc::SYS_lgetxattr,
            libc::SYS_fgetxattr,
            libc::SYS_listxattr,
            libc::SYS_llistxattr,
            libc::SYS_flistxattr,
            libc::SYS_inotify_init1,
            libc::SYS_inotify_add_watch,
            libc::SYS_inotify_rm_watch,
            libc::SYS_fanotify_init,
            libc::SYS_fanotify_mark,
            libc::SYS_name_to_handle_at,
            451, // cachestat
            457, // statmount
            458, // listmount
        ],
    );
    table.unsupervised(
        "Execution is outside the read policy; a new image inherits the sandbox.",
        &[libc::SYS_execve, libc::SYS_execveat],
    );
    table.unsupervised(
        "The read-only mount covers paths and read fds; write-authorized opens use the host mount.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_chown,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_lchown,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_mknod,
            #[cfg(target_arch = "aarch64")]
            libc::SYS_renameat,
            libc::SYS_fchmod,
            libc::SYS_fchown,
            libc::SYS_fchownat,
            libc::SYS_mknodat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
        ],
    );
    table.supervised(
        "Message headers may specify datagram destinations needing a UDP listener.",
        &[(libc::SYS_sendmmsg, SendMmsg)],
    );
    table.unsupervised(
        "The network namespace confines traffic to this execution and its relays.",
        &[
            libc::SYS_accept,
            libc::SYS_accept4,
            libc::SYS_listen,
            libc::SYS_getsockname,
            libc::SYS_getpeername,
            libc::SYS_getsockopt,
            libc::SYS_setsockopt,
            libc::SYS_recvfrom,
            libc::SYS_recvmsg,
            libc::SYS_recvmmsg,
            libc::SYS_shutdown,
        ],
    );
    table.unsupervised(
        "Each execution has a private IPC namespace.",
        &[
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmdt,
            libc::SYS_shmctl,
            libc::SYS_semget,
            libc::SYS_semop,
            libc::SYS_semctl,
            libc::SYS_semtimedop,
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_mq_open,
            libc::SYS_mq_unlink,
            libc::SYS_mq_timedsend,
            libc::SYS_mq_timedreceive,
            libc::SYS_mq_notify,
            libc::SYS_mq_getsetattr,
        ],
    );
    table.unsupervised(
        "Memory is local to the process or backed by an existing descriptor.",
        &[
            libc::SYS_brk,
            libc::SYS_mmap,
            libc::SYS_munmap,
            libc::SYS_mremap,
            libc::SYS_mprotect,
            libc::SYS_madvise,
            libc::SYS_msync,
            libc::SYS_mincore,
            libc::SYS_mlock,
            libc::SYS_mlock2,
            libc::SYS_mlockall,
            libc::SYS_munlock,
            libc::SYS_munlockall,
            libc::SYS_remap_file_pages,
            libc::SYS_mbind,
            libc::SYS_get_mempolicy,
            libc::SYS_set_mempolicy,
            450, // set_mempolicy_home_node
            libc::SYS_pkey_alloc,
            libc::SYS_pkey_free,
            libc::SYS_pkey_mprotect,
            libc::SYS_memfd_create,
            447, // memfd_secret
            libc::SYS_userfaultfd,
            libc::SYS_membarrier,
            453, // map_shadow_stack
            462, // mseal
        ],
    );
    table.unsupervised(
        "Thread coordination, signal handling and waiting do not grant file or network access.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_pause,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_signalfd,
            libc::SYS_futex,
            449, // futex_waitv
            454, // futex_wake
            455, // futex_wait
            456, // futex_requeue
            libc::SYS_rseq,
            libc::SYS_set_tid_address,
            libc::SYS_set_robust_list,
            libc::SYS_get_robust_list,
            libc::SYS_rt_sigaction,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigreturn,
            libc::SYS_rt_sigpending,
            libc::SYS_rt_sigtimedwait,
            libc::SYS_rt_sigsuspend,
            libc::SYS_sigaltstack,
            libc::SYS_signalfd4,
            libc::SYS_restart_syscall,
            libc::SYS_exit,
            libc::SYS_exit_group,
            libc::SYS_wait4,
            libc::SYS_waitid,
        ],
    );
    #[cfg(target_arch = "x86_64")]
    table.unsupervised(
        "Children inherit the filter and namespaces.",
        &[libc::SYS_fork, libc::SYS_vfork],
    );
    table.unsupervised(
        "The supervisor checks the target process when issuing the pidfd.",
        &[
            424, // pidfd_send_signal
            448, // process_mrelease
        ],
    );
    table.unsupervised(
        "The helper drops capabilities and sets no_new_privs before the command manages credentials.",
        &[
            libc::SYS_prctl,
            libc::SYS_seccomp,
            444, // landlock_create_ruleset
            445, // landlock_add_rule
            446, // landlock_restrict_self
            459, // lsm_get_self_attr
            460, // lsm_set_self_attr
            461, // lsm_list_modules
            libc::SYS_capget,
            libc::SYS_capset,
            libc::SYS_getuid,
            libc::SYS_geteuid,
            libc::SYS_getgid,
            libc::SYS_getegid,
            libc::SYS_getgroups,
            libc::SYS_getresuid,
            libc::SYS_getresgid,
            libc::SYS_setuid,
            libc::SYS_setgid,
            libc::SYS_setgroups,
            libc::SYS_setreuid,
            libc::SYS_setregid,
            libc::SYS_setresuid,
            libc::SYS_setresgid,
            libc::SYS_setfsuid,
            libc::SYS_setfsgid,
        ],
    );
    table.unsupervised(
        "Process identity and local settings do not authorize file or network access.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_getpgrp,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_arch_prctl,
            #[cfg(target_arch = "x86_64")]
            335, // uretprobe
            libc::SYS_umask,
            libc::SYS_personality,
            libc::SYS_getpid,
            libc::SYS_getppid,
            libc::SYS_gettid,
            libc::SYS_getsid,
            libc::SYS_setsid,
            libc::SYS_getpgid,
            libc::SYS_setpgid,
            libc::SYS_getrlimit,
            libc::SYS_setrlimit,
        ],
    );
    table.unsupervised(
        "System information, scheduling queries and timers do not grant file or network access.",
        &[
            #[cfg(target_arch = "x86_64")]
            libc::SYS_alarm,
            #[cfg(target_arch = "x86_64")]
            libc::SYS_time,
            libc::SYS_uname,
            libc::SYS_sysinfo,
            libc::SYS_getrandom,
            libc::SYS_getrusage,
            libc::SYS_getcpu,
            libc::SYS_getpriority,
            libc::SYS_ioprio_get,
            libc::SYS_sched_yield,
            libc::SYS_sched_getaffinity,
            libc::SYS_sched_getattr,
            libc::SYS_sched_getparam,
            libc::SYS_sched_getscheduler,
            libc::SYS_sched_get_priority_max,
            libc::SYS_sched_get_priority_min,
            libc::SYS_sched_rr_get_interval,
            libc::SYS_times,
            libc::SYS_gettimeofday,
            libc::SYS_nanosleep,
            libc::SYS_clock_gettime,
            libc::SYS_clock_getres,
            libc::SYS_clock_nanosleep,
            libc::SYS_getitimer,
            libc::SYS_setitimer,
            libc::SYS_timer_create,
            libc::SYS_timer_delete,
            libc::SYS_timer_getoverrun,
            libc::SYS_timer_gettime,
            libc::SYS_timer_settime,
            libc::SYS_timerfd_create,
            libc::SYS_timerfd_gettime,
            libc::SYS_timerfd_settime,
        ],
    );
    table.denied(
        "Flags live behind pointers; ENOSYS selects libc fallbacks with inspectable arguments.",
        libc::ENOSYS,
        &[SYS_CLONE3, SYS_OPENAT2, SYS_FCHMODAT2],
    );
    table.denied(
        "The supervisor does not mediate operations submitted through io_uring.",
        libc::EPERM,
        &[
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
        ],
    );
    table.denied(
        "A pidfd does not grant permission to copy descriptors out of another process.",
        libc::EPERM,
        &[SYS_PIDFD_GETFD],
    );
    table.denied(
        "An execution must remain in the namespaces established by the helper.",
        libc::EPERM,
        &[libc::SYS_setns],
    );
    table.denied(
        "The sandbox does not grant cross-process inspection or memory management.",
        libc::EPERM,
        &[
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_perf_event_open,
            libc::SYS_kcmp,
            libc::SYS_migrate_pages,
            libc::SYS_move_pages,
            SYS_PROCESS_MADVISE,
        ],
    );
    table
};
