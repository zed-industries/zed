use crate::wasm_host::wit::{CompletionKind, CompletionLabelDetails, InsertTextFormat, SymbolKind};
use crate::wasm_host::{
    WasmState,
    wit::{IntoWasmtimeResult, ToWasmtimeResult},
};
use ::http_client::{AsyncBody, HttpRequestExt};
use ::settings::{Settings, WorktreeId};
use anyhow::{Context as _, Result, bail};
use async_compression::futures::bufread::{BzDecoder, GzipDecoder};
use async_tar::Archive;
use async_trait::async_trait;
use extension::{
    ExtensionLanguageServerProxy, KeyValueStoreDelegate, ProjectDelegate, WorktreeDelegate,
};
use fs::{Fs, RenameOptions};
use futures::{AsyncReadExt, io::BufReader, lock::Mutex};
use gpui::{BackgroundExecutor, SharedString};
use language::{BinaryStatus, LanguageName, language_settings::AllLanguageSettings};
use project::project_settings::ProjectSettings;
use semver::Version;
use std::{
    env,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, OnceLock},
};
use task::{SpawnInTerminal, ZedDebugConfig};
use url::Url;
use util::{
    archive::extract_zip, fs::make_file_executable, maybe, paths::PathStyle, rel_path::RelPath,
};
use wasmtime::component::{Linker, Resource};

pub const MIN_VERSION: Version = Version::new(0, 8, 0);
pub const MAX_VERSION: Version = Version::new(0, 8, 0);

wasmtime::component::bindgen!({
    imports: {
        default: async | trappable,
    },
    exports: {
        default: async,
    },
    path: "../extension_api/wit/since_v0.8.0",
    with: {
         "worktree": ExtensionWorktree,
         "project": ExtensionProject,
         "key-value-store": ExtensionKeyValueStore,
         "zed:extension/http-client.http-response-stream": ExtensionHttpResponseStream
    },
});

pub use self::zed::extension::*;

mod settings {
    #![allow(dead_code)]
    include!(concat!(env!("OUT_DIR"), "/since_v0.8.0/settings.rs"));
}

pub type ExtensionWorktree = Arc<dyn WorktreeDelegate>;
pub type ExtensionProject = Arc<dyn ProjectDelegate>;
pub type ExtensionKeyValueStore = Arc<dyn KeyValueStoreDelegate>;
pub type ExtensionHttpResponseStream = Arc<Mutex<::http_client::Response<AsyncBody>>>;

pub fn linker(executor: &BackgroundExecutor) -> &'static Linker<WasmState> {
    static LINKER: OnceLock<Linker<WasmState>> = OnceLock::new();
    LINKER.get_or_init(|| {
        super::new_linker(executor, |linker| {
            Extension::add_to_linker::<_, WasmState>(linker, |s| s)
        })
    })
}

impl From<Range> for std::ops::Range<usize> {
    fn from(range: Range) -> Self {
        let start = range.start as usize;
        let end = range.end as usize;
        start..end
    }
}

impl From<Command> for extension::Command {
    fn from(value: Command) -> Self {
        Self {
            command: value.command.into(),
            args: value.args,
            env: value.env,
        }
    }
}

impl From<StartDebuggingRequestArgumentsRequest>
    for extension::StartDebuggingRequestArgumentsRequest
{
    fn from(value: StartDebuggingRequestArgumentsRequest) -> Self {
        match value {
            StartDebuggingRequestArgumentsRequest::Launch => Self::Launch,
            StartDebuggingRequestArgumentsRequest::Attach => Self::Attach,
        }
    }
}
impl TryFrom<dap::StartDebuggingRequestArguments> for extension::StartDebuggingRequestArguments {
    type Error = anyhow::Error;

    fn try_from(value: dap::StartDebuggingRequestArguments) -> Result<Self, Self::Error> {
        Ok(Self {
            configuration: serde_json::from_str(&value.configuration)?,
            request: value.request.into(),
        })
    }
}
impl From<dap::IpAddress> for IpAddr {
    fn from(value: dap::IpAddress) -> Self {
        match value {
            dap::IpAddress::Ipv4((a, b, c, d)) => IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
            dap::IpAddress::Ipv6((a, b, c, d, e, f, g, h)) => {
                IpAddr::V6(Ipv6Addr::new(a, b, c, d, e, f, g, h))
            }
        }
    }
}

impl From<IpAddr> for dap::IpAddress {
    fn from(value: IpAddr) -> Self {
        match value {
            IpAddr::V4(v4) => {
                let [a, b, c, d] = v4.octets();
                Self::Ipv4((a, b, c, d))
            }
            IpAddr::V6(v6) => {
                let [a, b, c, d, e, f, g, h] = v6.segments();
                Self::Ipv6((a, b, c, d, e, f, g, h))
            }
        }
    }
}

impl From<dap::TcpArguments> for extension::TcpArguments {
    fn from(value: dap::TcpArguments) -> Self {
        Self {
            host: value.host.into(),
            port: value.port,
            timeout: value.timeout,
            stdio_proxy: None,
        }
    }
}

impl From<extension::TcpArgumentsTemplate> for dap::TcpArgumentsTemplate {
    fn from(value: extension::TcpArgumentsTemplate) -> Self {
        Self {
            host: value.host.map(Into::into),
            port: value.port,
            timeout: value.timeout,
        }
    }
}

impl From<dap::TcpArgumentsTemplate> for extension::TcpArgumentsTemplate {
    fn from(value: dap::TcpArgumentsTemplate) -> Self {
        Self {
            host: value.host.map(Into::into),
            port: value.port,
            timeout: value.timeout,
        }
    }
}

impl TryFrom<extension::DebugTaskDefinition> for DebugTaskDefinition {
    type Error = anyhow::Error;
    fn try_from(value: extension::DebugTaskDefinition) -> Result<Self, Self::Error> {
        Ok(Self {
            label: value.label.to_string(),
            adapter: value.adapter.to_string(),
            config: value.config.to_string(),
            tcp_connection: value.tcp_connection.map(Into::into),
        })
    }
}

