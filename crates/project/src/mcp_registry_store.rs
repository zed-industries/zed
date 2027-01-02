use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result, ensure};
use async_lock::Semaphore;
use collections::{HashMap, HashSet};
use context_server::{ContextServerCommand, ContextServerId};
use feature_flags::{FeatureFlagAppExt as _, McpRegistryFeatureFlag};
use fs::Fs;
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Context, Entity, Global, SharedString,
    Subscription, Task, TaskExt, UpdateGlobal as _, WeakEntity,
};
use http_client::{HttpClient, StatusCode};
use managed_resources::{ExecutionBillRoot, ResourceExecutionBill};
use regex::Regex;
use semver::{Version, VersionReq};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;
use settings::{
    McpbContextServerSettings, McpbPackage, NpmContextServerSettings, Settings as _, SettingsStore,
    update_settings_file_with_completion,
};
use sha2::{Digest, Sha256};
use url::Url;
use util::ResultExt as _;

use crate::context_server_store::ContextServerStore;
use crate::project_settings::{ContextServerSettings, ProjectSettings};
use crate::registry_archive::InstalledArchive;
use crate::registry_http::{REGISTRY_FETCH_TIMEOUT, REGISTRY_REFRESH_INTERVAL, fetch_url_body};
use crate::registry_npm::NpmPackageSpec;
use crate::{DisableAiSettings, Project};

mod inputs;
mod mcpb;
use inputs::InputSpec;
pub use inputs::{RegistryInput, RegistryInputKind, RegistryInputValues};
pub use mcpb::McpbBundle;

