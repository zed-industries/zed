# `sandbox_linux` reference

> [!WARNING]
> Delta uses this crate to sandbox Linux terminal commands. Zed links the crate and registers its helper and supervisor entry points, but doesn't currently use it to sandbox commands.

This is reference-level documentation for the `sandbox_linux` crate. For a high-level overview of the motivation and design of this crate, see [DESIGN.md](./DESIGN.md).

Except for the [Implementation](#implementation) section, this document is considered the source of truth for the intended behaviour of the `sandbox_linux` crate. If the implementation deviates from this document, then it is a bug in the implementation. As such, be *very careful* when updating this document. :)

## Definitions

- The **host** is the trusted application that creates the sandbox, supplies its policy and answers requests for access.
- The **supervisor** is the trusted process that handles supervised syscalls. Each `SandboxContext` has one supervisor, which can serve multiple sandboxes.
- A **sandbox** is an instance of `Sandbox`. Commands run in the same sandbox share its policy, including any changes to that policy.
- An **execution** is a single invocation of a command, including any processes it spawns, directly or indirectly. Each execution has its own namespaces, even when two executions share a sandbox.
- An **untrusted process** is any process running as part of an execution.

## Goals

The purpose of this crate is to allow running an untrusted program, while providing fine-grained controls that limit the program's ability to access the following resources:
- files and directories, including changes to their contents and metadata
- IP sockets
- path sockets

It aims to do this while presenting an environment to the running program that is *as close as possible to an unsandboxed environment*, while still enforcing the given policy.

As mentioned in the design document, an *important* point about the security posture of this crate is that, unlike some other sandboxes, we treat both privilege escalation *and* usability bugs as *serious issues*. This sandbox can be trivially disabled by users, and users *will* disable it if it prevents them working, or creates too much friction.

Therefore, a bug that prevents a user from running a routine command is arguably *worse* than a niche privilege escalation bug, since the latter may only be exploitable under certain conditions, but the former will likely result in the user running fully unsandboxed commands, potentially for a long time.

### Non-goals

The sandbox does *not* attempt to do the following:
- hide the names of files and directories or prevent inspection of their metadata
- prevent a program from reading its own environment variables. The host chooses which variables to pass to the command
- isolate programs from the rest of the system (except where explicitly required by the policy)
  - for example, two sandboxed programs may be given write access to the same directory, and will be able to observe each other's changes
- guarantee reproducibility (e.g. by simulating randomness, etc.)
- prevent resource exhaustion/denial-of-service attacks
  - in fact, quite the opposite - if a sandboxed program wishes to consume 100% of your CPU, RAM and disk, it should be allowed to. This lines up with the principle of "providing an environment as close as possible to the unsandboxed environment".

## Policy interpretation

This crate exposes a type `SandboxPolicy`, which defines which resources may be accessed by the untrusted program. A policy must be provided when creating a sandbox, but it can be dynamically updated while the untrusted program is running.

The policy is formed of two lists of rules:
- filesystem rules (covering files, directories and path sockets)
- network rules (covering outgoing TCP connections and UDP flows over IP sockets)

### Socket terminology

A socket's *domain* is its address family, not a DNS domain name. IP sockets use IPv4 (`AF_INET`) or IPv6 (`AF_INET6`) addresses and ports. Unix domain sockets (`AF_UNIX`) are used for communication between processes on the same machine. Linux distinguishes three kinds of Unix domain socket:
- a *path socket* (pathname Unix domain socket) has a filesystem path, e.g. `/project/service.sock`
- an *abstract* Unix domain socket has a name in the network namespace, but no filesystem entry
- an *unnamed* Unix domain socket has no address, e.g. either end of a pair created by `socketpair`

`socket` creates a socket. `bind` assigns it a local address. `connect` specifies the address of its peer. For example, a server creates a Unix domain socket, binds it to `/project/service.sock` and listens for connections. It's `bind` that creates the filesystem entry. A client connects to that path without creating another filesystem entry.

### What does each permission allow?

Permissions apply to operations, not to particular syscalls. For an operation that requires a grant, the sandbox's permission is necessary but not sufficient. For example, granting `write` on `/etc/passwd` doesn't give an ordinary user permission to modify it. Linux still checks the file's Unix permissions.

| Permission | What it allows |
| --- | --- |
| `FsRule::read` | Opening a file for its contents and reading those contents. |
| `FsRule::write` | Opening a file for writing, modifying or truncating its contents, explicitly changing metadata (e.g. permissions or timestamps), creating or removing files and directories, renaming entries, creating links, and binding a path socket. |
| `FsRule::connect` | Connecting to a path socket and communicating over that connection. |
| `NetRule::connect` | Establishing an outgoing TCP connection or UDP flow to a matching destination on a matching port and protocol, and exchanging data over it. |

These permissions are independent. For example:
- opening an existing file with `O_RDONLY` requires `read`, `O_WRONLY` requires `write`, and `O_RDWR` requires *both*
- binding a path socket at `/project/service.sock` requires `write` at that path, whereas connecting to it requires `connect`. Neither operation requires a network rule
- creating a symlink requires `write` at the new link's path. Reading the contents of the file it points to requires `read` on the target
- renaming a file requires `write` at both the old and new paths. A rename or hard link must not give the program more access to a file through its new name than it had through the old one

### What doesn't require a grant?

The following operations don't require a grant, even if the policy explicitly denies read, write, connect and network access:
- listing a directory, including finding out the names of files in it
- inspecting file metadata such as the file's size, owner, permissions and modification time (`stat`)
- reading the path stored in a symlink (`readlink`)
- executing a program (`execve`). This doesn't grant an interpreter permission to open a script for reading
- communicating with other processes in the *same execution* using IP sockets over loopback or abstract Unix domain sockets. This doesn't include connecting to services on the host's loopback interface

For example, denying `read` on `/project/notes.txt` prevents the program from opening it to read its contents. It does *not* prevent the program from seeing `notes.txt` in a directory listing or finding out how large it is.

### Built-in grants

Some resources have special rules even when both rule lists are empty:
- each sandbox has a private temporary directory (`TMPDIR`). The sandbox always grants `read`, `write` and `connect` there
- a command can use the terminal it was given on standard input and the pseudoterminals it creates through `/dev/ptmx`. A path rule cannot grant access to another terminal
- the sandbox grants access to `/dev/null`, `/dev/zero`, `/dev/full`, `/dev/random`, `/dev/urandom`, `/dev/tty` and `/dev/ptmx` by default. Unlike the temporary directory grant, these defaults can be overridden by filesystem rules

### How are rules combined?

Rules are evaluated *in order*, with "last-match-wins" semantics. For each permission, the last matching rule that specifies that permission wins. If no matching rule specifies the required permission, access is denied.

When evaluating a request against a list of rules, the result is an `Access`:

```rust
pub enum Access {
    Allow,
    Deny,
    Ask(Handler),
}
```

`Allow` grants the requested permission, `Deny` refuses it, and `Ask` defers the decision to the host.

### Asking for access

When a rule specifies `Ask(handler)`, the operation waits for a decision. The host's `Handler` is a callback that receives:
- an `AccessRequest` describing the permissions needed, the ID of the requesting thread and, when available, its executable
- a `Responder` for answering the request with a `Decision`

The callback runs on a background thread shared by the sandboxes in the same `SandboxContext`, so it should return promptly. For example, it can arrange for the host to show a prompt and call `Responder::respond` from the UI thread when the user answers.

`Decision::allow()` and `Decision::deny()` answer the current request without changing the policy. The host can also supply rules in `Decision::remember`. These are appended to the sandbox's policy before the operation resumes and apply to subsequent requests from *all* commands in that sandbox.

For example, the host can offer "Allow once" and "Always allow writes to `/project`". Both approve the pending write, but only the latter appends a rule granting `write` on `/project`.

Within a sandbox, only one request to a given handler is presented at a time. Identical requests arriving while the prompt is open share its answer. Other requests to that handler wait and are checked against the updated policy before prompting again.

If the handler panics before answering or drops the `Responder` unanswered, the request is denied. Dropping an unanswered responder is a programming error: it panics in debug builds and logs a warning in release builds, except during unwinding or after cancellation. If `Responder::is_cancelled()` is true, the answer would no longer have any effect.

### Policy updates

`Sandbox::update_policy` replaces the policy, including any remembered rules. The new policy governs new access decisions in both running and future executions of that sandbox. It doesn't revoke access through existing file descriptors, TCP connections or UDP flows.

On success, `update_policy` returns a `Vec<OpenFile>` describing open files with access the new policy wouldn't grant without asking. Each entry contains the process ID, path and two flags, `read` and `write`. A flag is set only if the descriptor provides that access and the new rule decision for it is `Deny` or `Ask`.

For example, if a process has a file open for reading and writing, and the new policy allows reading but asks before writing, the entry has `read: false` and `write: true`. Reporting the file neither prompts the user nor closes the descriptor.

This is a [best-effort report](#reporting-open-files), not an atomic snapshot or a comparison of the old and new policies. It doesn't list network connections.

### Network rules

A network rule looks like this:
```rust
pub struct NetRule {
    pub target: NetTarget,
    pub ports: PortSet,
    pub tcp: bool,
    pub udp: bool,
    pub connect: Access,
    pub local_network: bool,
}

pub enum NetTarget {
    Any,
    Domain(DomainPattern),
    Ip(IpNet),
    Loopback,
    LocalNetwork,
}
```
When the untrusted program requests a TCP connection or UDP flow, the sandbox uses the `connect` field of the last rule for which *all* of the following are true:
- if the protocol is UDP, then the `udp` field is `true`
- if the protocol is TCP, then the `tcp` field is `true`
- the port is covered by at least one of the ranges in `ports`
- the destination matches the `target` field (see [Network targets](#network-targets))

For example, a rule that only covers UDP doesn't override an earlier TCP rule for the same host and port.

### Network targets

The destination is either a domain name or a literal IP address. A rule's `NetTarget` determines which destinations it matches:

| `NetTarget` | Matches |
| --- | --- |
| `Any` | Any domain name or IP address. |
| `Domain(pattern)` | A domain name matching `pattern`, not a literal IP address. |
| `Ip(network)` | A literal IP address equal to the specified address or within the specified CIDR block. |
| `Loopback` | Host loopback and unspecified addresses: `127.0.0.0/8`, `::1`, `0.0.0.0` and `::`. |
| `LocalNetwork` | Private IPv4 and unique-local IPv6 addresses, link-local and multicast addresses, the shared IPv4 range `100.64.0.0/10` and the IPv4 broadcast address `255.255.255.255`. |

Domain names are compared case-insensitively, ignoring a trailing dot. `example.com` matches only that name. `*.example.com` matches `api.example.com` and `v2.api.example.com`, but not `example.com` itself.

Granting access to a domain doesn't by itself grant access to local-network addresses it resolves to. Those addresses need a separate grant unless the rule allowing the domain has `local_network: true`. Host loopback addresses always need an applicable address grant, regardless of `local_network`.

### Filesystem rules

Filesystem rules look like this:
```rust
pub struct FsRule {
    pub path: PathPattern,
    pub read: Option<Access>,
    pub write: Option<Access>,
    pub connect: Option<Access>,
}
```
All three permissions use the same [path patterns](#path-patterns).

The overall algorithm is similar to that for network rules, except that each of the three modes (`read`, `write` and `connect`) stores `Option<Access>`. This is because a rule may only apply to one mode, without necessarily affecting the others. For example, a user might want to configure a rule that, when appended to an existing policy:
- denies connections to path sockets under `/`, except for the built-in grant on the sandbox's private temporary directory
- has no impact on read/write access to any files

This is implemented with the following rule: `{ path: /, read: None, write: None, connect: Some(Deny) }`. If, however, the modes took an `Access`, then this rule would be forced to make a single decision about read and write access for the whole filesystem. Having the rule take `Option` allows "layering" the rules while having "transparency".

### Path patterns

A `PathPattern` must be absolute and must not contain `.` or `..` as a component. Matching is case-sensitive and operates on bytes, not Unicode characters. A pattern matches the path itself and *everything beneath it*. For example, a rule for `/project` matches `/project/notes.txt` but not `/project-old`.

| Pattern | Meaning |
| --- | --- |
| `/foo` | `/foo` and everything beneath it. |
| `/foo/*` | Every child of `/foo` and everything beneath each child, but not `/foo` itself. |
| `/foo/?.txt` | A single byte followed by `.txt`, e.g. `a.txt` but not `ab.txt` or UTF-8 `é.txt`. |
| `/foo/**/bar` | `bar` beneath `/foo` with zero or more intervening components, e.g. `/foo/bar` and `/foo/a/b/bar`. |
| `/foo/.env.!(example)` | Names beginning with `.env.` under `/foo`, except `.env.example`. |

`*` matches zero or more bytes and `?` matches exactly one byte. Neither matches `/`. `**` must be a whole component. The `!(literal)` exclusion must end a component and both the prefix and the excluded suffix must be literal. Excluding a name from a pattern just means this rule doesn't match it; it doesn't deny access on its own.

### Worked example

Suppose the host supplies the following policy, with `handler` prompting the user for a decision:

```rust
use sandbox_linux::{Access::{Allow, Ask, Deny}, FsRule, Handler, NetRule, SandboxPolicy};

fn policy(handler: Handler) -> anyhow::Result<SandboxPolicy> {
    Ok(SandboxPolicy {
        fs: vec![
            FsRule::new("/")?.read(Allow),
            FsRule::new("/project")?.write(Allow),
            FsRule::new("/project/generated")?.write(Deny),
            FsRule::new("/project/config.toml")?.write(Ask(handler.clone())),
            FsRule::new("/project/run")?.connect(Ask(handler.clone())),
            FsRule::new("/project/run/build.sock")?.connect(Allow),
        ],
        net: vec![
            NetRule::parse("tcp/*.example.com:443", Ask(handler))?,
            NetRule::parse("tcp/docs.example.com:443", Allow)?,
            NetRule::parse("tcp/admin.example.com:443", Deny)?,
        ],
    })
}
```

Each row starts with the policy above, without any remembered decisions. `Ask` means the handler decides whether to allow the operation.

#### Filesystem operations

| Read/write | Path | Result |
| --- | --- | --- |
| Read | `/home/alice/notes.txt` | `Allow` |
| Write | `/home/alice/notes.txt` | `Deny` |
| Write | `/project/main.rs` | `Allow` |
| Read | `/project/generated/output.rs` | `Allow` |
| Write | `/project/generated/output.rs` | `Deny` |
| Read | `/project/config.toml` | `Allow` |
| Write | `/project/config.toml` | `Ask` |

#### Path socket connections

| Path | Result |
| --- | --- |
| `/project/run/build.sock` | `Allow` |
| `/project/run/test.sock` | `Ask` |
| `/project/service.sock` | `Deny` |

The program can bind a path socket at `/project/service.sock` because it has `write` access there, but no rule grants `connect` there.

#### Network connections

These are outgoing TCP connections on port 443, assuming the domains resolve to public IP addresses.

| Domain | Result |
| --- | --- |
| `docs.example.com` | `Allow` |
| `admin.example.com` | `Deny` |
| `api.example.com` | `Ask` |
| `example.com` | `Deny` |

The last two rules override the wildcard for two specific subdomains. `*.example.com` doesn't match `example.com` itself.

## Implementation

> [!NOTE]
> This section is non-normative.

Creating a `SandboxContext` starts a supervisor process. Creating a sandbox registers its initial policy with that supervisor. Each time the host runs a command, a helper sets up the execution's namespaces. Before the command runs, the helper's child installs a seccomp filter and passes its listener file descriptor to the supervisor.

### Syscall classification

The [syscall classifier](src/syscall_classifier.rs) produces a verdict for each invocation, based on the syscall number and arguments. The same classification policy is compiled into a BPF filter for the kernel and evaluated in Rust by the supervisor.

| Verdict | What the kernel does |
| --- | --- |
| `Unsupervised` | Executes the syscall normally, subject to the usual Linux checks. |
| `Denied` | Returns the specified error. |
| `Unknown` | Returns `ENOSYS`. |
| `Supervised` | Suspends the calling thread and sends a notification to the supervisor. |

The supervisor passes the syscall number and arguments from the notification to `classify` as `i32` and `&[u64; 6]`. The resulting `Supervised` verdict identifies the handler to run.

The notification contains register values. For a pointer argument, that's the address, not the data it points to. For example, to handle an `open` request for file contents, the supervisor copies the path into its own memory, resolves it and checks the requested permissions. If approved, the supervisor performs the open itself and returns a descriptor to the caller. It doesn't ask the kernel to read the caller's path again after approval.

Not every supervised syscall requires a filesystem or network rule. For example, the supervisor can check whether a target process belongs to the same execution and then let the kernel proceed with the original syscall. Seccomp user notifications let the supervisor supply a result, return an error or let the syscall proceed, not rewrite its arguments in place.

### Synthetic DNS

When a program calls `connect` on an IP socket, it supplies an IP address and port, not a DNS domain name. To support [domain rules](#network-targets), the sandbox's DNS resolver returns synthetic addresses for names it resolves. It assigns IPv4 addresses from `198.18.0.0/15` and IPv6 addresses from `fd73:6564:646e:7300::/64`.

The supervisor keeps a mapping between names and synthetic addresses for the lifetime of the sandbox. When a program connects to a synthetic address, the supervisor looks up the corresponding name and checks the domain rules. The relay uses the host's resolver to find the actual destination.

### Reporting open files

After installing a replacement policy, the supervisor [checks each running execution](src/supervisor.rs) in that sandbox. It enumerates the processes in the execution, reads `/proc/<pid>/fd` to find the paths of open files and reads `/proc/<pid>/fdinfo/<fd>` to determine each descriptor's access mode.

It skips directories, `O_PATH` descriptors, entries without an absolute path and entries it can't inspect. Processes can exit or change their descriptors during the scan. An empty report therefore means the supervisor *found* no open files to report, not that it proved none exist.

## Security invariants

The sandbox relies on several invariants to establish security. Therefore, they must be upheld at all times.

### File descriptors represent previously granted access

A sandboxed program must *never* acquire new read or write access to a file via a file descriptor unless the sandbox permits that access at the time it's granted. This is important because it allows `read` and `write` to remain unsupervised, avoiding a round trip to the supervisor on every read and write.

For example, suppose a program opens a file for reading, and the user then removes read access to that file:
- the program can continue to read from the file descriptor it already has
- the program must not be allowed to open the file for reading again while the policy denies it

The same distinction applies to network access: a removed grant must not authorise a new TCP connection or UDP flow. See [Policy updates](#policy-updates).

### Permission to perform one operation doesn't imply permission to perform another

For example, suppose a program has read access, but not write access, to a file. It can open the file with `O_RDONLY` and read its contents. It must *not* be able to explicitly set the file's modification time, even though it can refer to the file using the same descriptor. Changing the modification time is a write, regardless of how the program identifies the file.

If an operation requires multiple permissions, the program must have *all* of them. For example, opening an existing file with `O_RDWR` requires both read and write access.

### The operation performed is the operation that was authorised

When the sandbox authorises an operation, that decision applies to the particular resource and operation it checked. This must hold even if another thread changes the arguments or the filesystem while the supervisor is waiting for a decision.

For example, if a user approves a request to write to a particular file, the supervisor must not use that approval to write to a different file that now happens to have the same name.

### A network grant only applies to the destination it covers

For example, suppose the only network rule allows TCP connections to `example.com` on port 443. Resolving `example.com` to an IP address doesn't grant the program permission to:
- connect to a different domain that resolves to the same IP address
- connect to the IP address directly
- connect to `example.com` on another port, or use UDP on port 443

The distinction here is the destination the program asked to connect to. The sandbox doesn't check which application-level protocol the program speaks, or what it sends over an authorised connection.

### An approval is scoped to the request and the sandbox

An approval must not authorise a different request unless the host explicitly [remembers a rule](#asking-for-access) that covers it. Two sandboxes sharing a supervisor must *never* share grants merely because they share a supervisor.

### The sandbox fails closed

If the sandbox can't establish that an operation is permitted, it must not grant the requested access. For example:
- if no applicable rule sets a required permission, that permission is denied
- if a request requires approval and the handler fails to answer, the absence of an answer is *not* approval
- if an operation requires supervision and the supervisor is unavailable, the operation must not run unsupervised instead

Whether the operation would have succeeded outside the sandbox is irrelevant to this decision.