impl From<task::DebugRequest> for DebugRequest {
    fn from(value: task::DebugRequest) -> Self {
        match value {
            task::DebugRequest::Launch(launch_request) => Self::Launch(launch_request.into()),
            task::DebugRequest::Attach(attach_request) => Self::Attach(attach_request.into()),
        }
    }
}

impl From<DebugRequest> for task::DebugRequest {
    fn from(value: DebugRequest) -> Self {
        match value {
            DebugRequest::Launch(launch_request) => Self::Launch(launch_request.into()),
            DebugRequest::Attach(attach_request) => Self::Attach(attach_request.into()),
        }
    }
}

impl From<task::LaunchRequest> for LaunchRequest {
    fn from(value: task::LaunchRequest) -> Self {
        Self {
            program: value.program,
            cwd: value.cwd.map(|p| p.to_string_lossy().into_owned()),
            args: value.args,
            envs: value.env.into_iter().collect(),
        }
    }
}

impl From<task::AttachRequest> for AttachRequest {
    fn from(value: task::AttachRequest) -> Self {
        Self {
            process_id: value.process_id,
        }
    }
}

impl From<LaunchRequest> for task::LaunchRequest {
    fn from(value: LaunchRequest) -> Self {
        Self {
            program: value.program,
            cwd: value.cwd.map(|p| p.into()),
            args: value.args,
            env: value.envs.into_iter().collect(),
        }
    }
}
impl From<AttachRequest> for task::AttachRequest {
    fn from(value: AttachRequest) -> Self {
        Self {
            process_id: value.process_id,
        }
    }
}

impl From<ZedDebugConfig> for DebugConfig {
    fn from(value: ZedDebugConfig) -> Self {
        Self {
            label: value.label.into(),
            adapter: value.adapter.into(),
            request: value.request.into(),
            stop_on_entry: value.stop_on_entry,
        }
    }
}
impl TryFrom<DebugAdapterBinary> for extension::DebugAdapterBinary {
    type Error = anyhow::Error;
    fn try_from(value: DebugAdapterBinary) -> Result<Self, Self::Error> {
        Ok(Self {
            command: value.command,
            arguments: value.arguments,
            envs: value.envs.into_iter().collect(),
            cwd: value.cwd.map(|s| s.into()),
            connection: value.connection.map(Into::into),
            request_args: value.request_args.try_into()?,
        })
    }
}

impl From<dap::BuildTaskDefinition> for extension::BuildTaskDefinition {
    fn from(value: dap::BuildTaskDefinition) -> Self {
        match value {
            dap::BuildTaskDefinition::ByName(name) => Self::ByName(name.into()),
            dap::BuildTaskDefinition::Template(build_task_template) => Self::Template {
                task_template: build_task_template.template.into(),
                locator_name: build_task_template.locator_name.map(SharedString::from),
            },
        }
    }
}

impl From<extension::BuildTaskDefinition> for dap::BuildTaskDefinition {
    fn from(value: extension::BuildTaskDefinition) -> Self {
        match value {
            extension::BuildTaskDefinition::ByName(name) => Self::ByName(name.into()),
            extension::BuildTaskDefinition::Template {
                task_template,
                locator_name,
            } => Self::Template(dap::BuildTaskDefinitionTemplatePayload {
                template: task_template.into(),
                locator_name: locator_name.map(String::from),
            }),
        }
    }
}
impl From<BuildTaskTemplate> for extension::BuildTaskTemplate {
    fn from(value: BuildTaskTemplate) -> Self {
        Self {
            label: value.label,
            command: value.command,
            args: value.args,
            env: value.env.into_iter().collect(),
            cwd: value.cwd,
            ..Default::default()
        }
    }
}
impl From<extension::BuildTaskTemplate> for BuildTaskTemplate {
    fn from(value: extension::BuildTaskTemplate) -> Self {
        Self {
            label: value.label,
            command: value.command,
            args: value.args,
            env: value.env.into_iter().collect(),
            cwd: value.cwd,
        }
    }
}

impl TryFrom<DebugScenario> for extension::DebugScenario {
    type Error = anyhow::Error;

    fn try_from(value: DebugScenario) -> std::result::Result<Self, Self::Error> {
        Ok(Self {
            adapter: value.adapter.into(),
            label: value.label.into(),
            build: value.build.map(Into::into),
            config: serde_json::Value::from_str(&value.config)?,
            tcp_connection: value.tcp_connection.map(Into::into),
        })
    }
}

impl From<extension::DebugScenario> for DebugScenario {
    fn from(value: extension::DebugScenario) -> Self {
        Self {
            adapter: value.adapter.into(),
            label: value.label.into(),
            build: value.build.map(Into::into),
            config: value.config.to_string(),
            tcp_connection: value.tcp_connection.map(Into::into),
        }
    }
}

impl TryFrom<SpawnInTerminal> for ResolvedTask {
    type Error = anyhow::Error;

    fn try_from(value: SpawnInTerminal) -> Result<Self, Self::Error> {
        Ok(Self {
            label: value.label,
            command: value.command.context("missing command")?,
            args: value.args,
            env: value.env.into_iter().collect(),
            cwd: value.cwd.map(|s| {
                let s = s.to_string_lossy();
                if cfg!(target_os = "windows") {
                    s.replace('\\', "/")
                } else {
                    s.into_owned()
                }
            }),
        })
    }
}

impl From<CodeLabel> for extension::CodeLabel {
    fn from(value: CodeLabel) -> Self {
        Self {
            code: value.code,
            spans: value.spans.into_iter().map(Into::into).collect(),
            filter_range: value.filter_range.into(),
        }
    }
}

impl From<CodeLabelSpan> for extension::CodeLabelSpan {
    fn from(value: CodeLabelSpan) -> Self {
        match value {
            CodeLabelSpan::CodeRange(range) => Self::CodeRange(range.into()),
            CodeLabelSpan::Literal(literal) => Self::Literal(literal.into()),
        }
    }
}

impl From<CodeLabelSpanLiteral> for extension::CodeLabelSpanLiteral {
    fn from(value: CodeLabelSpanLiteral) -> Self {
        Self {
            text: value.text,
            highlight_name: value.highlight_name,
        }
    }
}

