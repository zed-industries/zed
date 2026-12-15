use agent_client_protocol::{schema::MaybeUndefined, v1::schema as acp_v1, v2::schema as acp_v2};
use anyhow::{Result, bail};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{App, AppContext, AsyncApp, Context, Entity, Task};
use http_proxy::Allowlist;
use language::LanguageRegistry;
use markdown::Markdown;
use project::Project;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap as StdHashMap,
    path::PathBuf,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use task::Shell;
use terminal::CapturedOutput;
use util::get_default_system_shell_preferring_bash;

/// Request to run a terminal command inside an OS-level sandbox.
///
/// Passed to [`super::AcpThread::create_terminal`]. The actual sandboxing
/// mechanism is platform-specific (macOS Seatbelt; Linux Bubblewrap; Windows
/// Process Security Environment), so callers describe the *intent* with plain data
/// here rather than constructing platform-specific types directly.
///
/// Default is the fully-sandboxed run (no network, project-only writes).
/// Setting `network` / `allow_fs_write` requests a relaxation; the caller is
/// responsible for having obtained user approval before reaching this point.
#[derive(Clone, Debug, Default)]
pub struct SandboxWrap {
    /// Directory subtrees the sandbox should allow writes to. Pass the
    /// project's worktree paths (and any per-command scratch directory)
    /// here — *not* the command's working directory, which is model-
    /// controlled and would let the model widen its own writable scope.
    pub writable_paths: Vec<PathBuf>,
    /// Additional write subtrees the user explicitly approved for this
    /// command (per-path write grants). Kept separate from `writable_paths`
    /// to make the trust boundary explicit: these originate from
    /// model-requested paths that passed a user-approval prompt. They are
    /// merged with `writable_paths` when generating the sandbox policy.
    ///
    /// Each grant carries the canonical target it resolved to at approval
    /// time; enforcement rebuilds the location via a verifying reopen (see
    /// [`granted_write_path_to_location`]) rather than re-resolving the bare
    /// requested path, which closes a symlink TOCTOU.
    pub extra_write_paths: Vec<settings::GrantedWritePath>,
    /// Outbound network access explicitly approved for this command.
    pub network: SandboxNetworkAccess,
    /// Additional paths that should remain readable but not writable, even when
    /// they fall under writable paths.
    pub protected_paths: Vec<PathBuf>,
    /// Allow unrestricted filesystem writes except for protected paths (ignores
    /// ordinary writable paths).
    pub allow_fs_write: bool,
}

#[derive(Clone, Debug, Default)]
pub enum SandboxNetworkAccess {
    /// Block all outbound network access.
    #[default]
    None,
    /// Allow only hosts in this allowlist, enforced by routing HTTP/HTTPS
    /// through an in-process proxy and confining the command to the proxy's
    /// loopback port.
    Restricted(Allowlist),
    /// Allow unrestricted outbound network access.
    All,
}

/// A structured, serializable reason the OS sandbox could not be created for a
/// command. Mirrors the Linux Bubblewrap failure modes (plus an `Other` catch-all,
/// which Windows uses); surfaced to the user
/// (and persisted in tool-call metadata) so the UI can
/// explain what went wrong.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxCreationError {
    /// No usable `bwrap` binary was found on `PATH`.
    BwrapNotFound,
    /// The only `bwrap` found is setuid-root, which Zed refuses to run.
    SetuidRejected,
    /// `bwrap` is present but couldn't set up the sandbox (typically because
    /// unprivileged user namespaces are disabled).
    SandboxProbeFailed,
    /// Any other failure, with a human-readable description.
    Other(String),
}

impl From<sandbox::SandboxError> for SandboxCreationError {
    fn from(error: sandbox::SandboxError) -> Self {
        match error {
            sandbox::SandboxError::BwrapNotFound => Self::BwrapNotFound,
            sandbox::SandboxError::BwrapSetuidRejected => Self::SetuidRejected,
            sandbox::SandboxError::SandboxProbeFailed => Self::SandboxProbeFailed,
            error => Self::Other(error.to_string()),
        }
    }
}

impl SandboxCreationError {
    /// A short, user-facing explanation of why the sandbox couldn't be created,
    /// suitable for display in the agent panel.
    pub fn user_facing_message(&self) -> String {
        match self {
            SandboxCreationError::BwrapNotFound => {
                "No usable `bwrap` binary was found on your PATH. Install Bubblewrap to let \
                 the agent sandbox terminal commands."
                    .to_string()
            }
            SandboxCreationError::SetuidRejected => {
                "The only `bwrap` available is setuid-root, which Zed refuses to run. Install \
                 a non-setuid Bubblewrap to let the agent sandbox terminal commands."
                    .to_string()
            }
            SandboxCreationError::SandboxProbeFailed => {
                "`bwrap` is installed but couldn't create a sandbox, likely because \
                 unprivileged user namespaces are disabled on this system."
                    .to_string()
            }
            SandboxCreationError::Other(message) => message.clone(),
        }
    }

    /// The slug of the sandboxing docs section that best explains how to resolve
    /// this failure, for deep-linking from the UI. Pair with
    /// `client::zed_urls::sandboxing_docs`.
    pub fn docs_section(&self) -> &'static str {
        match self {
            // Both "no bwrap" and "only a setuid-root bwrap" are resolved by
            // installing a non-setuid Bubblewrap.
            SandboxCreationError::BwrapNotFound | SandboxCreationError::SetuidRejected => {
                "installing-bubblewrap"
            }
            // A failed probe on Linux is almost always disabled unprivileged
            // user namespaces, which the Ubuntu-specific section covers.
            SandboxCreationError::SandboxProbeFailed => "installing-bubblewrap-ubuntu",
            // Catch-all (includes Windows messages): point at the platform
            // overview for the current OS.
            SandboxCreationError::Other(_) => {
                if cfg!(target_os = "windows") {
                    "windows"
                } else {
                    "linux"
                }
            }
        }
    }
}

