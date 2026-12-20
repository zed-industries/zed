//! Generic JSON-RPC 2.0 sidecar transport, shared-memory tile exchange,
//! and Extension View & Host Protocol for Zed extensions.
//!
//! This crate is intentionally independent of GPUI and Tokio so that both
//! host-side GPUI views and standalone extension sidecar binaries can share
//! the same wire types, shared-memory helpers, and stdio process transport.

pub mod process;
pub mod protocol;
pub mod shm;

pub use process::{SidecarClient, SidecarConfig, SidecarProcess};
pub use protocol::{
    EditorEventKind, HOST_COMMAND_METHOD, HighlightRect, HostCommand, JSONRPC_VERSION,
    JsonRpcError, JsonRpcId, JsonRpcMessage, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    LinkTarget, Modifiers, MouseButton, PageDimensions, TextBox, TilePayload, UiAlign, UiNode,
    UiTone, VIEW_EVENT_METHOD, ViewEvent, error_codes,
};
pub use shm::{ShmTileWriter, read_shm_tile};