impl From<extension::Completion> for Completion {
    fn from(value: extension::Completion) -> Self {
        Self {
            label: value.label,
            label_details: value.label_details.map(Into::into),
            detail: value.detail,
            kind: value.kind.map(Into::into),
            insert_text_format: value.insert_text_format.map(Into::into),
        }
    }
}

impl From<extension::CompletionLabelDetails> for CompletionLabelDetails {
    fn from(value: extension::CompletionLabelDetails) -> Self {
        Self {
            detail: value.detail,
            description: value.description,
        }
    }
}

impl From<extension::CompletionKind> for CompletionKind {
    fn from(value: extension::CompletionKind) -> Self {
        match value {
            extension::CompletionKind::Text => Self::Text,
            extension::CompletionKind::Method => Self::Method,
            extension::CompletionKind::Function => Self::Function,
            extension::CompletionKind::Constructor => Self::Constructor,
            extension::CompletionKind::Field => Self::Field,
            extension::CompletionKind::Variable => Self::Variable,
            extension::CompletionKind::Class => Self::Class,
            extension::CompletionKind::Interface => Self::Interface,
            extension::CompletionKind::Module => Self::Module,
            extension::CompletionKind::Property => Self::Property,
            extension::CompletionKind::Unit => Self::Unit,
            extension::CompletionKind::Value => Self::Value,
            extension::CompletionKind::Enum => Self::Enum,
            extension::CompletionKind::Keyword => Self::Keyword,
            extension::CompletionKind::Snippet => Self::Snippet,
            extension::CompletionKind::Color => Self::Color,
            extension::CompletionKind::File => Self::File,
            extension::CompletionKind::Reference => Self::Reference,
            extension::CompletionKind::Folder => Self::Folder,
            extension::CompletionKind::EnumMember => Self::EnumMember,
            extension::CompletionKind::Constant => Self::Constant,
            extension::CompletionKind::Struct => Self::Struct,
            extension::CompletionKind::Event => Self::Event,
            extension::CompletionKind::Operator => Self::Operator,
            extension::CompletionKind::TypeParameter => Self::TypeParameter,
            extension::CompletionKind::Other(value) => Self::Other(value),
        }
    }
}

impl From<extension::InsertTextFormat> for InsertTextFormat {
    fn from(value: extension::InsertTextFormat) -> Self {
        match value {
            extension::InsertTextFormat::PlainText => Self::PlainText,
            extension::InsertTextFormat::Snippet => Self::Snippet,
            extension::InsertTextFormat::Other(value) => Self::Other(value),
        }
    }
}

impl From<extension::Symbol> for Symbol {
    fn from(value: extension::Symbol) -> Self {
        Self {
            kind: value.kind.into(),
            name: value.name,
            container_name: value.container_name,
        }
    }
}

impl From<extension::SymbolKind> for SymbolKind {
    fn from(value: extension::SymbolKind) -> Self {
        match value {
            extension::SymbolKind::File => Self::File,
            extension::SymbolKind::Module => Self::Module,
            extension::SymbolKind::Namespace => Self::Namespace,
            extension::SymbolKind::Package => Self::Package,
            extension::SymbolKind::Class => Self::Class,
            extension::SymbolKind::Method => Self::Method,
            extension::SymbolKind::Property => Self::Property,
            extension::SymbolKind::Field => Self::Field,
            extension::SymbolKind::Constructor => Self::Constructor,
            extension::SymbolKind::Enum => Self::Enum,
            extension::SymbolKind::Interface => Self::Interface,
            extension::SymbolKind::Function => Self::Function,
            extension::SymbolKind::Variable => Self::Variable,
            extension::SymbolKind::Constant => Self::Constant,
            extension::SymbolKind::String => Self::String,
            extension::SymbolKind::Number => Self::Number,
            extension::SymbolKind::Boolean => Self::Boolean,
            extension::SymbolKind::Array => Self::Array,
            extension::SymbolKind::Object => Self::Object,
            extension::SymbolKind::Key => Self::Key,
            extension::SymbolKind::Null => Self::Null,
            extension::SymbolKind::EnumMember => Self::EnumMember,
            extension::SymbolKind::Struct => Self::Struct,
            extension::SymbolKind::Event => Self::Event,
            extension::SymbolKind::Operator => Self::Operator,
            extension::SymbolKind::TypeParameter => Self::TypeParameter,
            extension::SymbolKind::Other(value) => Self::Other(value),
        }
    }
}

impl TryFrom<ContextServerConfiguration> for extension::ContextServerConfiguration {
    type Error = anyhow::Error;

    fn try_from(value: ContextServerConfiguration) -> Result<Self, Self::Error> {
        let settings_schema: serde_json::Value = serde_json::from_str(&value.settings_schema)
            .context("Failed to parse settings_schema")?;

        Ok(Self {
            installation_instructions: value.installation_instructions,
            default_settings: value.default_settings,
            settings_schema,
        })
    }
}

impl HostKeyValueStore for WasmState {
    async fn insert(
        &mut self,
        kv_store: Resource<ExtensionKeyValueStore>,
        key: String,
        value: String,
    ) -> wasmtime::Result<Result<(), String>> {
        let kv_store = self.table.get(&kv_store)?;
        kv_store.insert(key, value).await.to_wasmtime_result()
    }

    async fn drop(&mut self, _worktree: Resource<ExtensionKeyValueStore>) -> wasmtime::Result<()> {
        // We only ever hand out borrows of key-value stores.
        Ok(())
    }
}

impl HostProject for WasmState {
    async fn worktree_ids(
        &mut self,
        project: Resource<ExtensionProject>,
    ) -> wasmtime::Result<Vec<u64>> {
        let project = self.table.get(&project)?;
        Ok(project.worktree_ids())
    }

    async fn drop(&mut self, _project: Resource<Project>) -> wasmtime::Result<()> {
        // We only ever hand out borrows of projects.
        Ok(())
    }
}

impl HostWorktree for WasmState {
    async fn id(&mut self, delegate: Resource<Arc<dyn WorktreeDelegate>>) -> wasmtime::Result<u64> {
        let delegate = self.table.get(&delegate)?;
        Ok(delegate.id())
    }

