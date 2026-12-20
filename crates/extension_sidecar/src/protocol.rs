//! JSON-RPC 2.0 wire types and the Extension View & Host Protocol.

use anyhow::{Context as _, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use std::fmt;

/// JSON-RPC protocol version string.
pub const JSONRPC_VERSION: &str = "2.0";

/// Standard JSON-RPC notification method used by the host to deliver [`ViewEvent`]s.
pub const VIEW_EVENT_METHOD: &str = "view/event";

/// Standard JSON-RPC notification method used by a sidecar/extension to emit [`HostCommand`]s.
pub const HOST_COMMAND_METHOD: &str = "host/command";

/// Standard JSON-RPC 2.0 error codes.
pub mod error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
}

fn default_jsonrpc_version() -> String {
    JSONRPC_VERSION.to_owned()
}

fn default_highlight_opacity() -> f32 {
    0.35
}

/// Identifier correlating a [`JsonRpcRequest`] with its [`JsonRpcResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    Number(u64),
    String(String),
}

impl From<u64> for JsonRpcId {
    fn from(value: u64) -> Self {
        Self::Number(value)
    }
}

impl From<String> for JsonRpcId {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for JsonRpcId {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl fmt::Display for JsonRpcId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::String(s) => f.write_str(s),
        }
    }
}

/// A JSON-RPC 2.0 request message expecting a [`JsonRpcResponse`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    pub id: JsonRpcId,
    pub method: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub params: serde_json::Value,
}

impl JsonRpcRequest {
    /// Creates a new JSON-RPC 2.0 request.
    pub fn new(
        id: impl Into<JsonRpcId>,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// A JSON-RPC 2.0 error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl JsonRpcError {
    /// Creates a new JSON-RPC error without additional data.
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// Creates a new JSON-RPC error with structured diagnostic data.
    pub fn with_data(code: i64, message: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(data),
        }
    }
}

impl fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for JsonRpcError {}

/// A JSON-RPC 2.0 response message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    pub id: JsonRpcId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// Creates a successful JSON-RPC 2.0 response.
    pub fn ok(id: impl Into<JsonRpcId>, result: serde_json::Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            result: Some(result),
            error: None,
        }
    }

    /// Creates an error JSON-RPC 2.0 response.
    pub fn err(id: impl Into<JsonRpcId>, error: JsonRpcError) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: id.into(),
            result: None,
            error: Some(error),
        }
    }

    /// Converts this response into a `Result`, returning `Value::Null` if neither
    /// `result` nor `error` is present.
    pub fn into_result(self) -> std::result::Result<serde_json::Value, JsonRpcError> {
        if let Some(error) = self.error {
            Err(error)
        } else {
            Ok(self.result.unwrap_or(serde_json::Value::Null))
        }
    }
}

/// A JSON-RPC 2.0 notification message (no `id`, no response expected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub params: serde_json::Value,
}

impl JsonRpcNotification {
    /// Creates a new JSON-RPC 2.0 notification.
    pub fn new(method: impl Into<String>, params: serde_json::Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params,
        }
    }
}

/// Any JSON-RPC 2.0 wire message exchanged over the sidecar transport.
///
/// Variant ordering is significant for untagged deserialization:
/// `Request` requires both `id` and `method`, `Response` requires `id`,
/// and `Notification` requires `method`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcMessage {
    Request(JsonRpcRequest),
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

/// Semantic color/style tone mapped to the host GPUI theme.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiTone {
    #[default]
    Default,
    Muted,
    Accent,
    Warning,
    Error,
    Success,
}

/// Cross-axis alignment for [`UiNode::Row`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiAlign {
    Start,
    #[default]
    Center,
    End,
    Stretch,
}

/// Declarative, GPUI-themed chrome tree rendered by the host around a custom view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiNode {
    Row {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        align: UiAlign,
    },
    Column {
        children: Vec<UiNode>,
        #[serde(default)]
        gap: f32,
    },
    Label {
        text: String,
        #[serde(default)]
        tone: UiTone,
    },
    Button {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tooltip: Option<String>,
        #[serde(default)]
        disabled: bool,
    },
    TextInput {
        id: String,
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
    Spacer,
    Divider,
    Badge {
        text: String,
        #[serde(default)]
        tone: UiTone,
    },
}