const REGISTRY_URL: &str = "https://registry.modelcontextprotocol.io/v0.1/servers";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryMcpServer {
    /// The registry's namespaced `name`, not its optional display title.
    pub id: SharedString,
    title: Option<SharedString>,
    pub description: SharedString,
    pub version: SharedString,
    pub website: Option<SharedString>,
    pub repository: Option<SharedString>,
    pub installation: McpServerInstallation,
    pub inputs: Arc<[RegistryInput]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerInstallation {
    StreamableHttp {
        url: SharedString,
    },
    Mcpb(McpbPackage),
    Npm {
        package: SharedString,
        version: Version,
    },
}

impl RegistryMcpServer {
    pub async fn install(
        self,
        inputs: RegistryInputValues,
        previous: Option<ContextServerSettings>,
        servers: Entity<ContextServerStore>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let id = ContextServerId(self.id.clone().into());
        let updating = previous.is_some();
        let enabled = previous.as_ref().is_none_or(ContextServerSettings::enabled);
        let registry_credentials =
            (!inputs.secrets.is_empty()).then(|| format!("{:032x}", rand::random::<u128>()));
        let server = match &self.installation {
            McpServerInstallation::StreamableHttp { url } => {
                let (timeout, oauth) = match &previous {
                    Some(old @ ContextServerSettings::Http { timeout, oauth, .. }) => {
                        let oauth = oauth
                            .clone()
                            .filter(|_| self.installation.preserves_inputs(old));
                        (*timeout, oauth)
                    }
                    _ => (None, None),
                };
                ContextServerSettings::Http {
                    enabled,
                    url: url.to_string(),
                    registry_version: Some(self.version.to_string()),
                    registry_credentials,
                    headers: inputs.values,
                    timeout,
                    oauth,
                }
            }
            McpServerInstallation::Mcpb(package) => {
                ContextServerSettings::Mcpb(McpbContextServerSettings {
                    enabled,
                    mcpb: package.clone(),
                    registry_version: self.version.to_string(),
                    user_config: inputs.values,
                    registry_credentials,
                })
            }
            McpServerInstallation::Npm { package, version } => {
                ContextServerSettings::Npm(NpmContextServerSettings {
                    enabled,
                    npm: format!("{package}@{version}"),
                    registry_version: self.version.to_string(),
                    registry_credentials,
                    env: inputs.values,
                    args: inputs.args,
                })
            }
        };
        let expected = previous.clone().map(Into::into);
        let can_install = {
            let id = id.clone();
            move |store: &ContextServerStore, cx: &App| {
                if !McpRegistryStore::is_enabled(cx) {
                    return false;
                }
                let Some(old) = &previous else {
                    return !store.server_ids().contains(&id);
                };
                store.settings_for_server(&id) == Some(old)
                    && McpRegistryUpdates::available_update(&id, old, cx)
                        .is_some_and(|(_, latest, _)| latest == &self)
            }
        };
        if !servers.read_with(cx, &can_install) {
            ensure!(
                !updating,
                "This MCP server changed. Review the update again."
            );
            return Ok(());
        }
        if updating {
            cx.update_global::<McpRegistryUpdates, _>(|updates, _| {
                let check = updates
                    .checks
                    .get_mut(&id.0)
                    .context("Update no longer available")?;
                ensure!(!check.updating, "An update is already in progress");
                check.updating = true;
                anyhow::Ok(())
            })?;
        } else if let Some(package) = server.registry_package() {
            servers
                .update(cx, |store, cx| {
                    store.prepare_package(id.clone(), package, cx)
                })
                .await?;
        }

        let key = server.registry_credentials_key(&id.0);
        let result = async {
            if let Some(key) = &key {
                let provider = cx.update(|cx| zed_credentials_provider::global(cx));
                let bytes = serde_json::to_vec(&inputs.secrets)?;
                provider
                    .write_credentials(key, "mcp-registry", &bytes, cx)
                    .await?;
            }
            if updating {
                ContextServerStore::prepare_registry_update(
                    &servers,
                    &id,
                    &server,
                    cx,
                    &can_install,
                )
                .await?;
            }

            let install = {
                let servers = servers.clone();
                let id = id.clone();
                let server = server.clone();
                move |settings: &mut settings::SettingsContent, cx: &App| {
                    // The file may have changed while approval or setup was pending.
                    let entries = &mut settings.project.context_servers;
                    if entries.get(&id.0) == expected.as_ref() && can_install(servers.read(cx), cx)
                    {
                        entries.insert(id.0, server.into());
                    }
                }
            };
            cx.update(|cx| update_settings_file_with_completion(<dyn Fs>::global(cx), cx, install))
                .await??;
            ensure!(
                !updating
                    || cx.update(
                        |cx| ProjectSettings::get_global(cx).context_servers.get(&id.0)
                            == Some(&server)
                    ),
                "This MCP server changed during setup. Review the update again."
            );
            Ok(())
        }
        .await;
        if updating {
            servers.update(cx, |store, _| store.discard_registry_update(&id));
            cx.update_global::<McpRegistryUpdates, _>(|updates, _| {
                if let Some(check) = updates.checks.get_mut(&id.0) {
                    check.updating = false;
                }
            });
        }
        if let Some(key) = key
            && !cx.update(|cx| credential_keys(cx).contains(&key))
        {
            let provider = cx.update(|cx| zed_credentials_provider::global(cx));
            provider.delete_credentials(&key, cx).await?;
        }
        result
    }
}

pub(crate) async fn read_registry_credentials(
    key: Option<&str>,
    cx: &AsyncApp,
) -> Result<HashMap<String, String>> {
    let Some(key) = key else {
        return Ok(HashMap::default());
    };
    let provider = cx.update(|cx| zed_credentials_provider::global(cx));
    let (_, bytes) = provider
        .read_credentials(key, cx)
        .await?
        .context("MCP credentials not found. Reinstall this server to enter them again.")?;
    serde_json::from_slice(&bytes).context("Invalid stored MCP credentials")
}

impl ContextServerSettings {
    pub(crate) fn registry_package(&self) -> Option<RegistryPackage> {
        match self {
            Self::Npm(server) => Some(RegistryPackage::Npm(server.npm.clone())),
            Self::Mcpb(server) => Some(RegistryPackage::Mcpb(server.clone())),
            _ => None,
        }
    }

    // A settings edit must never redirect saved credentials to a different
    // endpoint or package. Separate installs also need independent cleanup.
    pub(crate) fn registry_credentials_key(&self, id: &str) -> Option<String> {
        let (target, token) = match self {
            Self::Http {
                registry_version: Some(_),
                registry_credentials: Some(token),
                url,
                ..
            } => (url, token),
            Self::Npm(server) => (&server.npm, server.registry_credentials.as_ref()?),
            Self::Mcpb(server) => {
                let token = server.registry_credentials.as_ref()?;
                let McpbPackage { url, sha256 } = &server.mcpb;
                (&format!("{url}\0{sha256}"), token)
            }
            _ => return None,
        };
        let hash = Sha256::digest(format!("{id}\0{target}\0{token}"));
        Some(format!("mcp-registry:{hash:x}"))
    }
}

fn credential_keys(cx: &App) -> HashSet<String> {
    cx.global::<SettingsStore>()
        .raw_user_settings()
        .into_iter()
        .flat_map(|user| &user.content.project.context_servers)
        .filter_map(|(id, server)| {
            ContextServerSettings::from(server.clone()).registry_credentials_key(id)
        })
        .collect()
}

pub(crate) fn init(cx: &mut App) {
    let flag_subscription =
        cx.observe_flag::<McpRegistryFeatureFlag, _>(|_, cx| McpRegistryUpdates::sync(cx));

    // Track the user file, not merged settings: switching profiles, disabling a
    // server or closing a workspace must not delete its credentials.
    let mut previous = credential_keys(cx);
    let settings_subscription = cx.observe_global::<SettingsStore>(move |cx| {
        McpRegistryUpdates::sync(cx);
        let current = credential_keys(cx);
        for key in previous.difference(&current) {
            let key = key.clone();
            let provider = zed_credentials_provider::global(cx);
            cx.spawn(async move |cx| provider.delete_credentials(&key, cx).await)
                .detach_and_log_err(cx);
        }
        previous = current;
    });

    cx.set_global(McpRegistryUpdates {
        checks: HashMap::default(),
        request_limit: Arc::new(Semaphore::new(4)),
        _subscriptions: [flag_subscription, settings_subscription],
    });
    McpRegistryUpdates::sync(cx);
}

/// Update checks belong to user installations, not to individual projects or registry tabs.
pub struct McpRegistryUpdates {
    checks: HashMap<Arc<str>, UpdateCheck>,
    request_limit: Arc<Semaphore>,
    _subscriptions: [Subscription; 2],
}

impl Global for McpRegistryUpdates {}

struct UpdateCheck {
    latest: Option<RegistryMcpServer>,
    updating: bool,
    _task: Task<()>,
}

impl UpdateCheck {
    fn new(id: Arc<str>, limit: Arc<Semaphore>, cx: &App) -> Self {
        let task = cx.spawn(async move |cx| {
            loop {
                let result = {
                    let _permit = limit.acquire().await;
                    let client = cx.update(|cx| cx.http_client());
                    cx.background_spawn(latest_server(
                        id.clone(),
                        client,
                        cx.background_executor().clone(),
                    ))
                    .await
                };
                match result {
                    Ok(latest) => cx.update_global::<McpRegistryUpdates, _>(|updates, cx| {
                        if let Some(check) = updates.checks.get_mut(&id) {
                            let installed =
                                ProjectSettings::get_global(cx).context_servers.get(&id);
                            check.latest = latest
                                .and_then(|entry| RegistryMcpServer::from_entry(entry, installed));
                        }
                    }),
                    Err(error) => log::debug!("Checking for updates to {id}: {error:#}"),
                }
                cx.background_executor()
                    .timer(REGISTRY_REFRESH_INTERVAL)
                    .await;
            }
        });
        Self {
            latest: None,
            updating: false,
            _task: task,
        }
    }
}

impl McpRegistryUpdates {
    fn sync(cx: &mut App) {
        if !McpRegistryStore::is_enabled(cx) {
            if !cx.global::<Self>().checks.is_empty() {
                cx.global_mut::<Self>().checks.clear();
            }
            return;
        }

        Self::update_global(cx, |updates, cx| {
            let installed = &ProjectSettings::get_global(cx).context_servers;
            // Removing a check cancels both its request and its timer.
            updates.checks.retain(|id, _| {
                installed
                    .get(id)
                    .is_some_and(ContextServerSettings::is_from_registry)
            });
            for (id, server) in installed {
                if server.is_from_registry() {
                    updates.checks.entry(id.clone()).or_insert_with(|| {
                        UpdateCheck::new(id.clone(), updates.request_limit.clone(), cx)
                    });
                }
            }
        });
    }

    pub fn available_update<'a>(
        id: &ContextServerId,
        server: &'a ContextServerSettings,
        cx: &'a App,
    ) -> Option<(&'a str, &'a RegistryMcpServer, bool)> {
        let check = cx.try_global::<Self>()?.checks.get(&id.0)?;
        let latest = check.latest.as_ref()?;
        if ProjectSettings::get_global(cx).context_servers.get(&id.0) != Some(server) {
            return None;
        }
        let installed = server.registry_version()?;
        // The MCP registry recommends SemVer but also accepts opaque release names.
        let parse = |version: &str| Version::parse(version.strip_prefix('v').unwrap_or(version));
        let newer = match (parse(installed), parse(&latest.version)) {
            (Ok(installed), Ok(latest)) => latest.cmp_precedence(&installed).is_gt(),
            _ => installed != latest.version.as_ref(),
        };
        newer.then_some((installed, latest, check.updating))
    }
}

