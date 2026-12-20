use std::path::PathBuf;
use std::sync::Arc;

use collections::HashMap;
use editor::{Editor, EditorEvent, ToPoint as _};
use extension_sidecar::{
    process::{SidecarClient, SidecarConfig, SidecarProcess},
    protocol::{EditorEventKind, HostCommand, ViewEvent},
};
use futures::{
    StreamExt as _,
    future::{Either, select},
};
use gpui::{App, Context, Entity, Global, Subscription, Task, WeakEntity, Window, actions};
use parking_lot::Mutex;
use workspace::Workspace;

use crate::registry::{
    BusMessage, ExtensionViewRegistry, RegisteredExtensionCommand, resolve_sidecar_cwd,
};
use crate::view_item::{
    ExtensionViewItem, open_custom_view_in_workspace, open_location_in_workspace,
    parse_wasm_host_commands, send_lsp_request_in_project,
};

actions!(
    extension_views,
    [
        /// Forward-sync the active document cursor to its preview view.
        ForwardSync,
        /// Open the extension preview for the active document.
        OpenExtensionPreview,
        /// Toggle automatic cursor/save synchronization with extension previews.
        ToggleAutoSync,
    ]
);

#[derive(Clone)]
struct AutoSyncState {
    enabled: Arc<Mutex<bool>>,
}

impl Global for AutoSyncState {}

impl Default for AutoSyncState {
    fn default() -> Self {
        Self {
            enabled: Arc::new(Mutex::new(true)),
        }
    }
}

struct RunningCommandSidecar {
    extension_id: String,
    _process: SidecarProcess,
    client: SidecarClient,
    _task: Task<()>,
}

/// Manages persistent background command sidecars (such as `latex-sync` and `typst-sync`)
/// for a workspace.
#[derive(Default)]
struct CommandSidecarPool {
    sidecars: HashMap<String, RunningCommandSidecar>,
}

