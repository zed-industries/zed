//! Typst live preview & `tinymist` sync sidecar implementing the generic
//! `extension_sidecar` JSON-RPC 2.0 protocol.

pub mod compiler;

use anyhow::{Context as _, Result};
use compiler::{
    RenderedTypstPage, TypstBackend, TypstWatchProcess, WatchEvent,
    tinymist_inspect_preview_request, tinymist_scroll_preview_request,
};
use extension_sidecar::{
    EditorEventKind, HOST_COMMAND_METHOD, HostCommand, JsonRpcError, JsonRpcMessage,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, PageDimensions, ShmTileWriter,
    TilePayload, UiAlign, UiNode, UiTone, VIEW_EVENT_METHOD, ViewEvent, error_codes,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// JSON-RPC method used by the host to invoke extension commands.
pub const COMMAND_RUN_METHOD: &str = "command.run";

/// Custom view ID registered in `extension.toml` for live Typst previews.
pub const TYPST_PREVIEW_VIEW_ID: &str = "typst-preview";

/// URI scheme prefix for live Typst preview panes.
pub const TYPST_PREVIEW_SCHEME: &str = "typst-preview://";

/// Custom view ID for opening exported PDFs in the PDF viewer extension.
pub const PDF_VIEW_ID: &str = "pdf";

/// Extension ID used when targeting the PDF viewer over the extension message bus.
pub const PDF_EXTENSION_ID: &str = "pdf-viewer";

const DEFAULT_BASE_PPI: u32 = 144;
const MIN_ZOOM_SCALE: f32 = 0.25;
const MAX_ZOOM_SCALE: f32 = 4.0;
const ZOOM_STEP_FACTOR: f32 = 1.25;
const FALLBACK_LINES_PER_PAGE: u32 = 45;

/// Parameters for a `command.run` JSON-RPC message.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CommandRunParams {
    #[serde(alias = "id")]
    pub command: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub column: Option<u32>,
}

/// Stateful Typst live preview & sync sidecar controller.
pub struct TypstSyncSidecar<B: TypstBackend> {
    backend: B,
    shm_writer: ShmTileWriter,
    active_typ_path: Option<PathBuf>,
    active_uri: Option<String>,
    base_ppi: u32,
    zoom_scale: f32,
    auto_compile: bool,
    last_pages: Vec<RenderedTypstPage>,
    status_label: String,
    status_tone: UiTone,
}

impl<B: TypstBackend> TypstSyncSidecar<B> {
    /// Creates a new sidecar instance with the given [`TypstBackend`].
    pub fn new(backend: B) -> Result<Self> {
        let shm_writer = ShmTileWriter::new()?;
        Ok(Self::with_shm_writer(backend, shm_writer))
    }

    /// Creates a new sidecar instance using a caller-provided [`ShmTileWriter`].
    pub fn with_shm_writer(backend: B, shm_writer: ShmTileWriter) -> Self {
        Self {
            backend,
            shm_writer,
            active_typ_path: None,
            active_uri: None,
            base_ppi: DEFAULT_BASE_PPI,
            zoom_scale: 1.0,
            auto_compile: true,
            last_pages: Vec::new(),
            status_label: "Idle".to_owned(),
            status_tone: UiTone::Muted,
        }
    }

    /// Returns the currently open `.typ` source file path, if any.
    pub fn active_typ_path(&self) -> Option<&Path> {
        self.active_typ_path.as_deref()
    }

    /// Returns the last successfully compiled pages kept in memory.
    pub fn last_pages(&self) -> &[RenderedTypstPage] {
        &self.last_pages
    }

    /// Returns the current effective rasterization PPI (`base_ppi * zoom_scale`).
    pub fn effective_ppi(&self) -> u32 {
        ((self.base_ppi as f32) * self.zoom_scale)
            .round()
            .clamp(36.0, 600.0) as u32
    }

    /// Returns whether auto-compile on save is enabled.
    pub fn auto_compile(&self) -> bool {
        self.auto_compile
    }

    /// Handles a single incoming [`JsonRpcMessage`], returning any [`HostCommand`]s to emit
    /// and an optional [`JsonRpcResponse`] when the incoming message was a request.
    pub fn handle_message(
        &mut self,
        message: JsonRpcMessage,
    ) -> (Vec<HostCommand>, Option<JsonRpcResponse>) {
        match message {
            JsonRpcMessage::Notification(notification) => {
                let commands = self.handle_notification(notification);
                (commands, None)
            }
            JsonRpcMessage::Request(request) => self.handle_request(request),
            JsonRpcMessage::Response(_) => (Vec::new(), None),
        }
    }

    fn handle_notification(&mut self, notification: JsonRpcNotification) -> Vec<HostCommand> {
        match notification.method.as_str() {
            VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(notification.params) {
                Ok(event) => self.handle_view_event(event),
                Err(err) => {
                    log::warn!("failed to parse ViewEvent notification: {err}");
                    vec![HostCommand::ShowStatus {
                        message: format!("Invalid view event: {err}"),
                        tone: UiTone::Error,
                    }]
                }
            },
            COMMAND_RUN_METHOD => {
                match serde_json::from_value::<CommandRunParams>(notification.params) {
                    Ok(params) => self.handle_command_run(params),
                    Err(err) => {
                        log::warn!("failed to parse command.run notification: {err}");
                        vec![HostCommand::ShowStatus {
                            message: format!("Invalid command parameters: {err}"),
                            tone: UiTone::Error,
                        }]
                    }
                }
            }
            other => {
                log::debug!("ignoring unhandled notification method '{other}'");
                Vec::new()
            }
        }
    }

    fn handle_request(
        &mut self,
        request: JsonRpcRequest,
    ) -> (Vec<HostCommand>, Option<JsonRpcResponse>) {
        match request.method.as_str() {
            "ping" => (
                Vec::new(),
                Some(JsonRpcResponse::ok(request.id, json!({ "pong": true }))),
            ),
            VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(request.params) {
                Ok(event) => {
                    let commands = self.handle_view_event(event);
                    let resp = JsonRpcResponse::ok(
                        request.id,
                        json!({ "ok": true, "commands": commands.len() }),
                    );
                    (commands, Some(resp))
                }
                Err(err) => (
                    Vec::new(),
                    Some(JsonRpcResponse::err(
                        request.id,
                        JsonRpcError::new(
                            error_codes::INVALID_PARAMS,
                            format!("invalid ViewEvent params: {err}"),
                        ),
                    )),
                ),
            },
            COMMAND_RUN_METHOD => {
                match serde_json::from_value::<CommandRunParams>(request.params) {
                    Ok(params) => {
                        let commands = self.handle_command_run(params);
                        let resp = JsonRpcResponse::ok(
                            request.id,
                            json!({ "ok": true, "commands": commands.len() }),
                        );
                        (commands, Some(resp))
                    }
                    Err(err) => (
                        Vec::new(),
                        Some(JsonRpcResponse::err(
                            request.id,
                            JsonRpcError::new(
                                error_codes::INVALID_PARAMS,
                                format!("invalid command.run params: {err}"),
                            ),
                        )),
                    ),
                }
            }
            other => (
                Vec::new(),
                Some(JsonRpcResponse::err(
                    request.id,
                    JsonRpcError::new(
                        error_codes::METHOD_NOT_FOUND,
                        format!("unknown method '{other}'"),
                    ),
                )),
            ),
        }
    }

