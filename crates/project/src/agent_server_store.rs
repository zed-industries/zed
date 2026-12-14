use std::{
    any::Any,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use collections::HashMap;
use fs::{FileLock, FileLockKind, Fs, MTime, RemoveOptions, RenameOptions};
use futures::StreamExt;
use github_releases::AssetKind;
use gpui::{
    AppContext as _, AsyncApp, Context, Entity, EventEmitter, SharedString, Subscription, Task,
    TaskExt,
};
use http_client::HttpClient;
use itertools::Itertools as _;
use managed_resources::{ManagedResourceCommand, ManagedResourceStore};
use percent_encoding::percent_decode_str;
use remote::RemoteClient;
use rpc::{AnyProtoClient, TypedEnvelope, proto};
use schemars::JsonSchema;
use semver::Version;
use serde::{Deserialize, Serialize};
use settings::{AgentConfigOptionValue, RegisterSetting, SettingsStore, update_settings_file};
use sha2::{Digest, Sha256};
use url::Url;
use util::{ResultExt as _, debug_panic};

use crate::ProjectEnvironment;
use crate::agent_registry_store::{AgentRegistryStore, RegistryAgent, RegistryTargetConfig};

use crate::worktree_store::WorktreeStore;

#[derive(Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema)]
pub struct AgentServerCommand {
    #[serde(rename = "command")]
    pub path: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Option<HashMap<String, String>>,
}

impl std::fmt::Debug for AgentServerCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let filtered_env = self.env.as_ref().map(|env| {
            env.iter()
                .map(|(k, v)| {
                    (
                        k,
                        if util::redact::should_redact(k) {
                            "[REDACTED]"
                        } else {
                            v
                        },
                    )
                })
                .collect::<Vec<_>>()
        });

        f.debug_struct("AgentServerCommand")
            .field("path", &self.path)
            .field("args", &self.args)
            .field("env", &filtered_env)
            .finish()
    }
}

#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct AgentId(pub SharedString);

impl AgentId {
    pub fn new(id: impl Into<SharedString>) -> Self {
        AgentId(id.into())
    }
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&'static str> for AgentId {
    fn from(value: &'static str) -> Self {
        AgentId(value.into())
    }
}

impl From<AgentId> for SharedString {
    fn from(value: AgentId) -> Self {
        value.0
    }
}

impl AsRef<str> for AgentId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for AgentId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExternalAgentSource {
    #[default]
    Custom,
    Registry,
}

/// An [`AgentServerCommand`] together with the lease on the installation it runs from.
#[derive(Clone, Debug)]
pub struct ResolvedAgentServerCommand {
    pub command: AgentServerCommand,
    /// Must be held for as long as the agent launched with `command` is running.
    pub installation_lease: Option<AgentInstallationLease>,
    /// The latest version, when `command` runs an older installed version instead.
    pub newer_version_available: Option<String>,
}

impl ResolvedAgentServerCommand {
    /// For a command that doesn't run from an installation that Zed removes.
    pub fn without_installation_lease(command: AgentServerCommand) -> Self {
        Self {
            command,
            installation_lease: None,
            newer_version_available: None,
        }
    }
}

/// Keeps an installed agent version from being removed while an agent is running from it.
///
/// The lease is a shared lock on a file next to the version's directory, so it is
/// honored by every Zed process and released by the operating system if Zed crashes.
#[derive(Clone, Debug)]
pub struct AgentInstallationLease {
    path: Arc<Path>,
    _lock: Arc<FileLock>,
}

impl AgentInstallationLease {
    pub async fn acquire(fs: &dyn Fs, version_dir: &Path) -> Result<Self> {
        let base_dir = version_dir
            .parent()
            .with_context(|| format!("{version_dir:?} has no parent directory"))?;
        let path = installation_lease_path(version_dir)?;
        let _leases_lock = lock_installation_leases(fs, base_dir).await?;
        let lock = fs.lock_file(&path, FileLockKind::Shared).await?;
        Ok(Self {
            path: path.into(),
            _lock: Arc::new(lock),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn is_held_for(fs: &dyn Fs, version_dir: &Path) -> Result<bool> {
        let path = installation_lease_path(version_dir)?;
        let lock = fs.try_lock_file(&path, FileLockKind::Exclusive).await?;
        Ok(lock.is_none())
    }
}

pub trait ExternalAgentServer {
    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>>;

    fn version(&self) -> Option<&SharedString> {
        None
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        None
    }

    fn set_new_version_available_tx(&mut self, _tx: watch::Sender<Option<String>>) {}

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        None
    }

    fn set_loading_status_tx(&mut self, _tx: watch::Sender<Option<String>>) {}

    /// Makes the next [`Self::get_command`] install the latest version instead of
    /// launching an older one that is already installed.
    fn request_update(&mut self) {}

    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

enum AgentServerStoreState {
    Local {
        managed_resources: Entity<ManagedResourceStore>,
        fs: Arc<dyn Fs>,
        project_environment: Entity<ProjectEnvironment>,
        downstream_client: Option<(u64, AnyProtoClient)>,
        settings: Option<AllAgentServersSettings>,
        http_client: Arc<dyn HttpClient>,
        _subscriptions: Vec<Subscription>,
    },
    Remote {
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
        worktree_store: Entity<WorktreeStore>,
    },
    Collab,
}

pub struct ExternalAgentEntry {
    server: Box<dyn ExternalAgentServer>,
    icon: Option<SharedString>,
    display_name: Option<SharedString>,
    pub source: ExternalAgentSource,
}

impl ExternalAgentEntry {
    pub fn new(
        server: Box<dyn ExternalAgentServer>,
        source: ExternalAgentSource,
        icon: Option<SharedString>,
        display_name: Option<SharedString>,
    ) -> Self {
        Self {
            server,
            icon,
            display_name,
            source,
        }
    }
}

pub struct AgentServerStore {
    state: AgentServerStoreState,
    pub external_agents: HashMap<AgentId, ExternalAgentEntry>,
    // A remote client launches agents itself, so this store never learns when they exit
    // and keeps the lease of every version it resolved for one.
    remote_client_installation_leases: HashMap<Arc<Path>, AgentInstallationLease>,
}

pub struct AgentServersUpdated;

impl EventEmitter<AgentServersUpdated> for AgentServerStore {}

static EXTENSION_TO_REGISTRY_IDS: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        HashMap::from_iter([
            ("opencode", "opencode"),
            ("mistral-vibe", "mistral-vibe"),
            ("auggie", "auggie"),
            ("stakpak", "stakpak"),
            ("codebuddy", "codebuddy-code"),
            ("autohand-acp", "autohand"),
            ("corust-agent", "corust-agent"),
            ("factory-droid", "factory-droid"),
            // Unmaintained
            // ("qqcode", ""),
        ])
    });

impl AgentServerStore {
    pub fn migrate_agent_server_from_extensions(
        &mut self,
        id: Arc<str>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        let Some(registry_id) = EXTENSION_TO_REGISTRY_IDS.get(id.as_ref()) else {
            return;
        };

        update_settings_file(fs, cx, move |settings, _| {
            let agent_servers = settings.agent_servers.get_or_insert_default();
            // Take the old settings
            let settings = agent_servers.remove(id.as_ref());
            // If they had both installed, just remove the extension settings, leave theirregistry settings alone
            if agent_servers.contains_key(*registry_id) {
                return;
            }
            // Insert the old settings, or write new ones so it is "installed" via the registry
            agent_servers.insert(
                registry_id.to_string(),
                settings.unwrap_or_else(|| settings::CustomAgentServerSettings::Registry {
                    default_mode: None,
                    env: Default::default(),
                    default_config_options: HashMap::default(),
                    favorite_config_option_values: HashMap::default(),
                }),
            );
        });
    }

    pub fn agent_icon(&self, id: &AgentId) -> Option<SharedString> {
        self.external_agents
            .get(id)
            .and_then(|entry| entry.icon.clone())
    }

    pub fn agent_source(&self, name: &AgentId) -> Option<ExternalAgentSource> {
        self.external_agents.get(name).map(|entry| entry.source)
    }
}

impl AgentServerStore {
    pub fn agent_display_name(&self, name: &AgentId) -> Option<SharedString> {
        self.external_agents
            .get(name)
            .and_then(|entry| entry.display_name.clone())
    }

    pub fn init_remote(session: &AnyProtoClient) {
        session.add_entity_message_handler(Self::handle_external_agents_updated);
        session.add_entity_message_handler(Self::handle_loading_status_updated);
        session.add_entity_message_handler(Self::handle_new_version_available);
    }

    pub fn init_headless(session: &AnyProtoClient) {
        session.add_entity_request_handler(Self::handle_get_agent_server_command);
    }

    fn agent_servers_settings_changed(&mut self, cx: &mut Context<Self>) {
        let AgentServerStoreState::Local {
            settings: old_settings,
            ..
        } = &mut self.state
        else {
            debug_panic!(
                "should not be subscribed to agent server settings changes in non-local project"
            );
            return;
        };

        let new_settings = cx
            .global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None)
            .clone();
        if Some(&new_settings) == old_settings.as_ref() {
            return;
        }

        self.reregister_agents(cx);
    }

    fn reregister_agents(&mut self, cx: &mut Context<Self>) {
        let AgentServerStoreState::Local {
            managed_resources,
            fs,
            project_environment,
            downstream_client,
            settings: old_settings,
            http_client,
            ..
        } = &mut self.state
        else {
            debug_panic!("Non-local projects should never attempt to reregister. This is a bug!");

            return;
        };

        let new_settings = cx
            .global::<SettingsStore>()
            .get::<AllAgentServersSettings>(None)
            .clone();

        // If we don't have agents from the registry loaded yet, trigger a
        // refresh, which will cause this function to be called again
        let registry_store = AgentRegistryStore::try_global(cx);
        if new_settings.has_registry_agents()
            && let Some(registry) = registry_store.as_ref()
        {
            registry.update(cx, |registry, cx| registry.refresh_if_stale(cx));
        }

        let registry_agents_by_id = registry_store
            .as_ref()
            .map(|store| {
                store
                    .read(cx)
                    .agents()
                    .iter()
                    .cloned()
                    .map(|agent| (agent.id().to_string(), agent))
                    .collect::<HashMap<_, _>>()
            })
            .unwrap_or_default();

        // Drain the existing versioned agents, extracting reconnect state
        // from any active connection so we can preserve it or trigger a
        // reconnect when the version changes.
        let mut old_versioned_agents: HashMap<
            AgentId,
            (
                SharedString,
                Option<watch::Sender<Option<String>>>,
                Option<watch::Sender<Option<String>>>,
            ),
        > = HashMap::default();
        for (name, mut entry) in self.external_agents.drain() {
            if let Some(version) = entry.server.version().cloned() {
                let new_version_available_tx = entry.server.take_new_version_available_tx();
                let loading_status_tx = entry.server.take_loading_status_tx();
                if new_version_available_tx.is_some() || loading_status_tx.is_some() {
                    old_versioned_agents
                        .insert(name, (version, new_version_available_tx, loading_status_tx));
                }
            }
        }

        for (name, settings) in new_settings.iter() {
            match settings {
                CustomAgentServerSettings::Custom { command, .. } => {
                    let agent_name = AgentId(name.clone().into());
                    self.external_agents.insert(
                        agent_name,
                        ExternalAgentEntry::new(
                            Box::new(LocalCustomAgent {
                                command: command.clone(),
                                project_environment: project_environment.clone(),
                            }) as Box<dyn ExternalAgentServer>,
                            ExternalAgentSource::Custom,
                            None,
                            None,
                        ),
                    );
                }
                CustomAgentServerSettings::Registry { env, .. } => {
                    let Some(agent) = registry_agents_by_id.get(name) else {
                        if registry_store.is_some() {
                            log::debug!("Registry agent '{}' not found in ACP registry", name);
                        }
                        continue;
                    };

                    let agent_name = AgentId(name.clone().into());
                    match agent {
                        RegistryAgent::Binary(agent) => {
                            if !agent.supports_current_platform {
                                log::warn!(
                                    "Registry agent '{}' has no compatible binary for this platform",
                                    name
                                );
                                continue;
                            }

                            self.external_agents.insert(
                                agent_name,
                                ExternalAgentEntry::new(
                                    Box::new(LocalRegistryArchiveAgent {
                                        fs: fs.clone(),
                                        http_client: http_client.clone(),
                                        managed_resources: managed_resources.clone(),
                                        registry_id: Arc::from(name.as_str()),
                                        project_environment: project_environment.clone(),
                                        installation_dir: paths::external_agents_dir()
                                            .join("registry")
                                            .join(sanitize_path_component(name)),
                                        version: agent.metadata.version.clone(),
                                        targets: agent.targets.clone(),
                                        env: env.clone(),
                                        new_version_available_tx: None,
                                        loading_status_tx: None,
                                        install_latest: false,
                                    })
                                        as Box<dyn ExternalAgentServer>,
                                    ExternalAgentSource::Registry,
                                    agent.metadata.icon_path.clone(),
                                    Some(agent.metadata.name.clone()),
                                ),
                            );
                        }
                        RegistryAgent::Npx(agent) => {
                            self.external_agents.insert(
                                agent_name,
                                ExternalAgentEntry::new(
                                    Box::new(LocalRegistryNpxAgent {
                                        fs: fs.clone(),
                                        managed_resources: managed_resources.clone(),
                                        project_environment: project_environment.clone(),
                                        registry_id: Arc::from(name.as_str()),
                                        version: agent.metadata.version.clone(),
                                        package: agent.package.clone(),
                                        args: agent.args.clone(),
                                        distribution_env: agent.env.clone(),
                                        settings_env: env.clone(),
                                        new_version_available_tx: None,
                                    })
                                        as Box<dyn ExternalAgentServer>,
                                    ExternalAgentSource::Registry,
                                    agent.metadata.icon_path.clone(),
                                    Some(agent.metadata.name.clone()),
                                ),
                            );
                        }
                    }
                }
            }
        }

        // For each rebuilt versioned agent, compare the version. If it
        // changed, notify the active connection to reconnect. Otherwise,
        // transfer the channel to the new entry so future updates can use it.
        for (name, entry) in &mut self.external_agents {
            let Some((old_version, new_version_available_tx, loading_status_tx)) =
                old_versioned_agents.remove(name)
            else {
                continue;
            };
            let Some(new_version) = entry.server.version() else {
                continue;
            };

            if new_version != &old_version {
                if let Some(mut tx) = new_version_available_tx {
                    tx.send(Some(new_version.to_string())).ok();
                }
            } else {
                if let Some(tx) = new_version_available_tx {
                    entry.server.set_new_version_available_tx(tx);
                }
                if let Some(tx) = loading_status_tx {
                    entry.server.set_loading_status_tx(tx);
                }
            }
        }

        *old_settings = Some(new_settings);

        if let Some((project_id, downstream_client)) = downstream_client {
            downstream_client
                .send(proto::ExternalAgentsUpdated {
                    project_id: *project_id,
                    names: self
                        .external_agents
                        .keys()
                        .map(|name| name.to_string())
                        .collect(),
                })
                .log_err();
        }
        cx.emit(AgentServersUpdated);
    }

