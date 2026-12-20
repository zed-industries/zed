use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use collections::{BTreeMap, HashMap};
use extension::{
    CommandManifestEntry, CustomViewManifestEntry, Extension, ExtensionCustomViewProxy,
    ExtensionManifest, SidecarManifestEntry,
};
use futures::channel::mpsc;
use gpui::{App, EntityId, Global};
use language::LanguageName;
use parking_lot::RwLock;
use serde::Deserialize;

/// A custom view registered by a loaded extension.
#[derive(Clone)]
pub struct RegisteredCustomView {
    pub extension: Arc<dyn Extension>,
    pub view_id: Arc<str>,
    pub entry: CustomViewManifestEntry,
    pub sidecar_entry: Option<SidecarManifestEntry>,
}

impl RegisteredCustomView {
    pub fn extension_id(&self) -> Arc<str> {
        self.extension.manifest().id.clone()
    }
}

/// A command registered by a loaded extension.
#[derive(Clone)]
pub struct RegisteredExtensionCommand {
    pub extension: Arc<dyn Extension>,
    pub command_id: Arc<str>,
    pub entry: CommandManifestEntry,
    pub sidecar_entry: Option<SidecarManifestEntry>,
}

impl RegisteredExtensionCommand {
    pub fn extension_id(&self) -> Arc<str> {
        self.extension.manifest().id.clone()
    }
}

/// A message broadcast between extension views and background command sidecars.
#[derive(Debug, Clone)]
pub struct BusMessage {
    pub from_extension: String,
    pub target_extension: Option<String>,
    pub method: String,
    pub params: serde_json::Value,
}

struct BusSubscriber {
    targets: Vec<String>,
    tx: mpsc::UnboundedSender<BusMessage>,
}

/// In-process pub/sub bus connecting extension custom views and background sidecars.
#[derive(Clone, Default)]
pub struct ExtensionMessageBus {
    subscribers: Arc<RwLock<Vec<BusSubscriber>>>,
}

impl Global for ExtensionMessageBus {}

impl ExtensionMessageBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Subscribes to bus messages.
    ///
    /// If `extension_id` is `Some`, messages with a `target_extension` are only
    /// delivered when `target_extension` matches `extension_id`. Broadcast messages
    /// (`target_extension: None`) are delivered to all subscribers.
    pub fn subscribe(&self, extension_id: Option<String>) -> mpsc::UnboundedReceiver<BusMessage> {
        self.subscribe_targets(extension_id)
    }

    /// Subscribes to bus messages matching any of the given target identifiers
    /// (for example, both an extension ID and a custom view ID).
    ///
    /// Broadcast messages (`target_extension: None`) are always delivered.
    /// If `targets` is empty, all messages are delivered.
    pub fn subscribe_targets(
        &self,
        targets: impl IntoIterator<Item = String>,
    ) -> mpsc::UnboundedReceiver<BusMessage> {
        let (tx, rx) = mpsc::unbounded();
        self.subscribers.write().push(BusSubscriber {
            targets: targets.into_iter().collect(),
            tx,
        });
        rx
    }

    /// Publishes a message to all matching live subscribers, pruning closed channels.
    pub fn publish(&self, message: BusMessage) {
        let mut subscribers = self.subscribers.write();
        subscribers.retain(|sub| {
            if sub.tx.is_closed() {
                return false;
            }
            let targeted_match = match &message.target_extension {
                None => true,
                Some(_) if sub.targets.is_empty() => true,
                Some(target) => sub.targets.iter().any(|sub_target| sub_target == target),
            };
            if targeted_match {
                sub.tx.unbounded_send(message.clone()).is_ok()
            } else {
                true
            }
        });
    }
}

#[derive(Default)]
struct RegistryInner {
    views: HashMap<(Arc<str>, Arc<str>), RegisteredCustomView>,
    commands: HashMap<(Arc<str>, Arc<str>), RegisteredExtensionCommand>,
}

/// Global registry of extension-provided custom views and commands.
#[derive(Clone)]
pub struct ExtensionViewRegistry {
    inner: Arc<RwLock<RegistryInner>>,
    bus: ExtensionMessageBus,
}