    async fn root_path(
        &mut self,
        delegate: Resource<Arc<dyn WorktreeDelegate>>,
    ) -> wasmtime::Result<String> {
        let delegate = self.table.get(&delegate)?;
        Ok(delegate.root_path())
    }

    async fn read_text_file(
        &mut self,
        delegate: Resource<Arc<dyn WorktreeDelegate>>,
        path: String,
    ) -> wasmtime::Result<Result<String, String>> {
        let delegate = self.table.get(&delegate)?;
        Ok(delegate
            .read_text_file(
                &RelPath::new(Path::new(&path), PathStyle::Unix).into_wasmtime_result()?,
            )
            .await
            .map_err(|error| error.to_string()))
    }

    async fn shell_env(
        &mut self,
        delegate: Resource<Arc<dyn WorktreeDelegate>>,
    ) -> wasmtime::Result<EnvVars> {
        let delegate = self.table.get(&delegate)?;
        Ok(delegate.shell_env().await.into_iter().collect())
    }

    async fn which(
        &mut self,
        delegate: Resource<Arc<dyn WorktreeDelegate>>,
        binary_name: String,
    ) -> wasmtime::Result<Option<String>> {
        let delegate = self.table.get(&delegate)?;
        Ok(delegate.which(binary_name).await)
    }

    async fn drop(&mut self, _worktree: Resource<Worktree>) -> wasmtime::Result<()> {
        // We only ever hand out borrows of worktrees.
        Ok(())
    }
}

impl common::Host for WasmState {}

impl http_client::Host for WasmState {
    async fn fetch(
        &mut self,
        request: http_client::HttpRequest,
    ) -> wasmtime::Result<Result<http_client::HttpResponse, String>> {
        maybe!(async {
            let url = &request.url;
            let request = convert_request(&request)?;
            let mut response = self.host.http_client.send(request).await?;

            if response.status().is_client_error() || response.status().is_server_error() {
                bail!("failed to fetch '{url}': status code {}", response.status())
            }
            convert_response(&mut response).await
        })
        .await
        .to_wasmtime_result()
    }

    async fn fetch_stream(
        &mut self,
        request: http_client::HttpRequest,
    ) -> wasmtime::Result<Result<Resource<ExtensionHttpResponseStream>, String>> {
        let request = convert_request(&request).into_wasmtime_result()?;
        let response = self.host.http_client.send(request);
        maybe!(async {
            let response = response.await?;
            let stream = Arc::new(Mutex::new(response));
            let resource = self.table.push(stream)?;
            Ok(resource)
        })
        .await
        .to_wasmtime_result()
    }
}

impl http_client::HostHttpResponseStream for WasmState {
    async fn next_chunk(
        &mut self,
        resource: Resource<ExtensionHttpResponseStream>,
    ) -> wasmtime::Result<Result<Option<Vec<u8>>, String>> {
        let stream = self.table.get(&resource)?.clone();
        maybe!(async move {
            let mut response = stream.lock().await;
            let mut buffer = vec![0; 8192]; // 8KB buffer
            let bytes_read = response.body_mut().read(&mut buffer).await?;
            if bytes_read == 0 {
                Ok(None)
            } else {
                buffer.truncate(bytes_read);
                Ok(Some(buffer))
            }
        })
        .await
        .to_wasmtime_result()
    }

    async fn drop(
        &mut self,
        _resource: Resource<ExtensionHttpResponseStream>,
    ) -> wasmtime::Result<()> {
        Ok(())
    }
}

impl From<http_client::HttpMethod> for ::http_client::Method {
    fn from(value: http_client::HttpMethod) -> Self {
        match value {
            http_client::HttpMethod::Get => Self::GET,
            http_client::HttpMethod::Post => Self::POST,
            http_client::HttpMethod::Put => Self::PUT,
            http_client::HttpMethod::Delete => Self::DELETE,
            http_client::HttpMethod::Head => Self::HEAD,
            http_client::HttpMethod::Options => Self::OPTIONS,
            http_client::HttpMethod::Patch => Self::PATCH,
        }
    }
}

fn convert_request(
    extension_request: &http_client::HttpRequest,
) -> anyhow::Result<::http_client::Request<AsyncBody>> {
    let mut request = ::http_client::Request::builder()
        .method(::http_client::Method::from(extension_request.method))
        .uri(&extension_request.url)
        .follow_redirects(match extension_request.redirect_policy {
            http_client::RedirectPolicy::NoFollow => ::http_client::RedirectPolicy::NoFollow,
            http_client::RedirectPolicy::FollowLimit(limit) => {
                ::http_client::RedirectPolicy::FollowLimit(limit)
            }
            http_client::RedirectPolicy::FollowAll => ::http_client::RedirectPolicy::FollowAll,
        });
    for (key, value) in &extension_request.headers {
        request = request.header(key, value);
    }
    let body = extension_request
        .body
        .clone()
        .map(AsyncBody::from)
        .unwrap_or_default();
    request.body(body).map_err(anyhow::Error::from)
}

async fn convert_response(
    response: &mut ::http_client::Response<AsyncBody>,
) -> anyhow::Result<http_client::HttpResponse> {
    let mut extension_response = http_client::HttpResponse {
        body: Vec::new(),
        headers: Vec::new(),
    };

    for (key, value) in response.headers() {
        extension_response
            .headers
            .push((key.to_string(), value.to_str().unwrap_or("").to_string()));
    }

    response
        .body_mut()
        .read_to_end(&mut extension_response.body)
        .await?;

    Ok(extension_response)
}

impl nodejs::Host for WasmState {
    async fn node_binary_path(&mut self) -> wasmtime::Result<Result<String, String>> {
        self.execute_node_command(node_runtime::NodeBinaryPath, "Locate Node.js".into())
            .await
            .map(|path| path.to_string_lossy().into_owned())
            .to_wasmtime_result()
    }

    async fn npm_package_latest_version(
        &mut self,
        package_name: String,
    ) -> wasmtime::Result<Result<String, String>> {
        let reason = format!("Find the latest version of {package_name}");
        self.execute_node_command(
            node_runtime::LatestNpmPackageVersion {
                package: package_name,
                requirement: None,
            },
            reason,
        )
        .await
        .map(|v| v.to_string())
        .to_wasmtime_result()
    }

