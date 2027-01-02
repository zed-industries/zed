use std::sync::{Arc, LazyLock};

use anyhow::{Context as _, Result, ensure};
use collections::{HashMap, HashSet};
use context_server::{ContextServerCommand, ContextServerId};
use feature_flags::{FeatureFlagAppExt as _, McpRegistryFeatureFlag};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Context, SharedString, Task, WeakEntity,
};
use http_client::HttpClient;
use managed_resources::{ExecutionBillRoot, ResourceExecutionBill};
use regex::Regex;
use semver::{Version, VersionReq};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::value::RawValue;
use settings::Settings as _;
use sha2::{Digest, Sha256};
use url::Url;
use util::ResultExt as _;

use crate::registry_http::{REGISTRY_FETCH_TIMEOUT, fetch_url_body};
use crate::registry_npm::NpmPackageSpec;
use crate::{DisableAiSettings, Project};

const REGISTRY_URL: &str = "https://registry.modelcontextprotocol.io/v0.1/servers";

#[derive(Clone, Debug)]
pub struct RegistryMcpServer {
    /// The registry's namespaced `name`, not its optional display title.
    pub id: SharedString,
    title: Option<SharedString>,
    pub description: SharedString,
    pub version: SharedString,
    pub website: Option<SharedString>,
    pub repository: Option<SharedString>,
    pub installation: McpServerInstallation,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerInstallation {
    StreamableHttp {
        url: SharedString,
    },
    Npm {
        package: SharedString,
        version: Version,
    },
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
        .filter_map(RegistryMcpServer::from_entry)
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

    fn from_entry(entry: &RawValue) -> Option<Self> {
        // A malformed listing shouldn't hide the rest of the page.
        let ServerEntry { server, metadata } = serde_json::from_str(entry.get())
            .context("skipping invalid MCP registry entry")
            .warn_on_err()?;
        // `version=latest` can still return deprecated servers.
        if let Some(official) = metadata.official
            && official.status != ServerStatus::Active
        {
            return None;
        }

        // Prefer a compatible remote over installing and running local code.
        let mut remotes = server.remotes.unwrap_or_default().into_iter();
        let mut packages = server.packages.unwrap_or_default().into_iter();
        let installation = remotes
            .find_map(Transport::into_remote)
            .or_else(|| packages.find_map(Package::into_npm))?;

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
        headers: Option<Vec<IgnoredAny>>,
        variables: Option<HashMap<String, IgnoredAny>>,
    },
    #[serde(other)]
    Unsupported,
}

impl Transport {
    fn into_remote(self) -> Option<McpServerInstallation> {
        let Self::StreamableHttp {
            url: Some(url),
            headers,
            variables,
        } = self
        else {
            return None;
        };
        // Until configuration inputs are supported, don't silently drop them.
        if !headers.unwrap_or_default().is_empty()
            || !variables.unwrap_or_default().is_empty()
            || url.contains(['{', '}'])
        {
            return None;
        }
        Some(McpServerInstallation::StreamableHttp {
            url: https_url(url)?,
        })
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
    package_arguments: Option<Vec<IgnoredAny>>,
    environment_variables: Option<Vec<IgnoredAny>>,
}

impl Package {
    fn into_npm(self) -> Option<McpServerInstallation> {
        if self.registry_type != "npm"
            || !matches!(self.transport, Transport::Stdio)
            || !matches!(self.runtime_hint.as_deref(), None | Some("npx"))
            || !matches!(
                self.registry_base_url.as_deref(),
                None | Some("https://registry.npmjs.org" | "https://registry.npmjs.org/")
            )
            || self.file_sha256.is_some()
            || !self.runtime_arguments.unwrap_or_default().is_empty()
            || !self.package_arguments.unwrap_or_default().is_empty()
            || !self.environment_variables.unwrap_or_default().is_empty()
        {
            return None;
        }
        Some(McpServerInstallation::Npm {
            version: npm_package_version(&self.identifier, &self.version?)?,
            package: self.identifier,
        })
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

pub(crate) async fn npm_server_command(
    project: Option<&WeakEntity<Project>>,
    id: &ContextServerId,
    npm: &str,
    cx: &mut AsyncApp,
) -> Result<ContextServerCommand> {
    let (name, version) = npm.rsplit_once('@').context("Expected package@version")?;
    let version =
        npm_package_version(name, version).context("Invalid MCP npm package or version")?;
    let project = project.context("MCP installation requires a project")?;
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
    fn skips_distributions_the_installer_cannot_honor() {
        for overrides in [
            json!({"registryType": "pypi"}),
            json!({"identifier": "file:../other"}),
            json!({"identifier": "--prefix"}),
            json!({"version": "latest"}),
            json!({"registryBaseUrl": "https://other.example.org"}),
            json!({"transport": {"type": "streamable-http"}}),
            json!({"environmentVariables": [{"name": "TOKEN", "isRequired": true}]}),
            json!({"packageArguments": [{"type": "positional", "value": "/"}]}),
        ] {
            let mut package = npm_package();
            util::merge_json_value_into(overrides, &mut package);
            let package: Package = serde_json::from_value(package).expect("package fixture");
            assert!(package.into_npm().is_none());
        }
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
