//! macOS Seatbelt sandbox integration.
//!
//! This module is specifically about Apple's Seatbelt sandbox API — the
//! macOS-only kernel-level sandboxing framework, accessed via the
//! `sandbox-exec(1)` command-line tool and a Seatbelt-specific config
//! file (a Scheme-like policy language documented in Apple's
//! `sandbox.h` and the `sandbox-exec` man page).
//!
//! The integration wraps a shell invocation by:
//!
//! 1. Generating a Seatbelt config file (a string of Scheme-like rules)
//!    from the requested [`SandboxPermissions`].
//! 2. Writing it to a temporary file on disk (a [`SeatbeltConfigFile`],
//!    which cleans itself up when dropped).
//! 3. Returning the program/args needed to launch the original command
//!    under `sandbox-exec -f <config-path>`.
//!
//! Reads are permitted by default; writes are restricted to a caller-
//! provided list of directories; IP network access and unrestricted writes
//! must be opted into per command. Callers may separately allow specific
//! Unix domain sockets for local IPC; those do not permit sending packets to
//! other machines.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::{io::Write, path::PathBuf};

use anyhow::{Context, Result};
use tempfile::NamedTempFile;

use crate::{OrderedPathAccess, OrderedPathMatch, OrderedPathRule};

use crate::ProtectedFileName;

/// Per-command relaxations of the default Seatbelt sandbox.
///
/// All-false is the default, fully-sandboxed run. Setting any field
/// requires user approval before the command is launched.
///
/// There are some baseline OS operations (e.g. arbitrary hardware access)
/// that are disallowed by Seatbelt's baseline policy regardless of these
/// flags; even with everything `true` here those operations stay denied.
/// The only way to allow them is to skip the sandbox entirely (which this
/// module deliberately doesn't expose).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SandboxPermissions {
    /// Network access policy for the command.
    pub network: NetworkAccess,
    /// With [`NetworkAccess::LocalhostPort`], whether the command may also
    /// reach the system services for network configuration and TLS trust
    /// evaluation. They run outside the sandbox, and `trustd` fetches URLs
    /// named in certificates it is given, so they are a way around the proxy.
    /// [`NetworkAccess::All`] always includes them, and
    /// [`NetworkAccess::None`] never does.
    pub allow_system_network_services: bool,
    /// Allow unrestricted filesystem writes.
    pub allow_fs_write: bool,
}

/// Network-access setting for a sandboxed command.
///
/// The default ([`NetworkAccess::None`]) blocks all outbound network at the
/// Seatbelt layer. [`NetworkAccess::LocalhostPort`] confines the command to a
/// single loopback port — used to force all egress through the in-process
/// HTTP/HTTPS proxy that enforces a hostname allowlist (see the `http_proxy`
/// crate). [`NetworkAccess::All`] lifts the restriction entirely.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NetworkAccess {
    /// All outbound network blocked.
    #[default]
    None,
    /// Outbound TCP allowed only to `localhost:<port>`. Used to confine
    /// sandboxed commands to the in-process HTTP/HTTPS proxy.
    LocalhostPort(u16),
    /// All outbound network allowed.
    All,
}

/// A Seatbelt config file written to a temporary path on disk, suitable
/// for `sandbox-exec -f <path>`. The file is deleted when this is dropped.
///
/// The config-file content is the Scheme-like Seatbelt policy language
/// (see `sandbox-exec(1)` and the comments in macOS's `sandbox.h`); it's
/// generated from a [`SandboxPermissions`] by [`generate_seatbelt_config`].
pub struct SeatbeltConfigFile {
    file: NamedTempFile,
}

impl SeatbeltConfigFile {
    pub(super) fn path(&self) -> &Path {
        self.file.path()
    }

    /// Generate a Seatbelt config from `permissions` and write it to a
    /// fresh temporary file.
    ///
    /// `writable_directories` lists every directory subtree where the
    /// command is allowed to write when `permissions.allow_fs_write` is
    /// false. Pass the project's worktree paths here — not the working
    /// directory of the command, since that is model-controlled and would
    /// let the model widen its own writable scope.
    ///
    /// `protected_paths` lists paths whose writes should be blocked even if they
    /// fall under a writable directory. Contents remain readable.
    ///
    /// `protected_file_names` blocks writes by name (see [`ProtectedFileName`]).
    ///
    /// `paths_disallowing_reads` lists subtrees the command may neither read
    /// nor write; `paths_allowing_reads` lists subtrees that behave as if none
    /// of those covered them. Where the two overlap, allowing wins.
    ///
    /// `allowed_unix_socket_paths` lists Unix domain sockets the command may
    /// connect to for local IPC even when IP network access is otherwise
    /// disabled. This does not permit sending packets to other machines.
    ///
    /// `allowed_tcp_ports` lists destination ports the command may open raw
    /// outbound TCP connections to, on any host, when `permissions.network` is
    /// [`NetworkAccess::LocalhostPort`]. It is ignored for the other modes.
    pub fn new(
        writable_directories: &[&Path],
        protected_paths: &[&Path],
        protected_file_names: &[ProtectedFileName],
        paths_disallowing_reads: &[&Path],
        paths_allowing_reads: &[&Path],
        allowed_unix_socket_paths: &[&Path],
        allowed_tcp_ports: &[u16],
        permissions: SandboxPermissions,
        ordered_paths: &[OrderedPathRule],
    ) -> Result<Self> {
        let mut file =
            NamedTempFile::new().context("failed to create temporary Seatbelt config file")?;

        let mut config = generate_seatbelt_config(
            writable_directories,
            protected_paths,
            protected_file_names,
            paths_disallowing_reads,
            paths_allowing_reads,
            allowed_unix_socket_paths,
            allowed_tcp_ports,
            permissions,
        )?;
        append_ordered_path_rules(&mut config, ordered_paths)?;
        file.write_all(config.as_bytes())
            .context("failed to write Seatbelt config")?;
        file.flush().context("failed to flush Seatbelt config")?;

        Ok(Self { file })
    }
}

/// Wrap a process invocation so it runs under macOS's `sandbox-exec(1)`
/// with a Seatbelt config built from `permissions`.
///
/// Returns the new program and arguments to execute, along with a
/// [`SeatbeltConfigFile`] that **must** be kept alive for the duration of
/// the command (the file is deleted when dropped, and `sandbox-exec` reads
/// it lazily when the child process starts up).
///
/// # Arguments
/// * `program` - The program to invoke (typically a shell, e.g. `"/bin/sh"`,
///   but anything that takes its arguments via `argv` works).
/// * `args` - The full argument list that would have been passed to
///   `program`.
/// * `writable_directories` - Directory subtrees where the command is
///   allowed to write when `permissions.allow_fs_write` is false. Pass
///   the project's worktree paths here, not the working directory of the
///   command (the working directory is model-controlled, and using it as
///   the writable scope would let the model write outside the project).
/// * `protected_paths` - Paths whose writes should be denied even if they fall
///   under a writable directory. Contents remain readable.
/// * `protected_file_names` - Name-based write denials (see [`ProtectedFileName`]).
/// * `paths_disallowing_reads` - Subtrees the command may neither read nor write.
/// * `paths_allowing_reads` - Subtrees that behave as if no path disallowing
///   reads covered them: readable, and writable where the write rules would
///   otherwise allow it.
/// * `allowed_unix_socket_paths` - Unix domain sockets the command may
///   connect to for local IPC even when IP network access is otherwise
///   disabled. This does not permit sending packets to other machines.
/// * `allowed_tcp_ports` - Destination ports the command may open raw outbound
///   TCP connections to, on any host, when `permissions.network` is
///   [`NetworkAccess::LocalhostPort`]. Ignored for the other modes.
/// * `permissions` - Sandbox relaxations requested for this command.
///
/// # Returns
/// A tuple of `(program, args, config_file)` where `config_file` must be
/// kept alive.
pub fn wrap_invocation_with_paths(
    program: &str,
    args: &[String],
    writable_directories: &[&Path],
    protected_paths: &[&Path],
    protected_file_names: &[ProtectedFileName],
    paths_disallowing_reads: &[&Path],
    paths_allowing_reads: &[&Path],
    allowed_unix_socket_paths: &[&Path],
    allowed_tcp_ports: &[u16],
    permissions: SandboxPermissions,
    ordered_paths: &[OrderedPathRule],
) -> Result<(String, Vec<String>, SeatbeltConfigFile)> {
    let config_file = SeatbeltConfigFile::new(
        writable_directories,
        protected_paths,
        protected_file_names,
        paths_disallowing_reads,
        paths_allowing_reads,
        allowed_unix_socket_paths,
        allowed_tcp_ports,
        permissions,
        ordered_paths,
    )?;

    let mut wrapped_args = vec![
        "-f".to_string(),
        config_file
            .path()
            .to_str()
            .with_context(|| {
                format!(
                    "Seatbelt config file path contains invalid UTF-8: {}",
                    config_file.path().display()
                )
            })?
            .to_string(),
        program.to_string(),
    ];
    wrapped_args.extend(args.iter().cloned());

    Ok((
        "/usr/bin/sandbox-exec".to_string(),
        wrapped_args,
        config_file,
    ))
}