    async fn npm_package_installed_version(
        &mut self,
        package_name: String,
    ) -> wasmtime::Result<Result<Option<String>, String>> {
        let store = self.host.managed_resources.clone();
        let bill = managed_resources::ResourceExecutionBill {
            root: managed_resources::ExecutionBillRoot::Extension {
                id: self.manifest.id.clone().into(),
            },
            reasoning: vec![format!("Find the installed version of {package_name}").into()],
            source: self.language_server_status_source,
        };
        #[expect(
            clippy::async_yields_async,
            reason = "Await acquisition outside the shared main-thread message queue so approvals do not block other calls"
        )]
        let acquisition = self
            .on_main_thread(async move |cx| {
                managed_resources::ManagedResourceStore::acquire::<node_runtime::Npm>(
                    &store,
                    "node".into(),
                    bill,
                    cx,
                )
            })
            .await;
        let directory = self.work_dir();
        async move {
            acquisition
                .await?
                .installed_package_version(&directory, &package_name)
                .await
        }
        .await
        .map(|option| option.map(|version| version.to_string()))
        .to_wasmtime_result()
    }

    async fn npm_install_package(
        &mut self,
        package_name: String,
        version: String,
    ) -> wasmtime::Result<Result<(), String>> {
        self.capability_granter
            .grant_npm_install_package(&package_name)
            .into_wasmtime_result()?;

        let reason = format!("Install npm package {package_name}@{version}");
        self.execute_node_command(
            node_runtime::InstallNpmPackages {
                directory: self.work_dir(),
                packages: vec![(package_name, version)],
            },
            reason,
        )
        .await
        .to_wasmtime_result()
    }
}

impl WasmState {
    async fn execute_node_command<Output: Send + 'static>(
        &mut self,
        command: impl managed_resources::ManagedResourceCommand<
            node_runtime::Npm,
            Output = Result<Output>,
        > + Send,
        reason: String,
    ) -> Result<Output> {
        let store = self.host.managed_resources.clone();
        let bill = managed_resources::ResourceExecutionBill {
            root: managed_resources::ExecutionBillRoot::Extension {
                id: self.manifest.id.clone().into(),
            },
            reasoning: vec![reason.into()],
            source: self.language_server_status_source,
        };
        #[expect(
            clippy::async_yields_async,
            reason = "Await execution outside the shared main-thread message queue so approvals do not block other calls"
        )]
        let task = self
            .on_main_thread(async move |cx| {
                managed_resources::ManagedResourceStore::execute::<node_runtime::Npm, _>(
                    &store,
                    "node".into(),
                    command,
                    bill,
                    cx,
                )
            })
            .await;
        task.await?
    }
}

#[async_trait]
impl lsp::Host for WasmState {}

#[cfg(all(test, unix))]
mod npm_tests {
    use super::*;
    use crate::{capability_granter::CapabilityGranter, wasm_host::WasmHost};
    use gpui::{AppContext as _, Task, TestAppContext, UpdateGlobal as _};
    use managed_resources::{
        ExecutionBillRoot, ManagedResourceStore, ResourcePermission, ResourcePermissionRequest,
    };
    use node_runtime::Npm;
    use serde_json::json;
    use std::{cell::Cell, os::unix::fs::PermissionsExt, rc::Rc};

