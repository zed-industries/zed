pub mod extension;
pub mod registry;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use context_server::client::StdinPrefix;
use context_server::oauth::{self, McpOAuthTokenProvider, OAuthDiscovery, OAuthSession};
use context_server::transport::HttpTransport;
use context_server::{ContextServer, ContextServerCommand, ContextServerId};
use credentials_provider::CredentialsProvider;
use futures::future::Either;
use futures::{FutureExt as _, StreamExt as _, future::join_all};
use gpui::{
    App, AsyncApp, Context, Entity, EventEmitter, Subscription, Task, TaskExt, WeakEntity, actions,
};
use http_client::HttpClient;
use itertools::Itertools;
use rand::Rng as _;
use registry::ContextServerDescriptorRegistry;
use remote::{RemoteClient, command::RemoteCommand};
use rpc::{AnyProtoClient, TypedEnvelope, proto};
use settings::{Settings as _, SettingsLocation, SettingsStore, WorktreeId};
use util::{ResultExt as _, rel_path::RelPath};

use crate::{
    DisableAiSettings, Project,
    mcp_registry_store::{RegistryPackage, ResolvedPackage},
    project_settings::{ContextServerSettings, OAuthClientSettings, ProjectSettings},
    registry_archive::InstalledArchive,
    worktree_store::{WorktreeStore, WorktreeStoreEvent},
};

/// Maximum timeout for context server requests
/// Prevents extremely large timeout values from tying up resources indefinitely.
const MAX_TIMEOUT_SECS: u64 = 600; // 10 minutes

pub fn init(cx: &mut App) {
    extension::init(cx);
    crate::mcp_registry_store::init(cx);
}

actions!(
    context_server,
    [
        /// Restarts the context server.
        Restart
    ]
);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ContextServerStatus {
    Starting,
    Running,
    Stopped,
    Error(Arc<str>),
    /// The server returned 401 and OAuth authorization is needed. The UI
    /// should show an "Authenticate" button.
    AuthRequired,
    /// The server has a pre-registered OAuth client_id, but a client_secret
    /// is needed and not available in settings or the keychain.
    ClientSecretRequired {
        error: Option<Arc<str>>,
    },
    /// The OAuth browser flow is in progress — the user has been redirected
    /// to the authorization server and we're waiting for the callback.
    Authenticating,
}

impl ContextServerStatus {
    fn from_state(state: &ContextServerState) -> Self {
        match state {
            ContextServerState::Starting { .. } => ContextServerStatus::Starting,
            ContextServerState::Running { .. } => ContextServerStatus::Running,
            ContextServerState::Stopped { .. } => ContextServerStatus::Stopped,
            ContextServerState::Error { error, .. } => ContextServerStatus::Error(error.clone()),
            ContextServerState::AuthRequired { .. } => ContextServerStatus::AuthRequired,
            ContextServerState::ClientSecretRequired { error, .. } => {
                ContextServerStatus::ClientSecretRequired {
                    error: error.clone(),
                }
            }
            ContextServerState::Authenticating { .. } => ContextServerStatus::Authenticating,
        }
    }
}

enum ContextServerState {
    Starting {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        _task: Task<()>,
    },
    Running {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        // The package cache can move on to the next version before this process stops.
        _archive: Option<Arc<InstalledArchive>>,
        /// Initiates the OAuth flow if the transport shuts down on an
        /// authentication challenge; cancelled by any state transition.
        _transport_watch: Task<()>,
    },
    Stopped {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
    },
    Error {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        error: Arc<str>,
    },
    /// The server requires OAuth authorization before it can be used. The
    /// `OAuthDiscovery` holds everything needed to start the browser flow.
    AuthRequired {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        discovery: Arc<OAuthDiscovery>,
    },
    /// A pre-registered client_id is configured but no client_secret was found
    /// in settings or the keychain.
    ClientSecretRequired {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        discovery: Arc<OAuthDiscovery>,
        error: Option<Arc<str>>,
    },
    /// The OAuth browser flow is in progress. The user has been redirected
    /// to the authorization server and we're waiting for the callback.
    Authenticating {
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        _task: Task<()>,
    },
}

impl ContextServerState {
    pub fn server(&self) -> Arc<ContextServer> {
        match self {
            ContextServerState::Starting { server, .. }
            | ContextServerState::Running { server, .. }
            | ContextServerState::Stopped { server, .. }
            | ContextServerState::Error { server, .. }
            | ContextServerState::AuthRequired { server, .. }
            | ContextServerState::ClientSecretRequired { server, .. }
            | ContextServerState::Authenticating { server, .. } => server.clone(),
        }
    }

