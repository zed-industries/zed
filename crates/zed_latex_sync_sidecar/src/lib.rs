//! LaTeX SyncTeX sidecar implementing the Zed `extension_sidecar` JSON-RPC 2.0 protocol.

pub mod synctex;

use anyhow::{Context as _, Result};
use extension_sidecar::{
    EditorEventKind, HOST_COMMAND_METHOD, HostCommand, JsonRpcError, JsonRpcMessage,
    JsonRpcNotification, JsonRpcResponse, UiTone, VIEW_EVENT_METHOD, ViewEvent, error_codes,
};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use synctex::{
    CliSyncTexRunner, SyncTexForwardHit, SyncTexRunner, is_synctex_not_found, resolve_pdf_for_tex,
};

const PDF_VIEW_ID: &str = "pdf";
const PDF_EXTENSION_ID: &str = "pdf-viewer";
const FORWARD_SEARCH_COMMAND: &str = "latex:forward-search";
const TOGGLE_AUTO_SYNC_COMMAND: &str = "latex:toggle-auto-sync";

/// Stateful LaTeX SyncTeX sidecar controller.
pub struct LatexSyncSidecar<R: SyncTexRunner = CliSyncTexRunner> {
    runner: R,
    auto_sync: bool,
}

impl Default for LatexSyncSidecar<CliSyncTexRunner> {
    fn default() -> Self {
        Self::new(CliSyncTexRunner::new())
    }
}

impl<R: SyncTexRunner> LatexSyncSidecar<R> {
    /// Creates a new sidecar instance with `auto_sync` enabled by default.
    pub fn new(runner: R) -> Self {
        Self {
            runner,
            auto_sync: true,
        }
    }

    /// Returns whether auto-sync on `.tex` save is currently enabled.
    pub fn auto_sync(&self) -> bool {
        self.auto_sync
    }