    #[gpui::test]
    async fn node_operations_check_host_permissions(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = util::test::TempTree::new(json!({"test-extension": {
            "node_modules": {"test-package": {"package.json": "{\"version\":\"1.0.7\"}"}}
        }}));
        let node = directory.path().join("node");
        let npm = directory.path().join("npm");
        for path in [&node, &npm] {
            std::fs::write(
                path,
                r#"#!/bin/sh
echo called >> "$0.calls"
for arg in "$@"; do
  case "$arg" in
    install) printf '%s\n' "$@" > "$0.args"; exit 0;;
    info) echo '{"dist-tags":{"latest":"2.3.4"},"versions":["2.3.4"]}'; exit 0;;
    config) echo '{}'; exit 0;;
  esac
done
echo v22.0.0
"#,
            )
            .expect("write executable");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
                .expect("make executable");
        }
        let allow = Rc::new(Cell::new(false));
        let approvals = Rc::new(Cell::new(0));
        let host = cx.update(|cx| {
            let settings = ::settings::SettingsStore::test(cx);
            cx.set_global(settings);
            release_channel::init(Version::new(0, 0, 0), cx);
            extension::init(cx);
            gpui_tokio::init(cx);
            let store = cx.new(|_| {
                let allow = allow.clone();
                let approvals = approvals.clone();
                ManagedResourceStore::new(Default::default(), move |request, _| {
                    let ResourcePermissionRequest::ExecuteCommand { bill, .. } = request else {
                        panic!("configured Node must not require management");
                    };
                    assert_eq!(
                        bill.root,
                        ExecutionBillRoot::Extension {
                            id: "test-extension".into()
                        }
                    );
                    approvals.set(approvals.get() + 1);
                    Task::ready(if allow.get() {
                        ResourcePermission::Allowed
                    } else {
                        ResourcePermission::Denied
                    })
                })
            });
            cx.set_http_client(Arc::new(::http_client::BlockedHttpClient));
            WasmHost::new(
                fs::FakeFs::new(cx.background_executor().clone()),
                Arc::new(::http_client::BlockedHttpClient),
                store,
                Arc::new(extension::ExtensionHostProxy::default()),
                directory.path().to_path_buf(),
                cx,
            )
        });
        let configure = |cx: &mut TestAppContext, node: &std::path::Path, npm: &std::path::Path| {
            cx.update(|cx| {
                ::settings::SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.node = Some(::settings::NodeBinarySettings {
                            path: Some(node.to_string_lossy().into_owned()),
                            npm_path: Some(npm.to_string_lossy().into_owned()),
                            ..Default::default()
                        });
                    });
                })
            });
        };
        configure(cx, &directory.path().join("missing-node"), &npm);
        let manifest: Arc<extension::ExtensionManifest> = Arc::new(
            serde_json::from_value(json!({
                "id": "test-extension", "name": "Test", "version": "1.0.0", "schema_version": 1
            }))
            .expect("manifest"),
        );
        let mut state = WasmState {
            capability_granter: CapabilityGranter::new(Vec::new(), manifest.clone()),
            manifest: manifest.clone(),
            host,
            table: wasmtime::component::ResourceTable::new(),
            ctx: wasmtime_wasi::WasiCtxBuilder::new().build(),
            language_server_status_source: None,
        };
        assert!(
            ManagedResourceStore::acquire::<Npm>(
                &cx.new(|_| ManagedResourceStore::default()),
                "node".into(),
                managed_resources::ResourceExecutionBill {
                    root: ExecutionBillRoot::Extension {
                        id: "test-extension".into()
                    },
                    reasoning: vec![],
                    source: None,
                },
                &mut cx.to_async(),
            )
            .await
            .is_err(),
            "an installed package must not bypass runtime acquisition"
        );
        assert!(
            nodejs::Host::npm_package_installed_version(&mut state, "test-package".into())
                .await
                .expect("host response")
                .is_err(),
            "the host must acquire a runtime even when the package exists"
        );
        assert_eq!(approvals.get(), 0);
        configure(cx, &node, &npm);
        let rejected =
            nodejs::Host::npm_install_package(&mut state, "test-package".into(), "1.2.3".into())
                .await;
        assert!(rejected.is_err());
        assert_eq!(approvals.get(), 0);
        state.capability_granter = CapabilityGranter::new(
            vec![
                serde_json::from_value(json!({
                    "kind": "npm:install", "package": "test-package"
                }))
                .expect("capability"),
            ],
            manifest,
        );
        let rejected =
            nodejs::Host::npm_install_package(&mut state, "test-package".into(), "1.2.3".into())
                .await
                .expect("host response");
        assert!(rejected.is_err());
        assert_eq!(approvals.get(), 1);
        assert!(!directory.path().join("npm.args").exists());
        allow.set(true);
        nodejs::Host::npm_install_package(&mut state, "test-package".into(), "1.2.3".into())
            .await
            .expect("host response")
            .expect("installation");
        assert_eq!(approvals.get(), 2);
        let arguments =
            std::fs::read_to_string(directory.path().join("npm.args")).expect("npm ran");
        assert!(
            arguments
                .lines()
                .any(|argument| argument == "test-package@1.2.3")
        );
        assert!(
            arguments
                .lines()
                .any(|argument| argument == state.work_dir().to_str().expect("path"))
        );
        allow.set(false);
        assert!(
            nodejs::Host::node_binary_path(&mut state)
                .await
                .expect("host response")
                .is_err()
        );
        let calls = std::fs::read_to_string(directory.path().join("npm.calls")).expect("npm calls");
        assert!(
            nodejs::Host::npm_package_latest_version(&mut state, "test-package".into())
                .await
                .expect("host response")
                .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("npm.calls")).expect("npm calls"),
            calls
        );
        assert_eq!(approvals.get(), 4);
        allow.set(true);
        assert_eq!(
            nodejs::Host::node_binary_path(&mut state)
                .await
                .expect("host response")
                .expect("node path"),
            directory.path().join("node").to_string_lossy()
        );
        assert_eq!(
            nodejs::Host::npm_package_latest_version(&mut state, "test-package".into())
                .await
                .expect("host response")
                .expect("registry lookup"),
            "2.3.4"
        );
        assert_eq!(approvals.get(), 6);
        allow.set(false);
        assert_eq!(
            nodejs::Host::npm_package_installed_version(&mut state, "test-package".into())
                .await
                .expect("host response")
                .expect("runtime lookup"),
            Some("1.0.7".into())
        );
        assert_eq!(
            nodejs::Host::npm_package_installed_version(&mut state, "missing-package".into())
                .await
                .expect("host response")
                .expect("runtime lookup"),
            None
        );
        assert_eq!(approvals.get(), 6, "metadata needs no command approval");
        std::fs::write(
            state
                .work_dir()
                .join("node_modules/test-package/package.json"),
            "not JSON",
        )
        .expect("corrupt metadata");
        assert!(
            nodejs::Host::npm_package_installed_version(&mut state, "test-package".into())
                .await
                .expect("host response")
                .is_err()
        );
        configure(cx, &directory.path().join("missing-node"), &npm);
        assert!(
            nodejs::Host::npm_package_installed_version(&mut state, "missing-package".into())
                .await
                .expect("host response")
                .is_err(),
            "cached runtime must not bypass new settings"
        );
        assert_eq!(approvals.get(), 6);
    }
}