impl CommandSidecarPool {
    fn ensure_started(
        &mut self,
        command: &RegisteredExtensionCommand,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<SidecarClient> {
        let sidecar_id = command.entry.sidecar.as_ref()?;
        let extension_id = command.extension_id().to_string();
        let pool_key = format!("{extension_id}:{sidecar_id}");

        if let Some(existing) = self.sidecars.get(&pool_key)
            && !existing.client.is_closed()
        {
            return Some(existing.client.clone());
        }

        let sidecar_entry = command.sidecar_entry.as_ref()?;
        let work_dir = command.extension.work_dir();
        let binary_path =
            ExtensionViewRegistry::resolve_sidecar_binary(sidecar_entry, work_dir.as_ref())?;

        let sidecar_cwd = resolve_sidecar_cwd(&extension_id, work_dir.as_ref());
        let mut config = SidecarConfig::new(binary_path).args(sidecar_entry.args.iter().cloned());
        if sidecar_cwd.is_dir() {
            config = config.cwd(sidecar_cwd);
        }
        let mut process = match SidecarProcess::spawn(config) {
            Ok(process) => process,
            Err(err) => {
                log::warn!("failed to spawn command sidecar '{pool_key}': {err:#}");
                return None;
            }
        };

        let client = process.client();
        let host_commands_rx = process.take_host_commands();
        let bus_rx = ExtensionViewRegistry::try_global(cx)
            .map(|registry| registry.bus().subscribe(Some(extension_id.clone())));

        let client_for_task = client.clone();
        let ext_id_for_task = extension_id.clone();
        let task = window.spawn(cx, async move |cx| {
            let Some(mut host_commands_rx) = host_commands_rx else {
                return;
            };
            let mut bus_rx = bus_rx;
            loop {
                if let Some(bus) = bus_rx.as_mut() {
                    match select(host_commands_rx.next(), bus.next()).await {
                        Either::Left((Some(command), _)) => {
                            let _ = cx.update(|window, cx| {
                                handle_background_host_command(
                                    &ext_id_for_task,
                                    &workspace,
                                    command,
                                    window,
                                    cx,
                                );
                            });
                        }
                        Either::Left((None, _)) => break,
                        Either::Right((Some(bus_msg), _)) => {
                            let event = ViewEvent::ExtensionMessage {
                                from_extension: bus_msg.from_extension,
                                method: bus_msg.method,
                                params: bus_msg.params,
                            };
                            let _ = client_for_task.send_view_event(&event);
                        }
                        Either::Right((None, _)) => {
                            bus_rx = None;
                        }
                    }
                } else {
                    match host_commands_rx.next().await {
                        Some(command) => {
                            let _ = cx.update(|window, cx| {
                                handle_background_host_command(
                                    &ext_id_for_task,
                                    &workspace,
                                    command,
                                    window,
                                    cx,
                                );
                            });
                        }
                        None => break,
                    }
                }
            }
        });

        self.sidecars.insert(
            pool_key,
            RunningCommandSidecar {
                extension_id,
                _process: process,
                client: client.clone(),
                _task: task,
            },
        );

        Some(client)
    }

    fn broadcast_event(&self, event: &ViewEvent) {
        for running in self.sidecars.values() {
            if !running.client.is_closed() {
                if let Err(err) = running.client.send_view_event(event) {
                    log::debug!(
                        "failed to deliver event to command sidecar '{}': {err:#}",
                        running.extension_id
                    );
                }
            }
        }
    }
}

fn handle_background_host_command(
    from_extension: &str,
    workspace: &WeakEntity<Workspace>,
    command: HostCommand,
    window: &mut Window,
    cx: &mut App,
) {
    match command {
        HostCommand::OpenLocation {
            path,
            line,
            column,
            focus,
        } => {
            open_location_in_workspace(
                workspace.clone(),
                PathBuf::from(path),
                line,
                column,
                focus,
                window,
                cx,
            );
        }
        HostCommand::OpenCustomView {
            view_id,
            uri,
            split,
        } => {
            open_custom_view_in_workspace(workspace.clone(), view_id, uri, split, window, cx);
        }
        HostCommand::EmitExtensionMessage {
            target_extension,
            method,
            params,
        } => {
            if let Some(registry) = ExtensionViewRegistry::try_global(cx) {
                registry.bus().publish(BusMessage {
                    from_extension: from_extension.to_string(),
                    target_extension,
                    method,
                    params,
                });
            }
        }
        HostCommand::SendLspRequest {
            language_server,
            method,
            params,
        } => {
            if let Some(workspace_entity) = workspace.upgrade() {
                let project = workspace_entity.read(cx).project().clone();
                send_lsp_request_in_project(&project, &language_server, &method, params, cx);
            }
        }
        HostCommand::ShowStatus { message, tone } => {
            log::info!("extension '{from_extension}' status ({tone:?}): {message}");
        }
        _ => {}
    }
}

struct WorkspaceBridgeState {
    pool: CommandSidecarPool,
    active_editor_subscription: Option<Subscription>,
}

/// Initializes workspace observers and action handlers bridging editors and extension views.
pub fn init(cx: &mut App) {
    cx.set_global(AutoSyncState::default());

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        register_workspace(workspace, window, cx);
    })
    .detach();
}

