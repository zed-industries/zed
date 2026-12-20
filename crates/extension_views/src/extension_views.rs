pub mod chrome;
pub mod document_item;
pub mod editor_bridge;
pub mod registry;
pub mod view_item;

use std::sync::Arc;

use extension::ExtensionHostProxy;
use gpui::App;

pub use crate::document_item::{ExtensionDocumentEvent, ExtensionDocumentItem};
pub use crate::editor_bridge::{ForwardSync, OpenExtensionPreview, ToggleAutoSync};
pub use crate::registry::{
    BusMessage, ExtensionMessageBus, ExtensionViewRegistry, RegisteredCustomView,
    RegisteredExtensionCommand,
};
pub use crate::view_item::{ExtensionViewEvent, ExtensionViewItem};

/// Registers [`ExtensionViewRegistry`] as a GPUI global and hooks it into [`ExtensionHostProxy`].
///
/// Call this before `extension_host::init(...)` so `ExtensionStore` always sees the proxy
/// from the very first extension load.
pub fn register_proxy(extension_host_proxy: Arc<ExtensionHostProxy>, cx: &mut App) {
    if cx.has_global::<ExtensionViewRegistry>() {
        return;
    }
    let registry = ExtensionViewRegistry::new();
    registry.preload_from_index(paths::extensions_dir());
    cx.set_global(registry.clone());
    cx.set_global(registry.bus().clone());
    extension_host_proxy.register_custom_view_proxy(Arc::new(registry));
}

/// Registers [`ExtensionViewItem`] as a [`workspace::item::ProjectItem`] and installs
/// editor-to-view synchronization actions and workspace observers.
pub fn init_workspace(cx: &mut App) {
    workspace::register_project_item::<ExtensionViewItem>(cx);
    editor_bridge::init(cx);
}

/// Initializes the `extension_views` crate:
/// - Registers [`ExtensionViewRegistry`] as a GPUI global and hooks it into [`ExtensionHostProxy`].
/// - Registers [`ExtensionViewItem`] as a [`workspace::item::ProjectItem`].
/// - Installs editor-to-view synchronization actions and workspace observers.
pub fn init(extension_host_proxy: Arc<ExtensionHostProxy>, cx: &mut App) {
    register_proxy(extension_host_proxy, cx);
    init_workspace(cx);
}