    /// Processes a [`ViewEvent`] from the Zed host and returns resulting [`HostCommand`]s.
    pub fn handle_view_event(&mut self, event: ViewEvent) -> Vec<HostCommand> {
        match event {
            ViewEvent::Open { uri, path } => {
                let Some(typ_path) = resolve_typ_path(&uri, path.as_deref()) else {
                    self.status_label = "No file".to_owned();
                    self.status_tone = UiTone::Error;
                    return vec![HostCommand::ShowStatus {
                        message: format!("Cannot resolve Typst path from URI '{uri}'"),
                        tone: UiTone::Error,
                    }];
                };
                self.active_uri = Some(uri);
                self.active_typ_path = Some(typ_path);
                self.compile_and_emit(false)
            }
            ViewEvent::Reload => self.compile_and_emit(true),
            ViewEvent::Zoom { scale } => {
                self.zoom_scale = scale.clamp(MIN_ZOOM_SCALE, MAX_ZOOM_SCALE);
                self.compile_and_emit(true)
            }
            ViewEvent::RequestTiles { pages, dpi } => self.handle_request_tiles(&pages, dpi),
            ViewEvent::UiAction { id, .. } => self.handle_ui_action(&id),
            ViewEvent::EditorEvent {
                kind,
                path,
                line,
                column,
            } => self.handle_editor_event(kind, &path, line, column),
            ViewEvent::Click {
                page,
                x_pt,
                y_pt,
                modifiers,
                ..
            } => {
                if modifiers.command || modifiers.control {
                    self.handle_inverse_sync(page, x_pt, y_pt)
                } else {
                    Vec::new()
                }
            }
            ViewEvent::RunCommand { command_id, params } => {
                self.handle_run_command_value(&command_id, &params)
            }
            ViewEvent::ExtensionMessage { method, params, .. }
                if method == COMMAND_RUN_METHOD =>
            {
                self.handle_extension_command_run(&params)
            }
            ViewEvent::Resize { .. }
            | ViewEvent::Search { .. }
            | ViewEvent::ExtensionMessage { .. } => Vec::new(),
        }
    }

    fn handle_extension_command_run(&mut self, params: &serde_json::Value) -> Vec<HostCommand> {
        let Some(command_id) = params
            .get("command")
            .or_else(|| params.get("name"))
            .or_else(|| params.get("id"))
            .and_then(serde_json::Value::as_str)
        else {
            return Vec::new();
        };
        self.handle_run_command_value(command_id, params)
    }