/// Rebuild a user-approved write grant into an enforceable
/// [`sandbox::HostFilesystemLocation`].
///
/// When the grant carries a resolved canonical (the normal case, established at
/// approval time), the location is rebuilt via a verifying
/// [`sandbox::HostFilesystemLocation::reopen`] — the load-bearing step of the
/// TOCTOU fix. A legacy bare-string grant (no resolved canonical) falls back to
/// a fresh [`sandbox::HostFilesystemLocation::capture`].
pub fn granted_write_path_to_location(
    granted: &settings::GrantedWritePath,
) -> std::io::Result<sandbox::HostFilesystemLocation> {
    match &granted.resolved {
        Some(resolved) => sandbox::HostFilesystemLocation::reopen(&granted.requested, resolved),
        None => sandbox::HostFilesystemLocation::capture(&granted.requested),
    }
}

/// Rebuild a grant for enforcement, or log and drop it (fail-closed) if it
/// can't be verified.
///
/// A failure here is frequently the symlink-TOCTOU defense firing: the grant's
/// canonical was redirected or replaced by a symlink since approval, so
/// [`sandbox::HostFilesystemLocation::reopen`] refuses it. That is a
/// security-relevant event, so it must be logged rather than silently
/// swallowed. The grant is dropped (the command runs without it) rather than
/// bound unverified.
///
/// Only for **display** policies (the sandbox-status UI), where a stale grant
/// should simply not be shown. Enforcement must not drop grants silently — a
/// command would run with less access than the user approved with no signal —
/// so [`SandboxWrap::to_policy`] uses the erroring
/// [`granted_write_path_to_location`] instead.
pub fn granted_write_path_to_location_or_log(
    granted: &settings::GrantedWritePath,
) -> Option<sandbox::HostFilesystemLocation> {
    granted_write_path_to_location(granted)
        .inspect_err(|error| {
            log::warn!(
                "dropping sandbox write grant {}: {error}",
                granted.requested.display()
            );
        })
        .ok()
}

impl SandboxWrap {
    /// Whether the OS sandbox for this request can actually be created right now,
    /// returning a structured [`SandboxCreationError`] when it can't.
    ///
    /// The sandbox implementation never runs a command unsandboxed on its own —
    /// it aborts if it can't create the sandbox. This lets a caller decide, up
    /// front, whether to run sandboxed, fall back to an unsandboxed run
    /// (fail-open), or refuse (fail-closed). It runs a brief probe subprocess on
    /// Linux, so call it off the main thread. On platforms whose sandbox can't
    /// fail to set up this way it always returns `Ok`.
    pub fn can_create_sandbox(&self) -> Result<(), SandboxCreationError> {
        let policy = self
            .to_policy()
            .map_err(|error| SandboxCreationError::Other(format!("{error:#}")))?;
        sandbox::Sandbox::can_create(&policy).map_err(SandboxCreationError::from)
    }

    /// Translate this request into the cross-platform [`sandbox::SandboxPolicy`].
    ///
    /// This is the enforcement-policy construction point, so it **captures** each
    /// grant as a [`sandbox::HostFilesystemLocation`] (pinning the inode / canonical
    /// path) rather than passing a re-resolvable path.
    ///
    /// This function has **no filesystem side effects**: it never creates paths,
    /// and it **fails** (rather than silently narrowing the policy) when a
    /// writable path or approved grant can't be captured — running anyway would
    /// give the command silently less access than the model and user were told
    /// it has. On Linux a writable grant that doesn't exist can't be captured
    /// (bwrap can't bind a missing path); the sanctioned way to get a grant to a
    /// new directory is the `create_directory` tool, which creates it (pinning
    /// the inode) before the grant is recorded. On macOS a missing leaf still
    /// canonicalizes, so such grants are captured directly.
    ///
    /// It is used both by the side-effect-free [`Self::can_create_sandbox`] probe
    /// and by real sandbox construction, and must behave identically.
    ///
    /// A grant failure here can also be the symlink-TOCTOU defense firing: the
    /// grant's canonical was redirected or replaced by a symlink since approval,
    /// so the verifying reopen refuses it. Failing the command surfaces that
    /// security-relevant event instead of running with the grant quietly
    /// missing.
    ///
    /// Protected paths, by contrast, are **best-effort**: we protect only the
    /// ones that exist at creation time (`capture` succeeding *is* the existence
    /// check), and silently drop the rest. Unlike a writable grant, a protection
    /// can't be materialized — you can't pin the inode of a path that isn't
    /// there — and there is an inherent, *accepted* loophole regardless: a
    /// command in a non-git directory can `git init` and write hooks into a
    /// `.git` that didn't exist when the sandbox was built. Since the protection
    /// is defeatable that way no matter what, failing sandbox creation over a
    /// currently-absent (or otherwise uncapturable) `.git` would only break
    /// legitimate cases — non-git projects, single-file worktrees whose
    /// synthesized `settings.json/.git` routes through a file — without closing
    /// the hole. So we drop and move on.
    fn to_policy(&self) -> Result<sandbox::SandboxPolicy> {
        let protected_paths = self
            .protected_paths
            .iter()
            .filter_map(|path| sandbox::HostFilesystemLocation::capture(path).ok())
            .collect::<Vec<_>>();
        let fs = if self.allow_fs_write {
            sandbox::SandboxFsPolicy::Unrestricted {
                protected_paths,
                protected_file_names: Vec::new(),
                paths_disallowing_reads: Vec::new(),
                paths_allowing_reads: Vec::new(),
            }
        } else {
            // Project worktree paths are captured fresh; user-approved grants are
            // rebuilt via the verifying reopen (or captured when legacy bare
            // strings) through `granted_write_path_to_location`. A path that
            // can't be captured fails the whole construction (never created).
            let mut locations = Vec::new();
            for path in &self.writable_paths {
                let location = sandbox::HostFilesystemLocation::capture(path).map_err(|error| {
                    anyhow::anyhow!(error).context(format!(
                        "cannot capture writable sandbox path `{}`",
                        path.display()
                    ))
                })?;
                locations.push(location);
            }
            for granted in &self.extra_write_paths {
                let location = granted_write_path_to_location(granted).map_err(|error| {
                    anyhow::anyhow!(error).context(format!(
                        "cannot re-verify approved sandbox write grant `{}` (if the \
                         directory was removed, remove the grant or recreate the \
                         directory)",
                        granted.requested.display()
                    ))
                })?;
                locations.push(location);
            }
            // Dedupe to a minimal cover on the captured canonical paths, so a
            // grant nested under a worktree root (or another grant) is dropped
            // rather than bound redundantly.
            let writable_paths =
                sandbox::normalize_host_filesystem_locations(locations.into_iter());
            sandbox::SandboxFsPolicy::Restricted {
                writable_paths,
                protected_paths,
                protected_file_names: Vec::new(),
                paths_disallowing_reads: Vec::new(),
                paths_allowing_reads: Vec::new(),
            }
        };
        let network = match &self.network {
            SandboxNetworkAccess::None => sandbox::SandboxNetPolicy::Blocked,
            SandboxNetworkAccess::All => sandbox::SandboxNetPolicy::Unrestricted,
            SandboxNetworkAccess::Restricted(allowlist) => sandbox::SandboxNetPolicy::Restricted {
                allowed_domains: allowlist
                    .patterns()
                    .iter()
                    .map(|pattern| pattern.to_string())
                    .collect(),
                allowed_tcp_ports: Vec::new(),
                allow_system_network_services: true,
            },
        };
        Ok(sandbox::SandboxPolicy {
            fs,
            network,
            allowed_unix_sockets: Vec::new(),
        })
    }
}