    pub fn prepare_login_command(
        &self,
        mut login: task::SpawnInTerminal,
        cx: &mut Context<Self>,
    ) -> Task<Result<task::SpawnInTerminal>> {
        if login.command.as_deref() != Some("node") {
            return Task::ready(Ok(login));
        }
        let AgentServerStoreState::Local {
            managed_resources: resources,
            ..
        } = &self.state
        else {
            return Task::ready(Ok(login));
        };
        let resources = resources.clone();
        cx.spawn(async move |this, cx| {
            let path = ManagedResourceStore::execute::<node_runtime::Npm, _>(
                &resources,
                "node".into(),
                node_runtime::NodeBinaryPath,
                managed_resources::ResourceExecutionBill {
                    root: managed_resources::ExecutionBillRoot::AgentServer {
                        name: "Agent login".into(),
                    },
                    reasoning: vec!["Run the agent's terminal login command".into()],
                    source: Some(this.entity_id()),
                },
                cx,
            )
            .await??;
            login.command = Some(path.to_string_lossy().into_owned());
            Ok(login)
        })
    }

    pub fn local(
        managed_resources: Entity<ManagedResourceStore>,
        fs: Arc<dyn Fs>,
        project_environment: Entity<ProjectEnvironment>,
        http_client: Arc<dyn HttpClient>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = vec![cx.observe_global::<SettingsStore>(|this, cx| {
            this.agent_servers_settings_changed(cx);
        })];
        if let Some(registry_store) = AgentRegistryStore::try_global(cx) {
            subscriptions.push(cx.observe(&registry_store, |this, _, cx| {
                this.reregister_agents(cx);
            }));
        }
        let mut this = Self {
            state: AgentServerStoreState::Local {
                managed_resources,
                fs,
                project_environment,
                http_client,
                downstream_client: None,
                settings: None,
                _subscriptions: subscriptions,
            },
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        };
        this.agent_servers_settings_changed(cx);
        this
    }

    pub(crate) fn remote(
        project_id: u64,
        upstream_client: Entity<RemoteClient>,
        worktree_store: Entity<WorktreeStore>,
    ) -> Self {
        Self {
            state: AgentServerStoreState::Remote {
                project_id,
                upstream_client,
                worktree_store,
            },
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        }
    }

    pub fn collab() -> Self {
        Self {
            state: AgentServerStoreState::Collab,
            external_agents: HashMap::default(),
            remote_client_installation_leases: HashMap::default(),
        }
    }

    pub fn shared(&mut self, project_id: u64, client: AnyProtoClient, cx: &mut Context<Self>) {
        match &mut self.state {
            AgentServerStoreState::Local {
                downstream_client, ..
            } => {
                *downstream_client = Some((project_id, client.clone()));
                // Send the current list of external agents downstream, but only after a delay,
                // to avoid having the message arrive before the downstream project's agent server store
                // sets up its handlers.
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    let names = this.update(cx, |this, _| {
                        this.external_agents()
                            .map(|name| name.to_string())
                            .collect()
                    })?;
                    client
                        .send(proto::ExternalAgentsUpdated { project_id, names })
                        .log_err();
                    anyhow::Ok(())
                })
                .detach();
            }
            AgentServerStoreState::Remote { .. } => {
                debug_panic!(
                    "external agents over collab not implemented, remote project should not be shared"
                );
            }
            AgentServerStoreState::Collab => {
                debug_panic!("external agents over collab not implemented, should not be shared");
            }
        }
    }

    pub fn get_external_agent(
        &mut self,
        name: &AgentId,
    ) -> Option<&mut (dyn ExternalAgentServer + 'static)> {
        self.external_agents
            .get_mut(name)
            .map(|entry| entry.server.as_mut())
    }

    pub fn request_agent_update(&mut self, name: &AgentId) {
        if let Some(entry) = self.external_agents.get_mut(name) {
            entry.server.request_update();
        }
    }

    pub fn notify_new_agent_version(&mut self, name: &AgentId, version: String) {
        if let Some(entry) = self.external_agents.get_mut(name)
            && let Some(mut tx) = entry.server.take_new_version_available_tx()
        {
            tx.send(Some(version)).ok();
            entry.server.set_new_version_available_tx(tx);
        }
    }

    pub fn no_browser(&self) -> bool {
        match &self.state {
            AgentServerStoreState::Local {
                downstream_client, ..
            } => downstream_client
                .as_ref()
                .is_some_and(|(_, client)| !client.has_wsl_interop()),
            _ => false,
        }
    }

    pub fn has_external_agents(&self) -> bool {
        !self.external_agents.is_empty()
    }

    pub fn external_agents(&self) -> impl Iterator<Item = &AgentId> {
        self.external_agents.keys()
    }

    async fn handle_get_agent_server_command(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetAgentServerCommand>,
        mut cx: AsyncApp,
    ) -> Result<proto::AgentServerCommand> {
        let ResolvedAgentServerCommand {
            command,
            installation_lease,
            ..
        } = this
            .update(&mut cx, |this, cx| {
                let AgentServerStoreState::Local {
                    downstream_client, ..
                } = &this.state
                else {
                    debug_panic!("should not receive GetAgentServerCommand in a non-local project");
                    bail!("unexpected GetAgentServerCommand request in a non-local project");
                };
                let no_browser = this.no_browser();
                let agent = this
                    .external_agents
                    .get_mut(&*envelope.payload.name)
                    .map(|entry| entry.server.as_mut())
                    .with_context(|| format!("agent `{}` not found", envelope.payload.name))?;
                let new_version_available_tx =
                    downstream_client
                        .clone()
                        .map(|(project_id, downstream_client)| {
                            let (new_version_available_tx, mut new_version_available_rx) =
                                watch::channel(None);
                            cx.spawn({
                                let name = envelope.payload.name.clone();
                                async move |_, _| {
                                    if let Some(version) =
                                        new_version_available_rx.recv().await.ok().flatten()
                                    {
                                        downstream_client.send(
                                            proto::NewExternalAgentVersionAvailable {
                                                project_id,
                                                name: name.clone(),
                                                version,
                                            },
                                        )?;
                                    }
                                    anyhow::Ok(())
                                }
                            })
                            .detach_and_log_err(cx);
                            new_version_available_tx
                        });
                let loading_status_tx =
                    downstream_client
                        .clone()
                        .map(|(project_id, downstream_client)| {
                            let (loading_status_tx, mut loading_status_rx) = watch::channel(None);
                            cx.spawn({
                                let name = envelope.payload.name.clone();
                                async move |_, _| {
                                    while let Ok(status) = loading_status_rx.recv().await {
                                        downstream_client.send(
                                            proto::ExternalAgentLoadingStatusUpdated {
                                                project_id,
                                                name: name.clone(),
                                                status,
                                            },
                                        )?;
                                    }
                                    anyhow::Ok(())
                                }
                            })
                            .detach_and_log_err(cx);
                            loading_status_tx
                        });
                let mut extra_env = HashMap::default();
                if no_browser {
                    extra_env.insert("NO_BROWSER".to_owned(), "1".to_owned());
                }
                if let Some(new_version_available_tx) = new_version_available_tx {
                    agent.set_new_version_available_tx(new_version_available_tx);
                }
                if let Some(loading_status_tx) = loading_status_tx {
                    agent.set_loading_status_tx(loading_status_tx);
                }
                // The client can't ask a remote host to update, so it keeps the agent up to date.
                agent.request_update();
                anyhow::Ok(agent.get_command(vec![], extra_env, &mut cx.to_async()))
            })?
            .await?;
        if let Some(installation_lease) = installation_lease {
            this.update(&mut cx, |this, _| {
                this.remote_client_installation_leases
                    .insert(installation_lease.path.clone(), installation_lease);
            });
        }
        Ok(proto::AgentServerCommand {
            path: command.path.to_string_lossy().into_owned(),
            args: command.args,
            env: command
                .env
                .map(|env| env.into_iter().collect())
                .unwrap_or_default(),
            root_dir: envelope
                .payload
                .root_dir
                .unwrap_or_else(|| paths::home_dir().to_string_lossy().to_string()),
            login: None,
        })
    }

    async fn handle_external_agents_updated(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ExternalAgentsUpdated>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, cx| {
            let AgentServerStoreState::Remote {
                project_id,
                upstream_client,
                worktree_store,
            } = &this.state
            else {
                debug_panic!(
                    "handle_external_agents_updated should not be called for a non-remote project"
                );
                bail!("unexpected ExternalAgentsUpdated message")
            };

            let mut previous_entries = std::mem::take(&mut this.external_agents);
            let mut new_version_available_txs = HashMap::default();
            let mut loading_status_txs = HashMap::default();
            let mut metadata = HashMap::default();

            for (name, mut entry) in previous_entries.drain() {
                if let Some(tx) = entry.server.take_new_version_available_tx() {
                    new_version_available_txs.insert(name.clone(), tx);
                }
                if let Some(tx) = entry.server.take_loading_status_tx() {
                    loading_status_txs.insert(name.clone(), tx);
                }

                metadata.insert(name, (entry.icon, entry.display_name, entry.source));
            }

            this.external_agents = envelope
                .payload
                .names
                .into_iter()
                .map(|name| {
                    let agent_id = AgentId(name.into());
                    let (icon, display_name, source) = metadata
                        .remove(&agent_id)
                        .or_else(|| {
                            AgentRegistryStore::try_global(cx)
                                .and_then(|store| store.read(cx).agent(&agent_id))
                                .map(|s| {
                                    (
                                        s.icon_path().cloned(),
                                        Some(s.name().clone()),
                                        ExternalAgentSource::Registry,
                                    )
                                })
                        })
                        .unwrap_or((None, None, ExternalAgentSource::default()));
                    let agent = RemoteExternalAgentServer {
                        project_id: *project_id,
                        upstream_client: upstream_client.clone(),
                        worktree_store: worktree_store.clone(),
                        name: agent_id.clone(),
                        new_version_available_tx: new_version_available_txs.remove(&agent_id),
                        loading_status_tx: loading_status_txs.remove(&agent_id),
                    };
                    (
                        agent_id,
                        ExternalAgentEntry::new(
                            Box::new(agent) as Box<dyn ExternalAgentServer>,
                            source,
                            icon,
                            display_name,
                        ),
                    )
                })
                .collect();
            cx.emit(AgentServersUpdated);
            Ok(())
        })
    }

    async fn handle_loading_status_updated(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ExternalAgentLoadingStatusUpdated>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, _| {
            if let Some(entry) = this.external_agents.get_mut(&*envelope.payload.name)
                && let Some(mut tx) = entry.server.take_loading_status_tx()
            {
                tx.send(envelope.payload.status).ok();
                entry.server.set_loading_status_tx(tx);
            }
        });
        Ok(())
    }

    async fn handle_new_version_available(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::NewExternalAgentVersionAvailable>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, _| {
            this.notify_new_agent_version(
                &AgentId(envelope.payload.name.into()),
                envelope.payload.version,
            );
        });
        Ok(())
    }
}