    /// Processes a single [`ViewEvent`] and returns the resulting [`HostCommand`]s.
    pub fn handle_event(&mut self, event: ViewEvent) -> Vec<HostCommand> {
        match event {
            ViewEvent::EditorEvent {
                kind: EditorEventKind::Saved,
                path,
                line,
                column,
            } => self.handle_editor_saved(&path, line, column),
            ViewEvent::RunCommand { command_id, params } => {
                self.dispatch_command(&command_id, &params)
            }
            ViewEvent::ExtensionMessage { method, params, .. } => match method.as_str() {
                "command.run" => self.handle_command_run(&params),
                "pdf.clicked" => self.handle_pdf_clicked(&params),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Processes a single newline-delimited JSON-RPC 2.0 message line and returns
    /// outgoing JSON-RPC messages (host command notifications and/or responses).
    pub fn handle_json_rpc_line(&mut self, line: &str) -> Result<Vec<JsonRpcMessage>> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let message: JsonRpcMessage =
            serde_json::from_str(trimmed).context("failed to parse JSON-RPC 2.0 message")?;

        match message {
            JsonRpcMessage::Notification(notification) => {
                if notification.method != VIEW_EVENT_METHOD {
                    return Ok(Vec::new());
                }
                let event: ViewEvent = serde_json::from_value(notification.params)
                    .context("failed to deserialize ViewEvent notification params")?;
                let commands = self.handle_event(event);
                commands_to_notifications(commands)
            }
            JsonRpcMessage::Request(request) => match request.method.as_str() {
                VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(request.params) {
                    Ok(event) => {
                        let commands = self.handle_event(event);
                        let mut outgoing = commands_to_notifications(commands)?;
                        outgoing.push(JsonRpcMessage::Response(JsonRpcResponse::ok(
                            request.id,
                            json!({ "ok": true }),
                        )));
                        Ok(outgoing)
                    }
                    Err(err) => Ok(vec![JsonRpcMessage::Response(JsonRpcResponse::err(
                        request.id,
                        JsonRpcError::new(
                            error_codes::INVALID_PARAMS,
                            format!("invalid ViewEvent params: {err}"),
                        ),
                    ))]),
                },
                "ping" => Ok(vec![JsonRpcMessage::Response(JsonRpcResponse::ok(
                    request.id,
                    json!({ "pong": true }),
                ))]),
                other => Ok(vec![JsonRpcMessage::Response(JsonRpcResponse::err(
                    request.id,
                    JsonRpcError::new(
                        error_codes::METHOD_NOT_FOUND,
                        format!("unknown method: {other}"),
                    ),
                ))]),
            },
            JsonRpcMessage::Response(_) => Ok(Vec::new()),
        }
    }

    /// Runs the blocking newline-delimited JSON-RPC 2.0 event loop over `reader` and `writer`.
    pub fn run_stdio_loop<I: BufRead, O: Write>(
        &mut self,
        mut reader: I,
        mut writer: O,
    ) -> Result<()> {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader
                .read_line(&mut line)
                .context("failed to read JSON-RPC line from stdin")?;
            if bytes_read == 0 {
                break;
            }

            let outgoing = match self.handle_json_rpc_line(&line) {
                Ok(messages) => messages,
                Err(err) => {
                    log::warn!("ignoring malformed JSON-RPC message: {err:#}");
                    continue;
                }
            };

            for msg in outgoing {
                let encoded =
                    serde_json::to_string(&msg).context("failed to serialize outgoing JSON-RPC")?;
                writeln!(writer, "{encoded}")
                    .context("failed to write JSON-RPC message to stdout")?;
            }
            writer
                .flush()
                .context("failed to flush JSON-RPC stdout")?;
        }
        Ok(())
    }

    fn handle_editor_saved(&self, path: &str, line: u32, column: u32) -> Vec<HostCommand> {
        if !self.auto_sync || !is_tex_file(Path::new(path)) {
            return Vec::new();
        }

        let tex_path = Path::new(path);
        let Some(pdf_path) = resolve_pdf_for_tex(tex_path) else {
            return Vec::new();
        };
        let pdf_str = pdf_path.to_string_lossy().into_owned();

        let mut commands = vec![HostCommand::EmitExtensionMessage {
            target_extension: Some(PDF_EXTENSION_ID.to_owned()),
            method: "pdf.reload".to_owned(),
            params: json!({ "path": pdf_str }),
        }];

        match self.runner.forward_search(tex_path, line, column, &pdf_path) {
            Ok(hits) if !hits.is_empty() => {
                commands.extend(forward_hits_to_pdf_commands(&pdf_str, &hits));
            }
            Ok(_) => {}
            Err(err) if is_synctex_not_found(&err) => {
                commands.push(texlab_forward_search_request(tex_path, line, column));
            }
            Err(err) => {
                log::warn!("SyncTeX forward search on save failed: {err:#}");
            }
        }

        commands
    }

    fn handle_command_run(&mut self, params: &Value) -> Vec<HostCommand> {
        let Some(command_name) = params
            .get("command")
            .or_else(|| params.get("name"))
            .or_else(|| params.get("id"))
            .and_then(Value::as_str)
        else {
            return Vec::new();
        };

        self.dispatch_command(command_name, params)
    }

    fn dispatch_command(&mut self, command_id: &str, params: &Value) -> Vec<HostCommand> {
        let payload = params.get("args").unwrap_or(params);

        match command_id {
            FORWARD_SEARCH_COMMAND => self.handle_forward_search_command(payload),
            TOGGLE_AUTO_SYNC_COMMAND => {
                self.auto_sync = !self.auto_sync;
                let state = if self.auto_sync {
                    "enabled"
                } else {
                    "disabled"
                };
                vec![HostCommand::ShowStatus {
                    message: format!("LaTeX auto-sync on save: {state}"),
                    tone: UiTone::Accent,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn handle_forward_search_command(&self, payload: &Value) -> Vec<HostCommand> {
        let Some(tex_path_str) = payload.get("path").and_then(Value::as_str) else {
            return vec![HostCommand::ShowStatus {
                message: "LaTeX forward search requires a .tex file path".to_owned(),
                tone: UiTone::Warning,
            }];
        };

        let line = payload
            .get("line")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .min(u32::MAX as u64) as u32;
        let column = payload
            .get("column")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32;

        let tex_path = Path::new(tex_path_str);
        let Some(pdf_path) = resolve_pdf_for_tex(tex_path) else {
            return vec![HostCommand::ShowStatus {
                message: format!("No compiled PDF found for {}", tex_path.display()),
                tone: UiTone::Warning,
            }];
        };
        let pdf_str = pdf_path.to_string_lossy().into_owned();

        let mut commands = vec![HostCommand::OpenCustomView {
            view_id: PDF_VIEW_ID.to_owned(),
            uri: pdf_str.clone(),
            split: true,
        }];

        match self.runner.forward_search(tex_path, line, column, &pdf_path) {
            Ok(hits) if !hits.is_empty() => {
                commands.extend(forward_hits_to_pdf_commands(&pdf_str, &hits));
            }
            Ok(_) => {
                commands.push(HostCommand::ShowStatus {
                    message: "SyncTeX found no matching PDF location".to_owned(),
                    tone: UiTone::Warning,
                });
            }
            Err(err) if is_synctex_not_found(&err) => {
                commands.push(texlab_forward_search_request(tex_path, line, column));
                commands.push(HostCommand::ShowStatus {
                    message: "synctex binary not found; falling back to texlab LSP forwardSearch"
                        .to_owned(),
                    tone: UiTone::Muted,
                });
            }
            Err(err) => {
                commands.push(HostCommand::ShowStatus {
                    message: format!("SyncTeX forward search failed: {err}"),
                    tone: UiTone::Error,
                });
            }
        }

        commands
    }

    fn handle_pdf_clicked(&self, params: &Value) -> Vec<HostCommand> {
        let Some(pdf_path_str) = params.get("path").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Some(page) = params
            .get("page")
            .and_then(Value::as_u64)
            .map(|p| p.min(u32::MAX as u64) as u32)
        else {
            return Vec::new();
        };
        let Some(x_pt) = params.get("x_pt").and_then(Value::as_f64).map(|v| v as f32) else {
            return Vec::new();
        };
        let Some(y_pt) = params.get("y_pt").and_then(Value::as_f64).map(|v| v as f32) else {
            return Vec::new();
        };

        match self
            .runner
            .inverse_search(Path::new(pdf_path_str), page, x_pt, y_pt)
        {
            Ok(Some(hit)) => vec![HostCommand::OpenLocation {
                path: hit.path.to_string_lossy().into_owned(),
                line: hit.line,
                column: hit.column,
                focus: true,
            }],
            Ok(None) => vec![HostCommand::ShowStatus {
                message: "SyncTeX found no matching TeX source location".to_owned(),
                tone: UiTone::Warning,
            }],
            Err(err) => vec![HostCommand::ShowStatus {
                message: format!("SyncTeX inverse search failed: {err}"),
                tone: UiTone::Error,
            }],
        }
    }
}

fn commands_to_notifications(commands: Vec<HostCommand>) -> Result<Vec<JsonRpcMessage>> {
    commands
        .into_iter()
        .map(|command| {
            let params =
                serde_json::to_value(command).context("failed to serialize HostCommand")?;
            Ok(JsonRpcMessage::Notification(JsonRpcNotification::new(
                HOST_COMMAND_METHOD,
                params,
            )))
        })
        .collect()
}

fn forward_hits_to_pdf_commands(pdf_path: &str, hits: &[SyncTexForwardHit]) -> Vec<HostCommand> {
    let first = &hits[0];
    let rects: Vec<Value> = hits
        .iter()
        .filter(|hit| hit.page == first.page)
        .map(|hit| {
            json!({
                "x_pt": hit.h,
                "y_pt": (hit.v - hit.height).max(0.0),
                "width_pt": hit.width,
                "height_pt": hit.height,
            })
        })
        .collect();

    vec![
        HostCommand::EmitExtensionMessage {
            target_extension: Some(PDF_EXTENSION_ID.to_owned()),
            method: "pdf.scroll_to".to_owned(),
            params: json!({
                "path": pdf_path,
                "page": first.page,
                "x_pt": first.h,
                "y_pt": first.v,
            }),
        },
        HostCommand::EmitExtensionMessage {
            target_extension: Some(PDF_EXTENSION_ID.to_owned()),
            method: "pdf.highlight".to_owned(),
            params: json!({
                "path": pdf_path,
                "page": first.page,
                "rects": rects,
            }),
        },
    ]
}

fn texlab_forward_search_request(tex_path: &Path, line: u32, column: u32) -> HostCommand {
    HostCommand::SendLspRequest {
        language_server: "texlab".to_owned(),
        method: "textDocument/forwardSearch".to_owned(),
        params: json!({
            "textDocument": {
                "uri": path_to_file_uri(tex_path),
            },
            "position": {
                "line": line.saturating_sub(1),
                "character": column,
            },
        }),
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let path_str = path.to_string_lossy();
    if path_str.starts_with("file://") {
        path_str.into_owned()
    } else if path_str.starts_with('/') {
        format!("file://{path_str}")
    } else {
        format!("file:///{path_str}")
    }
}

fn is_tex_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tex") || ext.eq_ignore_ascii_case("ltx"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use synctex::SyncTexInverseHit;
    use tempfile::tempdir;

    #[derive(Default)]
    struct MockSyncTexRunner {
        forward_result: Mutex<Option<Result<Vec<SyncTexForwardHit>>>>,
        inverse_result: Mutex<Option<Result<Option<SyncTexInverseHit>>>>,
        forward_calls: Mutex<Vec<(PathBuf, u32, u32, PathBuf)>>,
        inverse_calls: Mutex<Vec<(PathBuf, u32, f32, f32)>>,
    }

    impl MockSyncTexRunner {
        fn with_forward_hits(hits: Vec<SyncTexForwardHit>) -> Self {
            Self {
                forward_result: Mutex::new(Some(Ok(hits))),
                ..Self::default()
            }
        }

        fn with_forward_error(err: anyhow::Error) -> Self {
            Self {
                forward_result: Mutex::new(Some(Err(err))),
                ..Self::default()
            }
        }

        fn with_inverse_hit(hit: Option<SyncTexInverseHit>) -> Self {
            Self {
                inverse_result: Mutex::new(Some(Ok(hit))),
                ..Self::default()
            }
        }
    }

    impl SyncTexRunner for MockSyncTexRunner {
        fn forward_search(
            &self,
            tex_path: &Path,
            line: u32,
            column: u32,
            pdf_path: &Path,
        ) -> Result<Vec<SyncTexForwardHit>> {
            self.forward_calls.lock().unwrap().push((
                tex_path.to_path_buf(),
                line,
                column,
                pdf_path.to_path_buf(),
            ));
            self.forward_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        fn inverse_search(
            &self,
            pdf_path: &Path,
            page: u32,
            x_pt: f32,
            y_pt: f32,
        ) -> Result<Option<SyncTexInverseHit>> {
            self.inverse_calls.lock().unwrap().push((
                pdf_path.to_path_buf(),
                page,
                x_pt,
                y_pt,
            ));
            self.inverse_result
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Ok(None))
        }
    }

    #[test]
    fn forward_search_command_opens_pdf_and_emits_scroll_and_highlight() {
        let dir = tempdir().unwrap();
        let tex_path = dir.path().join("paper.tex");
        let pdf_path = dir.path().join("paper.pdf");
        fs::write(&tex_path, "\\documentclass{article}").unwrap();
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();

        let hit = SyncTexForwardHit {
            page: 3,
            h: 72.0,
            v: 200.0,
            width: 400.0,
            height: 12.0,
        };
        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::with_forward_hits(vec![hit]));

        let commands = sidecar.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "zed".to_owned(),
            method: "command.run".to_owned(),
            params: json!({
                "command": "latex:forward-search",
                "path": tex_path.to_string_lossy(),
                "line": 42,
                "column": 5,
            }),
        });

        let pdf_str = pdf_path.to_string_lossy().into_owned();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0],
            HostCommand::OpenCustomView {
                view_id: "pdf".to_owned(),
                uri: pdf_str.clone(),
                split: true,
            }
        );
        assert_eq!(
            commands[1],
            HostCommand::EmitExtensionMessage {
                target_extension: Some("pdf-viewer".to_owned()),
                method: "pdf.scroll_to".to_owned(),
                params: json!({
                    "path": pdf_str,
                    "page": 3,
                    "x_pt": 72.0,
                    "y_pt": 200.0,
                }),
            }
        );
        assert_eq!(
            commands[2],
            HostCommand::EmitExtensionMessage {
                target_extension: Some("pdf-viewer".to_owned()),
                method: "pdf.highlight".to_owned(),
                params: json!({
                    "path": pdf_str,
                    "page": 3,
                    "rects": [{
                        "x_pt": 72.0,
                        "y_pt": 188.0,
                        "width_pt": 400.0,
                        "height_pt": 12.0,
                    }],
                }),
            }
        );
    }

    #[test]
    fn run_command_view_event_dispatches_forward_search_and_toggle_auto_sync() {
        let dir = tempdir().unwrap();
        let tex_path = dir.path().join("paper.tex");
        let pdf_path = dir.path().join("paper.pdf");
        fs::write(&tex_path, "\\documentclass{article}").unwrap();
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();

        let hit = SyncTexForwardHit {
            page: 2,
            h: 50.0,
            v: 120.0,
            width: 300.0,
            height: 10.0,
        };
        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::with_forward_hits(vec![hit]));

        let commands = sidecar.handle_event(ViewEvent::RunCommand {
            command_id: "latex:forward-search".to_owned(),
            params: json!({
                "path": tex_path.to_string_lossy(),
                "line": 12,
                "column": 3,
            }),
        });
        let pdf_str = pdf_path.to_string_lossy().into_owned();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[2],
            HostCommand::EmitExtensionMessage {
                target_extension: Some("pdf-viewer".to_owned()),
                method: "pdf.highlight".to_owned(),
                params: json!({
                    "path": pdf_str,
                    "page": 2,
                    "rects": [{
                        "x_pt": 50.0,
                        "y_pt": 110.0,
                        "width_pt": 300.0,
                        "height_pt": 10.0,
                    }],
                }),
            }
        );