fn register_workspace(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let bridge_state = Arc::new(Mutex::new(WorkspaceBridgeState {
        pool: CommandSidecarPool::default(),
        active_editor_subscription: None,
    }));

    // Register ForwardSync action.
    {
        let bridge_state = Arc::clone(&bridge_state);
        workspace.register_action(move |workspace, _: &ForwardSync, window, cx| {
            handle_forward_sync(workspace, &bridge_state, window, cx);
        });
    }

    // Register OpenExtensionPreview action.
    {
        let bridge_state = Arc::clone(&bridge_state);
        workspace.register_action(move |workspace, _: &OpenExtensionPreview, window, cx| {
            handle_open_preview(workspace, &bridge_state, window, cx);
        });
    }

    // Register ToggleAutoSync action.
    {
        let bridge_state = Arc::clone(&bridge_state);
        workspace.register_action(move |workspace, _: &ToggleAutoSync, window, cx| {
            handle_toggle_auto_sync(workspace, &bridge_state, window, cx);
        });
    }

    // Observe ActiveItemChanged to attach editor save/cursor listeners.
    let workspace_entity = cx.entity();
    let bridge_state_for_obs = Arc::clone(&bridge_state);
    cx.subscribe_in(
        &workspace_entity,
        window,
        move |workspace, _, event: &workspace::Event, window, cx| {
            if !matches!(event, workspace::Event::ActiveItemChanged) {
                return;
            }
            let Some(active_item) = workspace.active_item(cx) else {
                bridge_state_for_obs.lock().active_editor_subscription = None;
                return;
            };
            let Some(editor) = active_item.downcast::<Editor>() else {
                bridge_state_for_obs.lock().active_editor_subscription = None;
                return;
            };

            let bridge_state_for_editor = Arc::clone(&bridge_state_for_obs);
            let sub = cx.subscribe_in(
                &editor,
                window,
                move |workspace, editor, event: &EditorEvent, window, cx| {
                    let kind = match event {
                        EditorEvent::Saved => EditorEventKind::Saved,
                        EditorEvent::SelectionsChanged { local: true } => {
                            let auto_sync = cx
                                .try_global::<AutoSyncState>()
                                .map(|s| *s.enabled.lock())
                                .unwrap_or(true);
                            if !auto_sync {
                                return;
                            }
                            EditorEventKind::CursorMoved
                        }
                        _ => return,
                    };

                    if let Some((abs_path, line, column)) =
                        active_editor_location(workspace, &editor, cx)
                    {
                        dispatch_editor_event(
                            workspace,
                            &bridge_state_for_editor,
                            kind,
                            abs_path,
                            line,
                            column,
                            window,
                            cx,
                        );
                    }
                },
            );

            bridge_state_for_obs.lock().active_editor_subscription = Some(sub);
        },
    )
    .detach();
}