/// Logical dimensions of a rendered page in typographic points (72 pt = 1 in).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PageDimensions {
    pub page: u32,
    pub width_pt: f32,
    pub height_pt: f32,
}

/// Encoded pixel payload for a rendered page tile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TilePayload {
    SharedMemory {
        path: String,
        offset: usize,
        len: usize,
        width: u32,
        height: u32,
    },
    InlineRgbaBase64 {
        data: String,
        width: u32,
        height: u32,
    },
    InlinePngBase64 {
        data: String,
    },
}

impl TilePayload {
    /// Encodes raw RGBA8 pixel bytes into a [`TilePayload::InlineRgbaBase64`].
    pub fn inline_rgba(rgba: &[u8], width: u32, height: u32) -> Self {
        Self::InlineRgbaBase64 {
            data: BASE64_STANDARD.encode(rgba),
            width,
            height,
        }
    }

    /// Encodes PNG-encoded bytes into a [`TilePayload::InlinePngBase64`].
    pub fn inline_png(png_bytes: &[u8]) -> Self {
        Self::InlinePngBase64 {
            data: BASE64_STANDARD.encode(png_bytes),
        }
    }

    /// Decodes inline base64 payloads into raw bytes.
    ///
    /// Returns `Ok(None)` for [`TilePayload::SharedMemory`], which should be read
    /// using [`crate::shm::read_shm_tile`].
    pub fn decode_inline_bytes(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::SharedMemory { .. } => Ok(None),
            Self::InlineRgbaBase64 { data, .. } | Self::InlinePngBase64 { data } => {
                let bytes = BASE64_STANDARD
                    .decode(data)
                    .context("failed to decode base64 tile payload")?;
                Ok(Some(bytes))
            }
        }
    }
}

/// Highlight rectangle overlay positioned in page-point coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HighlightRect {
    pub page: u32,
    pub x_pt: f32,
    pub y_pt: f32,
    pub width_pt: f32,
    pub height_pt: f32,
    #[serde(default)]
    pub tone: UiTone,
    #[serde(default = "default_highlight_opacity")]
    pub opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pulse_ms: Option<u32>,
}

/// Selectable or searchable text span positioned in page-point coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextBox {
    pub page: u32,
    pub x_pt: f32,
    pub y_pt: f32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub text: String,
}

/// Clickable link region positioned in page-point coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkTarget {
    pub page: u32,
    pub x_pt: f32,
    pub y_pt: f32,
    pub width_pt: f32,
    pub height_pt: f32,
    pub target: String,
}

/// Keyboard modifier state for pointer events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Modifiers {
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub control: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub command: bool,
}

/// Editor lifecycle or cursor event forwarded by the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditorEventKind {
    Saved,
    CursorMoved,
    Opened,
}

/// Pointer button identifier for click events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