/// Why the OS sandbox was *not* applied to a terminal command, even though
/// sandboxing is active for the thread. Persisted in tool-call metadata so the
/// UI can explain the situation after the fact.
///
/// This is deliberately platform-agnostic — every variant exists on every
/// platform — so the serialized form stored in the thread database never
/// depends on which OS wrote it. Linux and Windows can fail to create a
/// sandbox (`CreationFailed`), and macOS can grow its own failure cases later
/// without a migration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxNotAppliedReason {
    /// The user disabled the sandbox for the rest of this thread, so the command
    /// ran without one. This happens either when the user approved a
    /// model-requested `unsandboxed: true` escape "for this thread", or when
    /// they chose to run unsandboxed for the thread after a sandbox-creation
    /// failure (in which case a preceding tool call's reason is
    /// [`SandboxNotAppliedReason::CreationFailed`]).
    DisabledForThisThread,
    /// The Linux or Windows sandbox could not be created for this command.
    // Serialized under its original name so existing thread metadata still loads.
    #[serde(rename = "ErrorLinuxWsl")]
    CreationFailed(SandboxCreationError),
}

/// The live sandbox kept alive for its per-command resources (the network proxy
/// and, on macOS, the Seatbelt policy file) until the terminal exits.
type SandboxConfigHandle = sandbox::Sandbox;

/// Wrap `(program, args)` for sandboxed execution, returning the wrapped
/// invocation (program, argv, env) plus the live [`sandbox::Sandbox`] that must
/// be kept alive for the command's duration. When `sandbox_wrap` is `None` the
/// command is returned unchanged.
///
/// The sandbox owns the network proxy (for restricted-network policies) and any
/// per-command policy file; the env it returns already routes through that
/// proxy when applicable.
pub(crate) async fn prepare_sandbox_wrap(
    program: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    sandbox_wrap: Option<SandboxWrap>,
    env: HashMap<String, String>,
) -> anyhow::Result<(
    String,
    Vec<String>,
    HashMap<String, String>,
    Option<SandboxConfigHandle>,
)> {
    let Some(sandbox_wrap) = sandbox_wrap else {
        return Ok((program, args, env, None));
    };

    let mut sandbox =
        sandbox::Sandbox::new(sandbox_wrap.to_policy()?).map_err(anyhow::Error::new)?;
    let command = sandbox::CommandAndArgs {
        program,
        args,
        env: env.into_iter().collect::<StdHashMap<_, _>>(),
        cwd,
    };
    let wrapped = sandbox.wrap(&command).await.map_err(anyhow::Error::new)?;
    Ok((
        wrapped.program,
        wrapped.args,
        wrapped.env.into_iter().collect(),
        Some(sandbox),
    ))
}

pub struct Terminal {
    id: acp_v2::TerminalId,
    command: Entity<Markdown>,
    working_dir: Option<PathBuf>,
    terminal: Entity<terminal::Terminal>,
    started_at: Instant,
    output: Option<TerminalOutput>,
    output_byte_limit: Option<usize>,
    execution: TerminalExecution,
    /// Flag indicating whether this terminal was stopped by explicit user action
    /// (e.g., clicking the Stop button). This is set before kill() is called
    /// so that code awaiting wait_for_exit() can check it deterministically.
    user_stopped: Arc<AtomicBool>,
    /// The live sandbox (Seatbelt policy file and/or network proxy) kept alive
    /// until the sandboxed command exits. `None` when the command isn't
    /// sandboxed or after it finishes. Dropping it tears down the proxy on a
    /// background thread (see `sandbox::Sandbox`'s `Drop`).
    _sandbox: Option<SandboxConfigHandle>,
}