fn dispatch_extension_command(
    cmd: &RegisteredExtensionCommand,
    params: serde_json::Value,
    bridge_state: &Arc<Mutex<WorkspaceBridgeState>>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    if cmd.sidecar_entry.is_some() {
        if let Some(client) =
            bridge_state
                .lock()
                .pool
                .ensure_started(cmd, workspace, window, cx)
        {
            if let Err(err) = client.send_view_event(&ViewEvent::RunCommand {
                command_id: cmd.command_id.to_string(),
                params,
            }) {
                log::warn!(
                    "failed to send RunCommand '{}' to sidecar: {err:#}",
                    cmd.command_id
                );
                return false;
            }
            return true;
        }
        return false;
    }

    let params_json = match serde_json::to_string(&params) {
        Ok(json) => json,
        Err(err) => {
            log::warn!(
                "failed to serialize params for WASM command '{}': {err:#}",
                cmd.command_id
            );
            return false;
        }
    };

    let extension = cmd.extension.clone();
    let command_id = cmd.command_id.clone();
    let from_extension = cmd.extension_id().to_string();

    window
        .spawn(cx, async move |cx| {
            match extension.run_command(command_id.as_ref(), params_json).await {
                Ok(Some(response_json)) => match parse_wasm_host_commands(&response_json) {
                    Ok(commands) => {
                        let _ = cx.update(|window, cx| {
                            for command in commands {
                                handle_background_host_command(
                                    &from_extension,
                                    &workspace,
                                    command,
                                    window,
                                    cx,
                                );
                            }
                        });
                    }
                    Err(err) => {
                        log::warn!(
                            "failed to parse host commands from WASM command '{}': {err:#}",
                            command_id
                        );
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    log::warn!("WASM run_command '{}' failed: {err:#}", command_id);
                }
            }
        })
        .detach();

    true
}

fn find_matching_command(
    registry: &ExtensionViewRegistry,
    ext: &str,
    id_predicate: impl Fn(&str) -> bool,
) -> Option<RegisteredExtensionCommand> {
    let mut candidates: Vec<RegisteredExtensionCommand> = registry
        .all_commands()
        .into_iter()
        .filter(|cmd| {
            let matches_language = cmd.entry.languages.is_empty()
                || cmd
                    .entry
                    .languages
                    .iter()
                    .any(|lang| matches_extension_for_language(ext, lang));
            if !matches_language {
                return false;
            }
            let id_lower = cmd.command_id.to_ascii_lowercase();
            id_predicate(&id_lower)
        })
        .collect();

    // Prefer commands that explicitly declare matching languages over wildcard commands,
    // then sort deterministically by command_id.
    candidates.sort_by(|a, b| {
        a.entry
            .languages
            .is_empty()
            .cmp(&b.entry.languages.is_empty())
            .then_with(|| a.command_id.cmp(&b.command_id))
    });

    candidates.into_iter().next()
}

fn handle_forward_sync(
    workspace: &mut Workspace,
    bridge_state: &Arc<Mutex<WorkspaceBridgeState>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.downcast::<Editor>())
    else {
        return;
    };
    let Some((abs_path, line, column)) = active_editor_location(workspace, &editor, cx) else {
        return;
    };

    let ext = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let path_str = abs_path.to_string_lossy().into_owned();
    let workspace_weak = workspace.weak_handle();

    if let Some(registry) = ExtensionViewRegistry::try_global(cx)
        && let Some(cmd) = find_matching_command(&registry, &ext, |id| {
            !id.contains("auto-sync") && (id.contains("forward") || id.contains("sync"))
        })
        && dispatch_extension_command(
            &cmd,
            serde_json::json!({
                "path": path_str,
                "line": line,
                "column": column,
            }),
            bridge_state,
            workspace_weak,
            window,
            cx,
        )
    {
        return;
    }

    // Fallback: broadcast cursor event to all active ExtensionViewItems & running sidecars.
    dispatch_editor_event(
        workspace,
        bridge_state,
        EditorEventKind::CursorMoved,
        abs_path,
        line,
        column,
        window,
        cx,
    );
}

fn handle_open_preview(
    workspace: &mut Workspace,
    bridge_state: &Arc<Mutex<WorkspaceBridgeState>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.downcast::<Editor>())
    else {
        return;
    };
    let Some((abs_path, line, column)) = active_editor_location(workspace, &editor, cx) else {
        return;
    };

    let ext = abs_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let workspace_weak = workspace.weak_handle();
    if let Some(registry) = ExtensionViewRegistry::try_global(cx)
        && let Some(cmd) = find_matching_command(&registry, &ext, |id| id.contains("preview"))
    {
        dispatch_extension_command(
            &cmd,
            serde_json::json!({
                "path": abs_path.to_string_lossy(),
                "line": line,
                "column": column,
            }),
            bridge_state,
            workspace_weak,
            window,
            cx,
        );
    }
}

