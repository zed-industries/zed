use std::path::{Path, PathBuf};
use std::sync::Arc;

use collections::HashMap;
use extension::{
    CommandManifestEntry, CustomViewManifestEntry, Extension, ExtensionCustomViewProxy,
    SidecarManifestEntry,
};
use futures::channel::mpsc;
use gpui::{App, Global};
use parking_lot::RwLock;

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
    extension_id: Option<String>,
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
        let (tx, rx) = mpsc::unbounded();
        self.subscribers
            .write()
            .push(BusSubscriber { extension_id, tx });
        rx
    }

    /// Publishes a message to all matching live subscribers, pruning closed channels.
    pub fn publish(&self, message: BusMessage) {
        let mut subscribers = self.subscribers.write();
        subscribers.retain(|sub| {
            if sub.tx.is_closed() {
                return false;
            }
            let targeted_match = match (&message.target_extension, &sub.extension_id) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(target), Some(sub_ext)) => target == sub_ext,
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