struct RemoteExternalAgentServer {
    project_id: u64,
    upstream_client: Entity<RemoteClient>,
    worktree_store: Entity<WorktreeStore>,
    name: AgentId,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
    loading_status_tx: Option<watch::Sender<Option<String>>>,
}

impl ExternalAgentServer for RemoteExternalAgentServer {
    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.loading_status_tx.take()
    }

    fn set_loading_status_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.loading_status_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let project_id = self.project_id;
        let name = self.name.to_string();
        let upstream_client = self.upstream_client.downgrade();
        let worktree_store = self.worktree_store.clone();
        cx.spawn(async move |cx| {
            let root_dir = worktree_store.read_with(cx, |worktree_store, cx| {
                crate::Project::default_visible_worktree_paths(worktree_store, cx)
                    .into_iter()
                    .next()
                    .map(|path| path.display().to_string())
            });

            let mut response = upstream_client
                .update(cx, |upstream_client, _| {
                    upstream_client
                        .proto_client()
                        .request(proto::GetAgentServerCommand {
                            project_id,
                            name,
                            root_dir,
                        })
                })?
                .await?;
            response.args.extend(extra_args);
            response.env.extend(extra_env);

            Ok(ResolvedAgentServerCommand::without_installation_lease(
                AgentServerCommand {
                    path: response.path.into(),
                    args: response.args,
                    env: Some(response.env.into_iter().collect()),
                },
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RegistryArchiveKind {
    Archive(AssetKind),
    /// The archive URL points directly at an executable, per the ACP registry
    /// schema: "URL to download archive (.zip, .tar.gz, .tgz, .tar.bz2, .tbz2,
    /// or raw binary)".
    RawBinary {
        file_name: String,
    },
}

fn registry_archive_kind_for_url(archive_url: &str) -> Result<RegistryArchiveKind> {
    const UNSUPPORTED_SUFFIXES: &[&str] = &[
        // Installer formats explicitly rejected by the registry schema.
        ".dmg",
        ".pkg",
        ".deb",
        ".rpm",
        ".msi",
        ".appimage",
        // Archive formats we cannot extract; treating them as raw binaries
        // would produce a broken install.
        ".tar.xz",
        ".txz",
        ".tar",
        ".gz",
        ".bz2",
        ".xz",
        ".7z",
    ];

    let archive_path = Url::parse(archive_url)
        .ok()
        .map(|url| url.path().to_string())
        .unwrap_or_else(|| archive_url.to_string());
    let lowercase_path = archive_path.to_lowercase();

    if lowercase_path.ends_with(".zip") {
        Ok(RegistryArchiveKind::Archive(AssetKind::Zip))
    } else if lowercase_path.ends_with(".tar.gz") || lowercase_path.ends_with(".tgz") {
        Ok(RegistryArchiveKind::Archive(AssetKind::TarGz))
    } else if lowercase_path.ends_with(".tar.bz2") || lowercase_path.ends_with(".tbz2") {
        Ok(RegistryArchiveKind::Archive(AssetKind::TarBz2))
    } else if let Some(suffix) = UNSUPPORTED_SUFFIXES
        .iter()
        .find(|suffix| lowercase_path.ends_with(*suffix))
    {
        bail!("unsupported archive type {suffix} in URL: {archive_url}");
    } else {
        let file_name = raw_binary_file_name(&archive_path)
            .with_context(|| format!("determining binary file name from URL: {archive_url}"))?;
        Ok(RegistryArchiveKind::RawBinary { file_name })
    }
}

fn raw_binary_file_name(archive_path: &str) -> Result<String> {
    let last_segment = archive_path
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .context("URL has no file name")?;
    let file_name = percent_decode_str(last_segment)
        .decode_utf8()
        .context("file name is not valid UTF-8")?
        .into_owned();
    anyhow::ensure!(
        !file_name.is_empty()
            && file_name != "."
            && file_name != ".."
            && !file_name.contains(['/', '\\'])
            && !file_name.contains('\0'),
        "invalid binary file name: {file_name}"
    );
    Ok(file_name)
}

struct GithubReleaseArchive {
    repo_name_with_owner: String,
    tag: String,
    asset_name: String,
}

fn github_release_archive_from_url(archive_url: &str) -> Option<GithubReleaseArchive> {
    fn decode_path_segment(segment: &str) -> Option<String> {
        percent_decode_str(segment)
            .decode_utf8()
            .ok()
            .map(|segment| segment.into_owned())
    }

    let url = Url::parse(archive_url).ok()?;
    if url.scheme() != "https" || url.host_str()? != "github.com" {
        return None;
    }

    let segments = url.path_segments()?.collect::<Vec<_>>();
    if segments.len() < 6 || segments[2] != "releases" || segments[3] != "download" {
        return None;
    }

    Some(GithubReleaseArchive {
        repo_name_with_owner: format!("{}/{}", segments[0], segments[1]),
        tag: decode_path_segment(segments[4])?,
        asset_name: segments[5..]
            .iter()
            .map(|segment| decode_path_segment(segment))
            .collect::<Option<Vec<_>>>()?
            .join("/"),
    })
}

/// The checksum that GitHub published for a release archive, if it published one.
async fn github_release_asset_sha256(
    archive_url: &str,
    http_client: Arc<dyn HttpClient>,
) -> Option<String> {
    let github_archive = github_release_archive_from_url(archive_url)?;
    let release = github_releases::get_release_by_tag_name(
        &github_archive.repo_name_with_owner,
        &github_archive.tag,
        http_client,
    )
    .await
    .ok()?;
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == github_archive.asset_name)?;
    let digest = asset.digest.as_ref()?;
    Some(digest.trim_prefix("sha256:").to_string())
}

fn sanitize_path_component(input: &str) -> String {
    let sanitized = input
        .chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => character,
            _ => '-',
        })
        .collect::<String>();

    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

fn versioned_archive_cache_dir(
    base_dir: &Path,
    version: Option<&str>,
    archive_url: &str,
    sha256: Option<&str>,
) -> PathBuf {
    let version = version.unwrap_or_default();
    let sanitized_version = sanitize_path_component(version);

    let mut version_hasher = Sha256::new();
    version_hasher.update(version.as_bytes());
    let version_hash = format!("{:x}", version_hasher.finalize());

    let mut archive_hasher = Sha256::new();
    archive_hasher.update(archive_url.as_bytes());
    if let Some(sha256) = sha256 {
        archive_hasher.update(b"\0sha256:");
        archive_hasher.update(sha256.to_ascii_lowercase().as_bytes());
    }
    let archive_hash = format!("{:x}", archive_hasher.finalize());

    base_dir.join(format!(
        "v_{sanitized_version}_{}_{}",
        &version_hash[..16],
        &archive_hash[..16],
    ))
}

// The `v_` prefix here must stay in sync with `versioned_archive_cache_dir`,
// so we only ever remove directories that we created ourselves.
const VERSIONED_ARCHIVE_CACHE_DIR_PREFIX: &str = "v_";

const INSTALLATION_LEASES_LOCK_FILE_NAME: &str = "leases.lock";

const INSTALLATION_LEASE_FILE_SUFFIX: &str = ".lease";

const INSTALLATION_LOCK_FILE_NAME: &str = "install.lock";

// A stale version is renamed with this prefix before it is deleted, so that a version
// is never left half-deleted under a name that still looks installed.
const RETIRED_ARCHIVE_CACHE_DIR_PREFIX: &str = "retired_";

fn installation_lease_path(version_dir: &Path) -> Result<PathBuf> {
    let mut file_name = version_dir
        .file_name()
        .with_context(|| format!("{version_dir:?} has no directory name"))?
        .to_os_string();
    file_name.push(INSTALLATION_LEASE_FILE_SUFFIX);
    Ok(version_dir.with_file_name(file_name))
}

fn leased_version_dir(lease_path: &Path) -> Option<PathBuf> {
    let version_dir_name = lease_path
        .file_name()?
        .to_str()?
        .strip_suffix(INSTALLATION_LEASE_FILE_SUFFIX)?;
    Some(lease_path.with_file_name(version_dir_name))
}

fn retired_archive_cache_dir(version_dir: &Path) -> Result<PathBuf> {
    let mut file_name = std::ffi::OsString::from(RETIRED_ARCHIVE_CACHE_DIR_PREFIX);
    file_name.push(
        version_dir
            .file_name()
            .with_context(|| format!("{version_dir:?} has no directory name"))?,
    );
    Ok(version_dir.with_file_name(file_name))
}

/// Serializes taking and removing the leases in `base_dir` until the returned lock is
/// dropped, so that a lease file is never removed between being opened and locked.
async fn lock_installation_leases(fs: &dyn Fs, base_dir: &Path) -> Result<FileLock> {
    fs.lock_file(
        &base_dir.join(INSTALLATION_LEASES_LOCK_FILE_NAME),
        FileLockKind::Exclusive,
    )
    .await
}

#[derive(Default)]
struct StaleArchiveCacheEntries {
    /// Versions installed before the current one.
    version_dirs: Vec<PathBuf>,
    /// Lease files without a version. They are left by a failed installation, or by a
    /// Zed build that removes versions without taking leases.
    orphaned_lease_paths: Vec<PathBuf>,
    /// Versions that an interrupted cleanup retired but didn't finish deleting.
    retired_dirs: Vec<PathBuf>,
}

async fn remove_stale_versioned_archive_cache_dirs(
    fs: &dyn Fs,
    base_dir: &Path,
    current_version_dir: &Path,
) -> Result<()> {
    let stale = stale_archive_cache_entries(fs, base_dir, current_version_dir).await?;
    // These go first so that a version retired again doesn't collide with them.
    remove_retired_archive_cache_dirs(fs, stale.retired_dirs).await;
    remove_orphaned_installation_leases(fs, base_dir, stale.orphaned_lease_paths).await?;
    remove_unleased_archive_cache_dirs(fs, base_dir, stale.version_dirs).await
}

async fn remove_unleased_archive_cache_dirs(
    fs: &dyn Fs,
    base_dir: &Path,
    version_dirs: Vec<PathBuf>,
) -> Result<()> {
    if version_dirs.is_empty() {
        return Ok(());
    }

    let mut retired_dirs = Vec::new();
    {
        let _leases_lock = lock_installation_leases(fs, base_dir).await?;
        for version_dir in version_dirs {
            // A version that can't be retired must not keep the others on disk.
            if let Some(retired_dir) = retire_unleased_archive_cache_dir(fs, &version_dir)
                .await
                .log_err()
                .flatten()
            {
                retired_dirs.push(retired_dir);
            }
        }
    }
    // Launching an agent waits for the lock on the leases, and deleting a version can
    // take a while, so the versions are deleted only after the lock is released.
    remove_retired_archive_cache_dirs(fs, retired_dirs).await;
    Ok(())
}

/// Moves `version_dir` aside unless an agent is still running from it, and returns where
/// it was moved to. The installation leases must be locked.
async fn retire_unleased_archive_cache_dir(
    fs: &dyn Fs,
    version_dir: &Path,
) -> Result<Option<PathBuf>> {
    let lease_path = installation_lease_path(version_dir)?;
    let Some(_lease_lock) = fs
        .try_lock_file(&lease_path, FileLockKind::Exclusive)
        .await?
    else {
        log::info!("keeping {version_dir:?}: an agent is still running from it");
        return Ok(None);
    };

    let retired_dir = retired_archive_cache_dir(version_dir)?;
    fs.rename(version_dir, &retired_dir, RenameOptions::default())
        .await
        .with_context(|| format!("retiring stale archive cache directory {version_dir:?}"))?;
    // A lease file that stays behind is removed as an orphan by a later cleanup.
    fs.remove_file(&lease_path, RemoveOptions::default())
        .await
        .with_context(|| format!("removing {lease_path:?}"))
        .log_err();
    Ok(Some(retired_dir))
}

async fn remove_retired_archive_cache_dirs(fs: &dyn Fs, retired_dirs: Vec<PathBuf>) {
    for retired_dir in retired_dirs {
        fs.remove_dir(
            &retired_dir,
            RemoveOptions {
                recursive: true,
                ignore_if_not_exists: true,
            },
        )
        .await
        .with_context(|| format!("removing retired archive cache directory {retired_dir:?}"))
        .log_err();
    }
}

async fn remove_orphaned_installation_leases(
    fs: &dyn Fs,
    base_dir: &Path,
    lease_paths: Vec<PathBuf>,
) -> Result<()> {
    if lease_paths.is_empty() {
        return Ok(());
    }

    let _leases_lock = lock_installation_leases(fs, base_dir).await?;
    for lease_path in lease_paths {
        remove_orphaned_installation_lease(fs, &lease_path)
            .await
            .log_err();
    }
    Ok(())
}

/// The installation leases must be locked.
async fn remove_orphaned_installation_lease(fs: &dyn Fs, lease_path: &Path) -> Result<()> {
    let Some(_lease_lock) = fs
        .try_lock_file(lease_path, FileLockKind::Exclusive)
        .await?
    else {
        // The version is being installed.
        return Ok(());
    };
    // The version may have been installed since the lease files were listed.
    if let Some(version_dir) = leased_version_dir(lease_path)
        && fs.is_dir(&version_dir).await
    {
        return Ok(());
    }
    fs.remove_file(lease_path, RemoveOptions::default())
        .await
        .with_context(|| format!("removing {lease_path:?}"))
}

async fn stale_archive_cache_entries(
    fs: &dyn Fs,
    base_dir: &Path,
    current_version_dir: &Path,
) -> Result<StaleArchiveCacheEntries> {
    let mut stale = StaleArchiveCacheEntries::default();
    let Some(current_dir_name) = current_version_dir.file_name() else {
        return Ok(stale);
    };

    let current_mtime = fs
        .metadata(current_version_dir)
        .await
        .with_context(|| format!("reading metadata for {current_version_dir:?}"))?
        .with_context(|| format!("missing metadata for {current_version_dir:?}"))?
        .mtime;

    let mut entries = fs
        .read_dir(base_dir)
        .await
        .with_context(|| format!("reading archive cache directory {base_dir:?}"))?;

    while let Some(entry) = entries.next().await {
        let entry = entry.with_context(|| format!("reading entry in {base_dir:?}"))?;
        let Some(entry_name) = entry.file_name() else {
            continue;
        };
        if entry_name == current_dir_name {
            continue;
        }
        let entry_name = entry_name.to_string_lossy();
        let is_retired = entry_name.starts_with(RETIRED_ARCHIVE_CACHE_DIR_PREFIX);
        if !is_retired && !entry_name.starts_with(VERSIONED_ARCHIVE_CACHE_DIR_PREFIX) {
            continue;
        }

        let Some(entry_metadata) = fs.metadata(&entry).await.log_err().flatten() else {
            continue;
        };
        if is_retired {
            if entry_metadata.is_dir {
                stale.retired_dirs.push(entry);
            }
            continue;
        }
        if !entry_metadata.is_dir {
            if let Some(version_dir) = leased_version_dir(&entry)
                && !fs.is_dir(&version_dir).await
            {
                stale.orphaned_lease_paths.push(entry);
            }
            continue;
        }
        // Only remove directories that predate the current version's directory.
        // This avoids racing with a concurrent extraction of a different version
        // that finished after we cached the current version's mtime.
        if !current_mtime.bad_is_greater_than(entry_metadata.mtime) {
            continue;
        }

        stale.version_dirs.push(entry);
    }

    Ok(stale)
}

const ARCHIVE_LAUNCH_CONFIG_FILE_NAME: &str = ".zed-launch-config.json";

/// How to launch an installed version, which the registry stops describing once a newer
/// version is released.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
struct ArchiveLaunchConfig {
    version: String,
    cmd: String,
    args: Vec<String>,
    env: HashMap<String, String>,
}

impl ArchiveLaunchConfig {
    fn from_target(version: &str, target_config: &RegistryTargetConfig) -> Self {
        Self {
            version: version.to_owned(),
            cmd: target_config.cmd.clone(),
            args: target_config.args.clone(),
            env: target_config.env.clone(),
        }
    }
}

async fn read_archive_launch_config(
    fs: &dyn Fs,
    version_dir: &Path,
) -> Result<Option<ArchiveLaunchConfig>> {
    let path = version_dir.join(ARCHIVE_LAUNCH_CONFIG_FILE_NAME);
    if !fs.is_file(&path).await {
        return Ok(None);
    }
    let contents = fs.load(&path).await?;
    let launch_config =
        serde_json::from_str(&contents).with_context(|| format!("parsing {path:?}"))?;
    Ok(Some(launch_config))
}

async fn write_archive_launch_config(
    fs: &dyn Fs,
    version_dir: &Path,
    launch_config: &ArchiveLaunchConfig,
) -> Result<()> {
    if read_archive_launch_config(fs, version_dir)
        .await
        .log_err()
        .flatten()
        .as_ref()
        == Some(launch_config)
    {
        return Ok(());
    }
    fs.atomic_write(
        version_dir.join(ARCHIVE_LAUNCH_CONFIG_FILE_NAME),
        serde_json::to_string(launch_config)?,
    )
    .await
}

struct InstalledArchiveFallback {
    version_dir: PathBuf,
    launch_config: ArchiveLaunchConfig,
    installation_lease: Option<AgentInstallationLease>,
}

/// Finds the most recently installed version other than `latest_version_dir` that can
/// still be launched.
async fn installed_archive_fallback(
    fs: &dyn Fs,
    base_dir: &Path,
    latest_version_dir: &Path,
) -> Result<Option<InstalledArchiveFallback>> {
    let mut newest: Option<(MTime, PathBuf, ArchiveLaunchConfig)> = None;
    let mut entries = fs
        .read_dir(base_dir)
        .await
        .with_context(|| format!("reading archive cache directory {base_dir:?}"))?;
    while let Some(entry) = entries.next().await {
        let Some(entry) = entry.log_err() else {
            continue;
        };
        if entry == latest_version_dir
            || !entry.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(VERSIONED_ARCHIVE_CACHE_DIR_PREFIX)
            })
        {
            continue;
        }
        let Some(metadata) = fs.metadata(&entry).await.log_err().flatten() else {
            continue;
        };
        if !metadata.is_dir {
            continue;
        }
        let Some(launch_config) = read_archive_launch_config(fs, &entry)
            .await
            .log_err()
            .flatten()
        else {
            continue;
        };
        if newest
            .as_ref()
            .is_none_or(|(mtime, ..)| metadata.mtime.bad_is_greater_than(*mtime))
        {
            newest = Some((metadata.mtime, entry, launch_config));
        }
    }

    let Some((_, version_dir, launch_config)) = newest else {
        return Ok(None);
    };
    let installation_lease = AgentInstallationLease::acquire(fs, &version_dir)
        .await
        .log_err();
    if !fs.is_dir(&version_dir).await {
        return Ok(None);
    }
    Ok(Some(InstalledArchiveFallback {
        version_dir,
        launch_config,
        installation_lease,
    }))
}