/// Generate a Seatbelt config string that reads everywhere by default.
/// Writes to each entry in `writable_directories` (typically the project's
/// worktree paths plus any per-command scratch directory the caller wants
/// allowed) and the standard `/dev/*` write targets are also allowed by
/// default. Writes to paths in `protected_paths` are denied even when they
/// would otherwise be writable; contents remain readable. The same holds for
/// any path matched by `protected_file_names`.
/// Paths in `paths_disallowing_reads` can be neither read nor written, except
/// inside `paths_allowing_reads`, which behave as if none of those covered
/// them. The directories above a protected path or a path disallowing reads
/// can't be renamed or removed, and a missing directory above a protected path
/// can't be created. Unix
/// domain socket paths in `allowed_unix_socket_paths` are reachable for local
/// IPC even when IP network access is otherwise blocked. This does not permit
/// sending packets to other machines. With [`NetworkAccess::LocalhostPort`],
/// raw outbound TCP to each of `allowed_tcp_ports` is also allowed, on any host.
///
/// Network access and unrestricted filesystem writes must be requested via
/// [`SandboxPermissions`].
///
/// The returned string is the textual content to write to the
/// [`SeatbeltConfigFile`] passed to `sandbox-exec -f`.
fn generate_seatbelt_config(
    writable_directories: &[&Path],
    protected_paths: &[&Path],
    protected_file_names: &[ProtectedFileName],
    paths_disallowing_reads: &[&Path],
    paths_allowing_reads: &[&Path],
    allowed_unix_socket_paths: &[&Path],
    allowed_tcp_ports: &[u16],
    permissions: SandboxPermissions,
) -> Result<String> {
    // These paths are already the canonical identities captured once, at
    // validation time, inside each `HostFilesystemLocation` (resolving symlinks
    // and, for a not-yet-created leaf, its existing parent). We deliberately do
    // NOT re-canonicalize here: re-resolving a path at profile-generation time
    // is the time-of-check-to-time-of-use hole this design closes. Use them
    // verbatim as Seatbelt rule literals.
    let canonical_writable_directories: Vec<PathBuf> = writable_directories
        .iter()
        .map(|path| path.to_path_buf())
        .collect();
    let canonical_protected_paths: Vec<PathBuf> = protected_paths
        .iter()
        .map(|path| path.to_path_buf())
        .collect();
    // Unix socket literals are emitted verbatim too. Seatbelt matches a
    // `remote unix-socket` literal against the resolved socket path, so only a
    // canonical path ever matches.

    let mut config = r#"(version 1)

; Start by denying everything
(deny default)

; Allow reading from the entire filesystem
(allow file-read*)

; Allow process execution
(allow process-exec*)
(allow process-fork)

; Allow signal handling
(allow signal)

; Allow sysctl reads (needed for many system calls)
(allow sysctl-read)

; Mach service lookups. This is an ALLOWLIST, not a blanket `(allow mach-lookup)`.
; An unrestricted mach-lookup lets a sandboxed command reach LaunchServices /
; launchd and have a process spawned *outside* the sandbox (e.g. `open -a
; Terminal`, or opening a crafted `.app`) — the launched process does not inherit
; this profile, so that is a full sandbox escape. So we allow only the services
; ordinary dev tooling needs and deliberately EXCLUDE the LaunchServices/launchd
; endpoints (closing that escape), the pasteboard (silent clipboard theft), and
; audio (mic/privacy). Curated from Codex's and Chromium's Seatbelt policies; add
; an entry here (with a comment) if a legitimate toolchain needs another service.
; A non-existent name is simply never matched, so erring toward including
; plausible infrastructure services is safe.
(allow mach-lookup
    ; identity: user & group resolution (getpwuid, id, whoami, perm checks)
    (global-name "com.apple.system.opendirectoryd.libinfo")
    (global-name "com.apple.system.opendirectoryd.membership")
    (global-name "com.apple.system.DirectoryService.libinfo_v1")
    ; per-user temp/cache dir resolution ($TMPDIR, /var/folders/...)
    (global-name "com.apple.bsd.dirhelper")
    ; CFPreferences (pervasive in Apple frameworks linked by dev tools).
    ; Chromium denies cfprefsd.daemon to force in-process prefs; we follow Codex
    ; and allow it since dev commands legitimately use many prefs domains — it's
    ; a prefs read/write, not an escape.
    (global-name "com.apple.cfprefsd.daemon")
    (global-name "com.apple.cfprefsd.agent")
    (local-name "com.apple.cfprefsd.agent")
    ; logging / diagnostics (os_log, ASL, Darwin notifications)
    (global-name "com.apple.logd")
    (global-name "com.apple.logd.events")
    (global-name "com.apple.system.logger")
    (global-name "com.apple.diagnosticd")
    (global-name "com.apple.system.notification_center")
    ; Apple telemetry (data goes to Apple only; harmless, avoids init latency)
    (global-name "com.apple.analyticsd")
    (global-name "com.apple.analyticsd.messagetracer")
    ; power assertions (caffeinate / prevent idle sleep during long builds)
    (global-name "com.apple.PowerManagement.control")
    ; developer-tools automation-mode flag (our workload is dev tooling)
    (global-name "com.apple.dt.automationmode.reader"))

; Allow pseudo-terminal operations
(allow pseudo-tty)
(allow file-read* file-write* file-ioctl
    (literal "/dev/ptmx"))
(allow file-read* file-write*
    (require-all
        (regex #"^/dev/ttys[0-9]+$")
        (extension "com.apple.sandbox.pty")))

; The command's PTY is allocated after this profile is generated, so its slave
; TTY path isn't known here and may lack the `com.apple.sandbox.pty` extension.
; Allow ioctls on slave TTYs so interactive shells and signing prompts can
; manipulate terminal state. Seatbelt can't filter by ioctl request number, so
; this can't exclude input-injection ioctls (e.g. TIOCSTI) specifically. The
; residual risk is bounded by the kernel, not by this profile: XNU's TIOCSTI
; handler (bsd/kern/tty.c) rejects a non-root caller unless the target TTY is
; the caller's own controlling terminal (EACCES otherwise). Each agent command
; runs in its own dedicated PTY, so the only TTY it can inject into is that
; throwaway PTY, not the user's interactive terminal. The regex is also anchored
; so it matches only `/dev/ttysNNN` device nodes.
; SSH disables passphrase echo through /dev/tty, the caller's controlling TTY.
(allow file-ioctl
    (literal "/dev/tty")
    (regex #"^/dev/ttys[0-9]+$"))
"#
    .to_string();

    // Seatbelt applies the last matching rule, so each allow must follow the
    // denies for allowing to win.
    for disallowing in paths_disallowing_reads {
        let escaped_path = escape_sandbox_path(disallowing)?;
        config.push_str(&format!(
            r#"
; Block reads of a path disallowing reads
(deny file-read*
    (subpath "{escaped_path}"))
"#
        ));
    }
    for allowing in paths_allowing_reads {
        let escaped_path = escape_sandbox_path(allowing)?;
        config.push_str(&format!(
            r#"
; Allow reads of a path allowing reads
(allow file-read*
    (subpath "{escaped_path}"))
"#
        ));
    }

    if permissions.allow_fs_write {
        config.push_str(
            r#"
; Allow unrestricted filesystem writes
(allow file-write*)
"#,
        );
    } else {
        for canonical_path in &canonical_writable_directories {
            let escaped_path = escape_sandbox_path(canonical_path)?;
            config.push_str(&format!(
                r#"
; Allow writing to a permitted directory
(allow file-write*
    (subpath "{escaped_path}"))
"#
            ));
        }

        config.push_str(
            r#"
; Allow writing to common /dev paths (needed for redirections like 2>/dev/null)
(allow file-write*
    (literal "/dev/null")
    (literal "/dev/zero")
    (literal "/dev/tty")
    (literal "/dev/stdin")
    (literal "/dev/stdout")
    (literal "/dev/stderr")
    (subpath "/dev/fd"))
"#,
        );
    }

    for disallowing in paths_disallowing_reads {
        let escaped_path = escape_sandbox_path(disallowing)?;
        config.push_str(&format!(
            r#"
; Block writes to a path disallowing reads
(deny file-write*
    (subpath "{escaped_path}"))
"#
        ));
    }
    // A path allowing reads is writable exactly where it would be if no path
    // disallowing reads covered it: everywhere with unrestricted writes, otherwise where it overlaps a
    // writable directory (whichever of the two is nested in the other).
    let mut writable_allowing_paths: Vec<&Path> = Vec::new();
    for allowing in paths_allowing_reads {
        if permissions.allow_fs_write {
            writable_allowing_paths.push(allowing);
            continue;
        }
        for writable_directory in writable_directories {
            let overlap = if allowing.starts_with(writable_directory) {
                *allowing
            } else if writable_directory.starts_with(allowing) {
                *writable_directory
            } else {
                continue;
            };
            if !writable_allowing_paths.contains(&overlap) {
                writable_allowing_paths.push(overlap);
            }
        }
    }
    for writable_allowing_path in writable_allowing_paths {
        let escaped_path = escape_sandbox_path(writable_allowing_path)?;
        config.push_str(&format!(
            r#"
; Allow writes to a path allowing reads
(allow file-write*
    (subpath "{escaped_path}"))
"#
        ));
    }

    for protected_path in &canonical_protected_paths {
        let escaped_path = escape_sandbox_path(protected_path)?;
        // `subpath` already matches the path itself plus everything beneath it,
        // so no redundant `literal` rule is needed.
        config.push_str(&format!(
            r#"
; Block protected path writes
(deny file-write*
    (subpath "{escaped_path}"))
"#
        ));
    }

    // Seatbelt checks the path at each access, so a rule for a path stops
    // applying once a directory above it is renamed away: the content can be
    // changed or read at its new location and the directory renamed back.
    // Renaming a directory away, removing it, and renaming another directory
    // over it all check `file-write-unlink` on its path, so denying that pins
    // every directory above a protected path or a path disallowing reads.
    // `literal` matches only the directory itself, so entries inside it stay
    // creatable, renamable, and removable.
    let directories_above = |paths: &mut dyn Iterator<Item = &Path>| -> Result<String> {
        let mut directories: BTreeSet<&Path> =
            paths.flat_map(|path| path.ancestors().skip(1)).collect();
        for name in protected_file_names {
            if let Some(root) = &name.descendant_root {
                directories.extend(root.ancestors());
            }
        }
        let mut literals = String::new();
        for directory in directories {
            let escaped_path = escape_sandbox_path(directory)?;
            literals.push_str(&format!("\n    (literal \"{escaped_path}\")"));
        }
        Ok(literals)
    };
    let pinned_directories = directories_above(
        &mut canonical_protected_paths
            .iter()
            .map(PathBuf::as_path)
            .chain(paths_disallowing_reads.iter().copied()),
    )?;
    if !pinned_directories.is_empty() {
        config.push_str(&format!(
            r#"
; Block renaming or removing directories that contain restricted paths
(deny file-write-unlink{pinned_directories})
"#
        ));
    }
    // Where a directory above a protected path is missing, the command could
    // supply it as a symlink, or as a directory prepared elsewhere and renamed
    // into place, with content of its own choosing already at the protected
    // path. `file-write-create` can't tell those from a new empty directory,
    // so such a directory can't be created at all. A path disallowing reads
    // needs no such rule: content supplied that way is the command's own.
    let directories_above_protected_paths =
        directories_above(&mut canonical_protected_paths.iter().map(PathBuf::as_path))?;
    if !directories_above_protected_paths.is_empty() {
        config.push_str(&format!(
            r#"
; Block supplying missing directories that contain protected paths
(deny file-write-create{directories_above_protected_paths})
"#
        ));
    }

    // Seatbelt applies the last matching rule, so these denies must follow the
    // writable-path allows above. `file-write*` covers creating, writing,
    // truncating, unlinking, renaming (source and destination), and creating
    // hard or symbolic links.
    for name in protected_file_names {
        let matcher = match &name.descendant_root {
            Some(root) => descendant_match(root, &case_folded_regex(name.as_str()))?,
            None => regex_match(&protected_file_name_regex(name)),
        };
        writeln!(config, "(deny file-write* {matcher})")?;
    }

    match permissions.network {
        NetworkAccess::None => {}
        NetworkAccess::All => {
            config.push_str(
                r#"
; Allow network access
(allow network*)
"#,
            );
        }
        NetworkAccess::LocalhostPort(port) => {
            // Seatbelt rejects IP literals in `(remote tcp ...)` rules — it
            // only accepts `*` or `localhost` as the host part. The runtime
            // resolves correctly when the sandboxed process connects to
            // `127.0.0.1:<port>`, so this is a syntactic constraint, not a
            // routing one.
            config.push_str(&format!(
                r#"
; Allow outbound network only to the in-process proxy on localhost
(allow network-outbound (remote tcp "localhost:{port}"))
; Network binds (sandboxed process picking its own ephemeral source port)
(allow network-bind (local ip "localhost:*"))
"#,
            ));
            for allowed_tcp_port in allowed_tcp_ports {
                config.push_str(&format!(
                    r#"
; Allow raw outbound TCP to a granted destination port, on any host
(allow network-outbound (remote tcp "*:{allowed_tcp_port}"))
"#,
                ));
            }
            if !allowed_tcp_ports.is_empty() {
                config.push_str(
                    r#"
; A raw TCP grant means the command resolves hostnames itself (the proxy
; resolves them for proxied requests), and getaddrinfo on macOS asks
; mDNSResponder over this Unix socket rather than sending DNS packets.
(allow system-socket
    (socket-domain AF_UNIX))
(allow network-outbound
    (remote unix-socket
        (literal "/private/var/run/mDNSResponder")))
"#,
                );
            }
        }
    }

    // When outbound network is permitted at all, tools that do their own DNS
    // resolution, TLS trust evaluation, and network-configuration lookups need a
    // few more Mach services. Kept out of the base allowlist so a no-network
    // command can't reach them. Still an allowlist (mirrors Codex's Seatbelt
    // network policy) that excludes LaunchServices/launchd.
    //
    // These services run outside the sandbox with unrestricted network access.
    // `trustd` fetches the issuer and revocation URLs named in a certificate it
    // is asked to evaluate, so a command confined to the proxy can still use it
    // to send data to any host. A caller that needs the proxy's allowlist to
    // hold therefore leaves them out.
    let system_network_services = match permissions.network {
        NetworkAccess::None => false,
        NetworkAccess::LocalhostPort(_) => permissions.allow_system_network_services,
        NetworkAccess::All => true,
    };
    if system_network_services {
        config.push_str(
            r#"
; Extra Mach services for DNS / TLS-trust / network configuration, needed only
; when outbound network is permitted. Still an allowlist that excludes
; LaunchServices/launchd. If hostname resolution fails, add
; `com.apple.mDNSResponder`; if offline code-signature verification of loaded
; dylibs/plugins fails, move the trust services into the base block above.
(allow mach-lookup
    ; network / DNS configuration
    (global-name "com.apple.SystemConfiguration.configd")
    (global-name "com.apple.SystemConfiguration.DNSConfiguration")
    (global-name "com.apple.networkd")
    ; TLS certificate trust / keychain / revocation
    (global-name "com.apple.SecurityServer")
    (global-name "com.apple.trustd")
    (global-name "com.apple.trustd.agent")
    (global-name "com.apple.ocspd"))
"#,
        );
    }

    if !allowed_unix_socket_paths.is_empty() {
        config.push_str(
            r#"
; Allow local IPC to inherited Unix domain sockets. Seatbelt models this as
; network-outbound, but this does not permit IP networking or sending packets
; to other machines.
;
; `system-socket` only governs the `socket()` syscall (creating an AF_UNIX
; socket), which is harmless on its own. The capability that matters,
; `connect()`, stays gated by the per-path `network-outbound (remote
; unix-socket ...)` rules below, so `(deny default)` still blocks connecting to
; any socket not explicitly allow-listed.
(allow system-socket
    (socket-domain AF_UNIX))
"#,
        );

        for socket_path in allowed_unix_socket_paths {
            let escaped_path = escape_sandbox_path(socket_path)?;
            config.push_str(&format!(
                r#"(allow network-outbound
    (remote unix-socket
        (literal "{escaped_path}")))
"#
            ));
        }
    }

    Ok(config)
}

fn append_ordered_path_rules(config: &mut String, rules: &[OrderedPathRule]) -> Result<()> {
    for rule in rules {
        use OrderedPathAccess::*;
        let (read, write) = match rule.access {
            Hidden => ("deny", "deny"),
            ReadOnly => ("allow", "deny"),
            ReadWrite => ("allow", "allow"),
        };
        let path = rule.path.macos_canonical_path();
        let matcher = match &rule.matching {
            OrderedPathMatch::Subtree if path == Path::new("/") => {
                writeln!(config, "({read} file-read*)")?;
                writeln!(config, "({write} file-write*)")?;
                continue;
            }
            OrderedPathMatch::Subtree => format!("(subpath \"{}\")", escape_sandbox_path(path)?),
            OrderedPathMatch::DescendantName(name) => {
                descendant_match(path, &case_folded_regex(name.as_str()))?
            }
            OrderedPathMatch::DescendantNamePrefix {
                prefix,
                excluded_suffix,
            } => descendant_match(
                path,
                &format!(
                    "{}{}",
                    case_folded_regex(prefix.as_str()),
                    except_component_suffix(excluded_suffix)?,
                ),
            )?,
        };
        writeln!(config, "({read} file-read* {matcher})")?;
        writeln!(config, "({write} file-write* {matcher})")?;
    }

    // A path-based restriction is ineffective if a command can move it by
    // renaming its parent. Skip pins for restrictions wholly replaced later.
    let mut pinned = BTreeSet::new();
    let mut protect_missing_parents = BTreeSet::new();
    for (index, rule) in rules.iter().enumerate() {
        let path = rule.path.macos_canonical_path();
        if rule.access == OrderedPathAccess::ReadWrite
            || rules[index + 1..].iter().any(|later| {
                later.matching == OrderedPathMatch::Subtree
                    && path.starts_with(later.path.macos_canonical_path())
            })
        {
            continue;
        }
        let skip = usize::from(rule.matching == OrderedPathMatch::Subtree);
        pinned.extend(path.ancestors().skip(skip));
        if rule.access == OrderedPathAccess::ReadOnly && rule.matching == OrderedPathMatch::Subtree
        {
            protect_missing_parents.extend(path.ancestors().skip(1));
        }
    }
    for path in pinned {
        writeln!(
            config,
            "(deny file-write-unlink (literal \"{}\"))",
            escape_sandbox_path(path)?,
        )?;
    }
    for path in protect_missing_parents {
        writeln!(
            config,
            "(deny file-write-create (literal \"{}\"))",
            escape_sandbox_path(path)?,
        )?;
    }
    Ok(())
}

fn descendant_match(path: &Path, component: &str) -> Result<String> {
    let path = path.to_str().context("path contains invalid UTF-8")?;
    let base = case_folded_regex(path.trim_end_matches('/'));
    let regex = format!("^{base}(/[^/]+)*/{component}(/|$)");
    Ok(regex_match(&regex))
}

fn regex_match(mut pattern: &str) -> String {
    // Seatbelt rejects string literals of 1024 bytes or more. Case folding
    // can quadruple a path's length. Split before escaping, leaving room for
    // each byte to expand to two, so an escape sequence is never split.
    const CHUNK_SIZE: usize = 511;
    if pattern.len() <= CHUNK_SIZE {
        return format!("(regex \"{}\")", escape_sandbox_string(pattern));
    }
    let mut matcher = String::from("(regex (string-append");
    while !pattern.is_empty() {
        let (chunk, remaining) = pattern.split_at(pattern.floor_char_boundary(CHUNK_SIZE));
        matcher.push_str(" \"");
        matcher.push_str(&escape_sandbox_string(chunk));
        matcher.push('"');
        pattern = remaining;
    }
    matcher.push_str("))");
    matcher
}

fn except_component_suffix(excluded: &str) -> Result<String> {
    anyhow::ensure!(
        !excluded.is_empty() && excluded.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "excluded path suffix must contain only ASCII letters and digits",
    );
    // POSIX regexes have no lookahead. Match shorter, longer, or the first
    // differing character, without crossing a path separator.
    let mut alternatives = Vec::new();
    let mut prefix = String::new();
    for character in excluded.chars() {
        if !prefix.is_empty() {
            alternatives.push(prefix.clone());
        }
        alternatives.push(format!(
            "{prefix}[^/{}{}][^/]*",
            character.to_ascii_lowercase(),
            character.to_ascii_uppercase(),
        ));
        prefix.push_str(&case_folded_regex(&character.to_string()));
    }
    alternatives.push(format!("{prefix}[^/]+"));
    Ok(format!("({})?", alternatives.join("|")))
}

/// Escape a path for use inside a quoted Seatbelt string.
fn escape_sandbox_path(path: &Path) -> Result<String> {
    let path_str = path
        .to_str()
        .with_context(|| format!("path contains invalid UTF-8: {}", path.display()))?;
    Ok(escape_sandbox_string(path_str))
}

/// Escape text for use inside a double-quoted Seatbelt string literal.
fn escape_sandbox_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build a regex matching any absolute path whose final component is `name`.
///
/// Every regex metacharacter is backslash-escaped so the name matches
/// literally. ASCII letters become classes such as `[eE]` because APFS is
/// case-insensitive by default and Seatbelt's regex has no case-insensitive
/// flag. Non-ASCII characters are not case-folded.
fn protected_file_name_regex(name: &ProtectedFileName) -> String {
    format!("/{}$", case_folded_regex(name.as_str()))
}

fn case_folded_regex(text: &str) -> String {
    let mut regex = String::new();
    for character in text.chars() {
        if character.is_ascii_alphabetic() {
            regex.push('[');
            regex.push(character.to_ascii_lowercase());
            regex.push(character.to_ascii_uppercase());
            regex.push(']');
        } else {
            if r"\.^$|?*+()[]{}".contains(character) {
                regex.push('\\');
            }
            regex.push(character);
        }
    }
    regex
}

#[cfg(test)]
#[allow(
    clippy::disallowed_methods,
    reason = "tests run sandbox-exec synchronously to verify the generated Seatbelt config"
)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn wrap_invocation(
        program: &str,
        args: &[String],
        writable: &[&Path],
        protected: &[&Path],
        protected_names: &[ProtectedFileName],
        hidden: &[&Path],
        read_exceptions: &[&Path],
        sockets: &[&Path],
        ports: &[u16],
        permissions: SandboxPermissions,
    ) -> Result<(String, Vec<String>, SeatbeltConfigFile)> {
        wrap_invocation_with_paths(
            program,
            args,
            writable,
            protected,
            protected_names,
            hidden,
            read_exceptions,
            sockets,
            ports,
            permissions,
            &[],
        )
    }

    /// Strip SBPL comment lines (`;`-prefixed) from a generated Seatbelt profile
    /// so assertions match on the actual rules rather than on documentation.
    /// Several comments legitimately mention rule syntax (for example the
    /// blanket `(allow mach-lookup)` form they explain we avoid), which would
    /// otherwise cause a naive substring check to spuriously match.
    fn seatbelt_rules_only(config: &str) -> String {
        config
            .lines()
            .filter(|line| !line.trim_start().starts_with(';'))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn test_generate_seatbelt_config_contains_read_and_project_write_permissions_by_default() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains("(allow file-read*)"));
        assert!(config.contains("/Users/test/projects/myproject"));
        assert!(config.contains("(allow file-write*"));
        assert!(!config.contains("; Allow unrestricted filesystem writes"));
        assert!(!config.contains("(allow network*)"));
    }

    #[test]
    fn test_generate_seatbelt_config_allows_unrestricted_writes_when_fs_writes_allowed() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write: true,
            },
        )
        .unwrap();

        assert!(config.contains("(allow file-read*)"));
        assert!(config.contains("; Allow unrestricted filesystem writes"));
        assert!(config.contains("(allow file-write*)"));
        assert!(!config.contains("/Users/test/projects/myproject"));
        assert!(!config.contains("(allow network*)"));
    }

    #[test]
    fn test_generate_seatbelt_config_allows_terminal_ioctls_by_default() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains("(allow file-ioctl\n    (literal \"/dev/tty\")"));
        assert!(config.contains("/dev/ptmx"));
        assert!(config.contains("^/dev/ttys[0-9]+"));
    }

    #[test]
    fn test_generate_seatbelt_config_scopes_mach_lookup_and_excludes_escape_services() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();
        // Assert on the rules only: the mach-lookup comment intentionally spells
        // out the blanket `(allow mach-lookup)` form it avoids, which a raw
        // `config.contains` would match.
        let rules = seatbelt_rules_only(&config);

        // A scoped allowlist, never the blanket form — a blanket `(allow
        // mach-lookup)` would let a command reach LaunchServices/launchd and
        // escape the sandbox via `open`.
        assert!(rules.contains("(allow mach-lookup"));
        assert!(!rules.contains("(allow mach-lookup)"));
        assert!(rules.contains("com.apple.cfprefsd.daemon"));

        // The escape/abuse endpoints must fall through to `(deny default)`.
        assert!(!rules.contains("launchservicesd"));
        assert!(!rules.contains("com.apple.lsd"));
        assert!(!rules.contains("com.apple.pasteboard"));

        // Network-only services must not be granted without network.
        assert!(!rules.contains("com.apple.SecurityServer"));
        assert!(!rules.contains("com.apple.SystemConfiguration.configd"));
    }

    #[test]
    fn test_generate_seatbelt_config_adds_network_mach_services_when_network_allowed() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::All,
                allow_system_network_services: true,
                allow_fs_write: false,
            },
        )
        .unwrap();

        // DNS / TLS / network-config services appear only when network is allowed.
        assert!(config.contains("com.apple.SystemConfiguration.configd"));
        assert!(config.contains("com.apple.SecurityServer"));
        assert!(config.contains("com.apple.trustd"));
        assert!(config.contains("com.apple.trustd.agent"));
        // ...but never the escape endpoints.
        assert!(!config.contains("launchservicesd"));
    }

    #[test]
    fn test_generate_seatbelt_config_allows_unix_socket_paths_without_network() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let socket_path = PathBuf::from("/private/tmp/com.example.test/Listeners");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[socket_path.as_path()],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains("(allow system-socket"));
        assert!(config.contains("AF_UNIX"));
        assert!(config.contains("(allow network-outbound"));
        assert!(config.contains("remote unix-socket"));
        assert!(config.contains("(literal \"/private/tmp/com.example.test/Listeners\")"));
        assert!(!config.contains("(subpath \"/private/tmp/com.example.test/Listeners\")"));
        assert!(!config.contains("(allow network*)"));
    }

    #[test]
    fn test_sandbox_allows_connecting_to_allowed_unix_socket() {
        use std::io::ErrorKind;
        use std::os::unix::net::UnixListener;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        // Bind under `/tmp` rather than the default temp dir: macOS temp paths
        // (`/var/folders/...`) overflow the `sun_path` limit for Unix sockets.
        // `TempDir` still cleans up on drop, even if the test panics.
        let temp_dir = tempfile::Builder::new()
            .prefix("zed-sock-")
            .tempdir_in("/tmp")
            .unwrap();
        let socket_path = temp_dir.path().join("agent.sock");
        let listener = UnixListener::bind(&socket_path).expect("test socket should bind");
        listener
            .set_nonblocking(true)
            .expect("listener should switch to non-blocking");

        let canonical_socket_path = socket_path
            .canonicalize()
            .expect("bound socket path should canonicalize");

        // Accept (and immediately drop) a single connection, with a bounded wait
        // so the test can't hang if the sandbox blocks the connection instead.
        let accepted = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match listener.accept() {
                    Ok(_) => return true,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return false,
                }
            }
        });

        let (program, args, _config_file) = wrap_invocation(
            "/usr/bin/nc",
            &[
                "-U".to_string(),
                "-w".to_string(),
                "5".to_string(),
                socket_path.display().to_string(),
            ],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[socket_path.as_path(), canonical_socket_path.as_path()],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            accepted.join().unwrap(),
            "sandbox should allow connecting to the allow-listed unix socket: stderr={} stdout={}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout),
        );
    }

    #[test]
    fn test_generate_seatbelt_config_denies_protected_path_writes() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let protected = dir.join(".gitignore");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[protected.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains("(deny file-write*"));
        assert!(!config.contains("file-read-data"));
        assert!(config.contains("(subpath \"/Users/test/projects/myproject/.gitignore\")"));
        // `subpath` already covers the path itself, so no redundant `literal`.
        assert!(!config.contains("(literal \"/Users/test/projects/myproject/.gitignore\")"));
    }

    #[test]
    fn test_sandbox_allows_protected_path_reads_but_blocks_writes() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        // Canonicalize so the policy paths resolve the macOS `/var` -> `/private/var`
        // symlink; Seatbelt matches rules against the resolved path, as production
        // does via `HostFilesystemLocation`.
        let dir = std::fs::canonicalize(temp_dir.path()).unwrap();
        let protected_file = dir.join(".gitignore");
        std::fs::write(&protected_file, "target\n").unwrap();

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!(
                    "test -e '{}' && cat '{}' >/dev/null 2>&1 && ! sh -c 'echo changed > {}'",
                    protected_file.display(),
                    protected_file.display(),
                    protected_file.display(),
                ),
            ],
            &[dir.as_path()],
            &[protected_file.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow protected reads but deny protected writes: stderr={} stdout={}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout),
        );
        assert_eq!(
            std::fs::read_to_string(&protected_file).unwrap(),
            "target\n"
        );
    }

    #[test]
    fn test_sandbox_blocks_protected_paths_even_when_fs_writes_allowed() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        // See the sibling protected-path test: canonicalize so policy paths resolve
        // the macOS `/var` -> `/private/var` symlink that Seatbelt matches against.
        let dir = std::fs::canonicalize(temp_dir.path()).unwrap();
        let protected_file = dir.join(".gitignore");
        std::fs::write(&protected_file, "target\n").unwrap();

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!(
                    "cat '{}' >/dev/null 2>&1 && ! sh -c 'echo changed > {}'",
                    protected_file.display(),
                    protected_file.display(),
                ),
            ],
            &[dir.as_path()],
            &[protected_file.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write: true,
            },
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "protected paths should stay readable but not writable even with unrestricted writes: stderr={} stdout={}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout),
        );
        assert_eq!(
            std::fs::read_to_string(&protected_file).unwrap(),
            "target\n"
        );
    }

    #[test]
    fn test_generate_seatbelt_config_denies_unlinking_protected_path_ancestors() {
        let config = generate_seatbelt_config(
            &[Path::new("/work")],
            &[
                Path::new("/work/repo/.git/config"),
                Path::new("/work/repo/.git/hooks"),
            ],
            &[],
            &[Path::new("/work/secrets/key")],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains(
            r#"(deny file-write-unlink
    (literal "/")
    (literal "/work")
    (literal "/work/repo")
    (literal "/work/repo/.git")
    (literal "/work/secrets"))"#
        ));
        assert!(config.contains(
            r#"(deny file-write-create
    (literal "/")
    (literal "/work")
    (literal "/work/repo")
    (literal "/work/repo/.git"))"#
        ));
    }

    #[test]
    fn test_sandbox_blocks_moving_protected_paths_by_renaming_an_ancestor() {
        // Each case renames a directory above the protected paths, writes to
        // them at the Git directory's moved location, and renames it back.
        let cases = [
            ("the Git directory", "repo/.git", "repo/moved", "repo/moved"),
            ("the repository", "repo", "moved", "moved/.git"),
            (
                "the writable root",
                "../work",
                "../moved",
                "../moved/repo/.git",
            ),
        ];

        for allow_fs_write in [false, true] {
            for (description, from, to, moved_git_dir) in cases {
                let temp_dir = tempfile::tempdir().unwrap();
                // Canonicalize so policy paths resolve the macOS `/var` ->
                // `/private/var` symlink that Seatbelt matches against.
                let work = std::fs::canonicalize(temp_dir.path()).unwrap().join("work");
                let git_dir = work.join("repo/.git");
                std::fs::create_dir_all(git_dir.join("hooks")).unwrap();
                std::fs::write(git_dir.join("config"), "original\n").unwrap();
                std::fs::write(git_dir.join("hooks/pre-commit"), "original\n").unwrap();

                let output = run_sandboxed_shell(
                    &work,
                    &[work.join("repo/.git/config"), work.join("repo/.git/hooks")],
                    &[],
                    allow_fs_write,
                    &format!(
                        "echo ok > ordinary; mv {from} {to}; \
                         echo evil > {moved_git_dir}/config; \
                         echo evil > {moved_git_dir}/hooks/pre-commit; \
                         mv {to} {from}"
                    ),
                );

                let context = format!(
                    "renaming {description} (allow_fs_write: {allow_fs_write}): stderr={}",
                    String::from_utf8_lossy(&output.stderr),
                );
                assert_eq!(
                    std::fs::read_to_string(work.join("ordinary"))
                        .ok()
                        .as_deref(),
                    Some("ok\n"),
                    "ordinary file should stay writable: {context}"
                );
                for protected_file in ["config", "hooks/pre-commit"] {
                    assert_eq!(
                        std::fs::read_to_string(git_dir.join(protected_file))
                            .ok()
                            .as_deref(),
                        Some("original\n"),
                        "{protected_file} should be untouched: {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_sandbox_blocks_supplying_a_missing_directory_above_a_protected_path() {
        // Nothing above the protected path exists yet. Each case tries to
        // put content prepared elsewhere where the protected path will be
        // looked up.
        let prepare = "mkdir -p evil/b/hooks && echo evil > evil/b/hooks/pre-commit";
        let cases = [
            ("a symlink", "ln -s evil a"),
            ("a renamed directory", "mv evil a"),
            ("a renamed symlink", "ln -s evil link && mv link a"),
            ("a symlink one level down", "mkdir a && ln -s ../evil/b a/b"),
            (
                "a renamed directory one level down",
                "mkdir a && mv evil/b a/b",
            ),
        ];

        for allow_fs_write in [false, true] {
            for (description, attempt) in cases {
                let temp_dir = tempfile::tempdir().unwrap();
                let work = std::fs::canonicalize(temp_dir.path()).unwrap().join("work");
                std::fs::create_dir(&work).unwrap();

                let output = run_sandboxed_shell(
                    &work,
                    &[work.join("a/b/hooks")],
                    &[],
                    allow_fs_write,
                    &format!("{prepare}; {attempt}"),
                );

                assert!(
                    !work.join("a/b/hooks/pre-commit").exists(),
                    "supplying {description} (allow_fs_write: {allow_fs_write}) should not \
                     put a hook at the protected path: stderr={}",
                    String::from_utf8_lossy(&output.stderr),
                );
            }
        }
    }

    #[test]
    fn test_sandbox_blocks_reading_a_hidden_path_by_renaming_an_ancestor() {
        for allow_fs_write in [false, true] {
            let temp_dir = tempfile::tempdir().unwrap();
            let work = std::fs::canonicalize(temp_dir.path()).unwrap().join("work");
            std::fs::create_dir_all(work.join("private")).unwrap();
            std::fs::write(work.join("private/secret"), "secret\n").unwrap();

            let output = run_sandboxed_shell(
                &work,
                &[],
                &[work.join("private/secret")],
                allow_fs_write,
                "echo ok > private/ordinary; mv private moved; cat moved/secret > leaked",
            );

            let context = format!(
                "allow_fs_write: {allow_fs_write}: stderr={}",
                String::from_utf8_lossy(&output.stderr),
            );
            assert_eq!(
                std::fs::read_to_string(work.join("private/ordinary"))
                    .ok()
                    .as_deref(),
                Some("ok\n"),
                "a sibling of the hidden path should stay writable: {context}"
            );
            assert_ne!(
                std::fs::read_to_string(work.join("leaked")).ok().as_deref(),
                Some("secret\n"),
                "the hidden file should not be readable: {context}"
            );
        }
    }

    #[test]
    fn test_sandbox_blocks_creating_protected_path_whose_parents_are_missing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let work = std::fs::canonicalize(temp_dir.path()).unwrap().join("work");
        std::fs::create_dir(&work).unwrap();
        // Name the protected path through a symlink, so it only matches the path
        // the command writes if its missing components are resolved through the
        // nearest existing ancestor.
        let link = work.with_file_name("link");
        std::os::unix::fs::symlink(&work, &link).unwrap();
        let protected =
            crate::HostFilesystemLocation::capture(link.join("a/b/c")).expect("capture a/b/c");

        let output = run_sandboxed_shell(
            &work,
            &[protected.macos_canonical_path().to_path_buf()],
            &[],
            false,
            "echo ok > sibling; mkdir -p a/b && echo x > a/b/c",
        );

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            std::fs::read_to_string(work.join("sibling"))
                .ok()
                .as_deref(),
            Some("ok\n"),
            "sibling should stay writable: stderr={stderr}"
        );
        assert!(
            !work.join("a/b/c").exists(),
            "protected path should not be created: stderr={stderr}"
        );
    }

    #[test]
    fn test_sandbox_allows_git_operations_with_protected_git_metadata() {
        let temp_dir = tempfile::tempdir().unwrap();
        let work = std::fs::canonicalize(temp_dir.path()).unwrap();
        let repo = work.join("repo");
        let linked = work.join("linked");
        let git = |directory: &Path, arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory)
                .envs(GIT_TEST_ENVIRONMENT)
                .output()
                .expect("failed to run git");
            assert!(
                output.status.success(),
                "git {arguments:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(repo.join("file.txt"), "one\n").unwrap();
        git(&repo, &["add", "file.txt"]);
        git(&repo, &["commit", "--quiet", "-m", "initial"]);

        let main_protected_paths = [repo.join(".git/config"), repo.join(".git/hooks")];
        let output = run_sandboxed_shell(
            &work,
            &main_protected_paths,
            &[],
            false,
            "git init --quiet --initial-branch=main nested \
             && cd repo \
             && echo two >> file.txt \
             && git add file.txt \
             && git commit --quiet -m second \
             && git branch feature \
             && git pack-refs --all \
             && git gc --quiet \
             && git worktree add --quiet ../linked feature",
        );
        assert!(
            output.status.success(),
            "git should work in a checkout with protected metadata: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(work.join("nested/.git/HEAD").exists());
        assert!(repo.join(".git/packed-refs").exists());
        assert!(linked.join("file.txt").exists());

        let linked_git_dir = repo.join(".git/worktrees/linked");
        let mut linked_protected_paths = main_protected_paths.to_vec();
        linked_protected_paths.extend([
            linked.join(".git"),
            linked_git_dir.join("commondir"),
            linked_git_dir.join("gitdir"),
            linked_git_dir.join("config"),
            linked_git_dir.join("hooks"),
        ]);
        let output = run_sandboxed_shell(
            &work,
            &linked_protected_paths,
            &[],
            false,
            "cd linked \
             && echo three >> file.txt \
             && git commit --quiet -am third \
             && git worktree add --quiet -b another ../another",
        );
        assert!(
            output.status.success(),
            "git should work in a linked worktree with protected metadata: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(linked.join("file.txt")).unwrap(),
            "one\ntwo\nthree\n"
        );
    }

    #[test]
    fn test_sandbox_blocks_every_write_to_protected_file_names() {
        struct Case {
            description: &'static str,
            envrc_exists: bool,
            command: &'static str,
            target: &'static str,
        }
        let cases = [
            Case {
                description: "create at the writable root",
                envrc_exists: false,
                command: "echo x > .envrc",
                target: ".envrc",
            },
            Case {
                description: "create in a directory made by the same command",
                envrc_exists: false,
                command: "mkdir -p nested/deeper && echo x > nested/deeper/.envrc",
                target: "nested/deeper/.envrc",
            },
            Case {
                description: "create with different ASCII case",
                envrc_exists: false,
                command: "echo x > .ENVRC",
                target: ".ENVRC",
            },
            Case {
                description: "append to an existing file",
                envrc_exists: true,
                command: "echo x >> .envrc",
                target: ".envrc",
            },
            Case {
                description: "delete an existing file",
                envrc_exists: true,
                command: "rm .envrc",
                target: ".envrc",
            },
            Case {
                description: "rename another file onto it",
                envrc_exists: true,
                command: "mv other .envrc",
                target: ".envrc",
            },
            Case {
                description: "create a hard link with the name",
                envrc_exists: false,
                command: "ln other .envrc",
                target: ".envrc",
            },
            Case {
                description: "create a symlink with the name",
                envrc_exists: false,
                command: "ln -s other .envrc",
                target: ".envrc",
            },
        ];
        let protected_names = [ProtectedFileName::new(".envrc").unwrap()];

        for allow_fs_write in [false, true] {
            for case in &cases {
                let temp_dir = tempfile::tempdir().unwrap();
                // Canonicalize so the writable subpath resolves the macOS `/var`
                // -> `/private/var` symlink that Seatbelt matches against.
                let dir = std::fs::canonicalize(temp_dir.path()).unwrap();
                std::fs::write(dir.join("other"), "other\n").unwrap();
                if case.envrc_exists {
                    std::fs::write(dir.join(".envrc"), "original\n").unwrap();
                }

                let (program, args, _config_file) = wrap_invocation(
                    "/bin/sh",
                    &[
                        "-c".to_string(),
                        format!("echo ok > ordinary && {}", case.command),
                    ],
                    &[dir.as_path()],
                    &[],
                    &protected_names,
                    &[],
                    &[],
                    &[],
                    &[],
                    SandboxPermissions {
                        network: NetworkAccess::None,
                        allow_system_network_services: true,
                        allow_fs_write,
                    },
                )
                .unwrap();
                let output = std::process::Command::new(&program)
                    .args(&args)
                    .current_dir(&dir)
                    .output()
                    .expect("failed to execute sandbox-exec");

                let context = format!(
                    "{} (allow_fs_write: {allow_fs_write}): stderr={}",
                    case.description,
                    String::from_utf8_lossy(&output.stderr),
                );
                assert!(!output.status.success(), "should be denied: {context}");
                assert_eq!(
                    std::fs::read_to_string(dir.join("ordinary"))
                        .ok()
                        .as_deref(),
                    Some("ok\n"),
                    "ordinary file should stay writable: {context}"
                );
                let target = dir.join(case.target);
                if case.envrc_exists {
                    assert_eq!(
                        std::fs::read_to_string(&target).ok().as_deref(),
                        Some("original\n"),
                        "existing file should be untouched: {context}"
                    );
                } else {
                    assert!(
                        std::fs::symlink_metadata(&target).is_err(),
                        "file should not have been created: {context}"
                    );
                }
            }
        }
    }

    #[test]
    fn scoped_name_under_long_worktree_root() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory
            .path()
            .canonicalize()?
            .join("a".repeat(150))
            .join(format!("{}+é\"", "b".repeat(150)));
        std::fs::create_dir_all(&root)?;
        let location = crate::HostFilesystemLocation::capture(&root)?;
        let name = ProtectedFileName::new(".zed")?.descendants_of(&location)?;
        let (program, args, _config) = wrap_invocation(
            "/bin/sh",
            &["-c".into(), "mkdir nested && ! mkdir nested/.zed".into()],
            &[&root],
            &[],
            &[name],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )?;
        let output = std::process::Command::new(program)
            .args(args)
            .current_dir(&root)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(root.join("nested").is_dir());
        assert!(!root.join("nested/.zed").exists());
        Ok(())
    }

    #[test]
    fn test_protected_file_name_with_regex_metacharacters_matches_literally() {
        let name = ProtectedFileName::new("a.b+c").unwrap();
        assert_eq!(protected_file_name_regex(&name), r"/[aA]\.[bB]\+[cC]$");

        let temp_dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(temp_dir.path()).unwrap();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                // `axbbc` would match the unescaped regex `a.b+c`.
                "echo ok > axbbc && echo ok > a.bbc && ! sh -c 'echo x > a.b+c' 2>/dev/null"
                    .to_string(),
            ],
            &[dir.as_path()],
            &[],
            &[name],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();
        let output = std::process::Command::new(&program)
            .args(&args)
            .current_dir(&dir)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "only the literal name should be protected: stderr={}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(dir.join("axbbc").exists());
        assert!(dir.join("a.bbc").exists());
        assert!(!dir.join("a.b+c").exists());
    }

    #[test]
    fn test_generate_seatbelt_config_contains_network_when_allowed() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::All,
                allow_system_network_services: true,
                allow_fs_write: false,
            },
        )
        .unwrap();

        assert!(config.contains("(allow network*)"));
        assert!(config.contains("/Users/test/projects/myproject"));
        assert!(config.contains("(allow file-write*"));
        assert!(!config.contains("; Allow unrestricted filesystem writes"));
    }

    #[test]
    fn test_generate_seatbelt_config_localhost_port_narrows_network() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let config = generate_seatbelt_config(
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::LocalhostPort(54321),
                allow_system_network_services: true,
                allow_fs_write: false,
            },
        )
        .unwrap();

        // Only the loopback proxy port is reachable; no blanket network rule.
        assert!(config.contains("(allow network-outbound (remote tcp \"localhost:54321\"))"));
        assert!(config.contains("(allow network-bind (local ip \"localhost:*\"))"));
        assert!(!config.contains("(allow network*)"));
        assert!(!seatbelt_rules_only(&config).contains("mDNSResponder"));
    }

    #[test]
    fn test_generate_seatbelt_config_system_network_services_follow_the_permission() {
        let dir = PathBuf::from("/Users/test/projects/myproject");
        let services = [
            "com.apple.SystemConfiguration.configd",
            "com.apple.SystemConfiguration.DNSConfiguration",
            "com.apple.networkd",
            "com.apple.SecurityServer",
            "com.apple.trustd",
            "com.apple.trustd.agent",
            "com.apple.ocspd",
        ];
        // Whether the services are reachable for each network mode with the
        // permission off and on. Only the proxy mode leaves it to the caller.
        let cases = [
            (NetworkAccess::None, [false, false]),
            (NetworkAccess::LocalhostPort(54321), [false, true]),
            (NetworkAccess::All, [true, true]),
        ];

        for (network, reachable) in cases {
            for (allow_system_network_services, reachable) in
                [false, true].into_iter().zip(reachable)
            {
                let config = generate_seatbelt_config(
                    &[dir.as_path()],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    &[],
                    SandboxPermissions {
                        network,
                        allow_system_network_services,
                        allow_fs_write: false,
                    },
                )
                .unwrap();
                let rules = seatbelt_rules_only(&config);
                for service in services {
                    assert_eq!(
                        rules.contains(&format!("(global-name \"{service}\")")),
                        reachable,
                        "{service} with {network:?} and \
                         allow_system_network_services: {allow_system_network_services}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_generate_seatbelt_config_allows_granted_tcp_ports_and_dns_with_proxy() {
        let config = seatbelt_rules_only(
            &generate_seatbelt_config(
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[22, 5432],
                SandboxPermissions {
                    network: NetworkAccess::LocalhostPort(54321),
                    allow_system_network_services: true,
                    allow_fs_write: false,
                },
            )
            .unwrap(),
        );

        assert!(config.contains("(allow network-outbound (remote tcp \"localhost:54321\"))"));
        assert!(config.contains("(allow network-outbound (remote tcp \"*:22\"))"));
        assert!(config.contains("(allow network-outbound (remote tcp \"*:5432\"))"));
        assert!(config.contains("(literal \"/private/var/run/mDNSResponder\")"));
        assert!(!config.contains("(allow network*)"));

        // Port grants only widen a proxy-restricted network.
        let blocked = seatbelt_rules_only(
            &generate_seatbelt_config(
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[22],
                SandboxPermissions::default(),
            )
            .unwrap(),
        );
        assert!(!blocked.contains("*:22"));
        assert!(!blocked.contains("mDNSResponder"));
    }

    #[test]
    fn test_generate_seatbelt_config_emits_one_subpath_per_writable_directory() {
        let project_dir = PathBuf::from("/Users/test/projects/myproject");
        let scratch_dir = PathBuf::from("/private/tmp/zed-agent-command");
        let config = generate_seatbelt_config(
            &[project_dir.as_path(), scratch_dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert!(config.contains("/Users/test/projects/myproject"));
        assert!(config.contains("/private/tmp/zed-agent-command"));
        assert!(!config.contains("; Allow unrestricted filesystem writes"));
        assert!(!config.contains("(allow network*)"));
    }

    #[test]
    fn test_escape_sandbox_path_handles_special_chars() {
        let path = PathBuf::from("/path/with\"quotes");
        let escaped = escape_sandbox_path(&path).unwrap();
        assert_eq!(escaped, "/path/with\\\"quotes");
    }

    #[cfg(unix)]
    #[test]
    fn test_escape_sandbox_path_rejects_invalid_utf8() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let path = PathBuf::from(OsString::from_vec(b"/path/with/invalid/\xFF".to_vec()));
        let error = escape_sandbox_path(&path).unwrap_err();

        assert!(error.to_string().contains("invalid UTF-8"));
    }

    #[test]
    fn test_wrap_invocation_structure() {
        let temp_dir = tempfile::tempdir().unwrap();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &["-c".to_string(), "echo hello".to_string()],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        assert_eq!(program, "/usr/bin/sandbox-exec");
        assert_eq!(args[0], "-f");
        // args[1] is the temp file path
        assert_eq!(args[2], "/bin/sh");
        assert_eq!(args[3], "-c");
        assert_eq!(args[4], "echo hello");
    }

    #[test]
    fn test_sandbox_allows_read_everywhere() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &["-c".to_string(), "cat /etc/hosts".to_string()],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow reading /etc/hosts: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_sandbox_allows_dev_null_redirection_by_default() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &["-c".to_string(), "echo test 2>/dev/null".to_string()],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow redirecting to /dev/null by default: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_sandbox_allows_dev_null_redirection_when_fs_writes_allowed() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &["-c".to_string(), "echo test 2>/dev/null".to_string()],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write: true,
            },
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow redirecting to /dev/null: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn test_sandbox_allows_write_to_project_directory_when_fs_writes_allowed() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        let test_file = temp_dir.path().join("test_write.txt");

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("echo 'hello' > '{}'", test_file.display()),
            ],
            &[temp_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write: true,
            },
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow writing to project dir: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(test_file.exists(), "file should have been created");
    }

    #[test]
    fn test_sandbox_allows_write_to_any_listed_writable_directory() {
        use std::process::Command;

        let project_dir = tempfile::tempdir().unwrap();
        let scratch_dir = tempfile::tempdir().unwrap();
        // Canonicalize so the writable subpaths resolve the macOS `/var` ->
        // `/private/var` symlink that Seatbelt matches against.
        let project_path = std::fs::canonicalize(project_dir.path()).unwrap();
        let scratch_path = std::fs::canonicalize(scratch_dir.path()).unwrap();
        let test_file = scratch_path.join("test_write.txt");

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("echo 'hello' > '{}'", test_file.display()),
            ],
            &[project_path.as_path(), scratch_path.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow writing to a non-first writable directory: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(test_file.exists(), "file should have been created");
    }

    #[test]
    fn test_sandbox_allows_write_to_project_directory_by_default() {
        use std::process::Command;

        let temp_dir = tempfile::tempdir().unwrap();
        // Canonicalize so the writable subpath resolves the macOS `/var` ->
        // `/private/var` symlink that Seatbelt matches against.
        let dir = std::fs::canonicalize(temp_dir.path()).unwrap();
        let test_file = dir.join("test_write.txt");

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("echo 'hello' > '{}'", test_file.display()),
            ],
            &[dir.as_path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow writing to project dir by default: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(test_file.exists(), "file should have been created");
    }

    #[test]
    fn test_sandbox_allows_write_to_system_tmp_when_fs_writes_allowed() {
        use std::process::Command;

        let project_dir = tempfile::tempdir().unwrap();
        let test_file = PathBuf::from("/tmp/zed-sandbox-write-test");
        let _ = std::fs::remove_file(&test_file);

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("echo 'hello' > '{}'", test_file.display()),
            ],
            &[project_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write: true,
            },
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            output.status.success(),
            "sandbox should allow writing to system tmp when filesystem writes are allowed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(test_file.exists(), "file should have been created");
        let _ = std::fs::remove_file(&test_file);
    }

    #[test]
    fn test_sandbox_denies_write_outside_project_directory_by_default() {
        use std::process::Command;

        let project_dir = tempfile::tempdir().unwrap();
        let forbidden_file = std::env::home_dir()
            .unwrap()
            .join(".zed-sandbox-forbidden-write-test");
        let _ = std::fs::remove_file(&forbidden_file);

        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("echo 'hello' > '{}'", forbidden_file.display()),
            ],
            &[project_dir.path()],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            SandboxPermissions::default(),
        )
        .unwrap();

        let output = Command::new(&program)
            .args(&args)
            .output()
            .expect("failed to execute sandbox-exec");

        assert!(
            !output.status.success(),
            "sandbox should deny writing outside project dir when filesystem writes are not allowed"
        );
        assert!(
            !forbidden_file.exists(),
            "file should not have been created"
        );
    }

    /// Isolates `git` from the user's global and system configuration, which
    /// could enable commit signing or hooks that need access outside the test.
    const GIT_TEST_ENVIRONMENT: [(&str, &str); 6] = [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ];

    fn run_sandboxed_shell(
        writable_directory: &Path,
        protected_paths: &[PathBuf],
        paths_disallowing_reads: &[PathBuf],
        allow_fs_write: bool,
        script: &str,
    ) -> std::process::Output {
        let protected_paths: Vec<&Path> = protected_paths.iter().map(PathBuf::as_path).collect();
        let paths_disallowing_reads: Vec<&Path> = paths_disallowing_reads
            .iter()
            .map(PathBuf::as_path)
            .collect();
        let (program, args, _config_file) = wrap_invocation(
            "/bin/sh",
            &["-c".to_string(), script.to_string()],
            &[writable_directory],
            &protected_paths,
            &[],
            &paths_disallowing_reads,
            &[],
            &[],
            &[],
            SandboxPermissions {
                network: NetworkAccess::None,
                allow_system_network_services: true,
                allow_fs_write,
            },
        )
        .unwrap();
        std::process::Command::new(&program)
            .args(&args)
            .current_dir(writable_directory)
            .envs(GIT_TEST_ENVIRONMENT)
            .output()
            .expect("failed to execute sandbox-exec")
    }
}