enum TerminalExecution {
    Process(Shared<Task<acp_v2::TerminalExitStatus>>),
    Display(DisplayTerminalState),
}

#[derive(Debug, Default)]
pub struct DisplayTerminalState {
    command: DisplayCommand,
    pub meta: Option<acp_v2::Meta>,
    pub output_meta: Option<acp_v2::Meta>,
    /// Whether the agent accepts `terminal/cancel` for this terminal.
    can_cancel: bool,
    legacy_created: bool,
    legacy_exited: bool,
}

#[derive(Debug, Default)]
enum DisplayCommand {
    #[default]
    Unknown,
    LegacyCaption(String),
    Reported(Option<String>),
}

impl DisplayTerminalState {
    pub fn command(&self) -> Option<&str> {
        match &self.command {
            DisplayCommand::LegacyCaption(command) | DisplayCommand::Reported(Some(command)) => {
                Some(command)
            }
            DisplayCommand::Unknown | DisplayCommand::Reported(None) => None,
        }
    }
}

/// Terminal patches use decoded bytes; decoding and validating wire data belongs to the adapter.
#[derive(Debug, Default)]
pub struct DisplayTerminalPatch {
    pub command: MaybeUndefined<String>,
    pub cwd: MaybeUndefined<acp_v2::AbsolutePath>,
    pub output: MaybeUndefined<DisplayTerminalOutput>,
    pub exit_status: MaybeUndefined<acp_v2::TerminalExitStatus>,
    pub capabilities: MaybeUndefined<acp_v2::TerminalCapabilities>,
    pub meta: MaybeUndefined<acp_v2::Meta>,
}

#[derive(Debug)]
pub struct DisplayTerminalOutput {
    pub data: Vec<u8>,
    pub meta: Option<acp_v2::Meta>,
}

/// Why the agent-visible output is shorter than what the command produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TruncationReason {
    #[default]
    None,
    /// The output was cut at `output_byte_limit`.
    ByteLimit,
    /// The output was very large and its middle was dropped by the byte capture.
    OmittedMiddle,
    /// A provider-supplied display terminal evicted rows from its 2D grid.
    DisplayEvicted,
}

/// Process snapshots are separate from agent-reported display output and wire response envelopes.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessOutput {
    pub output: String,
    pub truncated: bool,
    pub exit_status: Option<acp_v2::TerminalExitStatus>,
    /// Head of the byte capture, when the terminal captured the raw stream.
    pub head: Option<String>,
    /// Tail of the byte capture, kept separate so `tail_lines` never mixes heads in.
    pub tail: Option<String>,
    pub reason: TruncationReason,
}

impl ProcessOutput {
    pub fn new(output: impl Into<String>, truncated: bool) -> Self {
        Self {
            output: output.into(),
            truncated,
            exit_status: None,
            head: None,
            tail: None,
            reason: if truncated {
                TruncationReason::ByteLimit
            } else {
                TruncationReason::None
            },
        }
    }

    pub fn exit_status(mut self, status: acp_v2::TerminalExitStatus) -> Self {
        self.exit_status = Some(status);
        self
    }
}

pub struct TerminalOutput {
    pub ended_at: Instant,
    pub exit_status: acp_v2::TerminalExitStatus,
    pub content: String,
    pub original_content_len: usize,
    pub content_line_count: usize,
    pub head: Option<String>,
    pub tail: Option<String>,
    pub reason: TruncationReason,
}

/// Cuts `content` at `limit` bytes on a UTF-8 boundary and at the last whole line.
fn cut_to_byte_limit(mut content: String, limit: usize) -> String {
    let mut end_ix = limit.min(content.len());
    while end_ix > 0 && !content.is_char_boundary(end_ix) {
        end_ix -= 1;
    }
    end_ix = content[..end_ix].rfind('\n').unwrap_or(end_ix);
    content.truncate(end_ix);
    content
}

struct OutputSnapshot {
    content: String,
    original_len: usize,
    reason: TruncationReason,
    head: Option<String>,
    tail: Option<String>,
    line_count: usize,
}

fn has_truncation(reason: TruncationReason, content: &str, original_len: usize) -> bool {
    reason != TruncationReason::None || original_len > content.len()
}

fn capture_snapshot(captured: CapturedOutput, output_byte_limit: Option<usize>) -> OutputSnapshot {
    let full = captured.full_text();
    let original_len = captured.total_bytes.max(full.len());
    let (content, reason) = match output_byte_limit {
        Some(limit) if captured.middle_omitted && full.len() > limit => {
            // Never make the tail look like a continuation of a clipped prefix.
            let mut prefix = captured.head.clone();
            if prefix.len() > limit {
                prefix = cut_to_byte_limit(prefix, limit);
            }
            (prefix, TruncationReason::OmittedMiddle)
        }
        Some(limit) if full.len() > limit => (
            cut_to_byte_limit(full.clone(), limit),
            TruncationReason::ByteLimit,
        ),
        _ if captured.middle_omitted => (full.clone(), TruncationReason::OmittedMiddle),
        _ => (full.clone(), TruncationReason::None),
    };
    let line_count = content.lines().count();
    // `head_lines` and `tail_lines` must slice the true start and end of the
    // stream. Without an omitted middle the capture is contiguous, so the head
    // selector can see the whole text rather than the first capture window.
    let head_source = if captured.middle_omitted {
        captured.head
    } else {
        full.clone()
    };
    let tail_source = if captured.middle_omitted {
        captured.tail
    } else {
        full
    };
    OutputSnapshot {
        content,
        original_len,
        reason,
        head: Some(head_source),
        tail: Some(tail_source),
        line_count,
    }
}