async fn latest_server(
    id: Arc<str>,
    http_client: Arc<dyn HttpClient>,
    executor: BackgroundExecutor,
) -> Result<Option<ServerEntry>> {
    let mut url = Url::parse(REGISTRY_URL)?;
    url.path_segments_mut()
        .expect("registry URL has a path")
        .extend([id.as_ref(), "versions", "latest"]);
    let (status, body) =
        fetch_url_body(http_client, url.as_str(), REGISTRY_FETCH_TIMEOUT, &executor).await?;
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    ensure!(status.is_success(), "MCP registry returned {status}");
    let entry: ServerEntry = serde_json::from_slice(&body)?;
    ensure!(
        entry.server.name.as_ref() == id.as_ref(),
        "MCP registry returned a different server"
    );
    Ok(Some(entry))
}

/// Each registry page owns its search and cursor so windows don't affect each other.
#[derive(Default)]
pub struct McpRegistryStore {
    query: String,
    servers: Vec<RegistryMcpServer>,
    next_cursor: Option<String>,
    seen_cursors: HashSet<String>,
    pending_fetch: Option<Task<()>>,
    fetch_error: Option<SharedString>,
}

impl McpRegistryStore {
    pub fn is_enabled(cx: &App) -> bool {
        cx.has_flag::<McpRegistryFeatureFlag>() && !DisableAiSettings::get_global(cx).disable_ai
    }

    pub fn servers(&self) -> &[RegistryMcpServer] {
        &self.servers
    }

    pub fn is_fetching(&self) -> bool {
        self.pending_fetch.is_some()
    }

    pub fn fetch_error(&self) -> Option<SharedString> {
        self.fetch_error.clone()
    }

    pub fn has_more(&self) -> bool {
        self.next_cursor.is_some()
    }

    /// The v0.1 list endpoint requires at least three characters for nonempty searches.
    pub fn query_too_short(&self) -> bool {
        !self.query.is_empty() && self.query.chars().count() < 3
    }

    /// Use an empty query to browse the catalog.
    pub fn search(&mut self, query: &str, cx: &mut Context<Self>) {
        // Dropping the previous task cancels it before it can append stale results.
        *self = Self {
            query: query.trim().to_owned(),
            ..Self::default()
        };
        self.fetch_page(cx);
    }