    fn handle_run_command_value(
        &mut self,
        command_id: &str,
        params: &serde_json::Value,
    ) -> Vec<HostCommand> {
        let payload = params.get("args").unwrap_or(params);
        let run_params = CommandRunParams {
            command: command_id.to_owned(),
            path: payload
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            uri: payload
                .get("uri")
                .and_then(serde_json::Value::as_str)
                .map(ToOwned::to_owned),
            line: payload
                .get("line")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v.min(u32::MAX as u64) as u32),
            column: payload
                .get("column")
                .and_then(serde_json::Value::as_u64)
                .map(|v| v.min(u32::MAX as u64) as u32),
        };
        self.handle_command_run(run_params)
    }

    /// Processes a `command.run` invocation from the Zed host.
    pub fn handle_command_run(&mut self, params: CommandRunParams) -> Vec<HostCommand> {
        match params.command.as_str() {
            "typst:open-preview" => {
                let Some(typ_path) = self.resolve_command_path(&params) else {
                    return vec![HostCommand::ShowStatus {
                        message: "No active Typst document to preview".to_owned(),
                        tone: UiTone::Warning,
                    }];
                };
                let uri = format!("{TYPST_PREVIEW_SCHEME}{}", typ_path.display());
                vec![HostCommand::OpenCustomView {
                    view_id: TYPST_PREVIEW_VIEW_ID.to_owned(),
                    uri,
                    split: true,
                }]
            }
            "typst:export-pdf" => {
                let Some(typ_path) = self.resolve_command_path(&params) else {
                    return vec![HostCommand::ShowStatus {
                        message: "No active Typst document to export".to_owned(),
                        tone: UiTone::Warning,
                    }];
                };
                self.export_pdf_and_open(&typ_path)
            }
            "typst:sync-to-preview" => {
                let Some(typ_path) = self.resolve_command_path(&params) else {
                    return vec![HostCommand::ShowStatus {
                        message: "No active Typst document to sync".to_owned(),
                        tone: UiTone::Warning,
                    }];
                };
                let line = params.line.unwrap_or(0);
                let column = params.column.unwrap_or(0);
                self.sync_cursor_to_preview(&typ_path, line, column)
            }
            other => vec![HostCommand::ShowStatus {
                message: format!("Unknown typst-sync command '{other}'"),
                tone: UiTone::Warning,
            }],
        }
    }

    fn resolve_command_path(&self, params: &CommandRunParams) -> Option<PathBuf> {
        if let Some(path) = params.path.as_deref()
            && !path.is_empty()
        {
            return Some(PathBuf::from(path));
        }
        if let Some(uri) = params.uri.as_deref()
            && let Some(path) = resolve_typ_path(uri, None)
        {
            return Some(path);
        }
        self.active_typ_path.clone()
    }

    fn handle_ui_action(&mut self, id: &str) -> Vec<HostCommand> {
        match id {
            "recompile" => self.compile_and_emit(true),
            "export_pdf" => {
                let Some(typ_path) = self.active_typ_path.clone() else {
                    return vec![HostCommand::ShowStatus {
                        message: "No active Typst document to export".to_owned(),
                        tone: UiTone::Warning,
                    }];
                };
                self.export_pdf_and_open(&typ_path)
            }
            "zoom_in" => {
                self.zoom_scale = (self.zoom_scale * ZOOM_STEP_FACTOR).min(MAX_ZOOM_SCALE);
                self.compile_and_emit(true)
            }
            "zoom_out" => {
                self.zoom_scale = (self.zoom_scale / ZOOM_STEP_FACTOR).max(MIN_ZOOM_SCALE);
                self.compile_and_emit(true)
            }
            "toggle_auto_compile" => {
                self.auto_compile = !self.auto_compile;
                let state = if self.auto_compile { "on" } else { "off" };
                vec![
                    self.build_chrome_command(),
                    HostCommand::ShowStatus {
                        message: format!("Typst auto-compile turned {state}"),
                        tone: UiTone::Default,
                    },
                ]
            }
            _ => Vec::new(),
        }
    }

    fn handle_editor_event(
        &mut self,
        kind: EditorEventKind,
        path: &str,
        line: u32,
        column: u32,
    ) -> Vec<HostCommand> {
        let Some(active_path) = self.active_typ_path.clone() else {
            // Running as a background command sidecar (no `typst-preview://` pane open):
            // auto-compile `.typ` files to companion `.pdf` on save only when `<stem>.pdf`
            // already exists, so saving partial included `.typ` files does not litter spurious PDFs.
            if matches!(kind, EditorEventKind::Saved) && self.auto_compile {
                let typ_path = PathBuf::from(path);
                if typ_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("typ"))
                {
                    let pdf_path = typ_path.with_extension("pdf");
                    if !pdf_path.exists() {
                        return Vec::new();
                    }
                    return match self.backend.compile_to_pdf(&typ_path, &pdf_path) {
                        Ok(()) => vec![
                            HostCommand::EmitExtensionMessage {
                                target_extension: Some(PDF_EXTENSION_ID.to_owned()),
                                method: "pdf.reload".to_owned(),
                                params: json!({
                                    "path": pdf_path.to_string_lossy().into_owned(),
                                }),
                            },
                            HostCommand::ShowStatus {
                                message: format!("Compiled {}", pdf_path.display()),
                                tone: UiTone::Success,
                            },
                        ],
                        Err(err) => vec![HostCommand::ShowStatus {
                            message: format!("Typst compile error: {err}"),
                            tone: UiTone::Error,
                        }],
                    };
                }
            }
            return Vec::new();
        };
        if !paths_match(&active_path, Path::new(path)) {
            return Vec::new();
        }

        match kind {
            EditorEventKind::Saved => {
                if self.auto_compile {
                    self.compile_and_emit(true)
                } else {
                    Vec::new()
                }
            }
            EditorEventKind::CursorMoved => self.sync_cursor_to_preview(&active_path, line, column),
            EditorEventKind::Opened => Vec::new(),
        }
    }

    fn handle_request_tiles(&mut self, requested_pages: &[u32], dpi: f32) -> Vec<HostCommand> {
        let requested_ppi = dpi.round().clamp(36.0, 600.0) as u32;
        if requested_ppi != self.effective_ppi() && self.active_typ_path.is_some() {
            self.zoom_scale =
                (requested_ppi as f32 / self.base_ppi as f32).clamp(MIN_ZOOM_SCALE, MAX_ZOOM_SCALE);
            return self.compile_and_emit(true);
        }

        let effective_dpi = self.effective_ppi() as f32;
        let mut commands = Vec::new();
        for &page_idx in requested_pages {
            if let Some(rendered) = self.last_pages.iter().find(|p| p.page == page_idx) {
                let tile = encode_tile(&mut self.shm_writer, rendered);
                commands.push(HostCommand::SetTile {
                    page: rendered.page,
                    dpi: effective_dpi,
                    tile,
                });
            }
        }
        commands
    }

    fn compile_and_emit(&mut self, preserve_scroll: bool) -> Vec<HostCommand> {
        let Some(typ_path) = self.active_typ_path.clone() else {
            return vec![HostCommand::ShowStatus {
                message: "No Typst file is open".to_owned(),
                tone: UiTone::Warning,
            }];
        };

        let ppi = self.effective_ppi();
        let file_name = typ_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("document.typ")
            .to_owned();

        match self.backend.compile_to_png_pages(&typ_path, ppi) {
            Ok(pages) => {
                self.last_pages = pages;
                let page_count = self.last_pages.len();
                self.status_label = format!("Ready ({page_count} pp)");
                self.status_tone = UiTone::Success;

                let page_dims: Vec<PageDimensions> = self
                    .last_pages
                    .iter()
                    .map(|p| PageDimensions {
                        page: p.page,
                        width_pt: p.width_pt,
                        height_pt: p.height_pt,
                    })
                    .collect();

                let mut commands = Vec::with_capacity(page_count + 4);
                commands.push(HostCommand::SetTitle {
                    title: format!("Typst: {file_name}"),
                });
                commands.push(self.build_chrome_command());
                commands.push(HostCommand::SetPages {
                    pages: page_dims,
                    preserve_scroll,
                });

                self.shm_writer.clear();
                for page in &self.last_pages {
                    let tile = encode_tile(&mut self.shm_writer, page);
                    commands.push(HostCommand::SetTile {
                        page: page.page,
                        dpi: ppi as f32,
                        tile,
                    });
                }

                commands.push(HostCommand::ShowStatus {
                    message: format!("Compiled {file_name} ({page_count} page(s) at {ppi} PPI)"),
                    tone: UiTone::Success,
                });
                commands
            }
            Err(err) => {
                // Intentionally keep `self.last_pages` intact so the user keeps seeing
                // the last good preview while fixing the compile error.
                self.status_label = "Compile error".to_owned();
                self.status_tone = UiTone::Error;

                let mut commands = Vec::new();
                if !preserve_scroll {
                    commands.push(HostCommand::SetTitle {
                        title: format!("Typst: {file_name}"),
                    });
                }
                commands.push(self.build_chrome_command());
                commands.push(HostCommand::ShowStatus {
                    message: format!("Typst compile error in {file_name}: {err}"),
                    tone: UiTone::Error,
                });
                commands
            }
        }
    }

    fn export_pdf_and_open(&mut self, typ_path: &Path) -> Vec<HostCommand> {
        let output_pdf = typ_path.with_extension("pdf");
        match self.backend.compile_to_pdf(typ_path, &output_pdf) {
            Ok(()) => {
                let pdf_str = output_pdf.to_string_lossy().into_owned();
                let status_message = format!("Exported PDF: {pdf_str}");
                vec![
                    HostCommand::OpenCustomView {
                        view_id: PDF_VIEW_ID.to_owned(),
                        uri: pdf_str,
                        split: true,
                    },
                    HostCommand::ShowStatus {
                        message: status_message,
                        tone: UiTone::Success,
                    },
                ]
            }
            Err(err) => vec![HostCommand::ShowStatus {
                message: format!("Typst PDF export error: {err}"),
                tone: UiTone::Error,
            }],
        }
    }

    fn sync_cursor_to_preview(&self, typ_path: &Path, line: u32, column: u32) -> Vec<HostCommand> {
        let mut commands = vec![tinymist_scroll_preview_request(typ_path, line, column)];

        if !self.last_pages.is_empty() {
            let (page, y_pt) = estimate_preview_position(typ_path, line, &self.last_pages);
            commands.push(HostCommand::ScrollTo {
                page,
                x_pt: 0.0,
                y_pt,
            });
        }

        commands
    }

    fn handle_inverse_sync(&self, page: u32, x_pt: f32, y_pt: f32) -> Vec<HostCommand> {
        let Some(typ_path) = self.active_typ_path.as_deref() else {
            return Vec::new();
        };

        let estimated_line = estimate_source_line(typ_path, page, y_pt, &self.last_pages);
        vec![
            tinymist_inspect_preview_request(typ_path, page, x_pt, y_pt),
            HostCommand::OpenLocation {
                path: typ_path.to_string_lossy().into_owned(),
                line: estimated_line,
                column: 0,
                focus: true,
            },
        ]
    }

    fn build_chrome_command(&self) -> HostCommand {
        let zoom_percent = (self.zoom_scale * 100.0).round() as u32;
        let auto_label = if self.auto_compile {
            "Auto: On"
        } else {
            "Auto: Off"
        };

        let toolbar = UiNode::Row {
            gap: 6.0,
            align: UiAlign::Center,
            children: vec![
                UiNode::Button {
                    id: "recompile".to_owned(),
                    label: "Recompile".to_owned(),
                    icon: Some("refresh".to_owned()),
                    tooltip: Some("Recompile Typst document".to_owned()),
                    disabled: self.active_typ_path.is_none(),
                },
                UiNode::Button {
                    id: "export_pdf".to_owned(),
                    label: "Export PDF".to_owned(),
                    icon: Some("file_text".to_owned()),
                    tooltip: Some("Export to PDF and open in PDF viewer".to_owned()),
                    disabled: self.active_typ_path.is_none(),
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "zoom_out".to_owned(),
                    label: "-".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom out".to_owned()),
                    disabled: self.zoom_scale <= MIN_ZOOM_SCALE,
                },
                UiNode::Label {
                    text: format!("{zoom_percent}%"),
                    tone: UiTone::Muted,
                },
                UiNode::Button {
                    id: "zoom_in".to_owned(),
                    label: "+".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom in".to_owned()),
                    disabled: self.zoom_scale >= MAX_ZOOM_SCALE,
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "toggle_auto_compile".to_owned(),
                    label: auto_label.to_owned(),
                    icon: None,
                    tooltip: Some("Toggle automatic recompile on save".to_owned()),
                    disabled: false,
                },
                UiNode::Spacer,
                UiNode::Badge {
                    text: self.status_label.clone(),
                    tone: self.status_tone,
                },
            ],
        };

        HostCommand::SetChrome {
            toolbar: Some(toolbar),
            sidebar: None,
            status: Some(self.status_label.clone()),
        }
    }

    /// Runs the newline-delimited JSON-RPC 2.0 event loop over `reader` and `writer`.
    ///
    /// Wraps `writer` in an `Arc<Mutex<W>>` so background `typst watch` processes can
    /// stream [`HostCommand`]s concurrently with the main stdio loop.
    pub fn run_stdio_loop<R: BufRead, W: Write + Send + 'static>(
        &mut self,
        reader: R,
        writer: W,
    ) -> Result<()> {
        self.run_stdio_loop_shared(reader, Arc::new(Mutex::new(writer)))
    }

    /// Runs the newline-delimited JSON-RPC 2.0 event loop using a caller-owned shared
    /// `Arc<Mutex<W>>` writer.
    pub fn run_stdio_loop_shared<R: BufRead, W: Write + Send + 'static>(
        &mut self,
        mut reader: R,
        writer: Arc<Mutex<W>>,
    ) -> Result<()> {
        let mut watchers: HashMap<PathBuf, TypstWatchProcess> = HashMap::new();
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader
                .read_line(&mut line)
                .context("failed to read JSON-RPC line from stdin")?;
            if bytes_read == 0 {
                break;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let message: JsonRpcMessage = match serde_json::from_str(trimmed) {
                Ok(msg) => msg,
                Err(err) => {
                    log::warn!("failed to parse incoming JSON-RPC message: {err}");
                    let status = HostCommand::ShowStatus {
                        message: format!("Malformed JSON-RPC message: {err}"),
                        tone: UiTone::Error,
                    };
                    let mut guard = writer
                        .lock()
                        .map_err(|_| anyhow::anyhow!("stdout writer mutex poisoned"))?;
                    write_host_command(&mut *guard, &status)?;
                    continue;
                }
            };

            let handled_by_watcher = if self.active_typ_path.is_none()
                && self.auto_compile
                && let Some(typst_bin) = self.backend.watch_binary()
                && let Some(typ_path) = extract_background_watch_typ_path(&message)
            {
                let pdf_path = typ_path.with_extension("pdf");
                let watch_key = typ_path.canonicalize().unwrap_or_else(|_| typ_path.clone());
                if watchers
                    .get(&watch_key)
                    .is_some_and(TypstWatchProcess::is_alive)
                {
                    true
                } else {
                    let writer_for_cb = Arc::clone(&writer);
                    let callback_pdf_path = pdf_path.clone();
                    match TypstWatchProcess::spawn(
                        typst_bin,
                        typ_path.clone(),
                        pdf_path,
                        move |event| {
                            let commands = watch_event_to_host_commands(event, &callback_pdf_path);
                            if let Ok(mut guard) = writer_for_cb.lock() {
                                for cmd in &commands {
                                    if let Err(err) = write_host_command(&mut *guard, cmd) {
                                        log::warn!(
                                            "failed to write typst watch HostCommand: {err}"
                                        );
                                        break;
                                    }
                                }
                            }
                        },
                    ) {
                        Ok(watcher) => {
                            watchers.insert(watch_key, watcher);
                            true
                        }
                        Err(err) => {
                            log::warn!(
                                "failed to spawn persistent typst watch for '{}': {err}",
                                typ_path.display()
                            );
                            false
                        }
                    }
                }
            } else {
                false
            };

            if handled_by_watcher {
                if let JsonRpcMessage::Request(request) = message {
                    let resp =
                        JsonRpcResponse::ok(request.id, json!({ "ok": true, "commands": 0 }));
                    let mut guard = writer
                        .lock()
                        .map_err(|_| anyhow::anyhow!("stdout writer mutex poisoned"))?;
                    write_json_line(&mut *guard, &JsonRpcMessage::Response(resp))?;
                }
                continue;
            }

            let (commands, response) = self.handle_message(message);
            if !self.auto_compile && !watchers.is_empty() {
                watchers.clear();
            }
            {
                let mut guard = writer
                    .lock()
                    .map_err(|_| anyhow::anyhow!("stdout writer mutex poisoned"))?;
                for cmd in &commands {
                    write_host_command(&mut *guard, cmd)?;
                }
                if let Some(resp) = response {
                    write_json_line(&mut *guard, &JsonRpcMessage::Response(resp))?;
                }
            }
        }
        Ok(())
    }
}