impl Terminal {
    pub fn new(
        id: acp_v2::TerminalId,
        command_label: &str,
        working_dir: Option<PathBuf>,
        output_byte_limit: Option<usize>,
        terminal: Entity<terminal::Terminal>,
        language_registry: Arc<LanguageRegistry>,
        sandbox: Option<SandboxConfigHandle>,
        cx: &mut Context<Self>,
    ) -> Self {
        let command_task = terminal.read(cx).wait_for_completed_task(cx);
        // Tear the sandbox down on a GPUI background thread when this entity is
        // released, rather than relying on `Sandbox`'s `Drop` (which would spawn
        // a throwaway thread) on whatever thread releases us. `on_release` hands
        // us an `App`, so we can drive the teardown through the background
        // executor with `drop_on_current_thread`.
        cx.on_release(|this, cx| {
            if let Some(sandbox) = this._sandbox.take() {
                cx.background_executor()
                    .spawn(async move { sandbox.drop_on_current_thread() })
                    .detach();
            }
        })
        .detach();
        Self {
            id,
            _sandbox: sandbox,
            command: cx.new(|cx| {
                Markdown::new(
                    format!("```\n{}\n```", command_label).into(),
                    Some(language_registry.clone()),
                    None,
                    cx,
                )
            }),
            working_dir,
            terminal,
            started_at: Instant::now(),
            output: None,
            output_byte_limit,
            user_stopped: Arc::new(AtomicBool::new(false)),
            execution: TerminalExecution::Process(
                cx.spawn(async move |this, cx| {
                    let exit_status = command_task.await.map(Self::transform_exit_status);
                    let exit_status = acp_v2::TerminalExitStatus::new()
                        .exit_code(exit_status.as_ref().map(|status| status.0))
                        .signal(exit_status.and_then(|status| status.1));

                    this.update(cx, |this, cx| {
                        this.cache_output(exit_status.clone(), Instant::now(), cx);
                        this.terminal.update(cx, |terminal, _cx| {
                            terminal.release_pty_resources();
                        });
                        // Free the sandbox (and its network proxy) as soon as
                        // the command finishes, rather than holding it until
                        // this entity is released. The proxy's teardown joins a
                        // listener thread, so run it on the background executor
                        // to keep it off the foreground thread.
                        if let Some(sandbox) = this._sandbox.take() {
                            cx.background_executor()
                                .spawn(async move { sandbox.drop_on_current_thread() })
                                .detach();
                        }
                    })
                    .ok();

                    exit_status
                })
                .shared(),
            ),
        }
    }