    pub fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.has_more() && !self.is_fetching() {
            self.fetch_page(cx);
        }
    }

    fn fetch_page(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        if !Self::is_enabled(cx) || self.query_too_short() {
            return;
        }

        self.fetch_error = None;
        let response = cx.background_spawn(list_servers(
            cx.http_client(),
            self.query.clone(),
            self.next_cursor.clone(),
            cx.background_executor().clone(),
        ));
        self.pending_fetch = Some(cx.spawn(async move |this, cx| {
            let result = response.await;
            this.update(cx, |this, cx| {
                this.pending_fetch = None;
                match result {
                    Ok((servers, next_cursor)) => {
                        if let Some(cursor) = &next_cursor
                            && !this.seen_cursors.insert(cursor.clone())
                        {
                            this.fetch_error =
                                Some("MCP registry returned a repeated cursor".into());
                        } else {
                            this.next_cursor = next_cursor;
                            // The API paginates before we filter unsupported distributions.
                            if servers.is_empty() && this.has_more() {
                                this.fetch_page(cx);
                                return;
                            }
                            this.servers.extend(servers);
                        }
                    }
                    Err(error) => this.fetch_error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

async fn list_servers(
    http_client: Arc<dyn HttpClient>,
    query: String,
    cursor: Option<String>,
    executor: BackgroundExecutor,
) -> Result<(Vec<RegistryMcpServer>, Option<String>)> {
    let mut url = Url::parse_with_params(REGISTRY_URL, [("version", "latest")])?;
    if !query.is_empty() {
        url.query_pairs_mut().append_pair("search", &query);
    }
    if let Some(cursor) = cursor {
        url.query_pairs_mut().append_pair("cursor", &cursor);
    }

    let (status, body) =
        fetch_url_body(http_client, url.as_str(), REGISTRY_FETCH_TIMEOUT, &executor)
            .await
            .context("fetching MCP registry")?;
    ensure!(status.is_success(), "MCP registry returned {status}");
    let page: ServerList = serde_json::from_slice(&body).context("parsing MCP registry")?;
    let servers = page
        .servers
        .into_iter()
        // A malformed listing shouldn't hide the rest of the page.
        .filter_map(|entry| {
            serde_json::from_str(entry.get())
                .context("skipping invalid MCP registry entry")
                .warn_on_err()
        })
        .filter_map(|entry| RegistryMcpServer::from_entry(entry, None))
        .collect();
    Ok((servers, page.metadata.next_cursor))
}

#[derive(Deserialize)]
struct ServerList<'a> {
    #[serde(borrow)]
    servers: Vec<&'a RawValue>,
    metadata: PageMetadata,
}

#[derive(Deserialize)]
struct PageMetadata {
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct ServerEntry {
    server: Server,
    #[serde(rename = "_meta", default)]
    metadata: ServerMetadata,
}

#[derive(Default, Deserialize)]
struct ServerMetadata {
    #[serde(rename = "io.modelcontextprotocol.registry/official")]
    official: Option<OfficialMetadata>,
}

#[derive(Deserialize)]
struct OfficialMetadata {
    status: ServerStatus,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum ServerStatus {
    Active,
    Deprecated,
    Deleted,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Server {
    name: SharedString,
    title: Option<SharedString>,
    description: SharedString,
    version: SharedString,
    website_url: Option<String>,
    repository: Option<Repository>,
    remotes: Option<Vec<Transport>>,
    packages: Option<Vec<Package>>,
}

#[derive(Deserialize)]
struct Repository {
    url: Option<String>,
}

impl RegistryMcpServer {
    pub fn display_name(&self) -> &SharedString {
        self.title.as_ref().unwrap_or(&self.id)
    }

    fn from_entry(
        ServerEntry { server, metadata }: ServerEntry,
        installed: Option<&ContextServerSettings>,
    ) -> Option<Self> {
        // `version=latest` can still return deprecated servers.
        if let Some(official) = metadata.official
            && official.status != ServerStatus::Active
        {
            return None;
        }

        // Keep the approved destination when possible. For new installs prefer
        // a compatible remote over installing and running local code.
        let remotes = server.remotes.unwrap_or_default().into_iter();
        let packages = server.packages.unwrap_or_default().into_iter();
        let (installation, inputs) = remotes
            .filter_map(Transport::into_remote)
            .chain(packages.filter_map(Package::into_local))
            .min_by_key(|(installation, inputs)| {
                let priority = match (installation, installed) {
                    // Bundle URLs and checksums normally change on every release.
                    (McpServerInstallation::Mcpb(_), Some(ContextServerSettings::Mcpb(_))) => 0,
                    (McpServerInstallation::StreamableHttp { .. }, _) => 1,
                    (McpServerInstallation::Mcpb(_), _) => 2,
                    (McpServerInstallation::Npm { .. }, _) => 3,
                };
                (
                    !installed.is_some_and(|old| installation.preserves_inputs(old)),
                    priority,
                    !inputs.is_empty(),
                )
            })?;

        Some(Self {
            id: server.name,
            title: server.title,
            description: server.description,
            version: server.version,
            website: server.website_url.and_then(https_url),
            repository: server
                .repository
                .and_then(|repository| repository.url)
                .and_then(https_url),
            installation,
            inputs: inputs.into(),
        })
    }
}

fn https_url(value: String) -> Option<SharedString> {
    let url = Url::parse(&value).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
        .then(|| url.as_str().into())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
enum Transport {
    Stdio,
    StreamableHttp {
        url: Option<String>,
        headers: Option<Vec<InputSpec>>,
        variables: Option<HashMap<String, IgnoredAny>>,
    },
    #[serde(other)]
    Unsupported,
}

impl Transport {
    fn into_remote(self) -> Option<(McpServerInstallation, Vec<RegistryInput>)> {
        let Self::StreamableHttp {
            url: Some(url),
            headers,
            variables,
        } = self
        else {
            return None;
        };
        if !variables.unwrap_or_default().is_empty() || url.contains(['{', '}']) {
            return None;
        }
        let inputs = inputs::key_values(headers.unwrap_or_default(), RegistryInputKind::Header)?;
        Some((
            McpServerInstallation::StreamableHttp {
                url: https_url(url)?,
            },
            inputs,
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Package {
    registry_type: String,
    registry_base_url: Option<String>,
    identifier: SharedString,
    version: Option<String>,
    transport: Transport,
    file_sha256: Option<String>,
    runtime_hint: Option<String>,
    runtime_arguments: Option<Vec<IgnoredAny>>,
    package_arguments: Option<Vec<InputSpec>>,
    environment_variables: Option<Vec<InputSpec>>,
}

impl Package {
    fn into_local(self) -> Option<(McpServerInstallation, Vec<RegistryInput>)> {
        if !matches!(self.transport, Transport::Stdio)
            || !self.runtime_arguments.unwrap_or_default().is_empty()
        {
            return None;
        }
        if self.registry_type == "mcpb" {
            // The archive supplies the runtime and launch configuration.
            if self.runtime_hint.is_some()
                || self.registry_base_url.is_some()
                || !self.environment_variables.unwrap_or_default().is_empty()
                || !self.package_arguments.unwrap_or_default().is_empty()
            {
                return None;
            }
            let package = McpbPackage {
                url: self.identifier.into(),
                sha256: self.file_sha256?,
            };
            mcpb::validate_package(&package).ok()?;
            return Some((McpServerInstallation::Mcpb(package), Vec::new()));
        }
        if self.registry_type != "npm"
            || !matches!(self.runtime_hint.as_deref(), None | Some("npx"))
            || !matches!(
                self.registry_base_url.as_deref(),
                None | Some("https://registry.npmjs.org" | "https://registry.npmjs.org/")
            )
            || self.file_sha256.is_some()
        {
            return None;
        }
        let mut inputs = inputs::key_values(
            self.environment_variables.unwrap_or_default(),
            RegistryInputKind::Environment,
        )?;
        for argument in self.package_arguments.unwrap_or_default() {
            inputs.push(argument.into_argument()?);
        }
        Some((
            McpServerInstallation::Npm {
                version: npm_package_version(&self.identifier, &self.version?)?,
                package: self.identifier,
            },
            inputs,
        ))
    }
}

// Both the registry and settings can supply a package. Never pass paths, URLs,
// aliases, command-line flags or floating versions to npm.
fn npm_package_version(name: &str, version: &str) -> Option<Version> {
    static PACKAGE_NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*$")
            .expect("valid npm package name pattern")
    });
    if !PACKAGE_NAME.is_match(name) {
        return None;
    }
    Version::parse(version).ok()
}

/// npm arguments and environment variables are applied after resolution. Bundle
/// settings participate in resolution because they expand the manifest's templates.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum RegistryPackage {
    Npm(String),
    Mcpb(McpbContextServerSettings),
}

pub(crate) struct ResolvedPackage {
    pub command: ContextServerCommand,
    pub archive: Option<Arc<InstalledArchive>>,
}

impl RegistryPackage {
    pub async fn resolve(
        &self,
        project: Option<&WeakEntity<Project>>,
        id: &ContextServerId,
        cx: &mut AsyncApp,
    ) -> Result<ResolvedPackage> {
        let project = project.context("MCP installation requires a project")?;
        match self {
            Self::Npm(npm) => Ok(ResolvedPackage {
                command: npm_server_command(project, id, npm, cx).await?,
                archive: None,
            }),
            Self::Mcpb(server) => mcpb::resolve(project, id, server, cx).await,
        }
    }
}

async fn npm_server_command(
    project: &WeakEntity<Project>,
    id: &ContextServerId,
    npm: &str,
    cx: &mut AsyncApp,
) -> Result<ContextServerCommand> {
    let (name, version) = npm.rsplit_once('@').context("Expected package@version")?;
    let version =
        npm_package_version(name, version).context("Invalid MCP npm package or version")?;
    let (fs, resources) = project.read_with(cx, |project, _| {
        (project.fs().clone(), project.managed_resources().cloned())
    })?;
    let resources = resources.context("Managed Node.js is unavailable in this project")?;
    let bill = ResourceExecutionBill {
        root: ExecutionBillRoot::McpServer {
            name: id.0.clone().into(),
        },
        reasoning: vec![format!("Run {npm} locally as an MCP server").into()],
        source: Some(project.entity_id()),
    };
    // Keep distinct pins isolated, including scoped names and concurrent projects.
    let install_dir = paths::data_dir()
        .join("mcp_servers/npm")
        .join(format!("{:x}", Sha256::digest(npm.as_bytes())));
    let installed = NpmPackageSpec {
        name,
        install_argument: npm.to_owned(),
        cache_requirement: Some(VersionReq::parse(&format!("={version}"))?),
    }
    .ensure_installed(install_dir, fs, &resources, bill, cx)
    .await?;
    let env = node_runtime::npm_command_env(&installed.node_binary);
    Ok(ContextServerCommand {
        env: Some(env.into_iter().collect()),
        path: installed.node_binary,
        args: vec![installed.executable.to_string_lossy().into_owned()],
        timeout: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use feature_flags::FeatureFlag as _;
    use gpui::{Entity, TestAppContext};
    use http_client::{FakeHttpClient, Json, Response};
    use serde_json::{Value, json};
    use settings::SettingsStore;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn init_store(
        http_client: Arc<dyn HttpClient>,
        cx: &mut TestAppContext,
    ) -> Entity<McpRegistryStore> {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            cx.set_http_client(http_client);
            cx.new(|_| McpRegistryStore::default())
        })
    }

    fn npm_package() -> Value {
        json!({
            "registryType": "npm", "identifier": "@example/tools", "version": "1.2.3",
            "transport": {"type": "stdio"}
        })
    }

    #[gpui::test]
    fn checks_installed_registry_versions_without_opening_the_catalog(cx: &mut TestAppContext) {
        let requests = Arc::new(AtomicUsize::new(0));
        let client = FakeHttpClient::create({
            let requests = requests.clone();
            move |request| {
                let index = requests.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!(
                        request.uri().to_string(),
                        format!("{REGISTRY_URL}/org.example%2Ftools/versions/latest")
                    );
                    let version = match index {
                        0 => "v2.0.0",
                        1 => return Ok(Response::builder().status(503).body(Default::default())?),
                        2 => "1.0.0",
                        _ => panic!("unexpected registry request"),
                    };
                    let entry = json!({"server": {
                        "name": "org.example/tools", "description": "Tools", "version": version,
                        "packages": [npm_package()]
                    }});
                    Ok(Response::new(Json(entry).into()))
                }
            }
        });
        cx.update(|cx| {
            cx.set_http_client(client);
            let mut store = SettingsStore::test(cx);
            let user = json!({"context_servers": {
                "org.example/tools": {"npm": "@example/tools@9.0.0", "registry_version": "1.5.0", "enabled": false},
                "custom": {"url": "https://example.test/mcp"}
            }});
            store.set_user_settings(&user.to_string(), cx).result().expect("user settings");
            let local = json!({"context_servers": {
                "private": {"url": "https://private.test", "registry_version": "1"}
            }});
            store
                .set_local_settings(
                    crate::WorktreeId::from_usize(1),
                    settings::LocalSettingsPath::InWorktree(util::rel_path::RelPath::empty().into()),
                    settings::LocalSettingsKind::Settings,
                    Some(&local.to_string()),
                    cx,
                )
                .expect("worktree settings");
            cx.set_global(store);
            init(cx);
        });
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        let available = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let id = ContextServerId("org.example/tools".into());
                let server = ProjectSettings::get_global(cx)
                    .context_servers
                    .get(&id.0)
                    .expect("installed");
                McpRegistryUpdates::available_update(&id, server, cx)
                    .map(|(_, latest, _)| latest.version.clone())
            })
        };
        cx.update(|cx| cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]));
        cx.run_until_parked();
        assert_eq!(available(cx).as_deref(), Some("v2.0.0"));

        cx.executor().advance_clock(REGISTRY_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(available(cx).as_deref(), Some("v2.0.0"), "offline");
        cx.executor().advance_clock(REGISTRY_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(available(cx), None, "do not offer a downgrade");

        cx.update(|cx| {
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx)
        });
        cx.executor().advance_clock(REGISTRY_REFRESH_INTERVAL);
        cx.run_until_parked();
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }

    #[gpui::test]
    async fn lists_active_servers_and_prefers_remote_over_npm(executor: BackgroundExecutor) {
        let client = FakeHttpClient::create(|request| async move {
            assert_eq!(request.uri().query(), Some("version=latest"));
            let result = json!({
                "metadata": {"count": 4},
                "servers": [
                    {"server": {
                        "name": "org.example/tools", "title": "Tools",
                        "description": "Tools server", "version": "v4",
                        "websiteUrl": "file:///tmp/not-a-website",
                        "packages": [npm_package()],
                        "remotes": [
                            {"type": "sse", "url": "https://example.org/sse"},
                            {"type": "streamable-http", "url": "https://example.org/key",
                                "headers": [{"name": "X-API-Key", "isRequired": true}]},
                            {"type": "streamable-http", "url": "https://example.org/mcp"}
                        ]
                    }, "_meta": {"io.modelcontextprotocol.registry/official": {
                        "isLatest": true, "status": "active"
                    }}},
                    {"server": {"name": "malformed"}},
                    {"server": {
                        "name": "org.example/local", "description": "Local", "version": "2",
                        "remotes": [{"type": "streamable-http", "url": "https://example.org/{id}"}],
                        "packages": [npm_package()]
                    }},
                    {"server": {
                        "name": "org.example/old", "description": "Old", "version": "1",
                        "packages": [npm_package()]
                    }, "_meta": {"io.modelcontextprotocol.registry/official": {
                        "isLatest": true, "status": "deprecated"
                    }}}
                ]
            });
            Ok(Response::new(Json(result).into()))
        });

        let (servers, _) = list_servers(client, String::new(), None, executor)
            .await
            .expect("registry page");
        let [remote, local] = servers.as_slice() else {
            panic!("unexpected results: {servers:?}");
        };
        assert_eq!(remote.id, "org.example/tools");
        assert_eq!(remote.display_name(), "Tools");
        assert_eq!(remote.website, None);
        assert_eq!(
            remote.installation,
            McpServerInstallation::StreamableHttp {
                url: "https://example.org/mcp".into()
            }
        );
        assert_eq!(local.display_name(), "org.example/local");
        assert_eq!(local.version, "2");
        assert_eq!(
            local.installation,
            McpServerInstallation::Npm {
                package: "@example/tools".into(),
                version: Version::new(1, 2, 3)
            }
        );
    }

    #[test]
    fn prefers_a_pinned_bundle_to_npm_but_not_to_an_installed_package() {
        let server = |url: &str, digest: Option<&str>, installed| {
            let entry = serde_json::from_value(json!({"server": {
                "name": "org.example/tools", "description": "Tools", "version": "2",
                "packages": [npm_package(), {
                    "registryType": "mcpb", "identifier": url, "fileSha256": digest,
                    "transport": {"type": "stdio"}
                }]
            }}))
            .expect("listing");
            RegistryMcpServer::from_entry(entry, installed)
                .expect("supported")
                .installation
        };
        let url = "https://example.test/tools.mcpb";
        let digest = "a".repeat(64);
        let old = serde_json::from_value(json!({
            "source": "npm", "npm": "@example/tools@1.2.2", "registry_version": "1"
        }))
        .expect("installed");
        assert!(matches!(
            server(url, Some(&digest), None),
            McpServerInstallation::Mcpb(_)
        ));
        for installation in [
            server(url, Some(&digest), Some(&old)),
            server(url, None, None),
            server(url, Some("bad"), None),
            server("http://example.test/tools.mcpb", Some(&digest), None),
        ] {
            assert!(matches!(installation, McpServerInstallation::Npm { .. }));
        }
    }

    #[test]
    fn skips_distributions_the_installer_cannot_honor() {
        for overrides in [
            json!({"registryType": "pypi"}),
            json!({"identifier": "file:../other"}),
            json!({"identifier": "--prefix"}),
            json!({"version": "latest"}),
            json!({"registryBaseUrl": "https://other.example.org"}),
            json!({"transport": {"type": "streamable-http"}}),
            json!({"environmentVariables": [{"name": "NODE_OPTIONS"}]}),
            json!({"runtimeArguments": [{"type": "named", "name": "--eval"}]}),
            json!({"packageArguments": [{"type": "positional", "isSecret": true}]}),
            json!({"packageArguments": [{"type": "positional", "value": "{path}"}]}),
        ] {
            let mut package = npm_package();
            util::merge_json_value_into(overrides, &mut package);
            let package: Package = serde_json::from_value(package).expect("package fixture");
            assert!(package.into_local().is_none());
        }
    }

    #[test]
    fn resolves_npm_inputs_without_splitting_arguments_or_exposing_secrets() {
        let mut package = npm_package();
        package["environmentVariables"] = json!([
            {"name": "AUTH", "isSecret": true},
            {"name": "REGION", "choices": ["us", "eu"]},
        ]);
        package["packageArguments"] = json!([
            {"type": "named", "name": "--port", "format": "number"},
            {"type": "named", "name": "--optional"},
            {"type": "positional", "valueHint": "folder", "format": "filepath"}
        ]);
        let package: Package = serde_json::from_value(package).expect("package");
        let (_, mut fields) = package.into_local().expect("supported package");
        let [token, region, port, optional, folder] = fields.as_mut_slice() else {
            panic!("missing inputs");
        };
        let mut inputs = RegistryInputValues::default();
        assert!(inputs.add(region, "invalid".into()).is_err());
        assert!(inputs.add(port, "invalid".into()).is_err());
        inputs.add(token, "example".into()).expect("secret");
        inputs.add(region, "eu".into()).expect("choice");
        inputs.add(port, "1234".into()).expect("port");
        inputs.add(optional, String::new()).expect("optional");
        inputs.add(folder, "my folder".into()).expect("folder");
        assert_eq!(inputs.args, ["--port", "1234", "my folder"]);
        assert_eq!(
            inputs.values,
            HashMap::from_iter([("REGION".into(), "eu".into())])
        );
        assert_eq!(
            inputs.secrets,
            HashMap::from_iter([("AUTH".into(), "example".into())])
        );

        // A listing can't turn a saved secret into a plaintext default.
        token.secret = false;
        inputs.prefill(&mut fields);
        assert!(fields.first().is_some_and(|auth| auth.secret));
        assert_eq!(
            fields
                .iter()
                .map(|field| field.default.as_deref())
                .collect::<Vec<_>>(),
            [None, Some("eu"), Some("1234"), None, Some("my folder")]
        );
    }

    #[gpui::test]
    async fn keeps_the_approved_server_and_credentials_until_an_update_starts(
        cx: &mut TestAppContext,
    ) {
        use credentials_provider::test_support::FakeCredentialsProvider;
        use zed_credentials_provider::ZedCredentialsProvider;

        let fs = crate::FakeFs::new(cx.executor());
        let credentials = Arc::new(FakeCredentialsProvider::default());
        let entry = |version: &str| {
            json!({"server": {
                "name": "org.example/tools", "description": "Tools", "version": version,
                "remotes": [{"type": "streamable-http", "url": "https://example.test/mcp",
                    "headers": [{"name": "Authorization"}, {"name": "X-Region"}]
                }]
            }})
        };
        let executor = cx.executor();
        let client = FakeHttpClient::create(move |request| {
            let executor = executor.clone();
            async move {
                if request.uri().path().ends_with("/versions/latest") {
                    executor.timer(std::time::Duration::from_secs(1)).await;
                    return Ok(Response::new(Json(entry("3")).into()));
                }
                assert_eq!(request.uri(), "https://example.test/mcp");
                assert_eq!(
                    request.headers().get("authorization").expect("auth"),
                    "Bearer example"
                );
                assert_eq!(request.headers().get("x-region").expect("region"), "eu");
                let body = if request.headers().contains_key("X-Reject") {
                    json!({"jsonrpc": "2.0", "id": 0, "error": {"code": -32603, "message": "update rejected"}})
                } else {
                    json!({"jsonrpc": "2.0", "id": 0, "result": {
                        "protocolVersion": "2024-11-05", "capabilities": {},
                        "serverInfo": {"name": "tools", "version": "2"}
                    }})
                };
                Ok(Response::builder()
                    .header("Content-Type", "application/json")
                    .body(Json(body).into())?)
            }
        });
        init_store(client, cx);
        cx.update(|cx| {
            <dyn Fs>::set_global(fs.clone(), cx);
            cx.set_global(ZedCredentialsProvider(credentials.clone()));
            init(cx);
        });
        let project = Project::test(fs.clone(), [], cx).await;
        let servers = project.read_with(cx, |project, _| project.context_server_store());
        let server =
            RegistryMcpServer::from_entry(serde_json::from_value(entry("2")).expect("entry"), None)
                .expect("supported");
        let id = ContextServerId(server.id.clone().into());
        let [auth, region] = &*server.inputs else {
            panic!("missing headers")
        };
        let mut values = RegistryInputValues::default();
        assert!(values.add(auth, "a\r\nb".into()).is_err());
        values.add(auth, "Bearer example".into()).expect("token");
        values.add(region, "eu".into()).expect("region");
        let mut app = cx.to_async();
        server
            .install(values, None, servers.clone(), &mut app)
            .await
            .expect("install");
        cx.run_until_parked();
        let saved = fs.load(paths::settings_file()).await.expect("settings");
        assert!(!saved.contains("Bearer example"));
        let (old, running) = servers.read_with(cx, |store, _| {
            let config = store.configuration_for_server(&id).expect("configuration");
            assert!(!format!("{config:?}").contains("Bearer example"));
            (
                store.settings_for_server(&id).expect("installed").clone(),
                store.get_running_server(&id).expect("running"),
            )
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        let update = cx.update(|cx| {
            let (_, latest, _) =
                McpRegistryUpdates::available_update(&id, &old, cx).expect("update");
            latest.clone()
        });
        let mut invalid = update.saved_inputs(&old, &app).await.expect("saved inputs");
        invalid.values.insert("X-Reject".into(), "yes".into());
        let result = update
            .clone()
            .install(invalid, Some(old.clone()), servers.clone(), &mut app)
            .await;
        assert!(result.is_err());
        cx.run_until_parked();
        assert_eq!(
            fs.load(paths::settings_file()).await.expect("unchanged"),
            saved
        );
        assert_eq!(credentials.state.lock().keys.len(), 1);
        let current = servers.read_with(cx, |store, _| {
            store.get_running_server(&id).expect("still running")
        });
        assert!(Arc::ptr_eq(&running, &current));

        let values = update
            .saved_inputs(&old, &app)
            .await
            .expect("original credentials");
        update
            .install(values, Some(old), servers.clone(), &mut app)
            .await
            .expect("update");
        cx.run_until_parked();
        let saved = fs.load(paths::settings_file()).await.expect("updated");
        assert!(!saved.contains("Bearer example"));
        assert_eq!(credentials.state.lock().keys.len(), 1);
        servers.read_with(cx, |store, cx| {
            let installed = store.settings_for_server(&id).expect("updated");
            assert_eq!(installed.registry_version(), Some("3"));
            assert!(McpRegistryUpdates::available_update(&id, installed, cx).is_none());
            assert!(!Arc::ptr_eq(
                &running,
                &store.get_running_server(&id).expect("replacement")
            ));
        });
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store
                    .set_user_settings(&saved.replace("example.test", "different.test"), cx)
                    .result()
                    .expect("changed endpoint");
            });
        });
        cx.run_until_parked();
        assert!(credentials.state.lock().keys.is_empty());
        assert!(servers.read_with(cx, |store, _| store.get_running_server(&id).is_none()));
    }

    #[gpui::test]
    async fn retries_a_failed_page_with_the_same_query_and_cursor(cx: &mut TestAppContext) {
        const NEXT_PAGE: &str = "version=latest&search=a%2Bb%26c&cursor=a%2Fb%3Ac%2B%3D";
        let requests = AtomicUsize::new(0);
        let client = FakeHttpClient::create(move |request| {
            let index = requests.fetch_add(1, Ordering::SeqCst);
            async move {
                let cursor = match (index, request.uri().query()) {
                    (0, Some("version=latest&search=a%2Bb%26c")) => Some("a/b:c+="),
                    (1, Some(NEXT_PAGE)) => {
                        return Ok(Response::builder().status(503).body(Default::default())?);
                    }
                    (2, Some(NEXT_PAGE)) => None,
                    other => panic!("unexpected request: {other:?}"),
                };
                let result = json!({
                    "metadata": {"nextCursor": cursor},
                    "servers": [{"server": {
                        "name": format!("org.example/{index}"), "version": "1", "description": "Tools",
                        "packages": [npm_package()]
                    }}]
                });
                Ok(Response::new(Json(result).into()))
            }
        });
        let store = init_store(client, cx);
        store.update(cx, |store, cx| store.search("  a+b&c  ", cx));
        cx.run_until_parked();
        store.update(cx, |store, cx| {
            store.load_more(cx);
            store.load_more(cx);
        });
        cx.run_until_parked();
        store.update(cx, |store, cx| {
            assert!(store.fetch_error().expect("failed page").contains("503"));
            assert_eq!(store.servers().len(), 1);
            store.load_more(cx);
        });
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert_eq!(store.fetch_error(), None);
            assert!(!store.has_more());
            assert_eq!(store.servers().len(), 2);
        });
    }

    #[gpui::test]
    fn skips_filtered_pages_until_a_server_is_available(cx: &mut TestAppContext) {
        let client = FakeHttpClient::create(|request| async move {
            let page = match request.uri().query() {
                Some("version=latest&search=tools") => json!({
                    "servers": [{"server": {
                        "name": "org.example/old-tools", "description": "SSE", "version": "1",
                        "remotes": [{"type": "sse", "url": "https://example.org/sse"}]
                    }}],
                    "metadata": {"nextCursor": "next"}
                }),
                Some("version=latest&search=tools&cursor=next") => json!({
                    "servers": [{"server": {
                        "name": "org.example/tools", "description": "Tools", "version": "2",
                        "packages": [npm_package()]
                    }}],
                    "metadata": {}
                }),
                other => panic!("unexpected query: {other:?}"),
            };
            Ok(Response::new(Json(page).into()))
        });
        let store = init_store(client, cx);
        store.update(cx, |store, cx| store.search("tools", cx));
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert_eq!(store.servers().len(), 1);
            assert!(!store.has_more());
        });
    }

    #[gpui::test]
    async fn gates_requests_and_cancels_stale_searches(cx: &mut TestAppContext) {
        let client = FakeHttpClient::create(|_| std::future::pending());
        let store = init_store(client, cx);
        store.update(cx, |store, cx| {
            cx.update_flags(false, vec![]);
            store.search("", cx);
            assert!(!store.is_fetching());
            cx.update_flags(false, vec![McpRegistryFeatureFlag::NAME.into()]);
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx);
            store.search("", cx);
            assert!(!store.is_fetching());
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);
            store.search("old", cx);
        });
        cx.run_until_parked();
        store.update(cx, |store, cx| {
            assert!(store.is_fetching());
            store.search("  åb ", cx);
            assert!(store.query_too_short());
        });
        cx.executor().advance_clock(REGISTRY_FETCH_TIMEOUT);
        cx.run_until_parked();
        store.read_with(cx, |store, _| {
            assert!(!store.is_fetching());
            assert_eq!(store.fetch_error(), None);
        });
    }
}