impl From<::github_releases::GithubRelease> for github::GithubRelease {
    fn from(value: ::github_releases::GithubRelease) -> Self {
        Self {
            version: value.tag_name,
            assets: value.assets.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<::github_releases::GithubReleaseAsset> for github::GithubReleaseAsset {
    fn from(value: ::github_releases::GithubReleaseAsset) -> Self {
        Self {
            name: value.name,
            download_url: value.browser_download_url,
            digest: value.digest,
        }
    }
}

impl github::Host for WasmState {
    async fn latest_github_release(
        &mut self,
        repo: String,
        options: github::GithubReleaseOptions,
    ) -> wasmtime::Result<Result<github::GithubRelease, String>> {
        maybe!(async {
            let release = ::github_releases::latest_github_release(
                &repo,
                options.require_assets,
                options.pre_release,
                self.host.http_client.clone(),
            )
            .await?;
            Ok(release.into())
        })
        .await
        .to_wasmtime_result()
    }

    async fn github_release_by_tag_name(
        &mut self,
        repo: String,
        tag: String,
    ) -> wasmtime::Result<Result<github::GithubRelease, String>> {
        maybe!(async {
            let release = ::github_releases::get_release_by_tag_name(
                &repo,
                &tag,
                self.host.http_client.clone(),
            )
            .await?;
            Ok(release.into())
        })
        .await
        .to_wasmtime_result()
    }
}

impl platform::Host for WasmState {
    async fn current_platform(
        &mut self,
    ) -> wasmtime::Result<(platform::Os, platform::Architecture)> {
        Ok((
            match env::consts::OS {
                "macos" => platform::Os::Mac,
                "linux" => platform::Os::Linux,
                "windows" => platform::Os::Windows,
                _ => return Err(wasmtime::Error::msg("unsupported os")),
            },
            match env::consts::ARCH {
                "aarch64" => platform::Architecture::Aarch64,
                "x86_64" => platform::Architecture::X8664,
                _ => return Err(wasmtime::Error::msg("unsupported architecture")),
            },
        ))
    }
}

impl From<std::process::Output> for process::Output {
    fn from(output: std::process::Output) -> Self {
        Self {
            status: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }
    }
}

impl process::Host for WasmState {
    async fn run_command(
        &mut self,
        command: process::Command,
    ) -> wasmtime::Result<Result<process::Output, String>> {
        maybe!(async {
            self.capability_granter
                .grant_exec(&command.command, &command.args)?;

            let output = util::command::new_command(command.command.as_str())
                .args(&command.args)
                .envs(command.env)
                .output()
                .await?;

            Ok(output.into())
        })
        .await
        .to_wasmtime_result()
    }
}

#[async_trait]
impl slash_command::Host for WasmState {}

#[async_trait]
impl context_server::Host for WasmState {}

impl dap::Host for WasmState {
    async fn resolve_tcp_template(
        &mut self,
        template: dap::TcpArgumentsTemplate,
    ) -> wasmtime::Result<Result<dap::TcpArguments, String>> {
        maybe!(async {
            let (host, port, timeout) =
                ::dap::configure_tcp_connection(task::TcpArgumentsTemplate {
                    port: template.port,
                    host: template.host.map(Into::into),
                    timeout: template.timeout,
                })
                .await?;
            Ok(dap::TcpArguments {
                port,
                host: host.into(),
                timeout,
            })
        })
        .await
        .to_wasmtime_result()
    }
}

impl ExtensionImports for WasmState {
    async fn get_settings(
        &mut self,
        location: Option<self::SettingsLocation>,
        category: String,
        key: Option<String>,
    ) -> wasmtime::Result<Result<String, String>> {
        self.on_main_thread(async move |cx| {
            let path = location
                .as_ref()
                .and_then(|location| RelPath::new(Path::new(&location.path), PathStyle::Unix).ok());
            let location = path
                .as_ref()
                .zip(location.as_ref())
                .map(|(path, location)| ::settings::SettingsLocation {
                    worktree_id: WorktreeId::from_proto(location.worktree_id),
                    path,
                });

            cx.update(|cx| match category.as_str() {
                "language" => {
                    let key = key.map(|k| LanguageName::new(&k));
                    let settings =
                        AllLanguageSettings::get(location, cx).language(location, key.as_ref(), cx);
                    Ok(serde_json::to_string(&settings::LanguageSettings {
                        tab_size: settings.tab_size,
                        hard_tabs: settings.hard_tabs,
                        preferred_line_length: settings.preferred_line_length,
                    })?)
                }
                "lsp" => {
                    let settings = key
                        .and_then(|key| {
                            ProjectSettings::get(location, cx)
                                .lsp
                                .get(&::lsp::LanguageServerName::from_proto(key))
                        })
                        .cloned()
                        .unwrap_or_default();
                    Ok(serde_json::to_string(&settings::LspSettings {
                        binary: settings.binary.map(|binary| settings::CommandSettings {
                            path: binary.path,
                            arguments: binary.arguments,
                            env: binary.env.map(|env| env.into_iter().collect()),
                        }),
                        settings: settings.settings,
                        initialization_options: settings.initialization_options,
                    })?)
                }
                "context_servers" => {
                    let settings = key
                        .and_then(|key| {
                            ProjectSettings::get(location, cx)
                                .context_servers
                                .get(key.as_str())
                        })
                        .cloned()
                        .unwrap_or_else(|| {
                            project::project_settings::ContextServerSettings::default_extension()
                        });

                    match settings {
                        project::project_settings::ContextServerSettings::Stdio {
                            enabled: _,
                            command,
                            ..
                        } => Ok(serde_json::to_string(&settings::ContextServerSettings {
                            command: Some(settings::CommandSettings {
                                path: command.path.to_str().map(|path| path.to_string()),
                                arguments: Some(command.args),
                                env: command.env.map(|env| env.into_iter().collect()),
                            }),
                            settings: None,
                        })?),
                        project::project_settings::ContextServerSettings::Extension {
                            enabled: _,
                            settings,
                            ..
                        } => Ok(serde_json::to_string(&settings::ContextServerSettings {
                            command: None,
                            settings: Some(settings),
                        })?),
                        project::project_settings::ContextServerSettings::Http { .. } => {
                            bail!("remote context server settings not supported in 0.6.0")
                        }
                    }
                }
                _ => {
                    bail!("Unknown settings category: {}", category);
                }
            })
        })
        .await
        .to_wasmtime_result()
    }

    async fn set_language_server_installation_status(
        &mut self,
        server_name: String,
        status: LanguageServerInstallationStatus,
    ) -> wasmtime::Result<()> {
        let status = match status {
            LanguageServerInstallationStatus::CheckingForUpdate => BinaryStatus::CheckingForUpdate,
            LanguageServerInstallationStatus::Downloading => BinaryStatus::Downloading,
            LanguageServerInstallationStatus::None => BinaryStatus::None,
            LanguageServerInstallationStatus::Failed(error) => BinaryStatus::Failed { error },
        };

        self.host.proxy.update_language_server_status(
            self.language_server_status_source,
            ::lsp::LanguageServerName(server_name.into()),
            status,
        );

        Ok(())
    }

    async fn download_file(
        &mut self,
        url: String,
        path: String,
        file_type: DownloadedFileType,
    ) -> wasmtime::Result<Result<(), String>> {
        maybe!(async {
            let parsed_url = Url::parse(&url)?;
            self.capability_granter.grant_download_file(&parsed_url)?;

            let path = PathBuf::from(path);
            let extension_work_dir = self.host.work_dir.join(self.manifest.id.as_ref());

            self.host.fs.create_dir(&extension_work_dir).await?;

            let destination_path = self
                .host
                .writeable_path_from_extension(&self.manifest.id, &path)
                .await?;

            let mut response = self
                .host
                .http_client
                .get(&url, Default::default(), true)
                .await
                .context("downloading release")?;

            anyhow::ensure!(
                response.status().is_success(),
                "download failed with status {}",
                response.status()
            );
            let canonical_extension_work_dir =
                self.host.fs.canonicalize(&extension_work_dir).await?;
            write_download(
                self.host.fs.as_ref(),
                &canonical_extension_work_dir,
                &destination_path,
                &path,
                file_type,
                response.body_mut(),
            )
            .await?;

            Ok(())
        })
        .await
        .to_wasmtime_result()
    }

    async fn make_file_executable(&mut self, path: String) -> wasmtime::Result<Result<(), String>> {
        let path = self
            .host
            .writeable_path_from_extension(&self.manifest.id, Path::new(&path))
            .await
            .into_wasmtime_result()?;

        make_file_executable(&path)
            .await
            .with_context(|| format!("setting permissions for path {path:?}"))
            .to_wasmtime_result()
    }
}

/// Downloads to a staging directory first, because extensions treat an existing
/// destination as a finished download.
async fn write_download(
    fs: &dyn Fs,
    extension_work_dir: &Path,
    destination: &Path,
    path: &Path,
    file_type: DownloadedFileType,
    body: impl futures::AsyncRead + Send + Unpin,
) -> Result<()> {
    // Archives merge into a populated directory, and the work directory is held open by the
    // extension, so neither can be replaced by a staged copy.
    let write_in_place = destination == extension_work_dir
        || destination
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_some());
    if write_in_place {
        return extract_download(fs, destination, path, file_type, body).await;
    }

    let destination_parent = destination
        .parent()
        .with_context(|| format!("destination path has no parent: {destination:?}"))?;
    fs.create_dir(destination_parent).await?;
    let staging_directory = tempfile::Builder::new()
        .prefix(".tmp-extension-download-")
        .tempdir_in(destination_parent)
        .with_context(|| format!("creating staging directory in {destination_parent:?}"))?;
    let staged_path = staging_directory.path().join("download");
    extract_download(fs, &staged_path, path, file_type, body).await?;

    // Renaming over an existing directory fails on Windows.
    if destination.is_dir() {
        fs.remove_dir(destination, Default::default()).await?;
    }
    fs.rename(
        &staged_path,
        destination,
        RenameOptions {
            overwrite: true,
            ..Default::default()
        },
    )
    .await
    .with_context(|| format!("renaming {staged_path:?} to {destination:?}"))
}

async fn extract_download(
    fs: &dyn Fs,
    destination: &Path,
    path: &Path,
    file_type: DownloadedFileType,
    body: impl futures::AsyncRead + Send + Unpin,
) -> Result<()> {
    let mut body = BufReader::new(body);
    match file_type {
        DownloadedFileType::Uncompressed => {
            futures::pin_mut!(body);
            fs.create_file_with(destination, body).await?;
        }
        DownloadedFileType::Gzip => {
            let body = GzipDecoder::new(body);
            futures::pin_mut!(body);
            fs.create_file_with(destination, body).await?;
        }
        DownloadedFileType::GzipTar => {
            let mut tar_gz_bytes = Vec::new();
            body.read_to_end(&mut tar_gz_bytes).await?;
            let decompressed_bytes = GzipDecoder::new(BufReader::new(tar_gz_bytes.as_slice()));
            futures::pin_mut!(decompressed_bytes);
            fs.extract_tar_file(destination, Archive::new(decompressed_bytes))
                .await?;
        }
        DownloadedFileType::Zip => {
            futures::pin_mut!(body);
            extract_zip(destination, body)
                .await
                .with_context(|| format!("unzipping {path:?} archive"))?;
        }
        DownloadedFileType::Bzip2 => {
            let body = BzDecoder::new(body);
            futures::pin_mut!(body);
            fs.create_file_with(destination, body).await?;
        }
        DownloadedFileType::Bzip2Tar => {
            let mut tar_bz2_bytes = Vec::new();
            body.read_to_end(&mut tar_bz2_bytes).await?;
            let decompressed_bytes = BzDecoder::new(BufReader::new(tar_bz2_bytes.as_slice()));
            futures::pin_mut!(decompressed_bytes);
            fs.extract_tar_file(destination, Archive::new(decompressed_bytes))
                .await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::RealFs;
    use gpui::TestAppContext;

    // A stored zip entry holding "hello", followed by the signature that starts the next record.
    fn zip_bytes(next_signature: &[u8]) -> Vec<u8> {
        let mut bytes = b"PK\x03\x04\x14\0\0\0\0\0\0\0\0\0\x86\xa6\x10\x36\x05\0\0\0\x05\0\0\0\x05\0\0\0a.txthello".to_vec();
        bytes.extend_from_slice(next_signature);
        bytes
    }

    #[gpui::test]
    async fn test_interrupted_download_is_not_kept(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let fs = RealFs::new(None, cx.executor());
        let work_dir = tempfile::tempdir().unwrap();
        let destination = work_dir.path().join("adapter/v1");
        std::fs::create_dir(work_dir.path().join("adapter")).unwrap();
        let download = async |bytes: Vec<u8>| {
            write_download(
                fs.as_ref(),
                work_dir.path(),
                &destination,
                Path::new("adapter/v1"),
                DownloadedFileType::Zip,
                bytes.as_slice(),
            )
            .await
        };

        download(zip_bytes(b"PK\x03\x04")).await.unwrap_err();
        assert!(!destination.exists());

        download(zip_bytes(b"PK\x01\x02")).await.unwrap();
        assert_eq!(std::fs::read(destination.join("a.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read_dir(work_dir.path()).unwrap().count(), 1);
        assert_eq!(
            std::fs::read_dir(work_dir.path().join("adapter"))
                .unwrap()
                .count(),
            1
        );

        std::fs::write(destination.join("kept.txt"), "kept").unwrap();
        download(zip_bytes(b"PK\x01\x02")).await.unwrap();
        assert!(destination.join("kept.txt").exists());
    }
}