    pub fn new_display(
        id: acp_v2::TerminalId,
        command_label: Option<&str>,
        working_dir: Option<PathBuf>,
        output_byte_limit: Option<usize>,
        terminal: Entity<terminal::Terminal>,
        language_registry: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id,
            command: cx.new(|cx| {
                Markdown::new(
                    format!("```\n{}\n```", command_label.unwrap_or("Terminal")).into(),
                    Some(language_registry),
                    None,
                    cx,
                )
            }),
            working_dir,
            terminal,
            started_at: Instant::now(),
            output: None,
            output_byte_limit,
            execution: TerminalExecution::Display(DisplayTerminalState {
                command: command_label
                    .map(|command| DisplayCommand::LegacyCaption(command.to_owned()))
                    .unwrap_or_default(),
                ..Default::default()
            }),
            user_stopped: Arc::new(AtomicBool::new(false)),
            _sandbox: None,
        }
    }

    pub fn id(&self) -> &acp_v2::TerminalId {
        &self.id
    }

    /// Ownership is independent of the renderer's PTY: headless tasks still own a process.
    pub fn is_process_backed(&self) -> bool {
        matches!(self.execution, TerminalExecution::Process(_))
    }

    pub fn wait_for_exit(&self) -> Result<Shared<Task<acp_v2::TerminalExitStatus>>> {
        match &self.execution {
            TerminalExecution::Process(task) => Ok(task.clone()),
            TerminalExecution::Display(_) => {
                bail!("Agent-provided terminals have no client-owned process to wait for")
            }
        }
    }

    pub fn kill(&mut self, cx: &mut App) {
        if !self.is_process_backed() {
            return;
        }
        self.terminal.update(cx, |terminal, _cx| {
            terminal.kill_active_task();
        });
    }

    /// Marks this terminal as stopped by user action and then kills it.
    /// This should be called when the user explicitly clicks a Stop button.
    pub fn stop_by_user(&mut self, cx: &mut App) {
        if !self.is_process_backed() {
            return;
        }
        self.user_stopped.store(true, Ordering::SeqCst);
        self.kill(cx);
    }

    /// Returns whether this terminal was stopped by explicit user action.
    pub fn was_stopped_by_user(&self) -> bool {
        self.user_stopped.load(Ordering::SeqCst)
    }

    pub fn current_output(&self, cx: &App) -> ProcessOutput {
        if let Some(output) = self.output.as_ref() {
            return ProcessOutput {
                output: output.content.clone(),
                truncated: has_truncation(
                    output.reason,
                    &output.content,
                    output.original_content_len,
                ),
                exit_status: Some(output.exit_status.clone()),
                head: output.head.clone(),
                tail: output.tail.clone(),
                reason: output.reason,
            };
        }
        let snapshot = self.output_snapshot(cx);
        ProcessOutput {
            truncated: has_truncation(snapshot.reason, &snapshot.content, snapshot.original_len),
            output: snapshot.content,
            exit_status: None,
            head: snapshot.head,
            tail: snapshot.tail,
            reason: snapshot.reason,
        }
    }

    pub(crate) fn write_display_output(&mut self, data: &[u8], cx: &mut Context<Self>) {
        if self.is_process_backed() {
            return;
        }
        self.terminal
            .update(cx, |terminal, cx| terminal.write_output(data, cx));
        self.refresh_output(cx);
    }

    fn refresh_output(&mut self, cx: &mut Context<Self>) {
        if let Some(output) = &self.output {
            // A process may exit before its final output arrives. Refresh the
            // cached content without changing its completion time or status.
            self.cache_output(output.exit_status.clone(), output.ended_at, cx);
        }
    }

    pub(crate) fn finish_display(
        &mut self,
        exit_status: acp_v1::TerminalExitStatus,
        cx: &mut Context<Self>,
    ) {
        let TerminalExecution::Display(state) = &mut self.execution else {
            return;
        };
        if std::mem::replace(&mut state.legacy_exited, true) || self.output.is_some() {
            return;
        }
        self.terminal
            .update(cx, |terminal, _| terminal.shrink_to_used());
        self.cache_output(Self::exit_status_from_v1(exit_status), Instant::now(), cx);
    }

    fn exit_status_from_v1(status: acp_v1::TerminalExitStatus) -> acp_v2::TerminalExitStatus {
        acp_v2::TerminalExitStatus::new()
            .exit_code(status.exit_code.map(i64::from))
            .signal(status.signal)
            .meta(status.meta)
    }

    pub fn display_state(&self) -> Option<&DisplayTerminalState> {
        match &self.execution {
            TerminalExecution::Display(state) => Some(state),
            TerminalExecution::Process(_) => None,
        }
    }

    /// Whether Zed may stop this agent-run terminal with `terminal/cancel`: the agent
    /// advertises it and hasn't reported an exit status.
    pub fn can_cancel(&self) -> bool {
        self.output.is_none() && self.display_state().is_some_and(|state| state.can_cancel)
    }

    pub(crate) fn initialize_legacy_display(
        &mut self,
        command: &str,
        cwd: Option<PathBuf>,
        output_byte_limit: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let TerminalExecution::Display(state) = &mut self.execution else {
            return;
        };
        if std::mem::replace(&mut state.legacy_created, true) {
            return;
        }
        self.update_command_label(command, cx);
        self.working_dir = cwd;
        if self.output_byte_limit != output_byte_limit {
            self.output_byte_limit = output_byte_limit;
            self.refresh_output(cx);
        }
        cx.notify();
    }

    pub(crate) fn append_display_bytes(
        &mut self,
        data: &[u8],
        cx: &mut Context<Self>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.is_process_backed(),
            "Cannot patch a client-owned terminal"
        );
        self.terminal
            .update(cx, |terminal, cx| terminal.write_output(data, cx));
        self.refresh_output(cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn apply_display_patch(
        &mut self,
        patch: DisplayTerminalPatch,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        anyhow::ensure!(
            !self.is_process_backed(),
            "Cannot patch a client-owned terminal"
        );
        let DisplayTerminalPatch {
            command,
            cwd,
            output,
            exit_status,
            capabilities,
            meta,
        } = patch;
        let output_changed = !output.is_undefined();
        let output_meta = match output {
            MaybeUndefined::Undefined => None,
            MaybeUndefined::Null => {
                self.terminal
                    .update(cx, |terminal, cx| terminal.replace_display_output(&[], cx))?;
                Some(None)
            }
            MaybeUndefined::Value(output) => {
                self.terminal.update(cx, |terminal, cx| {
                    terminal.replace_display_output(&output.data, cx)
                })?;
                Some(output.meta)
            }
        };

        if let TerminalExecution::Display(state) = &mut self.execution {
            if !command.is_undefined() {
                state.command = DisplayCommand::Reported(command.take());
                self.command.update(cx, |markdown, cx| {
                    markdown.replace(
                        format!("```\n{}\n```", state.command().unwrap_or("Terminal")),
                        cx,
                    );
                });
            }
            crate::MetadataUpdate::V2(meta).apply(&mut state.meta);
            if let Some(meta) = output_meta {
                state.output_meta = meta;
            }
            if let Some(capabilities) = capabilities.as_opt_ref() {
                state.can_cancel =
                    capabilities.is_some_and(|capabilities| capabilities.cancel.is_some());
            }
        }
        if !cwd.is_undefined() {
            self.working_dir = cwd.take().map(|path| path.0);
        }
        match exit_status {
            MaybeUndefined::Undefined => {
                if output_changed {
                    self.refresh_output(cx);
                }
            }
            MaybeUndefined::Null => self.output = None,
            MaybeUndefined::Value(status) => {
                let ended_at = self
                    .output
                    .as_ref()
                    .map_or_else(Instant::now, |output| output.ended_at);
                self.terminal
                    .update(cx, |terminal, _| terminal.shrink_to_used());
                self.cache_output(status, ended_at, cx);
            }
        }
        cx.notify();
        Ok(())
    }

    fn cache_output(
        &mut self,
        exit_status: acp_v2::TerminalExitStatus,
        ended_at: Instant,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.output_snapshot(cx);
        self.output = Some(TerminalOutput {
            ended_at,
            exit_status,
            content: snapshot.content,
            original_content_len: snapshot.original_len,
            content_line_count: snapshot.line_count,
            head: snapshot.head,
            tail: snapshot.tail,
            reason: snapshot.reason,
        });
        cx.notify();
    }

    fn output_snapshot(&self, cx: &App) -> OutputSnapshot {
        let terminal = self.terminal.read(cx);
        if let Some(captured) = terminal.captured_output()
            && (!captured.head.is_empty() || !captured.tail.is_empty() || captured.middle_omitted)
        {
            return capture_snapshot(captured, self.output_byte_limit);
        }

        let content = terminal.get_content();
        let original_len = content.len();
        let reason = match self.output_byte_limit {
            Some(limit) if content.len() > limit => TruncationReason::ByteLimit,
            _ if terminal.scrollback_saturated() => TruncationReason::DisplayEvicted,
            _ => TruncationReason::None,
        };
        let content = match self.output_byte_limit {
            Some(limit) if content.len() > limit => cut_to_byte_limit(content, limit),
            _ => content,
        };
        OutputSnapshot {
            line_count: terminal.total_lines(),
            content,
            original_len,
            reason,
            head: None,
            tail: None,
        }
    }

    pub fn command(&self) -> &Entity<Markdown> {
        &self.command
    }

    pub fn update_command_label(&mut self, label: &str, cx: &mut App) {
        if let TerminalExecution::Display(state) = &mut self.execution {
            if matches!(state.command, DisplayCommand::Reported(_))
                || state.command() == Some(label)
            {
                return;
            }
            state.command = DisplayCommand::LegacyCaption(label.to_owned());
        }
        self.command.update(cx, |command, cx| {
            command.replace(format!("```\n{}\n```", label), cx);
        });
    }

    pub fn working_dir(&self) -> &Option<PathBuf> {
        &self.working_dir
    }

    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    pub fn output(&self) -> Option<&TerminalOutput> {
        self.output.as_ref()
    }

    pub fn inner(&self) -> &Entity<terminal::Terminal> {
        &self.terminal
    }

    pub fn to_markdown(&self, cx: &App) -> String {
        format!(
            "Terminal:\n```\n{}\n```\n",
            self.terminal.read(cx).export_content()
        )
    }

    // This method is adapted from `portable_pty::ExitStatus::from`, version 0.9.0
    fn transform_exit_status(exit_status: ExitStatus) -> (i64, Option<String>) {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;

            if let Some(signal) = exit_status.signal() {
                let signame = unsafe { libc::strsignal(signal) };
                let signal = if signame.is_null() {
                    format!("Signal {}", signal)
                } else {
                    let signame = unsafe { std::ffi::CStr::from_ptr(signame) };
                    signame.to_string_lossy().to_string()
                };

                return (exit_status.code().map(i64::from).unwrap_or(1), Some(signal));
            }
        }

        let code = exit_status
            .code()
            .map(i64::from)
            .unwrap_or_else(|| if exit_status.success() { 0 } else { 1 });

        (code, None)
    }
}