impl Default for ExtensionViewRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Global for ExtensionViewRegistry {}

impl ExtensionViewRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(RegistryInner::default())),
            bus: ExtensionMessageBus::new(),
        }
    }

    pub fn global(cx: &App) -> Self {
        cx.global::<Self>().clone()
    }

    pub fn try_global(cx: &App) -> Option<Self> {
        cx.try_global::<Self>().cloned()
    }

    pub fn bus(&self) -> &ExtensionMessageBus {
        &self.bus
    }

    /// Synchronously pre-loads `custom_views` and `commands` from `extensions/index.json`
    /// so custom file associations (such as `*.pdf`) are available immediately on cold start
    /// before `ExtensionStore` finishes asynchronous initialization.
    ///
    /// Subsequent registrations from `ExtensionStore` replace these entries cleanly by
    /// `(extension_id, view_id)` and `(extension_id, command_id)`.
    pub fn preload_from_index(&self, extensions_dir: &Path) {
        let index_path = extensions_dir.join("index.json");
        let content = match std::fs::read_to_string(&index_path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(err) => {
                log::warn!(
                    "failed to read extension index at '{}' for eager preload: {err}",
                    index_path.display()
                );
                return;
            }
        };

        let index: PreloadIndex = match serde_json::from_str(&content) {
            Ok(index) => index,
            Err(err) => {
                log::warn!(
                    "failed to parse extension index at '{}' for eager preload: {err}",
                    index_path.display()
                );
                return;
            }
        };

        let work_root = extensions_dir.join("work");
        let mut preloaded_views = 0usize;
        let mut preloaded_commands = 0usize;

        for (extension_id, entry) in index.extensions {
            if entry.manifest.custom_views.is_empty() && entry.manifest.commands.is_empty() {
                continue;
            }

            let manifest = Arc::new(entry.manifest);
            let work_dir: Arc<Path> = work_root.join(extension_id.as_ref()).into();
            let extension: Arc<dyn Extension> = Arc::new(EagerManifestExtension {
                manifest: manifest.clone(),
                work_dir,
            });

            for (view_id, view_entry) in &manifest.custom_views {
                self.register_custom_view(extension.clone(), view_id.clone(), view_entry.clone());
                preloaded_views += 1;
            }

            for (command_id, command_entry) in &manifest.commands {
                self.register_extension_command(
                    extension.clone(),
                    command_id.clone(),
                    command_entry.clone(),
                );
                preloaded_commands += 1;
            }
        }

        if preloaded_views > 0 || preloaded_commands > 0 {
            log::info!(
                "eagerly preloaded {preloaded_views} custom view(s) and {preloaded_commands} extension command(s) from {}",
                index_path.display()
            );
        }
    }

    /// Matches a file path by extension (case-insensitively), picking the highest priority view.
    pub fn match_file_path(&self, path: &Path) -> Option<RegisteredCustomView> {
        let ext = path.extension()?.to_str()?;
        let inner = self.inner.read();
        inner
            .views
            .values()
            .filter(|view| {
                view.entry.file_extensions.iter().any(|candidate| {
                    candidate
                        .trim_start_matches('.')
                        .eq_ignore_ascii_case(ext)
                })
            })
            .max_by_key(|view| view.entry.priority)
            .cloned()
    }

    /// Matches a virtual URI such as `typst-preview:///path/to/doc.typ` by scheme.
    pub fn match_uri_scheme(&self, uri: &str) -> Option<RegisteredCustomView> {
        let (scheme, _) = uri.split_once("://")?;
        let inner = self.inner.read();
        inner
            .views
            .values()
            .filter(|view| {
                view.entry
                    .uri_schemes
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(scheme))
            })
            .max_by_key(|view| view.entry.priority)
            .cloned()
    }

    /// Looks up a registered custom view by its `view_id`.
    pub fn get_view_by_id(&self, view_id: &str) -> Option<RegisteredCustomView> {
        let inner = self.inner.read();
        inner
            .views
            .values()
            .filter(|view| view.view_id.as_ref() == view_id)
            .max_by_key(|view| view.entry.priority)
            .cloned()
    }

    /// Looks up a registered extension command by its `command_id`.
    pub fn get_command(&self, command_id: &str) -> Option<RegisteredExtensionCommand> {
        let inner = self.inner.read();
        inner
            .commands
            .values()
            .find(|cmd| cmd.command_id.as_ref() == command_id)
            .cloned()
    }

    /// Returns all currently registered extension commands.
    pub fn all_commands(&self) -> Vec<RegisteredExtensionCommand> {
        self.inner.read().commands.values().cloned().collect()
    }

    /// Resolves a sidecar executable path by checking:
    /// 1. An absolute path if specified directly.
    /// 2. `<work_dir>/<binary>`.
    /// 3. Next to `std::env::current_exe()` (e.g., workspace `target/debug` or `target/release`).
    /// 4. Directories listed in the `PATH` environment variable.
    pub fn resolve_sidecar_binary(
        entry: &SidecarManifestEntry,
        work_dir: &Path,
    ) -> Option<PathBuf> {
        let binary = entry.binary.as_deref()?;
        if binary.is_empty() {
            return None;
        }

        let binary_path = Path::new(binary);
        if binary_path.is_absolute() && binary_path.is_file() {
            return Some(binary_path.to_path_buf());
        }

        let candidates = candidate_binary_names(binary);

        for name in &candidates {
            let in_work_dir = work_dir.join(name);
            if in_work_dir.is_file() {
                return Some(in_work_dir);
            }
        }

        if let Ok(exe) = std::env::current_exe()
            && let Some(exe_dir) = exe.parent()
        {
            for name in &candidates {
                let beside_exe = exe_dir.join(name);
                if beside_exe.is_file() {
                    return Some(beside_exe);
                }
            }
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for name in &candidates {
                    let in_path = dir.join(name);
                    if in_path.is_file() {
                        return Some(in_path);
                    }
                }
            }
        }

        None
    }
}