struct LocalRegistryArchiveAgent {
    fs: Arc<dyn Fs>,
    http_client: Arc<dyn HttpClient>,
    managed_resources: Entity<ManagedResourceStore>,
    registry_id: Arc<str>,
    project_environment: Entity<ProjectEnvironment>,
    installation_dir: PathBuf,
    version: SharedString,
    targets: HashMap<String, RegistryTargetConfig>,
    env: HashMap<String, String>,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
    loading_status_tx: Option<watch::Sender<Option<String>>>,
    install_latest: bool,
}

impl ExternalAgentServer for LocalRegistryArchiveAgent {
    fn version(&self) -> Option<&SharedString> {
        Some(&self.version)
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn request_update(&mut self) {
        self.install_latest = true;
    }

    fn take_loading_status_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.loading_status_tx.take()
    }

    fn set_loading_status_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.loading_status_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let fs = self.fs.clone();
        let http_client = self.http_client.clone();
        let managed_resources = self.managed_resources.clone();
        let registry_id = self.registry_id.clone();
        let project_environment = self.project_environment.downgrade();
        let installation_dir = self.installation_dir.clone();
        let targets = self.targets.clone();
        let settings_env = self.env.clone();
        let version = self.version.clone();
        let loading_status_tx = self.loading_status_tx.take();
        let install_latest = std::mem::take(&mut self.install_latest);