/// Events sent from the Zed host to a sidecar or extension custom view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ViewEvent {
    Open {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Reload,
    Resize {
        width_px: f32,
        height_px: f32,
        scale_factor: f32,
    },
    RequestTiles {
        pages: Vec<u32>,
        dpi: f32,
    },
    Zoom {
        scale: f32,
    },
    Click {
        page: u32,
        x_pt: f32,
        y_pt: f32,
        #[serde(default)]
        modifiers: Modifiers,
        #[serde(default)]
        button: MouseButton,
    },
    UiAction {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    Search {
        query: String,
    },
    EditorEvent {
        kind: EditorEventKind,
        path: String,
        line: u32,
        column: u32,
    },
    ExtensionMessage {
        from_extension: String,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
    },
    RunCommand {
        command_id: String,
        #[serde(default)]
        params: serde_json::Value,
    },
}

/// Commands sent from a sidecar or extension back to the Zed host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum HostCommand {
    SetTitle {
        title: String,
    },
    SetChrome {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        toolbar: Option<UiNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sidebar: Option<UiNode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    SetPages {
        pages: Vec<PageDimensions>,
        #[serde(default)]
        preserve_scroll: bool,
    },
    SetTile {
        page: u32,
        dpi: f32,
        tile: TilePayload,
    },
    SetOverlays {
        page: u32,
        #[serde(default)]
        highlights: Vec<HighlightRect>,
        #[serde(default)]
        text_boxes: Vec<TextBox>,
        #[serde(default)]
        links: Vec<LinkTarget>,
    },
    ScrollTo {
        page: u32,
        x_pt: f32,
        y_pt: f32,
    },
    OpenLocation {
        path: String,
        line: u32,
        column: u32,
        #[serde(default)]
        focus: bool,
    },
    OpenCustomView {
        view_id: String,
        uri: String,
        #[serde(default)]
        split: bool,
    },
    EmitExtensionMessage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_extension: Option<String>,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
    },
    SendLspRequest {
        language_server: String,
        method: String,
        #[serde(default)]
        params: serde_json::Value,
    },
    ShowStatus {
        message: String,
        #[serde(default)]
        tone: UiTone,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn jsonrpc_message_round_trip() {
        let req = JsonRpcMessage::Request(JsonRpcRequest::new(
            1u64,
            "ping",
            json!({"hello": "world"}),
        ));
        let req_json = serde_json::to_string(&req).unwrap();
        let req_parsed: JsonRpcMessage = serde_json::from_str(&req_json).unwrap();
        assert_eq!(req, req_parsed);

        let ok_resp = JsonRpcMessage::Response(JsonRpcResponse::ok(1u64, json!({"ok": true})));
        let ok_json = serde_json::to_string(&ok_resp).unwrap();
        let ok_parsed: JsonRpcMessage = serde_json::from_str(&ok_json).unwrap();
        assert_eq!(ok_resp, ok_parsed);

        let err_resp = JsonRpcMessage::Response(JsonRpcResponse::err(
            "req-2",
            JsonRpcError::with_data(
                error_codes::INVALID_PARAMS,
                "missing field",
                json!({"field": "uri"}),
            ),
        ));
        let err_json = serde_json::to_string(&err_resp).unwrap();
        let err_parsed: JsonRpcMessage = serde_json::from_str(&err_json).unwrap();
        assert_eq!(err_resp, err_parsed);

        let notif = JsonRpcMessage::Notification(JsonRpcNotification::new(
            VIEW_EVENT_METHOD,
            json!({"event": "reload"}),
        ));
        let notif_json = serde_json::to_string(&notif).unwrap();
        let notif_parsed: JsonRpcMessage = serde_json::from_str(&notif_json).unwrap();
        assert_eq!(notif, notif_parsed);
    }

    #[test]
    fn ui_node_tree_round_trip() {
        let toolbar = UiNode::Row {
            gap: 6.0,
            align: UiAlign::Center,
            children: vec![
                UiNode::Button {
                    id: "prev".into(),
                    label: "Prev".into(),
                    icon: Some("chevron_left".into()),
                    tooltip: Some("Previous page".into()),
                    disabled: false,
                },
                UiNode::TextInput {
                    id: "search".into(),
                    value: "theorem".into(),
                    placeholder: Some("Find in document...".into()),
                },
                UiNode::Spacer,
                UiNode::Badge {
                    text: "3 / 12".into(),
                    tone: UiTone::Accent,
                },
                UiNode::Divider,
                UiNode::Column {
                    gap: 2.0,
                    children: vec![UiNode::Label {
                        text: "Ready".into(),
                        tone: UiTone::Success,
                    }],
                },
            ],
        };

        let serialized = serde_json::to_string(&toolbar).unwrap();
        let deserialized: UiNode = serde_json::from_str(&serialized).unwrap();
        assert_eq!(toolbar, deserialized);
    }

    #[test]
    fn view_events_round_trip() {
        let events = vec![
            ViewEvent::Open {
                uri: "file:///tmp/paper.pdf".into(),
                path: Some("/tmp/paper.pdf".into()),
            },
            ViewEvent::Reload,
            ViewEvent::Resize {
                width_px: 1280.0,
                height_px: 800.0,
                scale_factor: 2.0,
            },
            ViewEvent::RequestTiles {
                pages: vec![0, 1, 2],
                dpi: 144.0,
            },
            ViewEvent::Zoom { scale: 1.25 },
            ViewEvent::Click {
                page: 0,
                x_pt: 72.5,
                y_pt: 144.0,
                modifiers: Modifiers {
                    shift: false,
                    control: true,
                    alt: false,
                    command: true,
                },
                button: MouseButton::Left,
            },
            ViewEvent::UiAction {
                id: "zoom_in".into(),
                value: None,
            },
            ViewEvent::Search {
                query: "lemma".into(),
            },
            ViewEvent::EditorEvent {
                kind: EditorEventKind::CursorMoved,
                path: "/tmp/paper.tex".into(),
                line: 42,
                column: 10,
            },
            ViewEvent::ExtensionMessage {
                from_extension: "latex".into(),
                method: "synctex/forward".into(),
                params: json!({"line": 42}),
            },
        ];

        for event in events {
            let encoded = serde_json::to_string(&event).unwrap();
            let decoded: ViewEvent = serde_json::from_str(&encoded).unwrap();
            assert_eq!(event, decoded);
        }
    }

    #[test]
    fn host_commands_round_trip() {
        let commands = vec![
            HostCommand::SetTitle {
                title: "paper.pdf".into(),
            },
            HostCommand::SetChrome {
                toolbar: Some(UiNode::Label {
                    text: "PDF".into(),
                    tone: UiTone::Default,
                }),
                sidebar: None,
                status: Some("Synced".into()),
            },
            HostCommand::SetPages {
                pages: vec![PageDimensions {
                    page: 0,
                    width_pt: 612.0,
                    height_pt: 792.0,
                }],
                preserve_scroll: true,
            },
            HostCommand::SetTile {
                page: 0,
                dpi: 144.0,
                tile: TilePayload::SharedMemory {
                    path: "/dev/shm/tile-0.rgba".into(),
                    offset: 0,
                    len: 16,
                    width: 2,
                    height: 2,
                },
            },
            HostCommand::SetOverlays {
                page: 0,
                highlights: vec![HighlightRect {
                    page: 0,
                    x_pt: 10.0,
                    y_pt: 20.0,
                    width_pt: 100.0,
                    height_pt: 12.0,
                    tone: UiTone::Warning,
                    opacity: 0.4,
                    pulse_ms: Some(600),
                }],
                text_boxes: vec![TextBox {
                    page: 0,
                    x_pt: 10.0,
                    y_pt: 20.0,
                    width_pt: 100.0,
                    height_pt: 12.0,
                    text: "Abstract".into(),
                }],
                links: vec![LinkTarget {
                    page: 0,
                    x_pt: 10.0,
                    y_pt: 40.0,
                    width_pt: 80.0,
                    height_pt: 12.0,
                    target: "https://zed.dev".into(),
                }],
            },
            HostCommand::ScrollTo {
                page: 2,
                x_pt: 0.0,
                y_pt: 120.0,
            },
            HostCommand::OpenLocation {
                path: "/tmp/paper.tex".into(),
                line: 15,
                column: 3,
                focus: true,
            },
            HostCommand::OpenCustomView {
                view_id: "pdf-preview".into(),
                uri: "file:///tmp/paper.pdf".into(),
                split: true,
            },
            HostCommand::EmitExtensionMessage {
                target_extension: Some("latex".into()),
                method: "synctex/inverse".into(),
                params: json!({"page": 1}),
            },
            HostCommand::SendLspRequest {
                language_server: "texlab".into(),
                method: "textDocument/forwardSearch".into(),
                params: json!({"position": {"line": 1, "character": 0}}),
            },
            HostCommand::ShowStatus {
                message: "Compiled in 0.4s".into(),
                tone: UiTone::Success,
            },
        ];

        for command in commands {
            let encoded = serde_json::to_string(&command).unwrap();
            let decoded: HostCommand = serde_json::from_str(&encoded).unwrap();
            assert_eq!(command, decoded);
        }
    }

    #[test]
    fn inline_tile_payload_base64_round_trip() {
        let pixels = vec![255, 0, 0, 255, 0, 255, 0, 255];
        let payload = TilePayload::inline_rgba(&pixels, 2, 1);
        assert_eq!(payload.decode_inline_bytes().unwrap(), Some(pixels));

        let png = vec![0x89, b'P', b'N', b'G'];
        let png_payload = TilePayload::inline_png(&png);
        assert_eq!(png_payload.decode_inline_bytes().unwrap(), Some(png));

        let shm = TilePayload::SharedMemory {
            path: "/dev/shm/x".into(),
            offset: 0,
            len: 4,
            width: 1,
            height: 1,
        };
        assert_eq!(shm.decode_inline_bytes().unwrap(), None);
    }
}