/// Converts a [`WatchEvent`] emitted by a persistent `typst watch` process into
/// [`HostCommand`]s to send over stdout.
pub fn watch_event_to_host_commands(event: WatchEvent, pdf_path: &Path) -> Vec<HostCommand> {
    match event {
        WatchEvent::CompiledOk => {
            let file_name = pdf_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| pdf_path.to_string_lossy().into_owned());
            vec![
                HostCommand::EmitExtensionMessage {
                    target_extension: Some(PDF_EXTENSION_ID.to_owned()),
                    method: "pdf.reload".to_owned(),
                    params: json!({
                        "path": pdf_path.to_string_lossy().into_owned(),
                    }),
                },
                HostCommand::ShowStatus {
                    message: format!("Typst compiled {file_name}"),
                    tone: UiTone::Success,
                },
            ]
        }
        WatchEvent::CompiledErr(message) => vec![HostCommand::ShowStatus {
            message,
            tone: UiTone::Error,
        }],
    }
}

fn extract_background_watch_typ_path(message: &JsonRpcMessage) -> Option<PathBuf> {
    let params = match message {
        JsonRpcMessage::Notification(notif) if notif.method == VIEW_EVENT_METHOD => &notif.params,
        JsonRpcMessage::Request(req) if req.method == VIEW_EVENT_METHOD => &req.params,
        _ => return None,
    };
    let Ok(ViewEvent::EditorEvent { kind, path, .. }) =
        serde_json::from_value::<ViewEvent>(params.clone())
    else {
        return None;
    };
    if !matches!(kind, EditorEventKind::Saved | EditorEventKind::Opened) {
        return None;
    }
    let typ_path = PathBuf::from(path);
    if !typ_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("typ"))
    {
        return None;
    }
    let pdf_path = typ_path.with_extension("pdf");
    if !pdf_path.exists() {
        return None;
    }
    Some(typ_path)
}