        cx.spawn(async move |cx| {
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();

            let dir = installation_dir;
            fs.create_dir(&dir).await?;

            let platform_keys = crate::agent_registry_store::current_platform_keys().await;
            anyhow::ensure!(!platform_keys.is_empty(), "unsupported platform");
            let target_config = platform_keys
                .iter()
                .find_map(|platform_key| targets.get(*platform_key))
                .with_context(|| {
                    format!(
                        "no target specified for platform '{}'. Available platforms: {}",
                        platform_keys.join("' or '"),
                        targets.keys().join(", ")
                    )
                })?;

            let archive_url = &target_config.archive;
            let mut version_dir = versioned_archive_cache_dir(
                &dir,
                Some(version.as_ref()),
                archive_url,
                target_config.sha256.as_deref(),
            );

            // Taken before looking for the installation, so that a cleanup in another
            // process can't remove it between this check and the agent starting.
            let mut installation_lease = AgentInstallationLease::acquire(fs.as_ref(), &version_dir)
                .await
                // Not every file system supports locking. The agent still works without
                // a lease, and cleanup never removes a version it can't lock.
                .log_err();

            let mut launch_config = ArchiveLaunchConfig::from_target(&version, target_config);
            let fallback = if install_latest || fs.is_dir(&version_dir).await {
                None
            } else {
                installed_archive_fallback(fs.as_ref(), &dir, &version_dir)
                    .await
                    .log_err()
                    .flatten()
            };

            let launches_latest_version = fallback.is_none();
            let newer_version_available = fallback.is_some().then(|| version.to_string());
            if let Some(fallback) = fallback {
                log::info!(
                    "launching installed version {} instead of installing {}",
                    fallback.launch_config.version,
                    version
                );
                version_dir = fallback.version_dir;
                installation_lease = fallback.installation_lease;
                launch_config = fallback.launch_config;
            } else if !fs.is_dir(&version_dir).await {
                let mut loading_status_tx = loading_status_tx;
                if let Some(tx) = loading_status_tx.as_mut() {
                    tx.send(Some(format!("Installing {}…", version.as_ref())))
                        .ok();
                }

                // Installing replaces the version directory. If another connection or
                // Zed process installed this version at the same time, it would remove
                // the directory that the first agent is already running from.
                let _installation_lock = fs
                    .lock_file(
                        &dir.join(INSTALLATION_LOCK_FILE_NAME),
                        FileLockKind::Exclusive,
                    )
                    .await
                    .log_err();
                if !fs.is_dir(&version_dir).await {
                    let sha256 = match &target_config.sha256 {
                        Some(sha256) => Some(sha256.clone()),
                        None => github_release_asset_sha256(archive_url, http_client.clone()).await,
                    };

                    let executor = cx.background_executor();
                    match registry_archive_kind_for_url(archive_url)? {
                        RegistryArchiveKind::Archive(asset_kind) => {
                            github_releases::download_server_binary(
                                executor,
                                http_client.clone(),
                                archive_url,
                                sha256.as_deref(),
                                &version_dir,
                                asset_kind,
                            )
                            .await?;
                        }
                        RegistryArchiveKind::RawBinary { file_name } => {
                            github_releases::download_server_raw_binary(
                                executor,
                                http_client.clone(),
                                archive_url,
                                sha256.as_deref(),
                                &version_dir,
                                &file_name,
                            )
                            .await?;
                        }
                    }
                }
            }

            if launches_latest_version {
                write_archive_launch_config(fs.as_ref(), &version_dir, &launch_config)
                    .await
                    .log_err();
            }

            env.extend(launch_config.env);
            env.extend(extra_env);
            env.extend(settings_env);

            let cmd = &launch_config.cmd;

            let cmd_path = if cmd == "node" {
                ManagedResourceStore::execute::<node_runtime::Npm, _>(
                    &managed_resources,
                    "node".into(),
                    node_runtime::NodeBinaryPath,
                    managed_resources::ResourceExecutionBill {
                        root: managed_resources::ExecutionBillRoot::AgentServer {
                            name: registry_id.into(),
                        },
                        reasoning: vec!["Start the registry agent".into()],
                        source: Some(project_environment.entity_id()),
                    },
                    cx,
                )
                .await??
            } else {
                if cmd.contains("..") {
                    anyhow::bail!("command path cannot contain '..': {}", cmd);
                }

                if cmd.starts_with("./") || cmd.starts_with(".\\") {
                    let cmd_path = version_dir.join(&cmd[2..]);
                    anyhow::ensure!(
                        fs.is_file(&cmd_path).await,
                        "Missing command {} after extraction",
                        cmd_path.to_string_lossy()
                    );
                    cmd_path
                } else {
                    anyhow::bail!("command must be relative (start with './'): {}", cmd);
                }
            };

            cx.background_spawn({
                let fs = fs.clone();
                let dir = dir.clone();
                let version_dir = version_dir.clone();
                async move {
                    remove_stale_versioned_archive_cache_dirs(fs.as_ref(), &dir, &version_dir)
                        .await
                        .log_err();
                }
            })
            .detach();

            let mut args = launch_config.args;
            args.extend(extra_args);

            let command = AgentServerCommand {
                path: cmd_path,
                args,
                env: Some(env),
            };

            Ok(ResolvedAgentServerCommand {
                command,
                installation_lease,
                newer_version_available,
            })
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

struct LocalRegistryNpxAgent {
    fs: Arc<dyn Fs>,
    managed_resources: Entity<ManagedResourceStore>,
    project_environment: Entity<ProjectEnvironment>,
    registry_id: Arc<str>,
    version: SharedString,
    package: SharedString,
    args: Vec<String>,
    distribution_env: HashMap<String, String>,
    settings_env: HashMap<String, String>,
    new_version_available_tx: Option<watch::Sender<Option<String>>>,
}

impl ExternalAgentServer for LocalRegistryNpxAgent {
    fn version(&self) -> Option<&SharedString> {
        Some(&self.version)
    }

    fn take_new_version_available_tx(&mut self) -> Option<watch::Sender<Option<String>>> {
        self.new_version_available_tx.take()
    }

    fn set_new_version_available_tx(&mut self, tx: watch::Sender<Option<String>>) {
        self.new_version_available_tx = Some(tx);
    }

    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let fs = self.fs.clone();
        let managed_resources = self.managed_resources.clone();
        let project_environment = self.project_environment.downgrade();
        let registry_id = self.registry_id.clone();
        let package = self.package.clone();
        let args = self.args.clone();
        let distribution_env = self.distribution_env.clone();
        let settings_env = self.settings_env.clone();

        cx.spawn(async move |cx| {
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();

            let install_dir = paths::external_agents_dir()
                .join("registry")
                .join("npx")
                .join(sanitize_path_component(&registry_id));

            // Every project and connection calls this, and concurrent `npm install`s in the same
            // directory can leave packages half-extracted (e.g. without a package.json).
            let install_lock = npx_install_lock(&install_dir);
            let _install_guard = install_lock.lock().await;

            fs.create_dir(&install_dir).await?;

            let (package_name, package_spec) = bounded_npm_package_spec(&package);
            let node_modules_dir = install_dir.join("node_modules");
            let bill = managed_resources::ResourceExecutionBill {
                root: managed_resources::ExecutionBillRoot::AgentServer {
                    name: registry_id.into(),
                },
                reasoning: vec!["Set up the registry agent".into()],
                source: Some(project_environment.entity_id()),
            };
            let (cached_executable, repair) =
                match cached_npx_executable(fs.as_ref(), &node_modules_dir, &package).await {
                    Ok(executable) => (executable, false),
                    Err(error) => {
                        log::warn!("Unusable cached npm agent {package_name}: {error:#}");
                        (None, true)
                    }
                };
            let executable = if let Some(executable) = cached_executable {
                executable
            } else {
                ManagedResourceStore::execute::<node_runtime::Npm, _>(
                    &managed_resources,
                    "node".into(),
                    InstallNpxPackage {
                        fs: fs.clone(),
                        command: node_runtime::RunNpmSubcommand {
                            directory: Some(install_dir.clone()),
                            subcommand: "install".into(),
                            args: vec![package_spec, "--save-exact".into()],
                        },
                        node_modules_dir: node_modules_dir.clone(),
                        repair,
                    },
                    bill.clone(),
                    cx,
                )
                .await??;
                npx_package_executable(fs.as_ref(), &node_modules_dir, package_name).await?
            };

            let node_binary = ManagedResourceStore::execute::<node_runtime::Npm, _>(
                &managed_resources,
                "node".into(),
                node_runtime::NodeBinaryPath,
                bill,
                cx,
            )
            .await??;
            env.extend(node_runtime::npm_command_env(&node_binary));
            env.extend(distribution_env);
            env.extend(extra_env);
            env.extend(settings_env);

            let mut command_args = vec![executable.to_string_lossy().into_owned()];
            command_args.extend(args);
            command_args.extend(extra_args);

            let command = AgentServerCommand {
                path: node_binary,
                args: command_args,
                env: Some(env),
            };

            Ok(ResolvedAgentServerCommand::without_installation_lease(
                command,
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

static NPX_INSTALL_LOCKS: LazyLock<
    parking_lot::Mutex<HashMap<PathBuf, Arc<async_lock::Mutex<()>>>>,
> = LazyLock::new(Default::default);

fn npx_install_lock(install_dir: &Path) -> Arc<async_lock::Mutex<()>> {
    NPX_INSTALL_LOCKS
        .lock()
        .entry(install_dir.to_path_buf())
        .or_default()
        .clone()
}

struct InstallNpxPackage {
    fs: Arc<dyn Fs>,
    command: node_runtime::RunNpmSubcommand,
    node_modules_dir: PathBuf,
    repair: bool,
}

impl ManagedResourceCommand<node_runtime::Npm> for InstallNpxPackage {
    type Output = Result<()>;

    fn command_kind(&self) -> node_runtime::NpmCommandKind {
        self.command.command_kind()
    }

    fn permission_command(&self) -> managed_resources::ResourceCommand {
        self.command.permission_command()
    }

    async fn run(
        self,
        resource: &node_runtime::Npm,
        executor: &gpui::BackgroundExecutor,
    ) -> Self::Output {
        // npm may trust its hidden lockfile instead of repairing missing files. Clear the
        // unusable installation only after Install is approved, not while checking the cache.
        if self.repair {
            self.fs
                .remove_dir(
                    &self.node_modules_dir,
                    RemoveOptions {
                        recursive: true,
                        ignore_if_not_exists: true,
                    },
                )
                .await
                .with_context(|| format!("removing {:?}", self.node_modules_dir))?;
        }
        self.command.run(resource, executor).await?;
        Ok(())
    }
}

async fn cached_npx_executable(
    fs: &dyn Fs,
    node_modules_dir: &Path,
    package_spec: &str,
) -> Result<Option<PathBuf>> {
    let (package_name, _) = bounded_npm_package_spec(package_spec);
    let installed =
        node_runtime::read_package_installed_version(node_modules_dir.to_path_buf(), package_name)
            .await?
            .context("npm agent is not installed")?;
    let executable = npx_package_executable(fs, node_modules_dir, package_name).await?;

    // Registry pins are installed as version ceilings by bounded_npm_package_spec.
    // Tags and other npm specs cannot be compared using Rust's semver range syntax.
    let Some((_, version)) = package_spec.rsplit_once('@') else {
        return Ok(None);
    };
    let Ok(version) = Version::parse(version) else {
        return Ok(None);
    };
    let requirement = semver::VersionReq::parse(&format!("<={version}"))?;
    Ok(requirement.matches(&installed).then_some(executable))
}

async fn npx_package_executable(
    fs: &dyn Fs,
    node_modules_dir: &Path,
    package_name: &str,
) -> Result<PathBuf> {
    if let Some(incomplete) = find_incomplete_npm_package(fs, node_modules_dir).await? {
        bail!("npm package at {incomplete:?} is missing its package.json");
    }
    let executable =
        node_runtime::read_package_executable(node_modules_dir.to_path_buf(), package_name).await?;
    anyhow::ensure!(
        fs.is_file(&executable).await,
        "missing npm executable {executable:?}"
    );
    Ok(executable)
}

/// Returns the first top-level package directory in `node_modules` that has no package.json.
///
/// Node resolves such a package to `index.js`, so the agent fails to start with
/// `ERR_MODULE_NOT_FOUND`. `npm install` doesn't repair this on its own when it trusts its
/// hidden lockfile (`node_modules/.package-lock.json`) over the package folders.
async fn find_incomplete_npm_package(
    fs: &dyn Fs,
    node_modules_dir: &Path,
) -> Result<Option<PathBuf>> {
    let mut package_dirs = Vec::new();
    for entry in npm_package_dir_entries(fs, node_modules_dir).await? {
        let is_scope = entry
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('@'));
        if is_scope {
            package_dirs.extend(npm_package_dir_entries(fs, &entry).await?);
        } else {
            package_dirs.push(entry);
        }
    }

    for package_dir in package_dirs {
        if !fs.is_file(&package_dir.join("package.json")).await {
            return Ok(Some(package_dir));
        }
    }
    Ok(None)
}

async fn npm_package_dir_entries(fs: &dyn Fs, dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs
        .read_dir(dir)
        .await
        .with_context(|| format!("reading {dir:?}"))?;
    let mut package_dirs = Vec::new();
    while let Some(entry) = entries.next().await {
        let entry = entry.with_context(|| format!("reading entry in {dir:?}"))?;
        // npm keeps metadata and in-progress extractions in dot-prefixed entries.
        let is_hidden = entry
            .file_name()
            .is_none_or(|name| name.to_string_lossy().starts_with('.'));
        if !is_hidden && fs.is_dir(&entry).await {
            package_dirs.push(entry);
        }
    }
    Ok(package_dirs)
}

/// People are using min-release-age more frequently. Which means a fresh registry will likely have
/// new package versions than the user can install.
/// We set the version to now be a ceiling and not an exact pin instead. This allows npm to resolve
/// the latest version it can find that satisfies the constraint. This does have a few downsides:
/// - A healthy cached version that satisfies the constraint is reused without checking for updates.
/// - The registry args/env may not be valid for the resolved version.
///
/// This is a best-effort attempt to install a version that works without overriding the user's
/// security settings, as the args don't change often. The registry will need to support this better
/// at some point, but until then, this is a best-effort workaround that hopefully solves the issue
/// for most users.
///
/// We use npm's hyphen-range syntax (`0.0.0 - <version>`, equivalent to `<=<version>`) instead of
/// the more compact `<=<version>` form because on Windows, `npm` is `npm.cmd` (a batch file run by
/// cmd.exe), and the quotes our shell builder emits are PowerShell string-literal syntax that PS
/// strips during parsing. PS only re-adds CRT-style transport quotes around native command args
/// containing whitespace, so `package@<=0.25.3` reaches cmd.exe bare and the unquoted `<` is
/// interpreted as input redirection. See zed-industries/zed#55921.
fn bounded_npm_package_spec(package_spec: &str) -> (&str, String) {
    let Some((package_name, version)) = package_spec.rsplit_once('@') else {
        return (package_spec, package_spec.to_string());
    };
    if package_name.is_empty() {
        return (package_spec, package_spec.to_string());
    }
    if Version::parse(version).is_err() {
        return (package_name, package_spec.to_string());
    }

    (package_name, format!("{package_name}@0.0.0 - {version}"))
}

struct LocalCustomAgent {
    project_environment: Entity<ProjectEnvironment>,
    command: AgentServerCommand,
}

impl ExternalAgentServer for LocalCustomAgent {
    fn get_command(
        &mut self,
        extra_args: Vec<String>,
        extra_env: HashMap<String, String>,
        cx: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let mut command = self.command.clone();
        let project_environment = self.project_environment.downgrade();
        cx.spawn(async move |cx| {
            let mut env = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.default_environment(cx)
                })?
                .await
                .unwrap_or_default();
            env.extend(command.env.unwrap_or_default());
            env.extend(extra_env);
            command.env = Some(env);
            command.args.extend(extra_args);
            Ok(ResolvedAgentServerCommand::without_installation_lease(
                command,
            ))
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Default, Clone, JsonSchema, Debug, PartialEq, RegisterSetting)]
pub struct AllAgentServersSettings(pub HashMap<String, CustomAgentServerSettings>);

impl std::ops::Deref for AllAgentServersSettings {
    type Target = HashMap<String, CustomAgentServerSettings>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for AllAgentServersSettings {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl AllAgentServersSettings {
    pub fn has_registry_agents(&self) -> bool {
        self.values()
            .any(|s| matches!(s, CustomAgentServerSettings::Registry { .. }))
    }
}

#[derive(Clone, JsonSchema, Debug, PartialEq)]
pub enum CustomAgentServerSettings {
    Custom {
        command: AgentServerCommand,
        /// The default mode to use for this agent.
        ///
        /// Note: Not only all agents support modes.
        ///
        /// Default: None
        default_mode: Option<String>,
        /// Default values for session config options.
        ///
        /// This is a map from config option ID to the default value for that option.
        ///
        /// Default: {}
        default_config_options: HashMap<String, AgentConfigOptionValue>,
        /// Favorited values for session config options.
        ///
        /// This is a map from config option ID to a list of favorited value IDs.
        ///
        /// Default: {}
        favorite_config_option_values: HashMap<String, Vec<String>>,
    },
    Registry {
        /// Additional environment variables to pass to the agent.
        ///
        /// Default: {}
        env: HashMap<String, String>,
        /// The default mode to use for this agent.
        ///
        /// Note: Not only all agents support modes.
        ///
        /// Default: None
        default_mode: Option<String>,
        /// Default values for session config options.
        ///
        /// This is a map from config option ID to the default value for that option.
        ///
        /// Default: {}
        default_config_options: HashMap<String, AgentConfigOptionValue>,
        /// Favorited values for session config options.
        ///
        /// This is a map from config option ID to a list of favorited value IDs.
        ///
        /// Default: {}
        favorite_config_option_values: HashMap<String, Vec<String>>,
    },
}

impl CustomAgentServerSettings {
    pub fn command(&self) -> Option<&AgentServerCommand> {
        match self {
            CustomAgentServerSettings::Custom { command, .. } => Some(command),
            CustomAgentServerSettings::Registry { .. } => None,
        }
    }

    pub fn default_mode(&self) -> Option<&str> {
        match self {
            CustomAgentServerSettings::Custom { default_mode, .. }
            | CustomAgentServerSettings::Registry { default_mode, .. } => default_mode.as_deref(),
        }
    }

    pub fn default_config_option(&self, config_id: &str) -> Option<&AgentConfigOptionValue> {
        self.default_config_options().get(config_id)
    }

    pub fn default_config_options(&self) -> &HashMap<String, AgentConfigOptionValue> {
        match self {
            CustomAgentServerSettings::Custom {
                default_config_options,
                ..
            }
            | CustomAgentServerSettings::Registry {
                default_config_options,
                ..
            } => default_config_options,
        }
    }

    pub fn favorite_config_option_values(&self, config_id: &str) -> Option<&[String]> {
        match self {
            CustomAgentServerSettings::Custom {
                favorite_config_option_values,
                ..
            }
            | CustomAgentServerSettings::Registry {
                favorite_config_option_values,
                ..
            } => favorite_config_option_values
                .get(config_id)
                .map(|v| v.as_slice()),
        }
    }
}

impl From<settings::CustomAgentServerSettings> for CustomAgentServerSettings {
    fn from(value: settings::CustomAgentServerSettings) -> Self {
        match value {
            settings::CustomAgentServerSettings::Custom {
                path,
                args,
                env,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            } => CustomAgentServerSettings::Custom {
                command: AgentServerCommand {
                    path: PathBuf::from(shellexpand::tilde(&path.to_string_lossy()).as_ref()),
                    args,
                    env: Some(env),
                },
                default_mode,
                default_config_options,
                favorite_config_option_values,
            },
            settings::CustomAgentServerSettings::Registry {
                env,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            } => CustomAgentServerSettings::Registry {
                env,
                default_mode,
                default_config_options,
                favorite_config_option_values,
            },
        }
    }
}

impl settings::Settings for AllAgentServersSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let agent_settings = content.agent_servers.clone().unwrap();
        Self(
            agent_settings
                .0
                .into_iter()
                .map(|(k, v)| {
                    (
                        EXTENSION_TO_REGISTRY_IDS
                            .get(&k.as_str())
                            .map(|v| v.to_string())
                            .unwrap_or(k),
                        v.into(),
                    )
                })
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_registry_store::{
        AgentRegistryStore, RegistryAgent, RegistryAgentMetadata, RegistryNpxAgent,
    };
    use crate::worktree_store::{WorktreeIdCounter, WorktreeStore};
    use gpui::TestAppContext;
    #[cfg(feature = "test-support")]
    use http_client::{AsyncBody, FakeHttpClient, Response};
    use settings::Settings as _;

    #[cfg(feature = "test-support")]
    const TEST_ARCHIVE_URL: &str = "https://example.test/agent";

    #[cfg(feature = "test-support")]
    fn static_http_client(body: Vec<u8>) -> Arc<dyn HttpClient> {
        FakeHttpClient::create(move |_| {
            let body = body.clone();
            async move {
                Ok(Response::builder()
                    .status(200)
                    .body(AsyncBody::from(body))?)
            }
        })
    }

    #[cfg(feature = "test-support")]
    fn make_registry_archive_agent(
        cx: &mut TestAppContext,
        installation_dir: PathBuf,
        http_client: Arc<dyn HttpClient>,
        sha256: Option<String>,
    ) -> LocalRegistryArchiveAgent {
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let target = RegistryTargetConfig {
            archive: TEST_ARCHIVE_URL.to_string(),
            cmd: "./agent".to_string(),
            args: Vec::new(),
            sha256,
            env: HashMap::default(),
        };
        let targets = [
            "darwin-aarch64",
            "darwin-x86_64",
            "linux-aarch64",
            "linux-x86_64",
            "windows-aarch64",
            "windows-x86_64",
        ]
        .into_iter()
        .map(|platform| (platform.to_string(), target.clone()))
        .collect();

        cx.update(|cx| {
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                crate::ProjectEnvironment::new(None, worktree_store.downgrade(), None, false, cx)
            });

            LocalRegistryArchiveAgent {
                fs,
                http_client,
                managed_resources: cx.new(|_| ManagedResourceStore::default()),
                registry_id: "test-agent".into(),
                project_environment,
                installation_dir,
                version: "1.0.0".into(),
                targets,
                env: HashMap::default(),
                new_version_available_tx: None,
                loading_status_tx: None,
                install_latest: false,
            }
        })
    }

    fn make_npx_agent(id: &str, version: &str) -> RegistryAgent {
        let id = SharedString::from(id.to_string());
        RegistryAgent::Npx(RegistryNpxAgent {
            metadata: RegistryAgentMetadata {
                id: AgentId::new(id.clone()),
                name: id.clone(),
                description: SharedString::from(""),
                version: SharedString::from(version.to_string()),
                repository: None,
                website: None,
                license_url: None,
                icon_path: None,
            },
            package: id,
            args: Vec::new(),
            env: HashMap::default(),
        })
    }

    fn init_test_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn init_registry(
        cx: &mut TestAppContext,
        agents: Vec<RegistryAgent>,
    ) -> gpui::Entity<AgentRegistryStore> {
        cx.update(|cx| AgentRegistryStore::init_test_global(cx, agents))
    }

    fn set_registry_settings(cx: &mut TestAppContext, agent_names: &[&str]) {
        cx.update(|cx| {
            AllAgentServersSettings::override_global(
                AllAgentServersSettings(
                    agent_names
                        .iter()
                        .map(|name| {
                            (
                                name.to_string(),
                                settings::CustomAgentServerSettings::Registry {
                                    env: HashMap::default(),
                                    default_mode: None,
                                    default_config_options: HashMap::default(),
                                    favorite_config_option_values: HashMap::default(),
                                }
                                .into(),
                            )
                        })
                        .collect(),
                ),
                cx,
            );
        });
    }

    fn create_agent_server_store(cx: &mut TestAppContext) -> gpui::Entity<AgentServerStore> {
        cx.update(|cx| {
            let fs: Arc<dyn Fs> = fs::FakeFs::new(cx.background_executor().clone());
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                crate::ProjectEnvironment::new(None, worktree_store.downgrade(), None, false, cx)
            });
            let http_client = http_client::FakeHttpClient::with_404_response();

            cx.new(|cx| {
                AgentServerStore::local(
                    cx.new(|_| ManagedResourceStore::default()),
                    fs,
                    project_environment,
                    http_client,
                    cx,
                )
            })
        })
    }

    #[test]
    fn builds_bounded_npm_package_specs() {
        assert_eq!(
            bounded_npm_package_spec("agent-package@1.2.3"),
            ("agent-package", "agent-package@0.0.0 - 1.2.3".to_string())
        );
        assert_eq!(
            bounded_npm_package_spec("@scope/agent-package@1.2.3-beta.1"),
            (
                "@scope/agent-package",
                "@scope/agent-package@0.0.0 - 1.2.3-beta.1".to_string()
            )
        );
        assert_eq!(
            bounded_npm_package_spec("@scope/agent-package"),
            ("@scope/agent-package", "@scope/agent-package".to_string())
        );
        assert_eq!(
            bounded_npm_package_spec("agent-package@latest"),
            ("agent-package", "agent-package@latest".to_string())
        );
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn registry_npx_reuses_healthy_installations(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;
        use managed_resources::{
            ResourceAccessError, ResourcePermission, ResourcePermissionRequest,
        };
        use node_runtime::NpmCommandKind;
        use std::{
            cell::{Cell, RefCell},
            os::unix::fs::PermissionsExt,
            rc::Rc,
        };

        // Node's scratch directory uses a process-global data path.
        cx.executor().allow_parking();
        if std::env::var_os("ZED_REGISTRY_NPX_TEST_CHILD").is_none() {
            let output = smol::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "agent_server_store::tests::registry_npx_reuses_healthy_installations",
                    "--nocapture",
                ])
                .env("ZED_REGISTRY_NPX_TEST_CHILD", "1")
                .env("ITERATIONS", "1")
                .output()
                .await
                .expect("isolated test");
            assert!(output.status.success(), "{output:?}");
            return;
        }

        let directory = tempfile::tempdir().expect("test directory");
        paths::set_custom_data_dir(&directory.path().join("data").to_string_lossy());
        let node = directory.path().join("node");
        let npm = directory.path().join("npm");
        std::fs::write(&node, "#!/bin/sh\necho v22.0.0\n").expect("node fixture");
        std::fs::write(&npm, r#"#!/bin/sh
set -eu
if test -f preserve-tree; then
    test -f node_modules/sentinel
else
    test ! -e node_modules
fi
printf '%s\n' "$@" >> "$0.args"
mkdir -p node_modules/@scope/agent/bin
printf '%s' '{"version":"1.2.3","bin":{"agent":"bin/agent.js"}}' > node_modules/@scope/agent/package.json
printf '%s' 'repaired agent' > node_modules/@scope/agent/bin/agent.js
"#).expect("npm fixture");
        for binary in [&node, &npm] {
            std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755))
                .expect("executable fixture");
        }
        init_test_settings(cx);
        cx.update(|cx| {
            cx.set_http_client(Arc::new(http_client::BlockedHttpClient));
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.node = Some(settings::NodeBinarySettings {
                        path: Some(node.to_string_lossy().into_owned()),
                        npm_path: Some(npm.to_string_lossy().into_owned()),
                        ..Default::default()
                    });
                });
            });
        });
        let install_allowed = Rc::new(Cell::new(false));
        let binary_allowed = Rc::new(Cell::new(true));
        let requested = Rc::new(RefCell::new(Vec::new()));
        let store = cx.new(|_| {
            let install_allowed = install_allowed.clone();
            let binary_allowed = binary_allowed.clone();
            let requested = requested.clone();
            ManagedResourceStore::new(Default::default(), move |request, _| {
                let ResourcePermissionRequest::ExecuteCommand { command, .. } = request else {
                    panic!("configured Node must not need management");
                };
                let kind = command.kind();
                requested.borrow_mut().push(kind);
                let allowed = match kind {
                    NpmCommandKind::BinaryPath => binary_allowed.get(),
                    NpmCommandKind::Install => install_allowed.get(),
                    _ => panic!("unexpected npm operation: {kind:?}"),
                };
                Task::ready(if allowed {
                    ResourcePermission::Allowed
                } else {
                    ResourcePermission::Denied
                })
            })
        });
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let mut agent = cx.update(|cx| {
            let worktree_store =
                cx.new(|cx| WorktreeStore::local(false, fs.clone(), WorktreeIdCounter::get(cx)));
            let project_environment = cx.new(|cx| {
                ProjectEnvironment::new(
                    Some(HashMap::default()),
                    worktree_store.downgrade(),
                    None,
                    false,
                    cx,
                )
            });
            LocalRegistryNpxAgent {
                fs,
                managed_resources: store,
                project_environment,
                registry_id: "test-agent".into(),
                version: "1.2.3".into(),
                package: "@scope/agent@1.2.3".into(),
                args: vec!["--stdio".into()],
                distribution_env: HashMap::from_iter([(
                    "PRECEDENCE".into(),
                    "distribution".into(),
                )]),
                settings_env: HashMap::from_iter([("PRECEDENCE".into(), "settings".into())]),
                new_version_available_tx: None,
            }
        });
        let install_dir = paths::external_agents_dir().join("registry/npx/test-agent");
        let node_modules = install_dir.join("node_modules");
        let package_dir = node_modules.join("@scope/agent");
        let executable = package_dir.join("bin/agent.js");
        std::fs::create_dir_all(executable.parent().expect("bin directory"))
            .expect("package directory");
        std::fs::write(&executable, "cached agent").expect("cached executable");
        for (version, ceiling) in [
            ("1.2.3", "1.2.3"),
            ("1.0.0", "1.2.3"),
            ("1.2.3-beta.1", "1.2.3-beta.2"),
        ] {
            agent.package = format!("@scope/agent@{ceiling}").into();
            std::fs::write(
                package_dir.join("package.json"),
                format!(r#"{{"version":"{version}","bin":{{"agent":"bin/agent.js"}}}}"#),
            )
            .expect("cached manifest");
            let command = agent
                .get_command(
                    vec!["--extra".into()],
                    HashMap::from_iter([("PRECEDENCE".into(), "extra".into())]),
                    &mut cx.to_async(),
                )
                .await
                .expect("healthy cached launch")
                .command;
            assert_eq!(command.path, node);
            assert_eq!(
                command.args,
                [
                    executable.to_string_lossy().into_owned(),
                    "--stdio".into(),
                    "--extra".into()
                ]
            );
            assert_eq!(
                command
                    .env
                    .as_ref()
                    .and_then(|env| env.get("PRECEDENCE"))
                    .map(String::as_str),
                Some("settings")
            );
            assert_eq!(
                std::fs::read_to_string(&executable).expect("cached executable"),
                "cached agent"
            );
        }
        assert_eq!(*requested.borrow(), [NpmCommandKind::BinaryPath; 3]);
        assert!(!npm.with_extension("args").exists());
        binary_allowed.set(false);
        let error = agent
            .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
            .await
            .expect_err("BinaryPath denied");
        assert!(matches!(
            error.downcast_ref::<ResourceAccessError>(),
            Some(ResourceAccessError::CommandDenied(_))
        ));
        binary_allowed.set(true);
        agent.package = "@scope/agent@1.2.3".into();

        for problem in [
            "missing",
            "newer-version",
            "prerelease",
            "manifest",
            "bin",
            "executable",
            "dependency",
            "tag",
            "range",
            "unversioned",
        ] {
            requested.borrow_mut().clear();
            install_allowed.set(false);
            let preserve_tree = matches!(
                problem,
                "newer-version" | "prerelease" | "tag" | "range" | "unversioned"
            );
            let preserve_marker = install_dir.join("preserve-tree");
            if preserve_tree {
                std::fs::write(&preserve_marker, "").expect("preserve healthy installation");
            } else if preserve_marker.exists() {
                std::fs::remove_file(&preserve_marker).expect("repair broken installation");
            }
            std::fs::write(
                package_dir.join("package.json"),
                r#"{"version":"1.2.3","bin":{"agent":"bin/agent.js"}}"#,
            )
            .expect("cached manifest");
            match problem {
                "missing" => std::fs::remove_dir_all(&package_dir).expect("remove package"),
                "newer-version" | "prerelease" => {
                    let version = if problem == "newer-version" {
                        "1.3.0"
                    } else {
                        "1.2.3-beta.1"
                    };
                    std::fs::write(
                        package_dir.join("package.json"),
                        format!(r#"{{"version":"{version}","bin":"bin/agent.js"}}"#),
                    )
                    .expect("mismatched manifest");
                }
                "manifest" => std::fs::write(package_dir.join("package.json"), "invalid json")
                    .expect("broken manifest"),
                "bin" => std::fs::write(package_dir.join("package.json"), r#"{"version":"1.2.3"}"#)
                    .expect("missing bin"),
                "executable" => std::fs::remove_file(&executable).expect("remove executable"),
                "dependency" => std::fs::create_dir_all(node_modules.join("@dependency/broken"))
                    .expect("incomplete dependency"),
                "tag" => agent.package = "@scope/agent@latest".into(),
                "range" => agent.package = "@scope/agent@^1.2.0".into(),
                "unversioned" => agent.package = "@scope/agent".into(),
                _ => unreachable!(),
            }
            let sentinel = node_modules.join("sentinel");
            std::fs::write(&sentinel, "preserve until approved").expect("sentinel");
            let error = agent
                .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
                .await
                .expect_err(problem);
            assert!(
                matches!(
                    error.downcast_ref::<ResourceAccessError>(),
                    Some(ResourceAccessError::CommandDenied(_))
                ),
                "{problem}: {error:#}"
            );
            assert_eq!(*requested.borrow(), [NpmCommandKind::Install], "{problem}");
            assert_eq!(
                std::fs::read_to_string(&sentinel).expect("denial must preserve cache"),
                "preserve until approved"
            );

            install_allowed.set(true);
            let command = agent
                .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
                .await
                .expect(problem)
                .command;
            assert_eq!(command.path, node);
            assert_eq!(
                command.args.first(),
                Some(&executable.to_string_lossy().into_owned())
            );
            assert_eq!(
                std::fs::read_to_string(&executable).expect("installed executable"),
                "repaired agent"
            );
            assert_eq!(sentinel.exists(), preserve_tree, "{problem}");
            assert_eq!(
                *requested.borrow(),
                [
                    NpmCommandKind::Install,
                    NpmCommandKind::Install,
                    NpmCommandKind::BinaryPath
                ]
            );

            agent.package = "@scope/agent@1.2.3".into();
            install_allowed.set(false);
            requested.borrow_mut().clear();
            let installed_args = std::fs::read(npm.with_extension("args")).expect("npm ran");
            agent
                .get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
                .await
                .expect("repaired cache reused");
            assert_eq!(*requested.borrow(), [NpmCommandKind::BinaryPath]);
            assert_eq!(
                std::fs::read(npm.with_extension("args")).expect("npm args"),
                installed_args
            );
        }
    }

    #[test]
    fn detects_supported_archive_suffixes() {
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.zip"),
            Ok(RegistryArchiveKind::Archive(AssetKind::Zip))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.zip?download=1"),
            Ok(RegistryArchiveKind::Archive(AssetKind::Zip))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tar.gz"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarGz))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tar.gz?download=1#latest"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarGz))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tgz"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarGz))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tgz#download"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarGz))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tar.bz2"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarBz2))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tar.bz2?download=1"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarBz2))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tbz2"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarBz2))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.tbz2#download"),
            Ok(RegistryArchiveKind::Archive(AssetKind::TarBz2))
        ));
        assert!(matches!(
            registry_archive_kind_for_url("https://example.com/agent.ZIP"),
            Ok(RegistryArchiveKind::Archive(AssetKind::Zip))
        ));
    }

    #[test]
    fn detects_raw_binary_archive_urls() {
        assert_eq!(
            registry_archive_kind_for_url("https://x.ai/cli/grok-0.2.20-macos-aarch64").unwrap(),
            RegistryArchiveKind::RawBinary {
                file_name: "grok-0.2.20-macos-aarch64".to_string()
            },
        );
        assert_eq!(
            registry_archive_kind_for_url("https://x.ai/cli/grok-0.2.20-windows-x86_64.exe")
                .unwrap(),
            RegistryArchiveKind::RawBinary {
                file_name: "grok-0.2.20-windows-x86_64.exe".to_string()
            },
        );
        assert_eq!(
            registry_archive_kind_for_url("https://example.com/agent-binary?download=1#latest")
                .unwrap(),
            RegistryArchiveKind::RawBinary {
                file_name: "agent-binary".to_string()
            },
        );
        assert_eq!(
            registry_archive_kind_for_url("https://example.com/agent%20binary").unwrap(),
            RegistryArchiveKind::RawBinary {
                file_name: "agent binary".to_string()
            },
        );
        // No file name to install the binary as.
        assert!(registry_archive_kind_for_url("https://example.com/").is_err());
        // Percent-decoding must not allow path traversal in the file name.
        assert!(registry_archive_kind_for_url("https://example.com/a%2F..%2Fevil").is_err());
        assert!(registry_archive_kind_for_url("https://example.com/%2E%2E").is_err());
    }

    #[test]
    fn parses_github_release_archive_urls() {
        let github_archive = github_release_archive_from_url(
            "https://github.com/owner/repo/releases/download/release%2F2.3.5/agent.tar.bz2?download=1",
        )
        .unwrap();

        assert_eq!(github_archive.repo_name_with_owner, "owner/repo");
        assert_eq!(github_archive.tag, "release/2.3.5");
        assert_eq!(github_archive.asset_name, "agent.tar.bz2");
    }

    #[test]
    fn rejects_unsupported_archive_suffixes() {
        let error = registry_archive_kind_for_url("https://example.com/agent.tar.xz")
            .err()
            .map(|error| error.to_string());

        assert_eq!(
            error,
            Some(
                "unsupported archive type .tar.xz in URL: https://example.com/agent.tar.xz"
                    .to_string()
            ),
        );

        for installer_url in [
            "https://example.com/agent.dmg",
            "https://example.com/agent.pkg",
            "https://example.com/agent.deb",
            "https://example.com/agent.rpm",
            "https://example.com/agent.msi",
            "https://example.com/agent.AppImage",
        ] {
            assert!(
                registry_archive_kind_for_url(installer_url).is_err(),
                "expected {installer_url} to be rejected"
            );
        }
    }

    #[test]
    fn versioned_archive_cache_dir_includes_artifact_identity() {
        let slash_version_dir = versioned_archive_cache_dir(
            Path::new("/tmp/agents"),
            Some("release/2.3.5"),
            "https://example.com/agent.zip",
            None,
        );
        let colon_version_dir = versioned_archive_cache_dir(
            Path::new("/tmp/agents"),
            Some("release:2.3.5"),
            "https://example.com/agent.zip",
            None,
        );
        let file_name = slash_version_dir
            .file_name()
            .and_then(|name| name.to_str())
            .expect("cache directory should have a file name");

        assert!(file_name.starts_with("v_release-2.3.5_"));
        assert_ne!(slash_version_dir, colon_version_dir);

        let lowercase_checksum_dir = versioned_archive_cache_dir(
            Path::new("/tmp/agents"),
            Some("release/2.3.5"),
            "https://example.com/agent.zip",
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        );
        let uppercase_checksum_dir = versioned_archive_cache_dir(
            Path::new("/tmp/agents"),
            Some("release/2.3.5"),
            "https://example.com/agent.zip",
            Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
        );
        let changed_checksum_dir = versioned_archive_cache_dir(
            Path::new("/tmp/agents"),
            Some("release/2.3.5"),
            "https://example.com/agent.zip",
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        );

        assert_ne!(slash_version_dir, lowercase_checksum_dir);
        assert_eq!(lowercase_checksum_dir, uppercase_checksum_dir);
        assert_ne!(lowercase_checksum_dir, changed_checksum_dir);
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_raw_binary_checksum_invalidates_unverified_cache_and_blocks_mismatch(
        cx: &mut TestAppContext,
    ) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let old_version_dir =
            versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None);
        std::fs::create_dir_all(&old_version_dir).unwrap();
        std::fs::write(old_version_dir.join("agent"), b"unverified agent").unwrap();

        let expected_sha256 = "0000000000000000000000000000000000000000000000000000000000000000";
        let http_client = static_http_client(b"unexpected agent".to_vec());
        let mut agent = make_registry_archive_agent(
            cx,
            installation_dir.clone(),
            http_client,
            Some(expected_sha256.to_string()),
        );
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let error = get_command.await.unwrap_err();
        assert!(
            error.to_string().contains("SHA-256 mismatch"),
            "unexpected error: {error:#}"
        );
        assert!(old_version_dir.exists());
        assert!(
            !versioned_archive_cache_dir(
                &installation_dir,
                Some("1.0.0"),
                TEST_ARCHIVE_URL,
                Some(expected_sha256),
            )
            .exists()
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_raw_binary_with_checksum_installs(cx: &mut TestAppContext) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let contents = b"verified agent";
        let expected_sha256 = format!("{:X}", Sha256::digest(contents));
        let http_client = static_http_client(contents.to_vec());
        let mut agent = make_registry_archive_agent(
            cx,
            installation_dir.clone(),
            http_client,
            Some(expected_sha256.clone()),
        );
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let command = get_command.await.unwrap().command;
        cx.run_until_parked();
        assert_eq!(
            command.path,
            versioned_archive_cache_dir(
                &installation_dir,
                Some("1.0.0"),
                TEST_ARCHIVE_URL,
                Some(&expected_sha256),
            )
            .join("agent")
        );
        assert_eq!(std::fs::read(command.path).unwrap(), contents);
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_raw_binary_without_checksum_installs(cx: &mut TestAppContext) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let contents = b"unchecked agent";
        let http_client = static_http_client(contents.to_vec());
        let mut agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client, None);
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let command = get_command.await.unwrap().command;
        cx.run_until_parked();
        assert_eq!(
            command.path,
            versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None,)
                .join("agent")
        );
        assert_eq!(std::fs::read(command.path).unwrap(), contents);
    }

    #[cfg(feature = "test-support")]
    fn install_old_archive_version(
        installation_dir: &Path,
        launch_config: Option<&ArchiveLaunchConfig>,
    ) -> PathBuf {
        let version_dir =
            versioned_archive_cache_dir(installation_dir, Some("0.9.0"), TEST_ARCHIVE_URL, None);
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(version_dir.join("old-agent"), b"old agent").unwrap();
        if let Some(launch_config) = launch_config {
            std::fs::write(
                version_dir.join(ARCHIVE_LAUNCH_CONFIG_FILE_NAME),
                serde_json::to_string(launch_config).unwrap(),
            )
            .unwrap();
        }
        version_dir
    }

    #[cfg(feature = "test-support")]
    fn old_archive_launch_config() -> ArchiveLaunchConfig {
        ArchiveLaunchConfig {
            version: "0.9.0".to_owned(),
            cmd: "./old-agent".to_owned(),
            args: vec!["--acp".to_owned()],
            env: HashMap::from_iter([("OLD_AGENT".to_owned(), "1".to_owned())]),
        }
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_launches_installed_version_instead_of_installing(
        cx: &mut TestAppContext,
    ) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let old_version_dir =
            install_old_archive_version(&installation_dir, Some(&old_archive_launch_config()));

        let http_client = FakeHttpClient::create(|request| async move {
            panic!("unexpected request to {}", request.uri())
        });
        let mut agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client, None);
        let (loading_status_tx, mut loading_status_rx) = watch::channel(None);
        agent.set_loading_status_tx(loading_status_tx);
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let ResolvedAgentServerCommand {
            command,
            installation_lease,
            newer_version_available,
        } = get_command.await.unwrap();
        cx.run_until_parked();
        assert_eq!(command.path, old_version_dir.join("old-agent"));
        assert_eq!(command.args, vec!["--acp".to_owned()]);
        assert_eq!(
            command.env.unwrap().get("OLD_AGENT").map(String::as_str),
            Some("1")
        );
        assert_eq!(newer_version_available.as_deref(), Some("1.0.0"));
        assert_eq!(*loading_status_rx.borrow(), None);
        assert!(installation_lease.is_some());
        assert!(
            AgentInstallationLease::is_held_for(agent.fs.as_ref(), &old_version_dir)
                .await
                .unwrap()
        );
        assert!(
            !versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None)
                .exists()
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_installs_latest_version_when_update_requested(
        cx: &mut TestAppContext,
    ) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        install_old_archive_version(&installation_dir, Some(&old_archive_launch_config()));

        let contents = b"new agent";
        let http_client = static_http_client(contents.to_vec());
        let mut agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client, None);
        agent.request_update();
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let ResolvedAgentServerCommand {
            command,
            newer_version_available,
            ..
        } = get_command.await.unwrap();
        cx.run_until_parked();
        let latest_version_dir =
            versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None);
        assert_eq!(command.path, latest_version_dir.join("agent"));
        assert_eq!(std::fs::read(&command.path).unwrap(), contents);
        assert_eq!(newer_version_available, None);
        assert!(!agent.install_latest);

        let launch_config = read_archive_launch_config(agent.fs.as_ref(), &latest_version_dir)
            .await
            .unwrap();
        assert_eq!(
            launch_config,
            Some(ArchiveLaunchConfig {
                version: "1.0.0".to_owned(),
                cmd: "./agent".to_owned(),
                args: Vec::new(),
                env: HashMap::default(),
            })
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_installs_latest_version_without_launchable_installation(
        cx: &mut TestAppContext,
    ) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        install_old_archive_version(&installation_dir, None);

        let contents = b"new agent";
        let http_client = static_http_client(contents.to_vec());
        let mut agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client, None);
        let get_command =
            cx.update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()));

        let command = get_command.await.unwrap().command;
        cx.run_until_parked();
        assert_eq!(
            command.path,
            versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None)
                .join("agent")
        );
    }

    #[gpui::test]
    async fn test_find_incomplete_npm_package(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let node_modules_dir = Path::new("/agent/node_modules");
        fs.insert_tree(
            node_modules_dir,
            serde_json::json!({
                ".bin": {},
                ".package-lock.json": "{}",
                "zod": { "package.json": "{}" },
                "@agentclientprotocol": {
                    "claude-agent-acp": { "package.json": "{}" },
                    ".claude-agent-acp-abc123": {},
                },
                "@anthropic-ai": {
                    "claude-agent-sdk": { "package.json": "{}", "sdk.mjs": "" },
                },
            }),
        )
        .await;

        assert_eq!(
            find_incomplete_npm_package(fs.as_ref(), node_modules_dir)
                .await
                .unwrap(),
            None
        );

        fs.remove_file(
            &node_modules_dir.join("@anthropic-ai/claude-agent-sdk/package.json"),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            find_incomplete_npm_package(fs.as_ref(), node_modules_dir)
                .await
                .unwrap(),
            Some(node_modules_dir.join("@anthropic-ai/claude-agent-sdk"))
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_version_is_kept_while_its_lease_is_held(cx: &mut TestAppContext) {
        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let contents = b"agent";
        let mut agent = make_registry_archive_agent(
            cx,
            installation_dir.clone(),
            static_http_client(contents.to_vec()),
            None,
        );
        let fs = agent.fs.clone();
        let version_dir =
            versioned_archive_cache_dir(&installation_dir, Some("1.0.0"), TEST_ARCHIVE_URL, None);

        let resolved = cx
            .update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()))
            .await
            .unwrap();
        cx.run_until_parked();
        let installation_lease = resolved
            .installation_lease
            .expect("archive agents hold a lease on their installation");
        let cloned_lease = installation_lease.clone();

        // What another connection does once it has installed a newer version.
        remove_unleased_archive_cache_dirs(
            fs.as_ref(),
            &installation_dir,
            vec![version_dir.clone()],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&resolved.command.path).unwrap(), contents);

        drop(installation_lease);
        remove_unleased_archive_cache_dirs(
            fs.as_ref(),
            &installation_dir,
            vec![version_dir.clone()],
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&resolved.command.path).unwrap(), contents);

        drop(cloned_lease);
        remove_unleased_archive_cache_dirs(
            fs.as_ref(),
            &installation_dir,
            vec![version_dir.clone()],
        )
        .await
        .unwrap();
        assert!(!version_dir.exists());
        assert!(!installation_lease_path(&version_dir).unwrap().exists());

        let reinstalled = cx
            .update(|cx| agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async()))
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(std::fs::read(&reinstalled.command.path).unwrap(), contents);
        assert!(
            AgentInstallationLease::is_held_for(fs.as_ref(), &version_dir)
                .await
                .unwrap()
        );
    }

    #[cfg(feature = "test-support")]
    #[gpui::test]
    async fn registry_archive_version_is_installed_once_by_concurrent_launches(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        init_test_settings(cx);
        cx.executor().allow_parking();
        let temp_dir = tempfile::tempdir().unwrap();
        let installation_dir = temp_dir.path().join("agent");
        let download_count = Arc::new(AtomicUsize::new(0));
        let http_client: Arc<dyn HttpClient> = FakeHttpClient::create({
            let download_count = download_count.clone();
            move |_| {
                download_count.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(Response::builder()
                        .status(200)
                        .body(AsyncBody::from(b"agent".to_vec()))?)
                }
            }
        });
        let mut first_agent =
            make_registry_archive_agent(cx, installation_dir.clone(), http_client.clone(), None);
        let mut second_agent = make_registry_archive_agent(cx, installation_dir, http_client, None);

        let first = cx.update(|cx| {
            first_agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
        });
        let second = cx.update(|cx| {
            second_agent.get_command(Vec::new(), HashMap::default(), &mut cx.to_async())
        });
        let (first, second) = futures::join!(first, second);
        cx.run_until_parked();

        assert_eq!(first.unwrap().command.path, second.unwrap().command.path);
        assert_eq!(download_count.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn test_remove_stale_versioned_archive_cache_dirs(cx: &mut TestAppContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let base_dir = Path::new("/cache");

        // FakeFs increments mtime on every create, so everything in this tree is older
        // than v_not_a_dir, v_current and v_newer, which are created after it.
        fs.insert_tree(
            base_dir,
            serde_json::json!({
                "v_old_1": {},
                "v_old_2": {},
                "v_old_3": {},
                "v_failed_install.lease": "",
                "retired_v_interrupted": { "agent": "" },
                "other": {},
            }),
        )
        .await;
        fs.insert_file(base_dir.join("v_not_a_dir"), b"keep me".to_vec())
            .await;
        let current_version_dir = base_dir.join("v_current");
        fs.create_dir(&current_version_dir).await.unwrap();
        // Sibling that "finished extracting" after the current dir was cached.
        fs.create_dir(&base_dir.join("v_newer")).await.unwrap();

        let _current_lease = AgentInstallationLease::acquire(fs.as_ref(), &current_version_dir)
            .await
            .unwrap();
        // An agent that is still running from an older version.
        let old_lease = AgentInstallationLease::acquire(fs.as_ref(), &base_dir.join("v_old_1"))
            .await
            .unwrap();
        // A version that can't be deleted must not keep the ones after it on disk.
        fs.set_remove_dir_error(
            base_dir.join("retired_v_old_2"),
            "directory is busy".to_string(),
        );

        remove_stale_versioned_archive_cache_dirs(fs.as_ref(), base_dir, &current_version_dir)
            .await
            .unwrap();
        assert_eq!(
            entry_names(fs.as_ref(), base_dir).await,
            [
                "leases.lock",
                "other",
                "retired_v_old_2",
                "v_current",
                "v_current.lease",
                "v_newer",
                "v_not_a_dir",
                "v_old_1",
                "v_old_1.lease",
            ]
        );

        drop(old_lease);
        fs.clear_remove_dir_error(base_dir.join("retired_v_old_2"));
        remove_stale_versioned_archive_cache_dirs(fs.as_ref(), base_dir, &current_version_dir)
            .await
            .unwrap();
        assert_eq!(
            entry_names(fs.as_ref(), base_dir).await,
            [
                "leases.lock",
                "other",
                "v_current",
                "v_current.lease",
                "v_newer",
                "v_not_a_dir",
            ]
        );

        // A lease file is kept if its version was installed after the leases were listed.
        let newer_lease_path = base_dir.join("v_newer.lease");
        fs.insert_file(&newer_lease_path, Vec::new()).await;
        remove_orphaned_installation_leases(fs.as_ref(), base_dir, vec![newer_lease_path.clone()])
            .await
            .unwrap();
        assert!(fs.is_file(&newer_lease_path).await);
    }

    async fn entry_names(fs: &dyn Fs, dir: &Path) -> Vec<String> {
        let mut names = fs
            .read_dir(dir)
            .await
            .unwrap()
            .filter_map(|entry| async move { entry.ok() })
            .map(|path| {
                path.file_name()
                    .expect("entry has a name")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect::<Vec<_>>()
            .await;
        names.sort();
        names
    }

    #[gpui::test]
    fn test_version_change_sends_notification(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let store = create_agent_server_store(cx);

        // Verify the agent was registered with version 1.0.0.
        store.read_with(cx, |store, _| {
            let entry = store
                .external_agents
                .get(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            assert_eq!(
                entry.server.version().map(|v| v.to_string()),
                Some("1.0.0".to_string())
            );
        });

        // Set up a watch channel and store the tx on the agent.
        let (tx, mut rx) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            entry.server.set_new_version_available_tx(tx);
        });

        // Update the registry to version 2.0.0.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "2.0.0")], cx);
        });
        cx.run_until_parked();

        // The watch channel should have received the new version.
        assert_eq!(rx.borrow().as_deref(), Some("2.0.0"));
    }

    #[gpui::test]
    fn test_same_version_preserves_tx(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let store = create_agent_server_store(cx);

        let (tx, mut rx) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            entry.server.set_new_version_available_tx(tx);
        });

        // "Refresh" the registry with the same version.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "1.0.0")], cx);
        });
        cx.run_until_parked();

        // No notification should have been sent.
        assert_eq!(rx.borrow().as_deref(), None);

        // The tx should have been transferred to the rebuilt agent entry.
        store.update(cx, |store, _| {
            let entry = store
                .external_agents
                .get_mut(&AgentId::new("test-agent"))
                .expect("agent should be registered");
            assert!(
                entry.server.take_new_version_available_tx().is_some(),
                "tx should have been transferred to the rebuilt agent"
            );
        });
    }

    #[gpui::test]
    fn test_no_tx_stored_does_not_panic_on_version_change(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(cx, vec![make_npx_agent("test-agent", "1.0.0")]);
        set_registry_settings(cx, &["test-agent"]);
        let _store = create_agent_server_store(cx);

        // Update the registry without having stored any tx — should not panic.
        registry.update(cx, |store, cx| {
            store.set_agents(vec![make_npx_agent("test-agent", "2.0.0")], cx);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn test_multiple_agents_independent_notifications(cx: &mut TestAppContext) {
        init_test_settings(cx);
        let registry = init_registry(
            cx,
            vec![
                make_npx_agent("agent-a", "1.0.0"),
                make_npx_agent("agent-b", "3.0.0"),
            ],
        );
        set_registry_settings(cx, &["agent-a", "agent-b"]);
        let store = create_agent_server_store(cx);

        let (tx_a, mut rx_a) = watch::channel::<Option<String>>(None);
        let (tx_b, mut rx_b) = watch::channel::<Option<String>>(None);
        store.update(cx, |store, _| {
            store
                .external_agents
                .get_mut(&AgentId::new("agent-a"))
                .expect("agent-a should be registered")
                .server
                .set_new_version_available_tx(tx_a);
            store
                .external_agents
                .get_mut(&AgentId::new("agent-b"))
                .expect("agent-b should be registered")
                .server
                .set_new_version_available_tx(tx_b);
        });

        // Update only agent-a to a new version; agent-b stays the same.
        registry.update(cx, |store, cx| {
            store.set_agents(
                vec![
                    make_npx_agent("agent-a", "2.0.0"),
                    make_npx_agent("agent-b", "3.0.0"),
                ],
                cx,
            );
        });
        cx.run_until_parked();

        // agent-a should have received a notification.
        assert_eq!(rx_a.borrow().as_deref(), Some("2.0.0"));

        // agent-b should NOT have received a notification.
        assert_eq!(rx_b.borrow().as_deref(), None);

        // agent-b's tx should have been transferred.
        store.update(cx, |store, _| {
            assert!(
                store
                    .external_agents
                    .get_mut(&AgentId::new("agent-b"))
                    .expect("agent-b should be registered")
                    .server
                    .take_new_version_available_tx()
                    .is_some(),
                "agent-b tx should have been transferred"
            );
        });
    }
}