/// Resolves the working directory for an extension sidecar process.
///
/// Returns `<extensions_dir>/installed/<extension_id>` if that directory exists so
/// relative script arguments (e.g. `python3 worker.py`, `lua plugin.lua`) resolve
/// automatically, and otherwise falls back to `work_dir`.
pub fn resolve_sidecar_cwd(extension_id: &str, work_dir: &Path) -> PathBuf {
    let installed_dir = paths::extensions_dir().join("installed").join(extension_id);
    if installed_dir.is_dir() {
        installed_dir
    } else {
        work_dir.to_path_buf()
    }
}

fn candidate_binary_names(binary: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        if binary.ends_with(".exe") {
            vec![binary.to_string()]
        } else {
            vec![format!("{binary}.exe"), binary.to_string()]
        }
    }
    #[cfg(not(windows))]
    {
        vec![binary.to_string()]
    }
}

impl ExtensionCustomViewProxy for ExtensionViewRegistry {
    fn register_custom_view(
        &self,
        extension: Arc<dyn Extension>,
        view_id: Arc<str>,
        entry: CustomViewManifestEntry,
    ) {
        let manifest = extension.manifest();
        let extension_id = manifest.id.clone();
        let sidecar_entry = entry
            .sidecar
            .as_ref()
            .and_then(|sidecar_id| manifest.sidecars.get(sidecar_id).cloned());

        self.inner.write().views.insert(
            (extension_id, view_id.clone()),
            RegisteredCustomView {
                extension,
                view_id,
                entry,
                sidecar_entry,
            },
        );
    }

    fn unregister_custom_view(&self, extension_id: Arc<str>, view_id: Arc<str>) {
        self.inner.write().views.remove(&(extension_id, view_id));
    }

    fn register_extension_command(
        &self,
        extension: Arc<dyn Extension>,
        command_id: Arc<str>,
        entry: CommandManifestEntry,
    ) {
        let manifest = extension.manifest();
        let extension_id = manifest.id.clone();
        let sidecar_entry = entry
            .sidecar
            .as_ref()
            .and_then(|sidecar_id| manifest.sidecars.get(sidecar_id).cloned());

        self.inner.write().commands.insert(
            (extension_id, command_id.clone()),
            RegisteredExtensionCommand {
                extension,
                command_id,
                entry,
                sidecar_entry,
            },
        );
    }