fn handle_toggle_auto_sync(
    workspace: &mut Workspace,
    bridge_state: &Arc<Mutex<WorkspaceBridgeState>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let enabled_now = if let Some(state) = cx.try_global::<AutoSyncState>() {
        let mut enabled = state.enabled.lock();
        *enabled = !*enabled;
        let value = *enabled;
        log::info!("extension_views auto-sync enabled = {value}");
        value
    } else {
        return;
    };

    if let Some(editor) = workspace
        .active_item(cx)
        .and_then(|item| item.downcast::<Editor>())
        && let Some((abs_path, line, column)) = active_editor_location(workspace, &editor, cx)
        && let Some(ext) = abs_path.extension().and_then(|e| e.to_str())
        && let Some(registry) = ExtensionViewRegistry::try_global(cx)
        && let Some(cmd) = find_matching_command(&registry, ext, |id| id.contains("auto-sync"))
    {
        let workspace_weak = workspace.weak_handle();
        dispatch_extension_command(
            &cmd,
            serde_json::json!({
                "path": abs_path.to_string_lossy(),
                "line": line,
                "column": column,
                "enabled": enabled_now,
            }),
            bridge_state,
            workspace_weak,
            window,
            cx,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_editor_event(
    workspace: &Workspace,
    bridge_state: &Arc<Mutex<WorkspaceBridgeState>>,
    kind: EditorEventKind,
    abs_path: PathBuf,
    line: u32,
    column: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let event = ViewEvent::EditorEvent {
        kind,
        path: abs_path.to_string_lossy().into_owned(),
        line,
        column,
    };

    // Forward to all open ExtensionViewItems across all panes in the workspace.
    for pane in workspace.panes() {
        let views: Vec<Entity<ExtensionViewItem>> = pane
            .read(cx)
            .items_of_type::<ExtensionViewItem>()
            .collect();
        for view in views {
            view.update(cx, |view, cx| {
                view.send_view_event(&event, window, cx);
            });
        }
    }

    // Ensure matching background command sidecars are running for this file extension.
    if let Some(ext) = abs_path.extension().and_then(|e| e.to_str())
        && let Some(registry) = ExtensionViewRegistry::try_global(cx)
    {
        let workspace_weak = workspace.weak_handle();
        let matching_commands: Vec<RegisteredExtensionCommand> = registry
            .all_commands()
            .into_iter()
            .filter(|cmd| {
                cmd.sidecar_entry.is_some()
                    && (cmd.entry.languages.is_empty()
                        || cmd.entry.languages.iter().any(|lang| {
                            matches_extension_for_language(ext, lang)
                        }))
            })
            .collect();

        let mut state = bridge_state.lock();
        for cmd in &matching_commands {
            let _ = state.pool.ensure_started(cmd, workspace_weak.clone(), window, cx);
        }
        state.pool.broadcast_event(&event);
    } else {
        bridge_state.lock().pool.broadcast_event(&event);
    }
}

fn matches_extension_for_language(ext: &str, language: &str) -> bool {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let lang = language.trim_start_matches('.').to_ascii_lowercase();
    if ext == lang {
        return true;
    }
    match lang.as_str() {
        "latex" | "tex" => matches!(ext.as_str(), "tex" | "ltx" | "sty" | "cls" | "bib"),
        "typst" | "typ" => ext == "typ",
        "python" | "py" => matches!(ext.as_str(), "py" | "pyi" | "pyw"),
        "julia" | "jl" => ext == "jl",
        "r" => matches!(ext.as_str(), "r" | "rmd" | "qmd"),
        "markdown" | "md" => matches!(ext.as_str(), "md" | "markdown" | "mdx"),
        "lua" => ext == "lua",
        "rust" | "rs" => ext == "rs",
        "javascript" | "js" => matches!(ext.as_str(), "js" | "mjs" | "cjs"),
        "typescript" | "ts" => matches!(ext.as_str(), "ts" | "mts" | "cts"),
        _ => false,
    }
}

fn active_editor_location(
    workspace: &Workspace,
    editor: &Entity<Editor>,
    cx: &App,
) -> Option<(PathBuf, u32, u32)> {
    let editor_ref = editor.read(cx);
    let buffer = editor_ref.buffer().read(cx).as_singleton()?;
    let file = buffer.read(cx).file()?;
    let project_path = project::ProjectPath {
        worktree_id: file.worktree_id(cx),
        path: file.path().clone(),
    };
    let abs_path = workspace.project().read(cx).absolute_path(&project_path, cx)?;

    let snapshot = editor_ref.buffer().read(cx).snapshot(cx);
    let head_anchor = editor_ref
        .selections
        .pending_anchor()
        .or_else(|| editor_ref.selections.disjoint_anchors().last())
        .map(|selection| selection.head())?;
    let head = head_anchor.to_point(&snapshot);

    // Protocol uses 1-based line and column numbers.
    Some((abs_path, head.row + 1, head.column + 1))
}
