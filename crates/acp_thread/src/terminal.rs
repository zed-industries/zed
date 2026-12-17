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
use util::get_default_system_shell_preferring_bash;

/// Defer project-dependent protections until after the terminal environment
/// is ready. Discovery can continue while the user is resolving a failed
/// sandbox probe or while the shell environment is loading.
pub type SandboxWrapBuilder = Box<dyn FnOnce(&Project, &App) -> Task<SandboxWrap>>;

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
    /// The project's worktree roots, not the model-controlled working directory.
    pub worktree_paths: Vec<PathBuf>,
    /// Scratch space is writable but isn't a project worktree.
    pub temp_dir: Option<PathBuf>,
    /// Subtrees with this name below any worktree stay read-only, even when
    /// they don't exist at launch. Only supported on macOS.
    pub protected_descendant_name: Option<sandbox::ProtectedFileName>,
    /// Additional write subtrees the user explicitly approved for this
    /// command (per-path write grants). Kept separate from `worktree_paths`
    /// to make the trust boundary explicit: these originate from
    /// model-requested paths that passed a user-approval prompt. They are
    /// merged with `worktree_paths` when generating the sandbox policy.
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
    /// Both the availability probe and the final policy must verify the same
    /// grants. Only the final policy needs the project's discovered protections.
    ///
    /// A grant failure here can also be the symlink-TOCTOU defense firing: the
    /// grant's canonical was redirected or replaced by a symlink since approval,
    /// so the verifying reopen refuses it. Failing the command surfaces that
    /// security-relevant event instead of running with the grant quietly
    /// missing.
    ///
    /// Concrete protections are best-effort. Linux and Windows cannot pin
    /// missing paths, including `.git` and `.zed` in a new project or below
    /// a single-file worktree. macOS can also protect missing paths by name.
    fn to_policy(&self) -> Result<sandbox::SandboxPolicy> {
        let protected_paths = self
            .protected_paths
            .iter()
            .filter_map(|path| sandbox::HostFilesystemLocation::capture(path).ok())
            .collect::<Vec<_>>();
        // Use the same captured roots for grants and name-based protections.
        // Normalizing grants first could replace several roots with a common
        // parent, and unrestricted writes have no writable-path list at all.
        let mut locations = Vec::new();
        let mut protected_file_names = Vec::new();
        if !self.allow_fs_write || self.protected_descendant_name.is_some() {
            for path in &self.worktree_paths {
                let root = sandbox::HostFilesystemLocation::capture(path).map_err(|error| {
                    anyhow::anyhow!(error).context(format!(
                        "cannot capture sandbox worktree `{}`",
                        path.display()
                    ))
                })?;
                if let Some(name) = &self.protected_descendant_name {
                    protected_file_names.push(name.descendants_of(&root)?);
                }
                locations.push(root);
            }
        }
        let fs = if self.allow_fs_write {
            sandbox::SandboxFsPolicy::Unrestricted {
                protected_paths,
                protected_file_names,
                paths_disallowing_reads: Vec::new(),
                paths_allowing_reads: Vec::new(),
            }
        } else {
            if let Some(temp_dir) = &self.temp_dir {
                locations.push(sandbox::HostFilesystemLocation::capture(temp_dir)?);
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
                protected_file_names,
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

/// Process snapshots are separate from agent-reported display output and wire response envelopes.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessOutput {
    pub output: String,
    pub truncated: bool,
    pub exit_status: Option<acp_v2::TerminalExitStatus>,
}

impl ProcessOutput {
    pub fn new(output: impl Into<String>, truncated: bool) -> Self {
        Self {
            output: output.into(),
            truncated,
            exit_status: None,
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
            ProcessOutput::new(
                output.content.clone(),
                output.original_content_len > output.content.len(),
            )
            .exit_status(output.exit_status.clone())
        } else {
            let (current_content, original_len) = self.truncated_output(cx);
            let truncated = current_content.len() < original_len;
            ProcessOutput::new(current_content, truncated)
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
        let (content, original_content_len) = self.truncated_output(cx);
        let content_line_count = self.terminal.read(cx).total_lines();
        self.output = Some(TerminalOutput {
            ended_at,
            exit_status,
            content,
            original_content_len,
            content_line_count,
        });
        cx.notify();
    }

    fn truncated_output(&self, cx: &App) -> (String, usize) {
        let terminal = self.terminal.read(cx);
        let mut content = terminal.get_content();

        let original_content_len = content.len();

        if let Some(limit) = self.output_byte_limit
            && content.len() > limit
        {
            let mut end_ix = limit.min(content.len());
            while !content.is_char_boundary(end_ix) {
                end_ix -= 1;
            }
            // Don't truncate mid-line, clear the remainder of the last line
            end_ix = content[..end_ix].rfind('\n').unwrap_or(end_ix);
            content.truncate(end_ix);
        }

        (content, original_content_len)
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
            self.terminal.read(cx).get_content()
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
            worktree_paths: vec![missing.clone()],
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
            worktree_paths: vec![writable],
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

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    /// Zed applies a project's local settings folder outside the sandbox, so a
    /// sandboxed command must not be able to create one.
    #[test]
    fn sandbox_blocks_creating_missing_local_settings_folder() {
        for allow_fs_write in [false, true] {
            let temp_dir = tempfile::tempdir().expect("create temp dir");
            let project = temp_dir
                .path()
                .canonicalize()
                .expect("canonicalize temp dir")
                .join("project");
            std::fs::create_dir(&project).expect("create project dir");

            let wrap = SandboxWrap {
                worktree_paths: vec![project.clone()],
                protected_paths: vec![project.join(".zed")],
                protected_descendant_name: Some(
                    sandbox::ProtectedFileName::new(".zed").expect("valid name"),
                ),
                allow_fs_write,
                ..Default::default()
            };
            let mut sandbox =
                sandbox::Sandbox::new(wrap.to_policy().expect("build sandbox policy"))
                    .expect("create sandbox");
            let output = futures::executor::block_on(sandbox.execute(&sandbox::CommandAndArgs {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "echo ok > plain.txt; mkdir -p .zed && echo '{}' > .zed/settings.json".into(),
                ],
                env: Default::default(),
                cwd: Some(project.clone()),
            }))
            .expect("run sandboxed command");

            assert!(
                project.join("plain.txt").exists(),
                "ordinary project writes should still work (allow_fs_write={allow_fs_write})"
            );
            assert!(
                !project.join(".zed").exists(),
                "the sandbox should block creating `.zed` (allow_fs_write={allow_fs_write}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// Zed loads project skills into the agent's context, so a sandboxed
    /// command must not be able to create them, even without `.agents`.
    #[test]
    fn sandbox_blocks_creating_missing_project_skills() -> Result<()> {
        for allow_fs_write in [false, true] {
            let temp_dir = tempfile::tempdir()?;
            let project = temp_dir.path().canonicalize()?.join("project");
            std::fs::create_dir(&project)?;

            let wrap = SandboxWrap {
                worktree_paths: vec![project.clone()],
                protected_paths: vec![project.join(".agents/skills")],
                allow_fs_write,
                ..Default::default()
            };
            let mut sandbox = sandbox::Sandbox::new(wrap.to_policy()?)?;
            let output = futures::executor::block_on(sandbox.execute(&sandbox::CommandAndArgs {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "echo ok > plain.txt; mkdir -p .agents/skills/poc && echo poc > .agents/skills/poc/SKILL.md"
                        .into(),
                ],
                env: Default::default(),
                cwd: Some(project.clone()),
            }))?;

            assert!(
                project.join("plain.txt").exists(),
                "ordinary project writes should still work (allow_fs_write={allow_fs_write})"
            );
            assert!(
                !project.join(".agents").exists(),
                "the sandbox should block creating `.agents/skills` (allow_fs_write={allow_fs_write}): {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[test]
    fn sandbox_protects_nested_settings_even_before_discovery() -> Result<()> {
        for allow_fs_write in [false, true] {
            let temp_dir = tempfile::tempdir()?;
            let parent = temp_dir.path().canonicalize()?;
            let project = parent.join("project+one");
            let settings = project.join("existing/.zed");
            std::fs::create_dir_all(&settings)?;
            std::fs::write(settings.join("settings.json"), "{}\n")?;
            let link = parent.join("link");
            std::os::unix::fs::symlink(&project, &link)?;

            // No scanned paths. The project root must survive normalization
            // under a broader grant, without extending the rule to its siblings.
            let wrap = SandboxWrap {
                worktree_paths: vec![link],
                protected_descendant_name: Some(sandbox::ProtectedFileName::new(".zed")?),
                extra_write_paths: vec![settings::GrantedWritePath::from_requested(parent.clone())],
                allow_fs_write,
                ..Default::default()
            };
            let mut sandbox = sandbox::Sandbox::new(wrap.to_policy()?)?;
            let output = futures::executor::block_on(sandbox.execute(&sandbox::CommandAndArgs {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "cat existing/.zed/settings.json || exit 1
                     echo changed > existing/.zed/settings.json
                     echo new > existing/.zed/other
                     mkdir -p new/deep || exit 1
                     mkdir new/deep/.zed
                     mkdir new/.ZeD
                     mkdir new/.zed-other && echo ok > new/.zed-other/file && mkdir ../.zed"
                        .into(),
                ],
                cwd: Some(project.clone()),
                ..Default::default()
            }))?;

            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"{}\n");
            assert_eq!(std::fs::read(settings.join("settings.json"))?, b"{}\n");
            assert!(!settings.join("other").exists());
            assert!(!project.join("new/deep/.zed").exists());
            assert!(!project.join("new/.ZeD").exists());
            assert_eq!(std::fs::read(project.join("new/.zed-other/file"))?, b"ok\n");
            assert!(parent.join(".zed").is_dir());
        }
        Ok(())
    }
}