    fn unregister_extension_command(&self, extension_id: Arc<str>, command_id: Arc<str>) {
        self.inner
            .write()
            .commands
            .remove(&(extension_id, command_id));
    }
}

#[derive(Deserialize)]
struct PreloadIndex {
    #[serde(default)]
    extensions: BTreeMap<Arc<str>, PreloadIndexEntry>,
}

#[derive(Deserialize)]
struct PreloadIndexEntry {
    manifest: ExtensionManifest,
}

/// Lightweight [`Extension`] implementation used for eager cold-start registration
/// from `extensions/index.json` before `ExtensionStore` finishes loading.
struct EagerManifestExtension {
    manifest: Arc<ExtensionManifest>,
    work_dir: Arc<Path>,
}

#[async_trait::async_trait]
impl Extension for EagerManifestExtension {
    fn manifest(&self) -> Arc<ExtensionManifest> {
        self.manifest.clone()
    }

    fn work_dir(&self) -> Arc<Path> {
        self.work_dir.clone()
    }

    async fn language_server_command(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _language_name: LanguageName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<extension::Command> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }

    async fn language_server_initialization_options(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _language_name: LanguageName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn language_server_workspace_configuration(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn language_server_initialization_options_schema(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn language_server_workspace_configuration_schema(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn language_server_additional_initialization_options(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _target_language_server_id: lsp::LanguageServerName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn language_server_additional_workspace_configuration(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _target_language_server_id: lsp::LanguageServerName,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
        _language_server_status_source: EntityId,
    ) -> Result<Option<String>> {
        Ok(None)
    }

    async fn labels_for_completions(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _completions: Vec<extension::Completion>,
    ) -> Result<Vec<Option<extension::CodeLabel>>> {
        Ok(Vec::new())
    }

    async fn labels_for_symbols(
        &self,
        _language_server_id: lsp::LanguageServerName,
        _symbols: Vec<extension::Symbol>,
    ) -> Result<Vec<Option<extension::CodeLabel>>> {
        Ok(Vec::new())
    }

    async fn context_server_command(
        &self,
        _context_server_id: Arc<str>,
        _project: Arc<dyn extension::ProjectDelegate>,
    ) -> Result<extension::Command> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }

    async fn context_server_configuration(
        &self,
        _context_server_id: Arc<str>,
        _project: Arc<dyn extension::ProjectDelegate>,
    ) -> Result<Option<extension::ContextServerConfiguration>> {
        Ok(None)
    }

    async fn suggest_docs_packages(&self, _provider: Arc<str>) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn index_docs(
        &self,
        _provider: Arc<str>,
        _package_name: Arc<str>,
        _kv_store: Arc<dyn extension::KeyValueStoreDelegate>,
    ) -> Result<()> {
        Ok(())
    }

    async fn get_dap_binary(
        &self,
        _dap_name: Arc<str>,
        _config: extension::DebugTaskDefinition,
        _user_installed_path: Option<PathBuf>,
        _worktree: Arc<dyn extension::WorktreeDelegate>,
    ) -> Result<extension::DebugAdapterBinary> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }

    async fn dap_request_kind(
        &self,
        _dap_name: Arc<str>,
        _config: serde_json::Value,
    ) -> Result<extension::StartDebuggingRequestArgumentsRequest> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }

    async fn dap_config_to_scenario(
        &self,
        _config: task::ZedDebugConfig,
    ) -> Result<extension::DebugScenario> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }

    async fn dap_locator_create_scenario(
        &self,
        _locator_name: String,
        _build_config_template: extension::BuildTaskTemplate,
        _resolved_label: String,
        _debug_adapter_name: String,
    ) -> Result<Option<extension::DebugScenario>> {
        Ok(None)
    }

    async fn run_dap_locator(
        &self,
        _locator_name: String,
        _config: task::SpawnInTerminal,
    ) -> Result<extension::DebugRequest> {
        bail!(
            "extension `{}` was eagerly preloaded from index.json without a WebAssembly runtime",
            self.manifest.id
        )
    }
}