pub async fn create_terminal_entity(
    command: String,
    args: &[String],
    env_vars: Vec<(String, String)>,
    cwd: Option<PathBuf>,
    project: &Entity<Project>,
    cx: &mut AsyncApp,
) -> Result<Entity<terminal::Terminal>> {
    let mut env = if let Some(dir) = &cwd {
        project
            .update(cx, |project, cx| {
                project.environment().update(cx, |env, cx| {
                    env.directory_environment(dir.clone().into(), cx)
                })
            })
            .await
            .unwrap_or_default()
    } else {
        Default::default()
    };

    disable_pagers_through_env(&mut env);
    env.extend(env_vars);

    // Use remote shell or default system shell, as appropriate
    let shell = project
        .update(cx, |project, cx| {
            project
                .remote_client()
                .and_then(|r| r.read(cx).default_system_shell())
                .map(Shell::Program)
        })
        .unwrap_or_else(|| Shell::Program(get_default_system_shell_preferring_bash()));
    let is_windows = project.read_with(cx, |project, cx| project.path_style(cx).is_windows());
    let (task_command, task_args) = task::ShellBuilder::new(&shell, is_windows)
        .redirect_stdin_to_dev_null()
        .build(Some(command.clone()), &args);

    project
        .update(cx, |project, cx| {
            project.create_terminal_task(
                task::SpawnInTerminal {
                    command: Some(task_command),
                    args: task_args,
                    cwd,
                    env,
                    ..Default::default()
                },
                cx,
            )
        })
        .await
}

// Disable pagers so agent/terminal commands don't hang behind interactive UIs
pub(crate) fn disable_pagers_through_env(env: &mut collections::HashMap<String, String>) {
    env.insert("PAGER".into(), "".into());
    // Override user core.pager (e.g. delta) which Git prefers over PAGER
    env.insert("GIT_PAGER".into(), "cat".into());
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    /// Regression test for the bug where enforcement-policy construction
    /// *created* missing write grants — famously turning a granted
    /// `~/.config/zed/AGENTS.md` file path into a directory. A grant whose
    /// target no longer exists must fail policy construction with an error
    /// naming it, and nothing may be created — a required safety grant that
    /// can't be honored must stop the command, not silently shrink its access.
    #[test]
    fn to_policy_fails_on_missing_grant_and_never_creates_it() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let missing = temp_dir.path().join("AGENTS.md");

        let wrap = SandboxWrap {
            extra_write_paths: vec![settings::GrantedWritePath::resolved(
                missing.clone(),
                missing.clone(),
            )],
            ..Default::default()
        };

        let error = wrap
            .to_policy()
            .expect_err("a grant to a missing path must fail policy construction");
        assert!(
            format!("{error:#}").contains("AGENTS.md"),
            "error should name the failing grant: {error:#}"
        );
        assert!(
            !missing.exists(),
            "policy construction must never create the granted path"
        );
    }

    /// A baseline writable path (worktree root / scratch dir) that doesn't
    /// exist must also fail: silently narrowing the sandbox would hand the
    /// command less access than the model was told it has.
    #[test]
    fn to_policy_fails_on_missing_writable_path() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let missing = temp_dir.path().join("gone");

        let wrap = SandboxWrap {
            writable_paths: vec![missing.clone()],
            ..Default::default()
        };

        wrap.to_policy()
            .expect_err("a missing writable path must fail policy construction");
        assert!(
            !missing.exists(),
            "policy construction must never create a writable path"
        );
    }

    /// Protected paths are best-effort: an uncapturable one is dropped, never
    /// fatal. That covers a missing path (`NotFound`) and one routed through a
    /// regular file (`NotADirectory`) — the latter is the synthesized `.git` of
    /// a single-file worktree (e.g. `settings.json/.git`). Unlike a writable
    /// grant, a protection can't be materialized, and `.git` protection has an
    /// inherent accepted loophole (`git init`), so failing here would only break
    /// legitimate cases. Unit-level companion to the `settings.json/.git` NixOS
    /// check.
    #[test]
    fn to_policy_skips_uncapturable_protected_paths() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let writable = temp_dir.path().join("writable");
        std::fs::create_dir(&writable).expect("create writable dir");
        let single_file_root = temp_dir.path().join("settings.json");
        std::fs::write(&single_file_root, b"{}").expect("create single-file worktree root");

        let wrap = SandboxWrap {
            writable_paths: vec![writable],
            protected_paths: vec![
                temp_dir.path().join("no-such-.git"),
                single_file_root.join(".git"),
            ],
            ..Default::default()
        };

        wrap.to_policy()
            .expect("uncapturable protected paths must be dropped, not fail the policy");
    }
}