        let toggle = sidecar.handle_event(ViewEvent::RunCommand {
            command_id: "latex:toggle-auto-sync".to_owned(),
            params: json!({}),
        });
        assert!(!sidecar.auto_sync());
        assert_eq!(
            toggle,
            vec![HostCommand::ShowStatus {
                message: "LaTeX auto-sync on save: disabled".to_owned(),
                tone: UiTone::Accent,
            }]
        );
    }

    #[test]
    fn forward_search_falls_back_to_texlab_when_synctex_missing() {
        let dir = tempdir().unwrap();
        let tex_path = dir.path().join("paper.tex");
        let pdf_path = dir.path().join("paper.pdf");
        fs::write(&tex_path, "\\documentclass{article}").unwrap();
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();

        let not_found_err =
            anyhow::Error::new(io::Error::new(io::ErrorKind::NotFound, "synctex not found"));
        let mut sidecar =
            LatexSyncSidecar::new(MockSyncTexRunner::with_forward_error(not_found_err));

        let commands = sidecar.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "zed".to_owned(),
            method: "command.run".to_owned(),
            params: json!({
                "command": "latex:forward-search",
                "path": tex_path.to_string_lossy(),
                "line": 10,
                "column": 2,
            }),
        });

        assert_eq!(commands.len(), 3);
        assert!(matches!(commands[0], HostCommand::OpenCustomView { .. }));
        assert_eq!(
            commands[1],
            HostCommand::SendLspRequest {
                language_server: "texlab".to_owned(),
                method: "textDocument/forwardSearch".to_owned(),
                params: json!({
                    "textDocument": {
                        "uri": path_to_file_uri(&tex_path),
                    },
                    "position": {
                        "line": 9,
                        "character": 2,
                    },
                }),
            }
        );
        assert!(matches!(
            commands[2],
            HostCommand::ShowStatus {
                tone: UiTone::Muted,
                ..
            }
        ));
    }

    #[test]
    fn editor_saved_emits_reload_scroll_and_highlight_when_auto_sync_enabled() {
        let dir = tempdir().unwrap();
        let tex_path = dir.path().join("paper.tex");
        let pdf_path = dir.path().join("paper.pdf");
        fs::write(&tex_path, "\\documentclass{article}").unwrap();
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();

        let hit = SyncTexForwardHit {
            page: 1,
            h: 100.0,
            v: 150.0,
            width: 250.0,
            height: 10.0,
        };
        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::with_forward_hits(vec![hit]));

        let commands = sidecar.handle_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: tex_path.to_string_lossy().into_owned(),
            line: 15,
            column: 0,
        });

        let pdf_str = pdf_path.to_string_lossy().into_owned();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0],
            HostCommand::EmitExtensionMessage {
                target_extension: Some("pdf-viewer".to_owned()),
                method: "pdf.reload".to_owned(),
                params: json!({ "path": pdf_str }),
            }
        );
        assert!(matches!(
            &commands[1],
            HostCommand::EmitExtensionMessage { method, .. } if method == "pdf.scroll_to"
        ));
        assert!(matches!(
            &commands[2],
            HostCommand::EmitExtensionMessage { method, .. } if method == "pdf.highlight"
        ));
    }

    #[test]
    fn toggle_auto_sync_disables_save_sync_and_reports_status() {
        let dir = tempdir().unwrap();
        let tex_path = dir.path().join("paper.tex");
        let pdf_path = dir.path().join("paper.pdf");
        fs::write(&tex_path, "\\documentclass{article}").unwrap();
        fs::write(&pdf_path, b"%PDF-1.7").unwrap();

        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::default());
        assert!(sidecar.auto_sync());

        let toggle_cmds = sidecar.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "zed".to_owned(),
            method: "command.run".to_owned(),
            params: json!({ "command": "latex:toggle-auto-sync" }),
        });
        assert!(!sidecar.auto_sync());
        assert_eq!(
            toggle_cmds,
            vec![HostCommand::ShowStatus {
                message: "LaTeX auto-sync on save: disabled".to_owned(),
                tone: UiTone::Accent,
            }]
        );

        let save_cmds = sidecar.handle_event(ViewEvent::EditorEvent {
            kind: EditorEventKind::Saved,
            path: tex_path.to_string_lossy().into_owned(),
            line: 5,
            column: 0,
        });
        assert!(save_cmds.is_empty());
    }

    #[test]
    fn pdf_clicked_emits_open_location() {
        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::with_inverse_hit(Some(
            SyncTexInverseHit {
                path: PathBuf::from("/workspace/sections/intro.tex"),
                line: 88,
                column: 4,
            },
        )));

        let commands = sidecar.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "pdf".to_owned(),
            method: "pdf.clicked".to_owned(),
            params: json!({
                "path": "/workspace/main.pdf",
                "page": 2,
                "x_pt": 144.5,
                "y_pt": 320.25,
            }),
        });

        assert_eq!(
            commands,
            vec![HostCommand::OpenLocation {
                path: "/workspace/sections/intro.tex".to_owned(),
                line: 88,
                column: 4,
                focus: true,
            }]
        );
    }

    #[test]
    fn stdio_loop_round_trips_json_rpc_notifications() {
        let mut sidecar = LatexSyncSidecar::new(MockSyncTexRunner::with_inverse_hit(Some(
            SyncTexInverseHit {
                path: PathBuf::from("/tmp/doc.tex"),
                line: 21,
                column: 0,
            },
        )));

        let event = ViewEvent::ExtensionMessage {
            from_extension: "pdf".to_owned(),
            method: "pdf.clicked".to_owned(),
            params: json!({
                "path": "/tmp/doc.pdf",
                "page": 1,
                "x_pt": 72.0,
                "y_pt": 100.0,
            }),
        };
        let notif =
            JsonRpcNotification::new(VIEW_EVENT_METHOD, serde_json::to_value(event).unwrap());
        let input = format!("{}\n", serde_json::to_string(&notif).unwrap());

        let mut output = Vec::new();
        sidecar
            .run_stdio_loop(io::Cursor::new(input.as_bytes()), &mut output)
            .unwrap();

        let output_str = String::from_utf8(output).unwrap();
        let lines: Vec<&str> = output_str.lines().collect();
        assert_eq!(lines.len(), 1);

        let msg: JsonRpcMessage = serde_json::from_str(lines[0]).unwrap();
        match msg {
            JsonRpcMessage::Notification(notif) => {
                assert_eq!(notif.method, HOST_COMMAND_METHOD);
                let cmd: HostCommand = serde_json::from_value(notif.params).unwrap();
                assert_eq!(
                    cmd,
                    HostCommand::OpenLocation {
                        path: "/tmp/doc.tex".to_owned(),
                        line: 21,
                        column: 0,
                        focus: true,
                    }
                );
            }
            other => panic!("expected notification, got {other:?}"),
        }
    }
}