fn encode_tile(shm_writer: &mut ShmTileWriter, page: &RenderedTypstPage) -> TilePayload {
    match shm_writer.write_tile(&page.rgba, page.width_px, page.height_px) {
        Ok(payload) => payload,
        Err(err) => {
            log::warn!(
                "failed to write SHM tile for page {}, falling back to inline base64: {err}",
                page.page
            );
            TilePayload::inline_rgba(&page.rgba, page.width_px, page.height_px)
        }
    }
}

fn write_host_command<W: Write>(writer: &mut W, command: &HostCommand) -> Result<()> {
    let params = serde_json::to_value(command).context("failed to serialize HostCommand")?;
    let notif = JsonRpcNotification::new(HOST_COMMAND_METHOD, params);
    write_json_line(writer, &JsonRpcMessage::Notification(notif))
}

fn write_json_line<W: Write>(writer: &mut W, message: &JsonRpcMessage) -> Result<()> {
    let encoded = serde_json::to_string(message).context("failed to serialize JSON-RPC message")?;
    writer
        .write_all(encoded.as_bytes())
        .context("failed to write JSON-RPC message to stdout")?;
    writer
        .write_all(b"\n")
        .context("failed to write newline to stdout")?;
    writer.flush().context("failed to flush stdout")?;
    Ok(())
}