    pub fn configuration(&self) -> Arc<ContextServerConfiguration> {
        match self {
            ContextServerState::Starting { configuration, .. }
            | ContextServerState::Running { configuration, .. }
            | ContextServerState::Stopped { configuration, .. }
            | ContextServerState::Error { configuration, .. }
            | ContextServerState::AuthRequired { configuration, .. }
            | ContextServerState::ClientSecretRequired { configuration, .. }
            | ContextServerState::Authenticating { configuration, .. } => configuration.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ContextServerConfiguration {
    Custom {
        command: ContextServerCommand,
        remote: bool,
        launcher: Option<RemoteStdioLauncher>,
        credential_key: Option<String>,
    },
    Extension {
        command: ContextServerCommand,
        settings: serde_json::Value,
        remote: bool,
    },
    Http {
        url: url::Url,
        headers: HashMap<String, String>,
        timeout: Option<u64>,
        oauth: Option<OAuthClientSettings>,
        credential_key: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteStdioLauncher {
    pub command: ContextServerCommand,
    pub stdin_prefix: StdinPrefix,
}

impl ContextServerConfiguration {
    pub fn credential_key(&self) -> Option<&str> {
        match self {
            Self::Custom { credential_key, .. } | Self::Http { credential_key, .. } => {
                credential_key.as_deref()
            }
            Self::Extension { .. } => None,
        }
    }

    pub fn command(&self) -> Option<&ContextServerCommand> {
        match self {
            ContextServerConfiguration::Custom { command, .. } => Some(command),
            ContextServerConfiguration::Extension { command, .. } => Some(command),
            ContextServerConfiguration::Http { .. } => None,
        }
    }

    pub fn has_static_auth_header(&self) -> bool {
        match self {
            Self::Http {
                credential_key: Some(_),
                ..
            } => true,
            Self::Http { headers, .. } => headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization")),
            _ => false,
        }
    }

    pub fn remote(&self) -> bool {
        match self {
            ContextServerConfiguration::Custom { remote, .. } => *remote,
            ContextServerConfiguration::Extension { remote, .. } => *remote,
            ContextServerConfiguration::Http { .. } => false,
        }
    }

    fn from_package(
        mut command: ContextServerCommand,
        settings: ContextServerSettings,
        credential_key: Option<String>,
    ) -> Self {
        if let ContextServerSettings::Npm(server) = settings {
            command.args.extend(server.args);
            command.env.get_or_insert_default().extend(server.env);
        }
        Self::Custom {
            command,
            remote: false,
            launcher: None,
            credential_key,
        }
    }

    async fn from_settings(
        settings: ContextServerSettings,
        id: ContextServerId,
        store: &WeakEntity<ContextServerStore>,
        cx: &AsyncApp,
    ) -> Option<Self> {
        const EXTENSION_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

        let credential_key = settings.registry_credentials_key(&id.0);
        match settings {
            ContextServerSettings::Stdio {
                enabled: _,
                command,
                remote,
            } => Some(ContextServerConfiguration::Custom {
                command,
                remote,
                launcher: None,
                credential_key: None,
            }),
            ContextServerSettings::Npm(_) | ContextServerSettings::Mcpb(_) => {
                let pin = settings.registry_package()?;
                let command = store
                    .read_with(cx, |store, _| match store.packages.get(&id.0) {
                        Some((package, PackageState::Ready(resolved))) if package == &pin => {
                            Some(resolved.command.clone())
                        }
                        _ => None,
                    })
                    .ok()??;
                Some(Self::from_package(command, settings, credential_key))
            }
            ContextServerSettings::Extension {
                enabled: _,
                settings,
                remote,
            } => {
                let (descriptor, worktree_store) = store
                    .read_with(cx, |store, cx| {
                        let descriptor =
                            store.registry.read(cx).context_server_descriptor(&id.0)?;
                        Some((descriptor, store.worktree_store.clone()))
                    })
                    .ok()??;

                let command_future = descriptor.command(worktree_store, cx);
                let timeout_future = cx.background_executor().timer(EXTENSION_COMMAND_TIMEOUT);

                match futures::future::select(command_future, timeout_future).await {
                    Either::Left((Ok(command), _)) => Some(ContextServerConfiguration::Extension {
                        command,
                        settings,
                        remote,
                    }),
                    Either::Left((Err(e), _)) => {
                        log::error!(
                            "Failed to create context server configuration from settings: {e:#}"
                        );
                        None
                    }
                    Either::Right(_) => {
                        log::error!(
                            "Timed out resolving command for extension context server {id}"
                        );
                        None
                    }
                }
            }
            ContextServerSettings::Http {
                url,
                headers: auth,
                timeout,
                oauth,
                ..
            } => {
                let url = url::Url::parse(&url).log_err()?;
                Some(ContextServerConfiguration::Http {
                    url,
                    headers: auth,
                    timeout,
                    oauth,
                    credential_key,
                })
            }
        }
    }
}

pub type ContextServerFactory =
    Box<dyn Fn(ContextServerId, Arc<ContextServerConfiguration>) -> Arc<ContextServer>>;

enum ContextServerStoreState {
    Local {
        downstream_client: Option<(u64, AnyProtoClient)>,
        is_headless: bool,
    },
    Remote {
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
    },
}

#[derive(Clone, PartialEq)]
struct ContextServerSettingsEntry {
    worktree_id: Option<WorktreeId>,
    settings: ContextServerSettings,
}

enum PackageState {
    Preparing,
    Installing { _task: Task<Result<()>> },
    Ready(ResolvedPackage),
    Failed(Arc<str>),
}

struct PreparedUpdate {
    settings: ContextServerSettings,
    package: Option<ResolvedPackage>,
    server: Arc<ContextServer>,
    configuration: Arc<ContextServerConfiguration>,
    working_directory: Option<Arc<Path>>,
}

pub struct ContextServerStore {
    state: ContextServerStoreState,
    context_server_settings: HashMap<Arc<str>, ContextServerSettingsEntry>,
    packages: HashMap<Arc<str>, (RegistryPackage, PackageState)>,
    prepared_updates: HashMap<ContextServerId, PreparedUpdate>,
    creation_errors: HashMap<ContextServerId, Arc<str>>,
    servers: HashMap<ContextServerId, ContextServerState>,
    server_ids: Vec<ContextServerId>,
    worktree_store: Entity<WorktreeStore>,
    project: Option<WeakEntity<Project>>,
    registry: Entity<ContextServerDescriptorRegistry>,
    update_servers_task: Option<Task<Result<()>>>,
    context_server_factory: Option<ContextServerFactory>,
    /// The working directory each server was last started with. The working
    /// directory of a stdio server depends on the resolved project root, which
    /// can only become available after the server has already started (e.g. a
    /// worktree is added moments after launch). Tracking it lets
    /// `maintain_servers` restart a server when its working directory changes,
    /// since the working directory is not part of `ContextServerConfiguration`.
    server_working_directories: HashMap<ContextServerId, Option<Arc<Path>>>,
    needs_server_update: bool,
    ai_disabled: bool,
    _subscriptions: Vec<Subscription>,
}

pub struct ServerStatusChangedEvent {
    pub server_id: ContextServerId,
    pub status: ContextServerStatus,
}

impl EventEmitter<ServerStatusChangedEvent> for ContextServerStore {}

impl ContextServerStore {
    pub fn local(
        worktree_store: Entity<WorktreeStore>,
        weak_project: Option<WeakEntity<Project>>,
        headless: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_internal(
            !headless,
            None,
            ContextServerDescriptorRegistry::default_global(cx),
            worktree_store,
            weak_project,
            ContextServerStoreState::Local {
                downstream_client: None,
                is_headless: headless,
            },
            cx,
        )
    }

    pub fn remote(
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
        worktree_store: Entity<WorktreeStore>,
        weak_project: Option<WeakEntity<Project>>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_internal(
            true,
            None,
            ContextServerDescriptorRegistry::default_global(cx),
            worktree_store,
            weak_project,
            ContextServerStoreState::Remote {
                project_id,
                upstream_client,
            },
            cx,
        )
    }

    pub fn init_headless(session: &AnyProtoClient) {
        session.add_entity_request_handler(Self::handle_get_context_server_command);
    }

    pub fn shared(&mut self, project_id: u64, client: AnyProtoClient) {
        if let ContextServerStoreState::Local {
            downstream_client, ..
        } = &mut self.state
        {
            *downstream_client = Some((project_id, client));
        }
    }

    pub fn is_remote_project(&self) -> bool {
        matches!(self.state, ContextServerStoreState::Remote { .. })
    }

    /// Returns all configured context server ids, excluding the ones that are disabled
    pub fn configured_server_ids(&self) -> Vec<ContextServerId> {
        self.context_server_settings
            .iter()
            .filter(|(_, entry)| entry.settings.enabled())
            .map(|(id, _)| ContextServerId(id.clone()))
            .collect()
    }

    #[cfg(feature = "test-support")]
    pub fn test(
        registry: Entity<ContextServerDescriptorRegistry>,
        worktree_store: Entity<WorktreeStore>,
        weak_project: Option<WeakEntity<Project>>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_internal(
            false,
            None,
            registry,
            worktree_store,
            weak_project,
            ContextServerStoreState::Local {
                downstream_client: None,
                is_headless: false,
            },
            cx,
        )
    }

    #[cfg(feature = "test-support")]
    pub fn set_context_server_factory(&mut self, factory: ContextServerFactory) {
        self.context_server_factory = Some(factory);
    }

    #[cfg(feature = "test-support")]
    pub fn registry(&self) -> &Entity<ContextServerDescriptorRegistry> {
        &self.registry
    }

    #[cfg(feature = "test-support")]
    pub fn test_start_server(&mut self, server: Arc<ContextServer>, cx: &mut Context<Self>) {
        let configuration = Arc::new(ContextServerConfiguration::Custom {
            credential_key: None,
            command: ContextServerCommand {
                path: "test".into(),
                args: vec![],
                env: None,
                timeout: None,
            },
            remote: false,
            launcher: None,
        });
        self.run_server(server, configuration, cx);
    }

    fn new_internal(
        maintain_server_loop: bool,
        context_server_factory: Option<ContextServerFactory>,
        registry: Entity<ContextServerDescriptorRegistry>,
        worktree_store: Entity<WorktreeStore>,
        weak_project: Option<WeakEntity<Project>>,
        state: ContextServerStoreState,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![cx.observe_global::<SettingsStore>(move |this, cx| {
            let ai_disabled = DisableAiSettings::get_global(cx).disable_ai;
            let ai_was_disabled = this.ai_disabled;
            this.ai_disabled = ai_disabled;

            let settings = Self::resolve_all_context_server_settings(&this.worktree_store, cx);
            let settings_changed = this.context_server_settings != settings;

            if settings_changed {
                this.context_server_settings = settings;
            }

            // When AI is disabled, stop all running servers
            if ai_disabled {
                this.packages.clear();
                this.prepared_updates.clear();
                let server_ids: Vec<_> = this.servers.keys().cloned().collect();
                for id in server_ids {
                    this.stop_server(&id, cx).log_err();
                }
                return;
            }

            // Trigger updates if AI was re-enabled or settings changed
            if maintain_server_loop && (ai_was_disabled || settings_changed) {
                this.adopt_registry_updates(cx);
                this.available_context_servers_changed(cx);
            }
        })];

        if maintain_server_loop {
            subscriptions.push(cx.observe(&registry, |this, _registry, cx| {
                if !DisableAiSettings::get_global(cx).disable_ai {
                    this.available_context_servers_changed(cx);
                }
            }));
            subscriptions.push(cx.subscribe(&worktree_store, |this, _store, event, cx| {
                if matches!(
                    event,
                    WorktreeStoreEvent::WorktreeAdded(_)
                        | WorktreeStoreEvent::WorktreeRemoved(_, _)
                ) && !DisableAiSettings::get_global(cx).disable_ai
                {
                    this.context_server_settings =
                        Self::resolve_all_context_server_settings(&this.worktree_store, cx);
                    this.available_context_servers_changed(cx);
                }
            }));
        }

        let ai_disabled = DisableAiSettings::get_global(cx).disable_ai;
        let mut this = Self {
            state,
            _subscriptions: subscriptions,
            context_server_settings: Self::resolve_all_context_server_settings(&worktree_store, cx),
            packages: HashMap::default(),
            prepared_updates: HashMap::default(),
            creation_errors: HashMap::default(),
            worktree_store,
            project: weak_project,
            registry,
            needs_server_update: false,
            ai_disabled,
            servers: HashMap::default(),
            server_ids: Default::default(),
            update_servers_task: None,
            context_server_factory,
            server_working_directories: HashMap::default(),
        };
        if maintain_server_loop && !DisableAiSettings::get_global(cx).disable_ai {
            this.available_context_servers_changed(cx);
        }
        this
    }

    pub fn get_server(&self, id: &ContextServerId) -> Option<Arc<ContextServer>> {
        self.servers.get(id).map(|state| state.server())
    }

    pub fn get_running_server(&self, id: &ContextServerId) -> Option<Arc<ContextServer>> {
        if let Some(ContextServerState::Running { server, .. }) = self.servers.get(id) {
            Some(server.clone())
        } else {
            None
        }
    }

    pub fn status_for_server(&self, id: &ContextServerId) -> Option<ContextServerStatus> {
        if let Some(error) = self.creation_errors.get(id) {
            return Some(ContextServerStatus::Error(error.clone()));
        }
        match self.packages.get(&id.0) {
            Some((_, PackageState::Preparing | PackageState::Installing { .. })) => {
                Some(ContextServerStatus::Starting)
            }
            Some((_, PackageState::Failed(error))) => {
                Some(ContextServerStatus::Error(error.clone()))
            }
            _ => self.servers.get(id).map(ContextServerStatus::from_state),
        }
    }

    pub fn configuration_for_server(
        &self,
        id: &ContextServerId,
    ) -> Option<Arc<ContextServerConfiguration>> {
        self.servers.get(id).map(|state| state.configuration())
    }

    /// Returns the configured settings for a server, if it is present in the user
    /// or project settings. This is available regardless of whether the server is
    /// currently running, unlike [`Self::configuration_for_server`].
    pub fn settings_for_server(&self, id: &ContextServerId) -> Option<&ContextServerSettings> {
        self.context_server_settings
            .get(&id.0)
            .map(|entry| &entry.settings)
    }

    /// Returns whether a server is provided by an extension (as opposed to a
    /// custom Stdio/HTTP server configured directly in settings).
    ///
    /// This is derived from the configured settings rather than the runtime
    /// configuration, so it stays correct even when a custom server is disabled
    /// or has not been started yet (in which case it has no runtime state).
    pub fn is_extension_provided(&self, id: &ContextServerId, cx: &App) -> bool {
        match self.settings_for_server(id) {
            Some(ContextServerSettings::Extension { .. }) => true,
            Some(_) => false,
            // No custom settings entry: the server can only originate from an
            // extension descriptor in the registry.
            None => self
                .registry
                .read(cx)
                .context_server_descriptor(&id.0)
                .is_some(),
        }
    }

    /// Returns whether a server is enabled.
    /// Servers with no settings entry only originate from an extension
    /// descriptor in the registry, and those are enabled by default
    /// ([`ContextServerSettings::default_extension`]).
    pub fn is_server_enabled(&self, id: &ContextServerId, cx: &App) -> bool {
        match self.settings_for_server(id) {
            Some(settings) => settings.enabled(),
            None => self
                .registry
                .read(cx)
                .context_server_descriptor(&id.0)
                .is_some(),
        }
    }

    /// Returns a sorted slice of available unique context server IDs. Within the
    /// slice, context servers which have `mcp-server-` as a prefix in their ID will
    /// appear after servers that do not have this prefix in their ID.
    pub fn server_ids(&self) -> &[ContextServerId] {
        self.server_ids.as_slice()
    }

    fn populate_server_ids(&mut self, cx: &App) {
        self.server_ids = self
            .servers
            .keys()
            .cloned()
            .chain(
                self.registry
                    .read(cx)
                    .context_server_descriptors()
                    .into_iter()
                    .map(|(id, _)| ContextServerId(id)),
            )
            .chain(
                self.context_server_settings
                    .keys()
                    .map(|id| ContextServerId(id.clone())),
            )
            .unique()
            .sorted_unstable_by(
                // Sort context servers: ones without mcp-server- prefix first, then prefixed ones
                |a, b| {
                    const MCP_PREFIX: &str = "mcp-server-";
                    match (a.0.strip_prefix(MCP_PREFIX), b.0.strip_prefix(MCP_PREFIX)) {
                        // If one has mcp-server- prefix and other doesn't, non-mcp comes first
                        (Some(_), None) => std::cmp::Ordering::Greater,
                        (None, Some(_)) => std::cmp::Ordering::Less,
                        // If both have same prefix status, sort by appropriate key
                        (Some(a), Some(b)) => a.cmp(b),
                        (None, None) => a.0.cmp(&b.0),
                    }
                },
            )
            .collect();
    }

    pub fn running_servers(&self) -> Vec<Arc<ContextServer>> {
        self.servers
            .values()
            .filter_map(|state| {
                if let ContextServerState::Running { server, .. } = state {
                    Some(server.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn start_server(&mut self, server: Arc<ContextServer>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let id = server.id();
            let settings = this
                .read_with(cx, |this, _| this.settings_for_server(&id).cloned())?
                .context("Failed to get context server settings")?;
            if !settings.enabled() {
                return Ok(());
            }
            let configuration = ContextServerConfiguration::from_settings(settings, id, &this, cx)
                .await
                .context("Failed to create context server configuration")?;

            this.update(cx, |this, cx| {
                this.run_server(server, Arc::new(configuration), cx)
            })
        })
        .detach_and_log_err(cx);
    }

    pub fn stop_server(&mut self, id: &ContextServerId, cx: &mut Context<Self>) -> Result<()> {
        if matches!(
            self.servers.get(id),
            Some(ContextServerState::Stopped { .. })
        ) {
            return Ok(());
        }

        let state = self
            .servers
            .remove(id)
            .context("Context server not found")?;

        let server = state.server();
        let configuration = state.configuration();
        let result = server.stop();
        drop(state);

        self.update_server_state(
            id.clone(),
            ContextServerState::Stopped {
                configuration,
                server,
            },
            cx,
        );

        result
    }

    fn run_server(
        &mut self,
        server: Arc<ContextServer>,
        configuration: Arc<ContextServerConfiguration>,
        cx: &mut Context<Self>,
    ) {
        let id = server.id();
        if matches!(
            self.servers.get(&id),
            Some(
                ContextServerState::Starting { .. }
                    | ContextServerState::Running { .. }
                    | ContextServerState::Authenticating { .. },
            )
        ) {
            self.stop_server(&id, cx).log_err();
        }
        let task = cx.spawn({
            let id = server.id();
            let server = server.clone();
            let configuration = configuration.clone();
            let archive = match self.packages.get(&id.0) {
                Some((_, PackageState::Ready(package))) => package.archive.clone(),
                _ => None,
            };

            async move |this, cx| {
                let started = if server.client().is_some() {
                    Ok(())
                } else {
                    server.start(cx).await
                };
                let new_state = match started {
                    Ok(_) => {
                        debug_assert!(server.client().is_some());
                        // Failed or cancelled replacements must never retire the working pin.
                        if let Some(archive) = &archive {
                            let fs = cx.update(|cx| <dyn fs::Fs>::global(cx));
                            archive.clean_up_older_versions(fs, cx.background_executor());
                        }
                        let _transport_watch =
                            Self::watch_transport_shutdown(this.clone(), server.clone(), cx);
                        ContextServerState::Running {
                            server,
                            configuration,
                            _archive: archive,
                            _transport_watch,
                        }
                    }
                    Err(err) => resolve_start_failure(&id, err, server, configuration, cx).await,
                };
                this.update(cx, |this, cx| {
                    this.update_server_state(id.clone(), new_state, cx)
                })
                .log_err();
            }
        });

        self.update_server_state(
            id.clone(),
            ContextServerState::Starting {
                configuration,
                _task: task,
                server,
            },
            cx,
        );
    }

    /// Watches a running server's transport and initiates the OAuth flow if it
    /// shuts down on an authentication challenge.
    ///
    /// MCP servers may accept `initialize` unauthenticated and only send a 401
    /// with a `WWW-Authenticate` challenge on a later request or notification.
    /// The HTTP transport records the challenge, and the failed send tears
    /// down the client's output loop. Observing that shutdown — rather than
    /// relying on some request to carry a typed error back to a caller — is
    /// what lets any post-initialize 401 move the server into `AuthRequired`
    /// instead of leaving it `Running` with a dead client.
    fn watch_transport_shutdown(
        this: WeakEntity<Self>,
        server: Arc<ContextServer>,
        cx: &mut AsyncApp,
    ) -> Task<()> {
        let Some(shutdown) = server
            .client()
            .and_then(|client| client.wait_for_shutdown())
        else {
            return Task::ready(());
        };
        cx.spawn(async move |cx| {
            let Some(www_authenticate) = shutdown.await else {
                // Non-auth transport deaths leave the server state untouched,
                // as they did before this watch existed.
                return;
            };
            this.update(cx, |this, cx| {
                this.handle_auth_challenge(server, www_authenticate, cx);
            })
            .log_err();
        })
    }

    fn handle_auth_challenge(
        &mut self,
        server: Arc<ContextServer>,
        www_authenticate: oauth::WwwAuthenticate,
        cx: &mut Context<Self>,
    ) {
        let id = server.id();

        // Act only if this exact server is still the one we consider running.
        // If the state has changed since the challenge was recorded, whoever
        // changed it owns the lifecycle now.
        let Some(ContextServerState::Running {
            server: running_server,
            configuration,
            ..
        }) = self.servers.get(&id)
        else {
            return;
        };
        if !Arc::ptr_eq(running_server, &server) {
            return;
        }
        let configuration = configuration.clone();

        log::info!("{id} received 401 after initialization; initiating OAuth authorization");

        // The 401 already tore down the client's output loop. Stop the dead
        // client, then resolve auth using the captured `WWW-Authenticate` — do
        // not restart via `run_server`, as a fresh `initialize` would succeed
        // and lose the challenge.
        server.stop().log_err();

        let task = cx.spawn({
            let id = id.clone();
            let server = server.clone();
            let configuration = configuration.clone();
            async move |this, cx| {
                let new_state =
                    resolve_auth_required(&id, &www_authenticate, server, configuration, cx).await;
                this.update(cx, |this, cx| {
                    this.update_server_state(id.clone(), new_state, cx)
                })
                .log_err();
            }
        });

        self.update_server_state(
            id,
            ContextServerState::Starting {
                configuration,
                _task: task,
                server,
            },
            cx,
        );
    }

    fn remove_server(&mut self, id: &ContextServerId, cx: &mut Context<Self>) -> Result<()> {
        let state = self
            .servers
            .remove(id)
            .context("Context server not found")?;
        self.server_working_directories.remove(id);

        if let ContextServerConfiguration::Http { url, .. } = state.configuration().as_ref() {
            let server_url = url.clone();
            let id = id.clone();
            cx.spawn(async move |_this, cx| {
                let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
                if let Err(err) = Self::clear_session(&credentials_provider, &server_url, &cx).await
                {
                    log::warn!("{} failed to clear OAuth session on removal: {}", id, err);
                }
            })
            .detach();
        }

        drop(state);
        cx.emit(ServerStatusChangedEvent {
            server_id: id.clone(),
            status: ContextServerStatus::Stopped,
        });
        cx.notify();
        Ok(())
    }

    /// The project root a locally-spawned stdio server should use as its working
    /// directory: the active project directory, falling back to the first visible
    /// worktree. Resolves to `None` before any worktree is available.
    fn resolve_root_path(&self, cx: &App) -> Option<Arc<Path>> {
        // A shared project's directory belongs to the host, not the guest.
        if self.worktree_store.read(cx).is_via_collab() {
            return None;
        }

        self.project
            .as_ref()
            .and_then(|project| {
                project
                    .read_with(cx, |project, cx| project.active_project_directory(cx))
                    .ok()
                    .flatten()
            })
            .or_else(|| {
                self.worktree_store.read_with(cx, |store, cx| {
                    store.visible_worktrees(cx).fold(None, |acc, item| {
                        if acc.is_none() {
                            item.read(cx).root_dir()
                        } else {
                            acc
                        }
                    })
                })
            })
    }

    pub async fn create_context_server(
        this: WeakEntity<Self>,
        id: ContextServerId,
        configuration: Arc<ContextServerConfiguration>,
        cx: &mut AsyncApp,
    ) -> Result<(Arc<ContextServer>, Arc<ContextServerConfiguration>)> {
        let remote = configuration.remote();
        let needs_remote_command = match configuration.as_ref() {
            ContextServerConfiguration::Custom { .. }
            | ContextServerConfiguration::Extension { .. } => remote,
            ContextServerConfiguration::Http { .. } => false,
        };

        let (remote_state, is_remote_project) = this.update(cx, |this, _| {
            let remote_state = match &this.state {
                ContextServerStoreState::Remote {
                    project_id,
                    upstream_client,
                } if needs_remote_command => Some((*project_id, upstream_client.clone())),
                _ => None,
            };
            (remote_state, this.is_remote_project())
        })?;

        let root_path: Option<Arc<Path>> =
            this.update(cx, |this, cx| this.resolve_root_path(cx))?;

        let configuration = if let Some((project_id, upstream_client)) = remote_state {
            let root_dir = root_path.as_ref().map(|p| p.display().to_string());

            let response = upstream_client
                .update(cx, |client, _| {
                    client
                        .proto_client()
                        .request(proto::GetContextServerCommand {
                            project_id,
                            server_id: id.0.to_string(),
                            root_dir: root_dir.clone(),
                        })
                })
                .await?;

            let command = ContextServerCommand {
                path: PathBuf::from(&response.path),
                args: response.args.clone(),
                env: Some(response.env.clone().into_iter().collect()),
                timeout: None,
            };

            let (launcher_command, stdin_prefix) = upstream_client.update(cx, |client, _| {
                client.build_stdio_command(RemoteCommand {
                    program: response.path,
                    args: response.args,
                    env: response.env.into_iter().collect(),
                    working_dir: root_dir,
                })
            })?;

            Arc::new(ContextServerConfiguration::Custom {
                command,
                remote,
                credential_key: None,
                launcher: Some(RemoteStdioLauncher {
                    command: ContextServerCommand {
                        path: launcher_command.program.into(),
                        args: launcher_command.args,
                        env: Some(launcher_command.env.into_iter().collect()),
                        timeout: None,
                    },
                    stdin_prefix: StdinPrefix(stdin_prefix),
                }),
            })
        } else {
            configuration
        };

        if let Some(server) = this.update(cx, |this, _| {
            this.context_server_factory
                .as_ref()
                .map(|factory| factory(id.clone(), configuration.clone()))
        })? {
            return Ok((server, configuration));
        }

        // Only the transport needs these values. In particular, keep them out
        // of the configuration that can be inspected or forwarded to agents.
        let secrets = crate::mcp_registry_store::read_registry_credentials(
            configuration.credential_key(),
            cx,
        )
        .await?;
        let cached_token_provider: Option<Arc<dyn oauth::OAuthTokenProvider>> =
            if let ContextServerConfiguration::Http { url, .. } = configuration.as_ref() {
                if configuration.has_static_auth_header() {
                    None
                } else {
                    let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
                    let http_client = cx.update(|cx| cx.http_client());

                    match Self::load_session(&credentials_provider, url, &cx).await {
                        Ok(Some(session)) => {
                            log::info!("{} loaded cached OAuth session from keychain", id);
                            Some(Self::create_oauth_token_provider(
                                &id,
                                url,
                                session,
                                http_client,
                                credentials_provider,
                                cx,
                            ))
                        }
                        Ok(None) => None,
                        Err(err) => {
                            log::warn!("{} failed to load cached OAuth session: {}", id, err);
                            None
                        }
                    }
                }
            } else {
                None
            };

        let server: Arc<ContextServer> = this.update(cx, |this, cx| {
            let global_timeout = this.timeout_for_server(&id, cx);

            match configuration.as_ref() {
                ContextServerConfiguration::Http {
                    url,
                    headers,
                    timeout,
                    ..
                } => {
                    let mut headers = headers.clone();
                    headers.extend(secrets);
                    let transport = HttpTransport::new_with_token_provider(
                        cx.http_client(),
                        url.to_string(),
                        headers,
                        cx.background_executor().clone(),
                        cached_token_provider.clone(),
                    );
                    anyhow::Ok(Arc::new(ContextServer::new_with_timeout(
                        id,
                        Arc::new(transport),
                        Some(Duration::from_secs(
                            timeout.unwrap_or(global_timeout).min(MAX_TIMEOUT_SECS),
                        )),
                    )))
                }
                _ => {
                    let (mut command, stdin_prefix) = match configuration.as_ref() {
                        ContextServerConfiguration::Custom {
                            launcher: Some(launcher),
                            ..
                        } => (
                            launcher.command.clone(),
                            Some(launcher.stdin_prefix.clone()),
                        ),
                        _ => (
                            configuration
                                .command()
                                .context("Missing command configuration for stdio context server")?
                                .clone(),
                            None,
                        ),
                    };
                    command.env.get_or_insert_default().extend(secrets);
                    command.timeout = Some(
                        command
                            .timeout
                            .unwrap_or(global_timeout)
                            .min(MAX_TIMEOUT_SECS),
                    );

                    // Don't pass remote paths as working directory for locally-spawned processes
                    let working_directory = if is_remote_project { None } else { root_path };
                    anyhow::Ok(Arc::new(ContextServer::stdio(
                        id,
                        command,
                        working_directory,
                        stdin_prefix,
                    )))
                }
            }
        })??;

        Ok((server, configuration))
    }

    async fn handle_get_context_server_command(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetContextServerCommand>,
        cx: AsyncApp,
    ) -> Result<proto::ContextServerCommand> {
        let server_id = ContextServerId(envelope.payload.server_id.into());

        let settings = this.read_with(&cx, |this, cx| {
            let ContextServerStoreState::Local {
                is_headless: true, ..
            } = &this.state
            else {
                anyhow::bail!("unexpected GetContextServerCommand request in a non-local project");
            };

            this.settings_for_server(&server_id)
                .cloned()
                .or_else(|| {
                    this.registry
                        .read(cx)
                        .context_server_descriptor(&server_id.0)
                        .map(|_| ContextServerSettings::default_extension())
                })
                .with_context(|| format!("context server `{}` not found", server_id))
        })?;

        let configuration = ContextServerConfiguration::from_settings(
            settings,
            server_id.clone(),
            &this.downgrade(),
            &cx,
        )
        .await
        .with_context(|| format!("failed to build configuration for `{}`", server_id))?;

        let command = configuration
            .command()
            .context("context server has no command (HTTP servers don't need RPC)")?;

        Ok(proto::ContextServerCommand {
            path: command.path.display().to_string(),
            args: command.args.clone(),
            env: command
                .env
                .clone()
                .map(|env| env.into_iter().collect())
                .unwrap_or_default(),
        })
    }

    /// Merges context server settings from all visible worktrees so that servers defined
    /// in any project folder in a multi-root workspace are picked up. With no visible
    /// worktrees or when joining via collab, only user settings apply.
    fn resolve_all_context_server_settings(
        worktree_store: &Entity<WorktreeStore>,
        cx: &App,
    ) -> HashMap<Arc<str>, ContextServerSettingsEntry> {
        let mut merged = HashMap::default();
        let worktree_store = worktree_store.read(cx);
        let mut visible_worktrees = worktree_store.visible_worktrees(cx).peekable();

        if worktree_store.is_via_collab() || visible_worktrees.peek().is_none() {
            // Without this, user servers are missing until the first worktree
            // is added, and never appear in a window that has no folder.
            for (id, settings) in &ProjectSettings::get(None, cx).context_servers {
                merged.insert(
                    id.clone(),
                    ContextServerSettingsEntry {
                        worktree_id: None,
                        settings: settings.clone(),
                    },
                );
            }
            return merged;
        }
        for worktree in visible_worktrees {
            let worktree_id = worktree.read(cx).id();
            let location = settings::SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            };
            for (id, settings) in &ProjectSettings::get(Some(location), cx).context_servers {
                // A checkout cannot authorize a local package or access to saved credentials.
                if matches!(
                    settings,
                    ContextServerSettings::Npm(_)
                        | ContextServerSettings::Mcpb(_)
                        | ContextServerSettings::Http {
                            registry_credentials: Some(_),
                            ..
                        }
                ) && ProjectSettings::get_global(cx).context_servers.get(id) != Some(settings)
                {
                    continue;
                }
                merged
                    .entry(id.clone())
                    .or_insert_with(|| ContextServerSettingsEntry {
                        worktree_id: Some(worktree_id),
                        settings: settings.clone(),
                    });
            }
        }
        merged
    }

    fn create_oauth_token_provider(
        id: &ContextServerId,
        server_url: &url::Url,
        session: OAuthSession,
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut AsyncApp,
    ) -> Arc<dyn oauth::OAuthTokenProvider> {
        let (token_refresh_tx, mut token_refresh_rx) = futures::channel::mpsc::unbounded();
        let id = id.clone();
        let server_url = server_url.clone();

        cx.spawn(async move |cx| {
            while let Some(refreshed_session) = token_refresh_rx.next().await {
                if let Err(err) =
                    Self::store_session(&credentials_provider, &server_url, &refreshed_session, &cx)
                        .await
                {
                    log::warn!("{} failed to persist refreshed OAuth session: {}", id, err);
                }
            }
            log::debug!("{} OAuth session persistence task ended", id);
        })
        .detach();

        Arc::new(McpOAuthTokenProvider::new(
            session,
            http_client,
            Some(token_refresh_tx),
        ))
    }

    fn timeout_for_server(&self, id: &ContextServerId, cx: &App) -> u64 {
        let worktree_id = self
            .context_server_settings
            .get(&id.0)
            .as_ref()
            .and_then(|entry| entry.worktree_id);

        ProjectSettings::get(
            worktree_id.map(|id| SettingsLocation {
                worktree_id: id,
                path: &RelPath::empty(),
            }),
            cx,
        )
        .context_server_timeout
    }

    /// Initiate the OAuth browser flow for a server in the `AuthRequired` state.
    ///
    /// This starts a loopback HTTP callback server on an ephemeral port, builds
    /// the authorization URL, opens the user's browser, waits for the callback,
    /// exchanges the code for tokens, persists them in the keychain, and restarts
    /// the server with the new token provider.
    pub fn authenticate_server(
        &mut self,
        id: &ContextServerId,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let state = self.servers.get(id).context("Context server not found")?;
        let global_timeout = self.timeout_for_server(id, cx);

        let (discovery, server, configuration) = match state {
            ContextServerState::AuthRequired {
                discovery,
                server,
                configuration,
            } => (discovery.clone(), server.clone(), configuration.clone()),
            _ => anyhow::bail!("Server is not in AuthRequired state"),
        };

        let needs_keychain_check = match configuration.as_ref() {
            ContextServerConfiguration::Http {
                url,
                oauth: Some(oauth_settings),
                ..
            } if oauth_settings.client_secret.is_none() => Some(url.clone()),
            _ => None,
        };

        let id = id.clone();

        let task = cx.spawn({
            let id = id.clone();
            let server = server.clone();
            let configuration = configuration.clone();
            async move |this, cx| {
                if let Some(server_url) = needs_keychain_check {
                    let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
                    let has_keychain_secret =
                        Self::load_client_secret(&credentials_provider, &server_url, cx)
                            .await
                            .ok()
                            .flatten()
                            .is_some();

                    if !has_keychain_secret {
                        this.update(cx, |this, cx| {
                            this.update_server_state(
                                id.clone(),
                                ContextServerState::ClientSecretRequired {
                                    server,
                                    configuration,
                                    discovery,
                                    error: None,
                                },
                                cx,
                            );
                        })
                        .log_err();
                        return;
                    }
                }

                let result = Self::run_oauth_flow(
                    this.clone(),
                    id.clone(),
                    discovery.clone(),
                    configuration.clone(),
                    global_timeout,
                    cx,
                )
                .await;

                if let Err(err) = &result {
                    log::error!("{} OAuth authentication failed: {:?}", id, err);
                    this.update(cx, |this, cx| {
                        this.update_server_state(
                            id.clone(),
                            ContextServerState::Error {
                                server,
                                configuration,
                                error: format!("{err:#}").into(),
                            },
                            cx,
                        )
                    })
                    .log_err();
                }
            }
        });

        self.update_server_state(
            id,
            ContextServerState::Authenticating {
                server,
                configuration,
                _task: task,
            },
            cx,
        );

        Ok(())
    }

    /// Store the client secret and proceed with authentication.
    pub fn submit_client_secret(
        &mut self,
        id: &ContextServerId,
        secret: String,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let state = self.servers.get(id).context("Context server not found")?;
        let global_timeout = self.timeout_for_server(id, cx);

        let (server, configuration, discovery) = match state {
            ContextServerState::ClientSecretRequired {
                server,
                configuration,
                discovery,
                ..
            } => (server.clone(), configuration.clone(), discovery.clone()),
            _ => anyhow::bail!("Server is not in ClientSecretRequired state"),
        };

        let server_url = match configuration.as_ref() {
            ContextServerConfiguration::Http { url, .. } => url.clone(),
            _ => anyhow::bail!("OAuth only supported for HTTP servers"),
        };

        let id = id.clone();

        let task = cx.spawn({
            let id = id.clone();
            let server = server.clone();
            let configuration = configuration.clone();
            async move |this, cx| {
                // Store the secret if non-empty (empty means public client / skip).
                if !secret.is_empty() {
                    let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
                    if let Err(err) =
                        Self::store_client_secret(&credentials_provider, &server_url, &secret, cx)
                            .await
                    {
                        log::error!(
                            "{} failed to store client secret in keychain: {:?}",
                            id,
                            err
                        );
                    }
                }

                let result = Self::run_oauth_flow(
                    this.clone(),
                    id.clone(),
                    discovery.clone(),
                    configuration.clone(),
                    global_timeout,
                    cx,
                )
                .await;

                if let Err(err) = &result {
                    log::error!("{} OAuth authentication failed: {:?}", id, err);

                    let is_bad_client_credentials = err
                        .downcast_ref::<oauth::OAuthTokenError>()
                        .is_some_and(|e| e.error == "unauthorized_client");

                    if is_bad_client_credentials {
                        // Clear the bad secret from the keychain so the user
                        // gets a fresh prompt.
                        let credentials_provider =
                            cx.update(|cx| zed_credentials_provider::global(cx));
                        Self::clear_client_secret(&credentials_provider, &server_url, cx)
                            .await
                            .log_err();

                        this.update(cx, |this, cx| {
                            this.update_server_state(
                                id.clone(),
                                ContextServerState::ClientSecretRequired {
                                    server,
                                    configuration,
                                    discovery,
                                    error: Some(format!("{err:#}").into()),
                                },
                                cx,
                            );
                        })
                        .log_err();
                    } else {
                        this.update(cx, |this, cx| {
                            this.update_server_state(
                                id.clone(),
                                ContextServerState::Error {
                                    server,
                                    configuration,
                                    error: format!("{err:#}").into(),
                                },
                                cx,
                            )
                        })
                        .log_err();
                    }
                }
            }
        });

        self.update_server_state(
            id,
            ContextServerState::Authenticating {
                server,
                configuration,
                _task: task,
            },
            cx,
        );

        Ok(())
    }

    async fn run_oauth_flow(
        this: WeakEntity<Self>,
        id: ContextServerId,
        discovery: Arc<OAuthDiscovery>,
        configuration: Arc<ContextServerConfiguration>,
        global_timeout: u64,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let resource = oauth::canonical_server_uri(&discovery.resource_metadata.resource);
        let pkce = oauth::generate_pkce_challenge();

        let mut state_bytes = [0u8; 32];
        rand::rng().fill(&mut state_bytes);
        let state_param: String = state_bytes.iter().map(|b| format!("{:02x}", b)).collect();

        // Start a loopback HTTP server on an ephemeral port. The redirect URI
        // includes this port so the browser sends the callback directly to our
        // process.
        let (redirect_uri, callback_rx) =
            oauth::start_callback_server().context("Failed to start OAuth callback server")?;

        let http_client = cx.update(|cx| cx.http_client());
        let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
        let server_url = match configuration.as_ref() {
            ContextServerConfiguration::Http { url, .. } => url.clone(),
            _ => anyhow::bail!("OAuth authentication only supported for HTTP servers"),
        };

        let client_registration = match configuration.as_ref() {
            ContextServerConfiguration::Http {
                url,
                oauth: Some(oauth_settings),
                ..
            } => {
                // Pre-registered client. Resolve the secret from settings, then keychain.
                let client_secret = if oauth_settings.client_secret.is_some() {
                    oauth_settings.client_secret.clone()
                } else {
                    Self::load_client_secret(&credentials_provider, url, cx)
                        .await
                        .ok()
                        .flatten()
                };
                oauth::OAuthClientRegistration {
                    client_id: oauth_settings.client_id.clone(),
                    client_secret,
                }
            }
            _ => oauth::resolve_client_registration(&http_client, &discovery, &redirect_uri)
                .await
                .context("Failed to resolve OAuth client registration")?,
        };

        let auth_url = oauth::build_authorization_url(
            &discovery.auth_server_metadata,
            &client_registration.client_id,
            &redirect_uri,
            &discovery.scopes,
            &resource,
            &pkce,
            &state_param,
        );

        cx.update(|cx| cx.open_url(auth_url.as_str()));

        let callback = callback_rx
            .await
            .context("OAuth callback server received an invalid request")?;

        if callback.state != state_param {
            anyhow::bail!("OAuth state parameter mismatch (possible CSRF)");
        }

        let tokens = oauth::exchange_code(
            &http_client,
            &discovery.auth_server_metadata,
            &callback.code,
            &client_registration.client_id,
            &redirect_uri,
            &pkce.verifier,
            &resource,
            client_registration.client_secret.as_deref(),
        )
        .await
        .context("Failed to exchange authorization code for tokens")?;

        let session = OAuthSession {
            token_endpoint: discovery.auth_server_metadata.token_endpoint.clone(),
            resource: discovery.resource_metadata.resource.clone(),
            client_registration,
            tokens,
        };

        Self::store_session(&credentials_provider, &server_url, &session, cx)
            .await
            .context("Failed to persist OAuth session in keychain")?;

        let token_provider = Self::create_oauth_token_provider(
            &id,
            &server_url,
            session,
            http_client.clone(),
            credentials_provider,
            cx,
        );

        let new_server = this.update(cx, |_this, cx| match configuration.as_ref() {
            ContextServerConfiguration::Http {
                url,
                headers,
                timeout,
                ..
            } => {
                let transport = HttpTransport::new_with_token_provider(
                    http_client.clone(),
                    url.to_string(),
                    headers.clone(),
                    cx.background_executor().clone(),
                    Some(token_provider.clone()),
                );
                Ok(Arc::new(ContextServer::new_with_timeout(
                    id.clone(),
                    Arc::new(transport),
                    Some(Duration::from_secs(
                        timeout.unwrap_or(global_timeout).min(MAX_TIMEOUT_SECS),
                    )),
                )))
            }
            _ => anyhow::bail!("OAuth authentication only supported for HTTP servers"),
        })??;

        this.update(cx, |this, cx| {
            this.run_server(new_server, configuration, cx);
        })?;

        Ok(())
    }

    /// Store the full OAuth session in the system keychain, keyed by the
    /// server's canonical URI.
    async fn store_session(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        session: &OAuthSession,
        cx: &AsyncApp,
    ) -> Result<()> {
        let key = Self::keychain_key(server_url);
        let json = serde_json::to_string(session)?;
        credentials_provider
            .write_credentials(&key, "mcp-oauth", json.as_bytes(), cx)
            .await
    }

    /// Load the full OAuth session from the system keychain for the given
    /// server URL.
    async fn load_session(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        cx: &AsyncApp,
    ) -> Result<Option<OAuthSession>> {
        let key = Self::keychain_key(server_url);
        match credentials_provider.read_credentials(&key, cx).await? {
            Some((_username, password_bytes)) => {
                let session: OAuthSession = serde_json::from_slice(&password_bytes)?;
                Ok(Some(session))
            }
            None => Ok(None),
        }
    }

    /// Clear the stored OAuth session from the system keychain.
    async fn clear_session(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        cx: &AsyncApp,
    ) -> Result<()> {
        let key = Self::keychain_key(server_url);
        credentials_provider.delete_credentials(&key, cx).await
    }

    fn keychain_key(server_url: &url::Url) -> String {
        format!("mcp-oauth:{}", oauth::canonical_server_uri(server_url))
    }

    fn client_secret_keychain_key(server_url: &url::Url) -> String {
        format!(
            "mcp-oauth-client-secret:{}",
            oauth::canonical_server_uri(server_url)
        )
    }

    async fn load_client_secret(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        cx: &AsyncApp,
    ) -> Result<Option<String>> {
        let key = Self::client_secret_keychain_key(server_url);
        match credentials_provider.read_credentials(&key, cx).await? {
            Some((_username, secret_bytes)) => Ok(Some(String::from_utf8(secret_bytes)?)),
            None => Ok(None),
        }
    }

    pub async fn store_client_secret(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        secret: &str,
        cx: &AsyncApp,
    ) -> Result<()> {
        let key = Self::client_secret_keychain_key(server_url);
        credentials_provider
            .write_credentials(&key, "mcp-oauth-client-secret", secret.as_bytes(), cx)
            .await
    }

    async fn clear_client_secret(
        credentials_provider: &Arc<dyn CredentialsProvider>,
        server_url: &url::Url,
        cx: &AsyncApp,
    ) -> Result<()> {
        let key = Self::client_secret_keychain_key(server_url);
        credentials_provider.delete_credentials(&key, cx).await
    }

    /// Log out of an OAuth-authenticated MCP server: clear the stored OAuth
    /// session from the keychain and stop the server.
    pub fn logout_server(&mut self, id: &ContextServerId, cx: &mut Context<Self>) -> Result<()> {
        let state = self.servers.get(id).context("Context server not found")?;
        let configuration = state.configuration();

        let server_url = match configuration.as_ref() {
            ContextServerConfiguration::Http { url, .. } => url.clone(),
            _ => anyhow::bail!("logout only applies to HTTP servers with OAuth"),
        };

        let id = id.clone();
        self.stop_server(&id, cx)?;

        cx.spawn(async move |this, cx| {
            let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
            if let Err(err) = Self::clear_session(&credentials_provider, &server_url, &cx).await {
                log::error!("{} failed to clear OAuth session: {}", id, err);
            }
            // Also clear any client secret so the user gets a fresh prompt on
            // the next authentication attempt.
            Self::clear_client_secret(&credentials_provider, &server_url, &cx)
                .await
                .log_err();
            // Trigger server recreation so the next start uses a fresh
            // transport without the old (now-invalidated) token provider.
            this.update(cx, |this, cx| {
                this.available_context_servers_changed(cx);
            })
            .log_err();
        })
        .detach();

        Ok(())
    }

    fn update_server_state(
        &mut self,
        id: ContextServerId,
        state: ContextServerState,
        cx: &mut Context<Self>,
    ) {
        let status = ContextServerStatus::from_state(&state);
        self.servers.insert(id.clone(), state);
        cx.emit(ServerStatusChangedEvent {
            server_id: id,
            status,
        });
        cx.notify();
    }

    // Keep the live command and connection intact until the replacement has
    // completed the MCP handshake and its settings have been saved.
    pub(crate) async fn prepare_registry_update(
        this: &Entity<Self>,
        id: &ContextServerId,
        settings: &ContextServerSettings,
        cx: &mut AsyncApp,
        still_approved: impl FnOnce(&Self, &App) -> bool,
    ) -> Result<()> {
        let mut resolved_package = None;
        let configuration = if let Some(package) = settings.registry_package() {
            let project = this.read_with(cx, |this, _| this.project.clone());
            let resolved = package.resolve(project.as_ref(), id, cx).await?;
            let command = resolved.command.clone();
            resolved_package = Some(resolved);
            ContextServerConfiguration::from_package(
                command,
                settings.clone(),
                settings.registry_credentials_key(&id.0),
            )
        } else {
            ContextServerConfiguration::from_settings(
                settings.clone(),
                id.clone(),
                &this.downgrade(),
                cx,
            )
            .await
            .context("Invalid MCP server update")?
        };
        if !settings.enabled() || this.read_with(cx, |this, _| {
            matches!(this.servers.get(id), Some(ContextServerState::Running { configuration: active, .. }) if **active == configuration)
        }) {
            return Ok(());
        }
        let working_directory = this.read_with(cx, |this, cx| {
            working_directory_for(
                &configuration,
                this.resolve_root_path(cx),
                this.is_remote_project(),
            )
        });
        let (server, configuration) =
            Self::create_context_server(this.downgrade(), id.clone(), Arc::new(configuration), cx)
                .await?;
        // The user can disable or remove the server during a Node permission prompt.
        anyhow::ensure!(
            this.read_with(cx, still_approved),
            "This MCP server changed during setup. Review the update again."
        );
        server
            .start(cx)
            .await
            .context("The updated MCP server failed to start")?;
        this.update(cx, |this, _| {
            this.prepared_updates.insert(
                id.clone(),
                PreparedUpdate {
                    settings: settings.clone(),
                    package: resolved_package,
                    server,
                    configuration,
                    working_directory,
                },
            );
        });
        Ok(())
    }

    fn adopt_registry_updates(&mut self, cx: &mut Context<Self>) {
        let ready = self
            .prepared_updates
            .extract_if(|id, update| {
                self.context_server_settings
                    .get(&id.0)
                    .is_some_and(|entry| entry.settings == update.settings)
            })
            .collect::<Vec<_>>();
        for (id, update) in ready {
            if let (Some(package), Some(resolved)) =
                (update.settings.registry_package(), update.package)
            {
                self.packages
                    .insert(id.0.clone(), (package, PackageState::Ready(resolved)));
            }
            self.server_working_directories
                .insert(id, update.working_directory);
            self.run_server(update.server, update.configuration, cx);
        }
    }

    pub(crate) fn discard_registry_update(&mut self, id: &ContextServerId) {
        self.prepared_updates.remove(id);
    }

    /// Resolve the approved pin before saving it. The settings observer will
    /// use this command without requesting the same permissions a second time.
    pub(crate) fn prepare_package(
        &mut self,
        id: ContextServerId,
        package: RegistryPackage,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.packages
            .insert(id.0.clone(), (package.clone(), PackageState::Preparing));
        cx.notify();
        self.resolve_package(id, package, cx)
    }

    fn resolve_package(
        &self,
        id: ContextServerId,
        package: RegistryPackage,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let project = self.project.clone();
        cx.spawn(async move |this, cx| {
            let result = package.resolve(project.as_ref(), &id, cx).await;
            this.update(cx, |this, cx| {
                let (_, state) = this
                    .packages
                    .get_mut(&id.0)
                    .filter(|(pin, _)| pin == &package)
                    .context("MCP installation cancelled")?;
                cx.notify();
                let preparing = matches!(state, PackageState::Preparing);
                match result {
                    Ok(command) => {
                        *state = PackageState::Ready(command);
                        if !preparing {
                            this.available_context_servers_changed(cx);
                        }
                        Ok(())
                    }
                    Err(error) if preparing => {
                        this.packages.remove(&id.0);
                        Err(error)
                    }
                    Err(error) => {
                        let message: Arc<str> = format!("{error:#}").into();
                        *state = PackageState::Failed(message.clone());
                        cx.emit(ServerStatusChangedEvent {
                            server_id: id,
                            status: ContextServerStatus::Error(message),
                        });
                        Err(error)
                    }
                }
            })?
        })
    }

    // Permission prompts and installs must not block startup of unrelated servers.
    // Dropping a pending task on disable, removal or a pin change cancels it.
    fn sync_packages(&mut self, cx: &mut Context<Self>) {
        self.packages.retain(|id, (package, state)| {
            matches!(state, PackageState::Preparing)
                || self.context_server_settings.get(id).is_some_and(|entry| {
                    entry.settings.enabled()
                        && entry.settings.registry_package().as_ref() == Some(package)
                })
        });
        for (id, entry) in &self.context_server_settings {
            if entry.settings.enabled()
                && !self.packages.contains_key(id)
                && let Some(package) = entry.settings.registry_package()
            {
                let task = self.resolve_package(ContextServerId(id.clone()), package.clone(), cx);
                self.packages.insert(
                    id.clone(),
                    (package, PackageState::Installing { _task: task }),
                );
            }
        }
    }

    fn available_context_servers_changed(&mut self, cx: &mut Context<Self>) {
        self.sync_packages(cx);
        if self.update_servers_task.is_some() {
            self.needs_server_update = true;
        } else {
            self.needs_server_update = false;
            self.update_servers_task = Some(cx.spawn(async move |this, cx| {
                if let Err(err) = Self::maintain_servers(this.clone(), cx).await {
                    log::error!("Error maintaining context servers: {}", err);
                }

                this.update(cx, |this, cx| {
                    this.populate_server_ids(cx);
                    cx.notify();
                    this.update_servers_task.take();
                    if this.needs_server_update {
                        this.available_context_servers_changed(cx);
                    }
                })?;

                Ok(())
            }));
        }
    }

    async fn maintain_servers(this: WeakEntity<Self>, cx: &mut AsyncApp) -> Result<()> {
        // Don't start context servers if AI is disabled
        let ai_disabled = this.update(cx, |_, cx| DisableAiSettings::get_global(cx).disable_ai)?;
        if ai_disabled {
            // Stop all running servers when AI is disabled
            this.update(cx, |this, cx| {
                let server_ids: Vec<_> = this.servers.keys().cloned().collect();
                for id in server_ids {
                    let _ = this.stop_server(&id, cx);
                }
            })?;
            return Ok(());
        }

        let (mut configured_servers, registry) = this.update(cx, |this, _| {
            (this.context_server_settings.clone(), this.registry.clone())
        })?;

        for (id, _) in registry.read_with(cx, |registry, _| registry.context_server_descriptors()) {
            configured_servers
                .entry(id)
                .or_insert(ContextServerSettingsEntry {
                    worktree_id: None,
                    settings: ContextServerSettings::default_extension(),
                });
        }

        let (enabled_servers, disabled_servers): (HashMap<_, _>, HashMap<_, _>) =
            configured_servers
                .into_iter()
                .partition(|(_, entry)| entry.settings.enabled());

        let configured_servers =
            join_all(enabled_servers.into_iter().map(|(id, settings_entry)| {
                let id = ContextServerId(id);
                ContextServerConfiguration::from_settings(
                    settings_entry.settings,
                    id.clone(),
                    &this,
                    cx,
                )
                .map(move |config| (id, config))
            }))
            .await
            .into_iter()
            .filter_map(|(id, config)| config.map(|config| (id, config)))
            .collect::<HashMap<_, _>>();

        let mut servers_to_start = Vec::new();
        let mut servers_to_remove = HashSet::default();
        let mut servers_to_stop = HashSet::default();

        this.update(cx, |this, cx| {
            this.creation_errors.clear();
            for server_id in this.servers.keys() {
                // All servers that are not in desired_servers should be removed from the store.
                // This can happen if the user removed a server from the context server settings.
                if !configured_servers.contains_key(server_id) {
                    if disabled_servers.contains_key(&server_id.0) {
                        servers_to_stop.insert(server_id.clone());
                    } else {
                        servers_to_remove.insert(server_id.clone());
                    }
                }
            }

            let is_remote_project = this.is_remote_project();
            let root_path = this.resolve_root_path(cx);

            for (id, config) in configured_servers {
                let state = this.servers.get(&id);
                let is_stopped = matches!(state, Some(ContextServerState::Stopped { .. }));
                let existing_config = state.as_ref().map(|state| state.configuration());
                let working_directory =
                    working_directory_for(&config, root_path.clone(), is_remote_project);
                // A running server that was started before the project root became
                // available keeps its stale working directory, since the working
                // directory is not part of `ContextServerConfiguration`. Restart it
                // when the resolved working directory no longer matches.
                let working_directory_changed = state.is_some()
                    && !is_stopped
                    && this.server_working_directories.get(&id) != Some(&working_directory);
                if existing_config.as_deref() != Some(&config)
                    || is_stopped
                    || working_directory_changed
                {
                    let config = Arc::new(config);
                    servers_to_start.push((id.clone(), config, working_directory));
                    if this.servers.contains_key(&id) {
                        servers_to_stop.insert(id);
                    }
                }
            }

            anyhow::Ok(())
        })??;

        this.update(cx, |this, inner_cx| {
            for id in servers_to_stop {
                this.stop_server(&id, inner_cx)?;
            }
            for id in servers_to_remove {
                this.remove_server(&id, inner_cx)?;
            }
            anyhow::Ok(())
        })??;

        for (id, config, working_directory) in servers_to_start {
            match Self::create_context_server(this.clone(), id.clone(), config, cx).await {
                Ok((server, config)) => {
                    this.update(cx, |this, cx| {
                        this.server_working_directories
                            .insert(id.clone(), working_directory);
                        this.run_server(server, config, cx);
                    })?;
                }
                Err(err) => {
                    log::error!("{id} context server failed to create: {err:#}");
                    this.update(cx, |this, cx| {
                        let error: Arc<str> = format!("{err:#}").into();
                        this.creation_errors.insert(id.clone(), error.clone());
                        cx.emit(ServerStatusChangedEvent {
                            server_id: id,
                            status: ContextServerStatus::Error(error),
                        });
                        cx.notify();
                    })?;
                }
            }
        }

        Ok(())
    }
}

/// The working directory a server will be spawned with, mirroring the choice
/// made in [`ContextServerStore::create_context_server`]: only locally-spawned
/// stdio servers use the project root; HTTP and remote servers use none.
fn working_directory_for(
    configuration: &ContextServerConfiguration,
    root_path: Option<Arc<Path>>,
    is_remote_project: bool,
) -> Option<Arc<Path>> {
    match configuration {
        ContextServerConfiguration::Http { .. } => None,
        _ if is_remote_project => None,
        _ => root_path,
    }
}

/// Determines the appropriate server state after a start attempt fails.
///
/// When the error is an HTTP 401 with no static auth header configured,
/// attempts OAuth discovery so the UI can offer an authentication flow.
async fn resolve_start_failure(
    id: &ContextServerId,
    err: anyhow::Error,
    server: Arc<ContextServer>,
    configuration: Arc<ContextServerConfiguration>,
    cx: &AsyncApp,
) -> ContextServerState {
    // Read the challenge from the transport rather than downcasting `err`: it
    // is recorded before the failed send's error propagates, so a 401 is
    // recognized even when another error (e.g. the request timeout) wins the
    // race to become the reported startup failure.
    let www_authenticate = server.auth_challenge();

    // When the error is NOT a 401 but there is a cached OAuth session in the
    // keychain, the session is likely stale/expired and caused the failure
    // (e.g. timeout because the server rejected the token silently). Clear it
    // so the next start attempt can get a clean 401 and trigger the auth flow.
    // If there is no such session this is an ordinary startup error.
    if www_authenticate.is_none() {
        let server_url = match configuration.as_ref() {
            ContextServerConfiguration::Http { url, .. }
                if !configuration.has_static_auth_header() =>
            {
                url.clone()
            }
            _ => {
                log::error!("{id} context server failed to start: {err}");
                return ContextServerState::Error {
                    configuration,
                    server,
                    error: err.to_string().into(),
                };
            }
        };

        let credentials_provider = cx.update(|cx| zed_credentials_provider::global(cx));
        match ContextServerStore::load_session(&credentials_provider, &server_url, cx).await {
            Ok(Some(_)) => {
                log::info!("{id} start failed with a cached OAuth session present; clearing it");
                ContextServerStore::clear_session(&credentials_provider, &server_url, cx)
                    .await
                    .log_err();
            }
            _ => {
                log::error!("{id} context server failed to start: {err}");
                return ContextServerState::Error {
                    configuration,
                    server,
                    error: err.to_string().into(),
                };
            }
        }
    }

    let default_www_authenticate = oauth::WwwAuthenticate {
        resource_metadata: None,
        scope: None,
        error: None,
        error_description: None,
    };
    let www_authenticate = www_authenticate
        .as_ref()
        .unwrap_or(&default_www_authenticate);

    resolve_auth_required(id, www_authenticate, server, configuration, cx).await
}

/// Runs OAuth discovery for a server that returned a 401 and produces the
/// appropriate state (`AuthRequired`, `ClientSecretRequired`, or `Error`).
///
/// Shared by the startup path ([`resolve_start_failure`]) and the
/// post-initialize path ([`ContextServerStore::handle_auth_challenge`]) so
/// that a 401 at any point — not only during `initialize` — can initiate the
/// OAuth flow.
async fn resolve_auth_required(
    id: &ContextServerId,
    www_authenticate: &oauth::WwwAuthenticate,
    server: Arc<ContextServer>,
    configuration: Arc<ContextServerConfiguration>,
    cx: &AsyncApp,
) -> ContextServerState {
    if configuration.has_static_auth_header() {
        log::warn!("{id} received 401 with a static Authorization header configured");
        return ContextServerState::Error {
            configuration,
            server,
            error: "Server returned 401 Unauthorized. Check your configured Authorization header."
                .into(),
        };
    }

    let server_url = match configuration.as_ref() {
        ContextServerConfiguration::Http { url, .. } => url.clone(),
        _ => {
            log::error!("{id} got OAuth 401 on a non-HTTP transport");
            return ContextServerState::Error {
                configuration,
                server,
                error: "Server returned 401 Unauthorized on a non-HTTP transport".into(),
            };
        }
    };

    let http_client = cx.update(|cx| cx.http_client());

    match context_server::oauth::discover(&http_client, &server_url, www_authenticate).await {
        Ok(discovery) => {
            use context_server::oauth::{
                ClientRegistrationStrategy, determine_registration_strategy,
            };

            let has_preregistered_client_id = matches!(
                configuration.as_ref(),
                ContextServerConfiguration::Http { oauth: Some(_), .. }
            );

            let strategy = determine_registration_strategy(&discovery.auth_server_metadata);

            if matches!(strategy, ClientRegistrationStrategy::Unavailable)
                && !has_preregistered_client_id
            {
                log::error!(
                    "{id} authorization server supports neither CIMD nor DCR, \
                     and no pre-registered client_id is configured"
                );
                return ContextServerState::Error {
                    configuration,
                    server,
                    error: "Authorization server supports neither CIMD nor DCR. \
                            Configure a pre-registered client_id in your settings \
                            under the \"oauth\" key."
                        .into(),
                };
            }

            log::info!(
                "{id} requires OAuth authorization (auth server: {})",
                discovery.auth_server_metadata.issuer,
            );
            ContextServerState::AuthRequired {
                server,
                configuration,
                discovery: Arc::new(discovery),
            }
        }
        Err(discovery_err) => {
            log::error!("{id} OAuth discovery failed: {discovery_err}");
            ContextServerState::Error {
                configuration,
                server,
                error: format!("OAuth discovery failed: {discovery_err}").into(),
            }
        }
    }
}