#[cfg(test)]
mod output_snapshot_tests {
    use super::{TruncationReason, capture_snapshot};
    use terminal::CapturedOutput;

    #[test]
    fn keeps_head_and_tail_separate_when_middle_is_omitted() {
        let captured = CapturedOutput {
            head: "1\n2\n3\n".to_string(),
            tail: "39998\n39999\n40000\n".to_string(),
            middle_omitted: true,
            total_bytes: 200_000,
        };

        let snapshot = capture_snapshot(captured, None);

        assert_eq!(snapshot.reason, TruncationReason::OmittedMiddle);
        assert_eq!(snapshot.head.as_deref(), Some("1\n2\n3\n"));
        assert_eq!(snapshot.tail.as_deref(), Some("39998\n39999\n40000\n"));
        assert_eq!(snapshot.line_count, 6);
    }

    #[test]
    fn keeps_tail_complete_when_byte_limit_cuts_the_content() {
        let captured = CapturedOutput {
            head: "1\n2\n3\n".to_string(),
            tail: "39998\n39999\n40000\n".to_string(),
            middle_omitted: true,
            total_bytes: 200_000,
        };

        let snapshot = capture_snapshot(captured, Some(8));

        // Cutting the concatenated head+tail would put the tail right after the
        // head, claiming the gap never existed. Report the gap and keep the head
        // contiguous instead.
        assert_eq!(snapshot.reason, TruncationReason::OmittedMiddle);
        assert_eq!(snapshot.content, "1\n2\n3\n");
        assert_eq!(snapshot.tail.as_deref(), Some("39998\n39999\n40000\n"));
    }

    #[test]
    fn byte_limit_does_not_splice_numbered_rows_across_a_gap() {
        let output: String = (1..=12_000).map(|row| format!("{row:063}\n")).collect();
        let head: String = output
            .lines()
            .take(4096)
            .map(|row| format!("{row}\n"))
            .collect();
        let tail: String = output
            .lines()
            .skip(7170)
            .map(|row| format!("{row}\n"))
            .collect();
        let snapshot = capture_snapshot(
            CapturedOutput {
                head: head.clone(),
                tail: tail.clone(),
                middle_omitted: true,
                total_bytes: output.len(),
            },
            Some(320_000),
        );
        assert_eq!(snapshot.reason, TruncationReason::OmittedMiddle);
        assert_eq!(snapshot.content, head);
        assert_eq!(snapshot.tail, Some(tail));
    }

    #[test]
    fn omitted_middle_respects_limits_inside_the_head() {
        for (limit, expected) in [(0, ""), (3, "é"), (4, "éé")] {
            let snapshot = capture_snapshot(
                CapturedOutput {
                    head: "ééé".into(),
                    tail: "end".into(),
                    middle_omitted: true,
                    total_bytes: 100,
                },
                Some(limit),
            );
            assert_eq!(snapshot.content, expected);
            assert_eq!(snapshot.reason, TruncationReason::OmittedMiddle);
            assert_eq!(snapshot.head.as_deref(), Some("ééé"));
            assert_eq!(snapshot.tail.as_deref(), Some("end"));
        }
    }

    #[test]
    fn head_is_full_when_the_capture_has_no_gap() {
        // The head is the whole retained stream when nothing was dropped in the
        // middle; reporting only the head window's bytes would undercount an
        // oversized first line. The capture splits an oversized line across its
        // head and tail windows without a gap, so the head must span both.
        let line = "x".repeat(300 * 1024);
        let (head_window, tail_window) = line.split_at(256 * 1024);
        let captured = CapturedOutput {
            head: head_window.to_string(),
            tail: tail_window.to_string(),
            middle_omitted: false,
            total_bytes: line.len(),
        };

        let snapshot = capture_snapshot(captured, None);

        assert_eq!(snapshot.head.as_deref(), Some(line.as_str()));
    }

    #[test]
    fn oversized_single_line_keeps_a_valid_utf8_prefix() {
        let captured = CapturedOutput {
            head: "é".repeat(200_000),
            tail: String::new(),
            middle_omitted: false,
            total_bytes: 400_000,
        };

        let snapshot = capture_snapshot(captured, Some(64 * 1024));

        assert_eq!(snapshot.reason, TruncationReason::ByteLimit);
        assert!(snapshot.content.len() <= 64 * 1024);
        assert!(
            snapshot.content.chars().all(|character| character == 'é'),
            "truncation must not split a multi-byte character"
        );
        assert!(!snapshot.content.is_empty(), "a prefix must be kept");
    }
}