/// Resolves a filesystem path from a `typst-preview://`, `file://`, or plain path URI.
pub fn resolve_typ_path(uri: &str, explicit_path: Option<&str>) -> Option<PathBuf> {
    if let Some(path) = explicit_path
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    if let Some(stripped) = uri.strip_prefix(TYPST_PREVIEW_SCHEME)
        && !stripped.is_empty()
    {
        return Some(PathBuf::from(stripped));
    }
    if let Some(stripped) = uri.strip_prefix("file://")
        && !stripped.is_empty()
    {
        return Some(PathBuf::from(stripped));
    }
    if !uri.is_empty() {
        return Some(PathBuf::from(uri));
    }
    None
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn count_source_lines(path: &Path) -> Option<u32> {
    let content = std::fs::read_to_string(path).ok()?;
    let lines = content.lines().count().max(1) as u32;
    Some(lines)
}

fn estimate_preview_position(
    typ_path: &Path,
    line: u32,
    pages: &[RenderedTypstPage],
) -> (u32, f32) {
    let total_pages = pages.len().max(1) as u32;
    let total_lines = count_source_lines(typ_path)
        .unwrap_or_else(|| total_pages.saturating_mul(FALLBACK_LINES_PER_PAGE).max(1));

    let fraction = (line as f32 / total_lines as f32).clamp(0.0, 0.9999);
    let scaled = fraction * total_pages as f32;
    let page_idx = (scaled.floor() as u32).min(total_pages - 1);
    let page_frac = (scaled - page_idx as f32).clamp(0.0, 1.0);
    let page_height = pages
        .get(page_idx as usize)
        .map(|p| p.height_pt)
        .unwrap_or(792.0);
    (page_idx, page_frac * page_height)
}

fn estimate_source_line(
    typ_path: &Path,
    page: u32,
    y_pt: f32,
    pages: &[RenderedTypstPage],
) -> u32 {
    let total_pages = pages.len().max(1) as u32;
    let clamped_page = page.min(total_pages - 1);
    let page_height = pages
        .get(clamped_page as usize)
        .map(|p| p.height_pt)
        .unwrap_or(792.0)
        .max(1.0);
    let page_frac = (y_pt / page_height).clamp(0.0, 1.0);
    let doc_frac = ((clamped_page as f32 + page_frac) / total_pages as f32).clamp(0.0, 1.0);

    let total_lines = count_source_lines(typ_path)
        .unwrap_or_else(|| total_pages.saturating_mul(FALLBACK_LINES_PER_PAGE).max(1));
    (doc_frac * total_lines as f32).round() as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::{
        TINYMIST_LANGUAGE_SERVER, WORKSPACE_EXECUTE_COMMAND, tinymist_export_pdf_request,
    };
    use anyhow::anyhow;
    use extension_sidecar::{Modifiers, MouseButton, read_shm_tile};

    #[derive(Clone)]
    struct MockState {
        pages_result: Result<Vec<RenderedTypstPage>, String>,
        pdf_result: Result<(), String>,
        compile_png_calls: Vec<(PathBuf, u32)>,
        compile_pdf_calls: Vec<(PathBuf, PathBuf)>,
    }

    #[derive(Clone)]
    struct MockTypstBackend {
        state: Arc<Mutex<MockState>>,
    }

    impl MockTypstBackend {
        fn new(pages: Vec<RenderedTypstPage>) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockState {
                    pages_result: Ok(pages),
                    pdf_result: Ok(()),
                    compile_png_calls: Vec::new(),
                    compile_pdf_calls: Vec::new(),
                })),
            }
        }

        fn set_png_result(&self, result: Result<Vec<RenderedTypstPage>, String>) {
            self.state.lock().unwrap().pages_result = result;
        }

        fn set_pdf_result(&self, result: Result<(), String>) {
            self.state.lock().unwrap().pdf_result = result;
        }

        fn png_calls(&self) -> Vec<(PathBuf, u32)> {
            self.state.lock().unwrap().compile_png_calls.clone()
        }

        fn pdf_calls(&self) -> Vec<(PathBuf, PathBuf)> {
            self.state.lock().unwrap().compile_pdf_calls.clone()
        }
    }

    impl TypstBackend for MockTypstBackend {
        fn compile_to_png_pages(&self, typ_path: &Path, ppi: u32) -> Result<Vec<RenderedTypstPage>> {
            let mut state = self.state.lock().unwrap();
            state.compile_png_calls.push((typ_path.to_path_buf(), ppi));
            state
                .pages_result
                .clone()
                .map_err(|msg| anyhow!("{msg}"))
        }

        fn compile_to_pdf(&self, typ_path: &Path, output_pdf: &Path) -> Result<()> {
            let mut state = self.state.lock().unwrap();
            state
                .compile_pdf_calls
                .push((typ_path.to_path_buf(), output_pdf.to_path_buf()));
            state.pdf_result.clone().map_err(|msg| anyhow!("{msg}"))
        }
    }

    fn sample_page(page: u32, r: u8, g: u8, b: u8) -> RenderedTypstPage {
        RenderedTypstPage {
            page,
            width_px: 2,
            height_px: 2,
            width_pt: 595.0,
            height_pt: 842.0,
            rgba: vec![
                r, g, b, 255, r, g, b, 255, r, g, b, 255, r, g, b, 255,
            ],
        }
    }

    #[test]
    fn open_compiles_pages_writes_shm_tiles_and_sets_chrome() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![
            sample_page(0, 255, 0, 0),
            sample_page(1, 0, 255, 0),
        ]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend.clone(), shm);

        let commands = sidecar.handle_view_event(ViewEvent::Open {
            uri: "typst-preview:///tmp/paper.typ".to_owned(),
            path: Some("/tmp/paper.typ".to_owned()),
        });

        assert_eq!(
            backend.png_calls(),
            vec![(PathBuf::from("/tmp/paper.typ"), 144)]
        );
        assert_eq!(sidecar.last_pages().len(), 2);

        assert!(matches!(
            &commands[0],
            HostCommand::SetTitle { title } if title == "Typst: paper.typ"
        ));
        assert!(matches!(
            &commands[1],
            HostCommand::SetChrome { toolbar: Some(UiNode::Row { .. }), .. }
        ));
        assert!(matches!(
            &commands[2],
            HostCommand::SetPages { pages, preserve_scroll: false } if pages.len() == 2
        ));

        // Verify SHM tile contents for both pages.
        let mut tiles = Vec::new();
        for cmd in &commands {
            if let HostCommand::SetTile { page, dpi, tile } = cmd {
                assert_eq!(*dpi, 144.0);
                let TilePayload::SharedMemory {
                    path,
                    offset,
                    len,
                    width,
                    height,
                } = tile
                else {
                    panic!("expected SharedMemory tile payload");
                };
                assert_eq!((*width, *height), (2, 2));
                let bytes = read_shm_tile(path, *offset, *len).unwrap();
                tiles.push((*page, bytes));
            }
        }
        assert_eq!(tiles.len(), 2);
        assert_eq!(tiles[0].0, 0);
        assert_eq!(tiles[0].1[0..4], [255, 0, 0, 255]);
        assert_eq!(tiles[1].0, 1);
        assert_eq!(tiles[1].1[0..4], [0, 255, 0, 255]);

        assert!(matches!(
            commands.last(),
            Some(HostCommand::ShowStatus { tone: UiTone::Success, .. })
        ));
    }

    #[test]
    fn save_recompiles_preserving_scroll_and_error_keeps_last_good_preview() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![sample_page(0, 10, 20, 30)]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend.clone(), shm);

        let _ = sidecar.handle_view_event(ViewEvent::Open {
            uri: "typst-preview:///tmp/notes.typ".to_owned(),
            path: None,
        });
        assert_eq!(sidecar.last_pages().len(), 1);

        // Successful save recompiles in-place with preserve_scroll: true.
        backend.set_png_result(Ok(vec![
            sample_page(0, 1, 2, 3),
            sample_page(1, 4, 5, 6),
        ]));
        let save_cmds = sidecar.handle_view_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: "/tmp/notes.typ".to_owned(),
            line: 12,
            column: 0,
        });
        assert!(save_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { pages, preserve_scroll: true } if pages.len() == 2
        )));
        assert_eq!(sidecar.last_pages().len(), 2);

        // Compile error on next save must show UiTone::Error WITHOUT wiping last good pages.
        backend.set_png_result(Err("error: unclosed delimiter".to_owned()));
        let err_cmds = sidecar.handle_view_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: "/tmp/notes.typ".to_owned(),
            line: 15,
            column: 4,
        });

        assert!(
            !err_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetPages { .. })),
            "compile error must not overwrite or wipe existing pages"
        );
        assert!(err_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ShowStatus { message, tone: UiTone::Error }
                if message.contains("unclosed delimiter")
        )));
        assert_eq!(
            sidecar.last_pages().len(),
            2,
            "last good pages must remain cached after compile error"
        );
    }

    #[test]
    fn commands_open_preview_export_pdf_and_sync_to_preview() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![sample_page(0, 0, 0, 255)]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend.clone(), shm);

        // typst:open-preview
        let open_cmds = sidecar.handle_command_run(CommandRunParams {
            command: "typst:open-preview".to_owned(),
            path: Some("/tmp/thesis.typ".to_owned()),
            uri: None,
            line: None,
            column: None,
        });
        assert_eq!(
            open_cmds,
            vec![HostCommand::OpenCustomView {
                view_id: "typst-preview".to_owned(),
                uri: "typst-preview:///tmp/thesis.typ".to_owned(),
                split: true,
            }]
        );

        // typst:export-pdf
        let export_cmds = sidecar.handle_command_run(CommandRunParams {
            command: "typst:export-pdf".to_owned(),
            path: Some("/tmp/thesis.typ".to_owned()),
            uri: None,
            line: None,
            column: None,
        });
        assert_eq!(
            backend.pdf_calls(),
            vec![(
                PathBuf::from("/tmp/thesis.typ"),
                PathBuf::from("/tmp/thesis.pdf")
            )]
        );
        assert!(export_cmds.iter().any(|c| matches!(
            c,
            HostCommand::OpenCustomView { view_id, uri, split: true }
                if view_id == "pdf" && uri == "/tmp/thesis.pdf"
        )));

        // PDF export error reports UiTone::Error
        backend.set_pdf_result(Err("missing font".to_owned()));
        let export_err = sidecar.handle_command_run(CommandRunParams {
            command: "typst:export-pdf".to_owned(),
            path: Some("/tmp/thesis.typ".to_owned()),
            uri: None,
            line: None,
            column: None,
        });
        assert!(matches!(
            export_err.as_slice(),
            [HostCommand::ShowStatus { message, tone: UiTone::Error }]
                if message.contains("missing font")
        ));
    }

    #[test]
    fn run_command_and_extension_message_command_run_dispatch_typst_commands() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![sample_page(0, 0, 0, 255)]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend.clone(), shm);

        // ViewEvent::RunCommand -> typst:open-preview
        let open_cmds = sidecar.handle_view_event(ViewEvent::RunCommand {
            command_id: "typst:open-preview".to_owned(),
            params: json!({ "path": "/tmp/paper.typ" }),
        });
        assert_eq!(
            open_cmds,
            vec![HostCommand::OpenCustomView {
                view_id: "typst-preview".to_owned(),
                uri: "typst-preview:///tmp/paper.typ".to_owned(),
                split: true,
            }]
        );

        // ViewEvent::RunCommand -> typst:export-pdf
        let export_cmds = sidecar.handle_view_event(ViewEvent::RunCommand {
            command_id: "typst:export-pdf".to_owned(),
            params: json!({ "path": "/tmp/paper.typ" }),
        });
        assert!(export_cmds.iter().any(|c| matches!(
            c,
            HostCommand::OpenCustomView { view_id, uri, split: true }
                if view_id == "pdf" && uri == "/tmp/paper.pdf"
        )));

        // ViewEvent::RunCommand -> typst:sync-to-preview
        let sync_cmds = sidecar.handle_view_event(ViewEvent::RunCommand {
            command_id: "typst:sync-to-preview".to_owned(),
            params: json!({ "path": "/tmp/paper.typ", "line": 12, "column": 3 }),
        });
        assert!(sync_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SendLspRequest { language_server, .. }
                if language_server == TINYMIST_LANGUAGE_SERVER
        )));

        // ViewEvent::ExtensionMessage { method: "command.run", .. } compatibility
        let ext_cmds = sidecar.handle_view_event(ViewEvent::ExtensionMessage {
            from_extension: "zed".to_owned(),
            method: COMMAND_RUN_METHOD.to_owned(),
            params: json!({
                "command": "typst:open-preview",
                "path": "/tmp/compat.typ",
            }),
        });
        assert_eq!(
            ext_cmds,
            vec![HostCommand::OpenCustomView {
                view_id: "typst-preview".to_owned(),
                uri: "typst-preview:///tmp/compat.typ".to_owned(),
                split: true,
            }]
        );
    }

    #[test]
    fn background_save_only_compiles_when_companion_pdf_exists_and_targets_pdf_viewer() {
        let dir = tempfile::tempdir().unwrap();
        let shm_dir = tempfile::tempdir().unwrap();
        let typ_path = dir.path().join("chapter.typ");
        let pdf_path = dir.path().join("chapter.pdf");
        std::fs::write(&typ_path, "= Chapter 1").unwrap();

        let backend = MockTypstBackend::new(vec![]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend.clone(), shm);

        // Without companion PDF, saving should not auto-compile.
        let skipped = sidecar.handle_view_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: typ_path.to_string_lossy().into_owned(),
            line: 1,
            column: 0,
        });
        assert!(skipped.is_empty());
        assert!(backend.pdf_calls().is_empty());

        // Once companion PDF exists, saving compiles and targets "pdf-viewer".
        std::fs::write(&pdf_path, b"%PDF-1.7").unwrap();
        let compiled = sidecar.handle_view_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: typ_path.to_string_lossy().into_owned(),
            line: 1,
            column: 0,
        });
        assert_eq!(backend.pdf_calls().len(), 1);
        assert_eq!(
            compiled[0],
            HostCommand::EmitExtensionMessage {
                target_extension: Some("pdf-viewer".to_owned()),
                method: "pdf.reload".to_owned(),
                params: json!({ "path": pdf_path.to_string_lossy().into_owned() }),
            }
        );
    }

    #[test]
    fn cursor_sync_and_cmd_click_emit_tinymist_lsp_requests() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![
            sample_page(0, 10, 10, 10),
            sample_page(1, 20, 20, 20),
        ]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend, shm);

        let _ = sidecar.handle_view_event(ViewEvent::Open {
            uri: "typst-preview:///tmp/article.typ".to_owned(),
            path: Some("/tmp/article.typ".to_owned()),
        });

        // Forward cursor sync
        let sync_cmds = sidecar.handle_view_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::CursorMoved,
            path: "/tmp/article.typ".to_owned(),
            line: 60,
            column: 8,
        });
        assert!(sync_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SendLspRequest { language_server, method, params }
                if language_server == TINYMIST_LANGUAGE_SERVER
                    && method == WORKSPACE_EXECUTE_COMMAND
                    && params["command"] == "tinymist.scrollPreview"
                    && params["arguments"][0]["line"] == 60
                    && params["arguments"][0]["character"] == 8
        )));
        assert!(
            sync_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::ScrollTo { page: 1, .. }))
        );

        // Inverse Cmd/Ctrl+Click sync
        let click_cmds = sidecar.handle_view_event(ViewEvent::Click {
            page: 1,
            x_pt: 120.0,
            y_pt: 421.0,
            modifiers: Modifiers {
                command: true,
                ..Default::default()
            },
            button: MouseButton::Left,
        });
        assert!(click_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SendLspRequest { language_server, method, params }
                if language_server == TINYMIST_LANGUAGE_SERVER
                    && method == WORKSPACE_EXECUTE_COMMAND
                    && params["command"] == "tinymist.doInspectPreview"
                    && params["arguments"][0]["page"] == 1
        )));
        assert!(click_cmds.iter().any(|c| matches!(
            c,
            HostCommand::OpenLocation { path, focus: true, .. }
                if path == "/tmp/article.typ"
        )));
    }

    #[test]
    fn tinymist_lsp_request_formatting() {
        let path = Path::new("/work/main.typ");
        let pdf = Path::new("/work/main.pdf");

        let scroll = tinymist_scroll_preview_request(path, 42, 7);
        assert_eq!(
            scroll,
            HostCommand::SendLspRequest {
                language_server: "tinymist".to_owned(),
                method: "workspace/executeCommand".to_owned(),
                params: json!({
                    "command": "tinymist.scrollPreview",
                    "arguments": [{
                        "event": "panelScrollTo",
                        "filepath": "/work/main.typ",
                        "line": 42,
                        "character": 7,
                    }],
                }),
            }
        );

        let export = tinymist_export_pdf_request(path, Some(pdf));
        assert_eq!(
            export,
            HostCommand::SendLspRequest {
                language_server: "tinymist".to_owned(),
                method: "workspace/executeCommand".to_owned(),
                params: json!({
                    "command": "tinymist.exportPdf",
                    "arguments": [
                        "/work/main.typ",
                        { "outputPath": "/work/main.pdf" }
                    ],
                }),
            }
        );

        let inspect = tinymist_inspect_preview_request(path, 2, 100.5, 250.0);
        assert_eq!(
            inspect,
            HostCommand::SendLspRequest {
                language_server: "tinymist".to_owned(),
                method: "workspace/executeCommand".to_owned(),
                params: json!({
                    "command": "tinymist.doInspectPreview",
                    "arguments": [{
                        "filepath": "/work/main.typ",
                        "page": 2,
                        "x": 100.5,
                        "y": 250.0,
                    }],
                }),
            }
        );
    }

    #[test]
    fn stdio_loop_handles_jsonrpc_notifications_and_requests() {
        let shm_dir = tempfile::tempdir().unwrap();
        let backend = MockTypstBackend::new(vec![sample_page(0, 100, 150, 200)]);
        let shm = ShmTileWriter::new_in(shm_dir.path().to_path_buf()).unwrap();
        let mut sidecar = TypstSyncSidecar::with_shm_writer(backend, shm);

        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"command.run","params":{"command":"typst:open-preview","path":"/tmp/doc.typ"}}"#,
            "\n"
        );
        let output = Arc::new(Mutex::new(Vec::new()));
        sidecar
            .run_stdio_loop_shared(std::io::Cursor::new(input.as_bytes()), Arc::clone(&output))
            .unwrap();

        let out_str = String::from_utf8(output.lock().unwrap().clone()).unwrap();
        let lines: Vec<&str> = out_str.lines().collect();
        assert_eq!(lines.len(), 2);

        let first: JsonRpcMessage = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            first,
            JsonRpcMessage::Response(JsonRpcResponse::ok(1u64, json!({ "pong": true })))
        );

        let second: JsonRpcMessage = serde_json::from_str(lines[1]).unwrap();
        let JsonRpcMessage::Notification(notif) = second else {
            panic!("expected HostCommand notification");
        };
        assert_eq!(notif.method, HOST_COMMAND_METHOD);
        let cmd: HostCommand = serde_json::from_value(notif.params).unwrap();
        assert_eq!(
            cmd,
            HostCommand::OpenCustomView {
                view_id: "typst-preview".to_owned(),
                uri: "typst-preview:///tmp/doc.typ".to_owned(),
                split: true,
            }
        );
    }

    #[test]
    fn watch_event_to_host_commands_emits_reload_and_status() {
        let pdf_path = Path::new("/tmp/paper.pdf");

        let ok_cmds = watch_event_to_host_commands(WatchEvent::CompiledOk, pdf_path);
        assert_eq!(
            ok_cmds,
            vec![
                HostCommand::EmitExtensionMessage {
                    target_extension: Some("pdf-viewer".to_owned()),
                    method: "pdf.reload".to_owned(),
                    params: json!({ "path": "/tmp/paper.pdf" }),
                },
                HostCommand::ShowStatus {
                    message: "Typst compiled paper.pdf".to_owned(),
                    tone: UiTone::Success,
                },
            ]
        );

        let err_cmds = watch_event_to_host_commands(
            WatchEvent::CompiledErr("error: unclosed delimiter".to_owned()),
            pdf_path,
        );
        assert_eq!(
            err_cmds,
            vec![HostCommand::ShowStatus {
                message: "error: unclosed delimiter".to_owned(),
                tone: UiTone::Error,
            }]
        );
    }

    #[test]
    fn extract_background_watch_typ_path_filters_events_and_requires_companion_pdf() {
        let dir = tempfile::tempdir().unwrap();
        let typ_path = dir.path().join("paper.typ");
        let pdf_path = dir.path().join("paper.pdf");
        let rs_path = dir.path().join("lib.rs");
        std::fs::write(&typ_path, "= Title").unwrap();
        std::fs::write(&rs_path, "fn main() {}").unwrap();

        let make_msg = |kind: EditorEventKind, path: &Path| {
            JsonRpcMessage::Notification(JsonRpcNotification::new(
                VIEW_EVENT_METHOD,
                serde_json::to_value(ViewEvent::EditorEvent {
                    kind,
                    path: path.to_string_lossy().into_owned(),
                    line: 1,
                    column: 0,
                })
                .unwrap(),
            ))
        };

        // Without companion PDF, neither Saved nor Opened triggers a watcher.
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::Saved, &typ_path)),
            None
        );
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::Opened, &typ_path)),
            None
        );

        // Once companion PDF exists, both Saved and Opened match, while CursorMoved and non-.typ do not.
        std::fs::write(&pdf_path, b"%PDF-1.7").unwrap();
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::Saved, &typ_path)),
            Some(typ_path.clone())
        );
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::Opened, &typ_path)),
            Some(typ_path.clone())
        );
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::CursorMoved, &typ_path)),
            None
        );
        assert_eq!(
            extract_background_watch_typ_path(&make_msg(EditorEventKind::Saved, &rs_path)),
            None
        );
    }
}
