use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use askpass::EncryptedPassword;
use editor::Editor;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{AppContext, AsyncApp, Entity, EntityId, Global, PromptLevel, WindowHandle};

use project::{ProjectHost, trusted_worktrees};
use remote::{
    ConnectionState, DockerConnectionOptions, Interactive, RemoteClient, RemoteConnection,
    RemoteConnectionOptions, SshConnectionOptions,
};
pub use settings::SshConnection;
use settings::{DevContainerConnection, ExtendingVec, RegisterSetting, Settings, WslConnection};
use util::paths::{PathStyle, PathWithPosition, url_path_to_path};
use workspace::{AppState, MultiWorkspace, OpenOptions, Workspace, find_existing_workspace};

pub use remote_connection::{
    RemoteClientDelegate, RemoteConnectionModal, RemoteConnectionPrompt, SshConnectionHeader,
    connect,
};

#[derive(RegisterSetting)]
pub struct RemoteSettings {
    pub ssh_connections: ExtendingVec<SshConnection>,
    pub wsl_connections: ExtendingVec<WslConnection>,
    /// Whether to read ~/.ssh/config for ssh connection sources.
    pub read_ssh_config: bool,
}

impl RemoteSettings {
    pub fn ssh_connections(&self) -> impl Iterator<Item = SshConnection> + use<> {
        self.ssh_connections.clone().0.into_iter()
    }

    pub fn wsl_connections(&self) -> impl Iterator<Item = WslConnection> + use<> {
        self.wsl_connections.clone().0.into_iter()
    }

    pub fn fill_connection_options_from_settings(&self, options: &mut SshConnectionOptions) {
        let host = options.host.to_string();
        for conn in self.ssh_connections() {
            if conn.host == host && conn.username == options.username && conn.port == options.port {
                options.nickname = conn.nickname;
                options.upload_binary_over_ssh = conn.upload_binary_over_ssh.unwrap_or_default();
                options.args = Some(conn.args);
                options.port_forwards = conn.port_forwards;
                break;
            }
        }
    }

    pub fn connection_options_for(
        &self,
        host: String,
        port: Option<u16>,
        username: Option<String>,
    ) -> SshConnectionOptions {
        let mut options = SshConnectionOptions {
            host: host.into(),
            port,
            username,
            ..Default::default()
        };
        self.fill_connection_options_from_settings(&mut options);
        options
    }
}

#[derive(Clone, PartialEq)]
pub enum Connection {
    Ssh(SshConnection),
    Wsl(WslConnection),
    DevContainer(DevContainerConnection),
}

impl From<Connection> for RemoteConnectionOptions {
    fn from(val: Connection) -> Self {
        match val {
            Connection::Ssh(conn) => RemoteConnectionOptions::Ssh(conn.into()),
            Connection::Wsl(conn) => RemoteConnectionOptions::Wsl(conn.into()),
            Connection::DevContainer(conn) => {
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: conn.name,
                    remote_user: conn.remote_user,
                    container_id: conn.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: conn.use_podman,
                    remote_env: conn.remote_env,
                })
            }
        }
    }
}

impl From<SshConnection> for Connection {
    fn from(val: SshConnection) -> Self {
        Connection::Ssh(val)
    }
}

impl From<WslConnection> for Connection {
    fn from(val: WslConnection) -> Self {
        Connection::Wsl(val)
    }
}

impl Settings for RemoteSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let remote = &content.remote;
        Self {
            ssh_connections: remote.ssh_connections.clone().unwrap_or_default().into(),
            wsl_connections: remote.wsl_connections.clone().unwrap_or_default().into(),
            read_ssh_config: remote.read_ssh_config.unwrap(),
        }
    }
}

#[derive(Default)]
struct RemoteOpenWindows(HashMap<WindowHandle<MultiWorkspace>, RemoteOpenWindow>);

#[derive(Default)]
struct PreservedWorkspaces(HashSet<EntityId>);

struct RemoteOpenWindow {
    placeholder: Entity<Workspace>,
    requests: usize,
}

impl Global for RemoteOpenWindows {}
impl Global for PreservedWorkspaces {}

fn register_remote_open_window(
    window: WindowHandle<MultiWorkspace>,
    placeholder: &Entity<Workspace>,
    cx: &mut AsyncApp,
) {
    cx.update(|cx| {
        cx.default_global::<RemoteOpenWindows>().0.insert(
            window,
            RemoteOpenWindow {
                placeholder: placeholder.clone(),
                requests: 1,
            },
        );
    });
}

fn adopt_remote_open_window(window: WindowHandle<MultiWorkspace>, cx: &mut AsyncApp) -> bool {
    cx.update(|cx| {
        let Some(open_window) = cx.default_global::<RemoteOpenWindows>().0.get_mut(&window) else {
            return false;
        };
        open_window.requests += 1;
        true
    })
}

fn release_remote_open_window(window: Option<WindowHandle<MultiWorkspace>>, cx: &mut AsyncApp) {
    let Some(window) = window else {
        return;
    };
    let placeholder = cx.update(|cx| {
        let registry = cx.default_global::<RemoteOpenWindows>();
        let open_window = registry.0.get_mut(&window)?;
        open_window.requests = open_window.requests.saturating_sub(1);
        if open_window.requests > 0 {
            return None;
        }
        let placeholder = open_window.placeholder.clone();
        registry.0.remove(&window);
        Some(placeholder)
    });

    if let Some(placeholder) = placeholder {
        remove_window_if_placeholder_empty(window, &placeholder, cx);
    }
}

fn preserve_workspace_on_ai_collapse(
    window: WindowHandle<MultiWorkspace>,
    workspace: Entity<Workspace>,
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) -> Option<gpui::Subscription> {
    window
        .update(cx, |_multi_workspace, _, cx| {
            cx.subscribe_self::<workspace::MultiWorkspaceEvent>({
                let workspace = workspace.clone();
                let app_state = app_state.clone();
                move |multi_workspace, event, cx| {
                    let workspace::MultiWorkspaceEvent::WorkspaceRemoved(removed_id) = event else {
                        return;
                    };
                    if *removed_id != workspace.entity_id()
                        || multi_workspace.multi_workspace_enabled(cx)
                        || !cx
                            .default_global::<PreservedWorkspaces>()
                            .0
                            .insert(workspace.entity_id())
                    {
                        return;
                    }

                    let workspace = workspace.clone();
                    let app_state = app_state.clone();
                    cx.spawn(async move |_, cx| {
                        let options = cx.update(|cx| (app_state.build_window_options)(None, cx));
                        if let Ok(window) = cx.open_window(options, |window, cx| {
                            cx.new(|cx| MultiWorkspace::new(workspace.clone(), window, cx))
                        }) {
                            window
                                .update(cx, |_, window, _| window.activate_window())
                                .ok();
                        }
                    })
                    .detach();
                }
            })
        })
        .ok()
}

/// Finds a window that can present the remote connection modal.
///
/// The worktree trust modal and an in-flight remote connection modal refuse to
/// be dismissed until the user acts. `Workspace::toggle_modal` silently
/// declines to replace such a modal, so installing the connection prompt in
/// that window would drop the remote open request. Skip windows with a modal
/// that cannot be dismissed and use another existing multi-workspace window
/// instead; `None` means a new window should be opened.
fn find_window_for_remote_connection(
    requested_window: WindowHandle<MultiWorkspace>,
    allow_other_windows: bool,
    cx: &mut AsyncApp,
) -> Option<(WindowHandle<MultiWorkspace>, Entity<Workspace>)> {
    let candidates = cx.update(|cx| {
        let mut candidates: Vec<WindowHandle<MultiWorkspace>> = vec![requested_window];
        if allow_other_windows {
            let active_window = cx
                .active_window()
                .and_then(|window| window.downcast::<MultiWorkspace>());
            for window in active_window.into_iter().chain(
                cx.windows()
                    .into_iter()
                    .filter_map(|window| window.downcast::<MultiWorkspace>()),
            ) {
                if !candidates.contains(&window) {
                    candidates.push(window);
                }
            }
        }
        candidates
    });

    candidates.into_iter().find_map(|candidate| {
        candidate
            .update(cx, |multi_workspace, window, cx| {
                // The requested window is always an acceptable target, even
                // when multi-workspace mode is disabled. Other windows are only
                // fallbacks when their sidebar can retain the current project.
                if candidate != requested_window && !multi_workspace.multi_workspace_enabled(cx) {
                    return None;
                }
                let workspace = multi_workspace.workspace().clone();
                let can_show_modal = workspace.update(cx, |workspace, cx| {
                    !workspace.has_active_modal(window, cx) || workspace.hide_modal(window, cx)
                });
                can_show_modal.then_some((candidate, workspace))
            })
            .ok()
            .flatten()
    })
}

async fn open_remote_project_window(
    requested_window: Option<WindowHandle<MultiWorkspace>>,
    allow_other_windows: bool,
    connection_options: &RemoteConnectionOptions,
    paths: &[PathBuf],
    app_state: &Arc<AppState>,
    cx: &mut AsyncApp,
) -> Result<(
    WindowHandle<MultiWorkspace>,
    Entity<Workspace>,
    Option<Entity<Workspace>>,
)> {
    let usable_window = requested_window
        .and_then(|window| find_window_for_remote_connection(window, allow_other_windows, cx));
    if let Some((window, workspace)) = usable_window {
        return Ok((window, workspace, None));
    }

    let workspace_position = cx
        .update(|cx| {
            workspace::remote_workspace_position_from_db(connection_options.clone(), paths, cx)
        })
        .await
        .context("fetching remote workspace position from db")?;

    let mut options =
        cx.update(|cx| (app_state.build_window_options)(workspace_position.display, cx));
    options.window_bounds = workspace_position.window_bounds;

    let window = cx.open_window(options, |window, cx| {
        let project = project::Project::local(
            app_state.client.clone(),
            app_state.node_runtime.clone(),
            app_state.user_store.clone(),
            app_state.languages.clone(),
            app_state.fs.clone(),
            None,
            project::LocalProjectFlags {
                init_worktree_trust: false,
                ..Default::default()
            },
            cx,
        );
        let workspace = cx.new(|cx| {
            let mut workspace = Workspace::new(None, project, app_state.clone(), window, cx);
            workspace.centered_layout = workspace_position.centered_layout;
            workspace
        });
        cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
    })?;
    let workspace = window.update(cx, |multi_workspace, _, _cx| {
        multi_workspace.workspace().clone()
    })?;
    Ok((window, workspace.clone(), Some(workspace)))
}

fn remove_window_if_placeholder_empty(
    window: WindowHandle<MultiWorkspace>,
    placeholder: &Entity<Workspace>,
    cx: &mut AsyncApp,
) -> bool {
    window
        .update(cx, |multi_workspace, window, cx| {
            let mut workspaces = multi_workspace.workspaces();
            let only_placeholder =
                workspaces.next() == Some(placeholder) && workspaces.next().is_none();
            let placeholder_is_empty = {
                let workspace = placeholder.read(cx);
                workspace.project().read(cx).worktrees(cx).next().is_none()
                    && workspace.items(cx).next().is_none()
            };
            let placeholder_has_modal =
                placeholder.update(cx, |workspace, cx| workspace.has_active_modal(window, cx));

            if only_placeholder && placeholder_is_empty && !placeholder_has_modal {
                window.remove_window();
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
}

pub async fn open_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    let existing = find_existing_workspace(
        &paths,
        &open_options,
        &ProjectHost::Remote(&connection_options),
        cx,
    );
    let mut reconnecting_existing_workspace = false;

    if let Some(existing) = existing {
        let existing_window = existing.window;
        let existing_workspace = existing.workspace;

        let reconnecting_client = cx.update(|cx| {
            existing_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .filter(|client| {
                    client.read(cx).connection_state() == ConnectionState::Reconnecting
                })
        });
        if let Some(reconnecting_client) = reconnecting_client {
            existing_window.update(cx, |multi_workspace, window, cx| {
                window.activate_window();
                multi_workspace.activate(existing_workspace.clone(), None, window, cx);
            })?;
            wait_while_reconnecting(&reconnecting_client, cx).await;
        }

        let remote_connection = cx.update(|cx| {
            existing_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .and_then(|client| client.read(cx).remote_connection())
        });

        if let Some(remote_connection) = remote_connection {
            let (resolved_paths, paths_with_positions) =
                determine_paths_with_positions(&remote_connection, paths).await;

            let open_results = existing_window
                .update(cx, |multi_workspace, window, cx| {
                    window.activate_window();
                    multi_workspace.activate(existing_workspace.clone(), None, window, cx);
                    existing_workspace.update(cx, |workspace, cx| {
                        workspace.open_paths(
                            resolved_paths,
                            OpenOptions {
                                visible: Some(existing.visible),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })
                })?
                .await;

            _ = existing_window.update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    for item in open_results.iter().flatten() {
                        if let Err(e) = item {
                            workspace.show_error(format!("{e}"), cx);
                        }
                    }
                });
            });

            let items = open_results
                .into_iter()
                .map(|r| r.and_then(|r| r.ok()))
                .collect::<Vec<_>>();
            navigate_to_positions(&existing_window, items, &paths_with_positions, cx);

            return Ok(existing_window);
        }
        // If the remote connection is dead (e.g. server not running after failed reconnect),
        // fall through to establish a fresh connection instead of showing an error.
        reconnecting_existing_workspace = true;
        log::info!(
            "existing remote workspace found but connection is dead, starting fresh connection"
        );
    }

    let allow_other_windows = open_options.requesting_window.is_some();
    let mut requested_window = open_options.requesting_window;
    let mut temporary_window = None;
    let mut workspace_preservation = None;

    loop {
        // Revalidate on every attempt: another external open may have installed
        // its connection prompt in the previously selected window while we were
        // waiting for the user or for a connection to fail.
        let (window, initial_workspace, created_placeholder) = match open_remote_project_window(
            requested_window,
            allow_other_windows,
            &connection_options,
            &paths,
            &app_state,
            cx,
        )
        .await
        {
            Ok(target) => target,
            Err(error) => {
                release_remote_open_window(temporary_window, cx);
                return Err(error);
            }
        };
        if let Some(placeholder) = created_placeholder {
            release_remote_open_window(temporary_window, cx);
            register_remote_open_window(window, &placeholder, cx);
            temporary_window = Some(window);
        } else if temporary_window != Some(window) {
            let adopted = adopt_remote_open_window(window, cx);
            release_remote_open_window(temporary_window, cx);
            temporary_window = adopted.then_some(window);
        }
        let is_temporary_window = temporary_window == Some(window);
        requested_window = Some(window);

        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let delegate = match window.update(cx, {
            let paths = paths.clone();
            let connection_options = connection_options.clone();
            let initial_workspace = initial_workspace.clone();
            move |_multi_workspace: &mut MultiWorkspace, window, cx| {
                window.activate_window();
                initial_workspace.update(cx, |workspace, cx| {
                    let previous_modal_id = workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .map(|modal| modal.entity_id());

                    workspace.hide_modal(window, cx);
                    workspace.toggle_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&connection_options, paths, window, cx)
                    });

                    // `active_modal` also returns a pre-existing prompt when
                    // replacing the modal failed. Only use the prompt this
                    // attempt installed, otherwise setting the cancellation
                    // sender would cancel the other open.
                    let modal = workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .filter(|modal| Some(modal.entity_id()) != previous_modal_id)?;
                    let ui = modal.read(cx).prompt.clone();

                    ui.update(cx, |ui, _cx| {
                        ui.set_cancellation_tx(cancel_tx);
                    });

                    Some((
                        Arc::new(RemoteClientDelegate::new(
                            window.window_handle(),
                            ui.downgrade(),
                            if let RemoteConnectionOptions::Ssh(options) = &connection_options {
                                options
                                    .password
                                    .as_deref()
                                    .and_then(|pw| EncryptedPassword::try_from(pw).ok())
                            } else {
                                None
                            },
                        )),
                        modal,
                    ))
                })
            }
        }) {
            Ok(delegate) => delegate,
            Err(error) => {
                release_remote_open_window(temporary_window, cx);
                return Err(error);
            }
        };

        let Some((delegate, connection_modal)) = delegate else {
            release_remote_open_window(temporary_window, cx);
            anyhow::bail!(
                "cannot show the remote connection prompt: the window has a modal that cannot be dismissed"
            );
        };

        let connection = remote::connect(connection_options.clone(), delegate.clone(), cx);
        let connection = select! {
            _ = cancel_rx => {
                connection_modal.update(cx, |modal, cx| modal.finished(cx));
                release_remote_open_window(temporary_window, cx);
                return Ok(window);
            },
            result = connection.fuse() => result,
        };
        let remote_connection = match connection {
            Ok(connection) => connection,
            Err(e) => {
                connection_modal.update(cx, |modal, cx| modal.finished(cx));
                log::error!("Failed to open project: {e:#}");
                let response = match window.update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Critical,
                        match connection_options {
                            RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                            RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                            RemoteConnectionOptions::Docker(_) => {
                                "Failed to connect to Dev Container"
                            }
                            #[cfg(any(test, feature = "test-support"))]
                            RemoteConnectionOptions::Mock(_) => "Failed to connect to mock server",
                        },
                        Some(&format!("{e:#}")),
                        &["Retry", "Cancel"],
                        cx,
                    )
                }) {
                    Ok(response) => response,
                    Err(error) => {
                        release_remote_open_window(temporary_window, cx);
                        return Err(error);
                    }
                }
                .await;

                if response == Ok(0) {
                    continue;
                }

                release_remote_open_window(temporary_window, cx);
                return Ok(window);
            }
        };

        let should_prepare_sidebar = open_options.auto_open_sidebar
            && !is_temporary_window
            && !reconnecting_existing_workspace;

        let (paths, paths_with_positions) =
            determine_paths_with_positions(&remote_connection, paths.clone()).await;

        if !is_temporary_window && !reconnecting_existing_workspace {
            let workspace_id = initial_workspace.entity_id();
            if workspace_preservation.as_ref().map(|(id, _)| *id) != Some(workspace_id) {
                workspace_preservation = preserve_workspace_on_ai_collapse(
                    window,
                    initial_workspace.clone(),
                    app_state.clone(),
                    cx,
                )
                .map(|subscription| (workspace_id, subscription));
            }
        }

        let opened = cx
            .update(|cx| {
                workspace::open_remote_project_with_new_connection(
                    window,
                    remote_connection,
                    cancel_rx,
                    delegate.clone(),
                    app_state.clone(),
                    paths.clone(),
                    cx,
                )
            })
            .await;

        connection_modal.update(cx, |modal, cx| modal.finished(cx));

        match opened {
            Err(e) => {
                log::error!("Failed to open project: {e:#}");
                let response = match window.update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Critical,
                        match connection_options {
                            RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                            RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                            RemoteConnectionOptions::Docker(_) => {
                                "Failed to connect to Dev Container"
                            }
                            #[cfg(any(test, feature = "test-support"))]
                            RemoteConnectionOptions::Mock(_) => "Failed to connect to mock server",
                        },
                        Some(&format!("{e:#}")),
                        &["Retry", "Cancel"],
                        cx,
                    )
                }) {
                    Ok(response) => response,
                    Err(error) => {
                        release_remote_open_window(temporary_window, cx);
                        return Err(error);
                    }
                }
                .await;
                if response == Ok(0) {
                    continue;
                }

                initial_workspace.update(cx, |workspace, cx| {
                    trusted_worktrees::track_worktree_trust(
                        workspace.project().read(cx).worktree_store(),
                        None,
                        None,
                        None,
                        cx,
                    );
                });
            }

            Ok((Some(_), items)) => {
                if should_prepare_sidebar {
                    if let Err(error) = window.update(cx, |multi_workspace, _, cx| {
                        if multi_workspace.multi_workspace_enabled(cx) {
                            multi_workspace.prepare_for_new_workspace(cx);
                        }
                    }) {
                        log::error!("Failed to prepare window for remote project: {error:#}");
                    }
                }
                if let Some((_, subscription)) = workspace_preservation.take() {
                    subscription.detach();
                }
                navigate_to_positions(&window, items, &paths_with_positions, cx);
            }

            Ok((None, _)) => {}
        }

        release_remote_open_window(temporary_window, cx);
        return Ok(window);
    }
}

pub fn navigate_to_positions(
    window: &WindowHandle<MultiWorkspace>,
    items: impl IntoIterator<Item = Option<Box<dyn workspace::item::ItemHandle>>>,
    positions: &[PathWithPosition],
    cx: &mut AsyncApp,
) {
    for (item, path) in items.into_iter().zip(positions) {
        let Some(item) = item else {
            continue;
        };
        let Some(row) = path.row else {
            continue;
        };
        if let Some(active_editor) = item.downcast::<Editor>() {
            window
                .update(cx, |_, window, cx| {
                    active_editor.update(cx, |editor, cx| {
                        let row = row.saturating_sub(1);
                        let col = path.column.unwrap_or(0).saturating_sub(1);
                        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                            return;
                        };
                        let buffer_snapshot = buffer.read(cx).snapshot();
                        let point = buffer_snapshot.point_from_external_input(row, col);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                })
                .ok();
        }
    }
}

pub(crate) async fn determine_paths_with_positions(
    remote_connection: &Arc<dyn RemoteConnection>,
    mut paths: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathWithPosition>) {
    let mut paths_with_positions = Vec::<PathWithPosition>::new();
    url_paths_to_paths(&mut paths, remote_connection.path_style());
    for path in &mut paths {
        if let Some(path_str) = path.to_str() {
            let path_with_position = PathWithPosition::parse_str(&path_str);
            if path_with_position.row.is_some() {
                if !path_exists(&remote_connection, &path).await {
                    *path = path_with_position.path.clone();
                    paths_with_positions.push(path_with_position);
                    continue;
                }
            }
        }
        paths_with_positions.push(PathWithPosition::from_path(path.clone()))
    }
    (paths, paths_with_positions)
}

/// `ssh://` URL paths are converted here rather than when the URL is parsed, because the remote's
/// path style is only known once connected.
fn url_paths_to_paths(paths: &mut [PathBuf], path_style: PathStyle) {
    for path in paths {
        if let Some(url_path) = path.to_str() {
            *path = PathBuf::from(url_path_to_path(url_path, path_style));
        }
    }
}

async fn path_exists(connection: &Arc<dyn RemoteConnection>, path: &Path) -> bool {
    let Ok(command) = connection.build_command(
        Some("test".to_string()),
        &["-e".to_owned(), path.to_string_lossy().to_string()],
        &Default::default(),
        None,
        None,
        Interactive::No,
    ) else {
        return false;
    };
    let Ok(mut child) = util::command::new_command(command.program)
        .args(command.args)
        .envs(command.env)
        .spawn()
    else {
        return false;
    };
    child.status().await.is_ok_and(|status| status.success())
}

async fn wait_while_reconnecting(remote_client: &Entity<RemoteClient>, cx: &mut AsyncApp) {
    let (reconnect_ended_tx, reconnect_ended_rx) = oneshot::channel();
    let mut reconnect_ended_tx = Some(reconnect_ended_tx);
    let _subscription = cx.update(|cx| {
        cx.observe(remote_client, move |remote_client, cx| {
            if remote_client.read(cx).connection_state() != ConnectionState::Reconnecting
                && let Some(reconnect_ended_tx) = reconnect_ended_tx.take()
            {
                reconnect_ended_tx.send(()).ok();
            }
        })
    });
    reconnect_ended_rx.await.ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disconnected_overlay::DisconnectedOverlay;
    use agent_settings::AgentSettings;
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{AppContext, Entity, TestAppContext, UpdateGlobal as _};
    use http_client::BlockedHttpClient;
    use node_runtime::NodeRuntime;
    use project::Project;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use rpc::proto;
    use serde_json::json;
    use util::path;
    use workspace::find_existing_workspace;

    // Each remote path style is set explicitly, so the client and remote styles differ on every
    // platform the tests run on.
    #[gpui::test]
    async fn test_determine_paths_with_positions_converts_url_paths_for_remote_path_style(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        init_test(cx);
        // As parsed from `ssh://host/C:/`, `ssh://host/C:/project/src/lib.rs` and `ssh://host/a:12`.
        let url_paths = ["/C:/", "/C:/project/src/lib.rs", "/a:12"];
        for (path_style, expected_paths) in [
            (PathStyle::Windows, ["C:/", "C:/project/src/lib.rs", "/a"]),
            (PathStyle::Unix, ["/C:/", "/C:/project/src/lib.rs", "/a"]),
        ] {
            let (opts, _server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
            cx.update(|cx| remote::MockConnection::set_path_style(&opts, path_style, cx));
            drop(connect_guard);
            let connection =
                remote::connect(opts, Arc::new(remote::MockDelegate), &mut cx.to_async())
                    .await
                    .unwrap();

            let (paths, paths_with_positions) = determine_paths_with_positions(
                &connection,
                url_paths.iter().map(PathBuf::from).collect(),
            )
            .await;

            let expected_paths = expected_paths.map(PathBuf::from).to_vec();
            assert_eq!(paths, expected_paths, "{path_style:?}");
            assert_eq!(
                paths_with_positions
                    .iter()
                    .map(|path| (path.path.clone(), path.row))
                    .collect::<Vec<_>>(),
                expected_paths
                    .into_iter()
                    .zip([None, None, Some(12)])
                    .collect::<Vec<_>>(),
                "{path_style:?}"
            );
        }
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_matches_saved_connection_with_other_options(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let host = || SshConnectionOptions {
            host: "example.com".to_string().into(),
            ..Default::default()
        };
        // A saved connection keeps its timeout; options built from a URL leave it unset.
        let saved = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            connection_timeout: Some(30),
            ..host()
        });
        cx.update(|cx| remote::MockConnection::report_connection_options(&opts, saved, cx));
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        let found = find_existing_workspace(
            &[PathBuf::from("/C:/project/src/lib.rs")],
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&RemoteConnectionOptions::Ssh(host())),
            &mut async_cx,
        );

        assert_eq!(found.map(|target| target.window), Some(window));
    }

    // A retained workspace on a Windows host matches the requested host, which now answers with a
    // Unix path style, as when an SSH alias is repointed. Its style must not leak into the paths
    // sent over the fresh connection. It stays connected because the mock disconnect looks the
    // connection up by its reported options; no lookup here depends on connection state.
    #[gpui::test]
    async fn test_url_path_reaches_fresh_connection_unconverted(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let requested_paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&opts, PathStyle::Unix, cx);
            remote::MockConnection::intercept_messages(
                &opts,
                cx,
                {
                    let requested_paths = requested_paths.clone();
                    move |envelope| {
                        if let Some(proto::envelope::Payload::AddWorktree(request)) =
                            envelope.payload.as_mut()
                        {
                            // Record the path, then open one the fake server has.
                            let path = path!("/project/src/lib.rs").to_string();
                            let requested = std::mem::replace(&mut request.path, path);
                            requested_paths.lock().unwrap().push(requested);
                        }
                    }
                },
                |_| {},
            );
        });

        let (stale_opts, stale_session, stale_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        stale_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        cx.update(|cx| {
            remote::MockConnection::set_path_style(&stale_opts, PathStyle::Windows, cx);
            remote::MockConnection::report_connection_options(&stale_opts, opts.clone(), cx);
        });
        drop(stale_guard);
        let stale_client = RemoteClient::connect_mock(stale_opts, cx).await;
        let stale_project = cx.update(|cx| {
            Project::remote(
                stale_client.clone(),
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        cx.add_window(|window, cx| {
            let workspace = cx.new(|cx| {
                Workspace::new(None, stale_project.clone(), app_state.clone(), window, cx)
            });
            MultiWorkspace::new(workspace, window, cx)
        });
        cx.executor().run_until_parked();
        assert_eq!(
            stale_project.read_with(cx, |project, cx| project.path_style(cx)),
            PathStyle::Windows
        );

        // As parsed from `ssh://host/C:/project/src/lib.rs`, opened with `--new`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            *requested_paths.lock().unwrap(),
            vec!["/C:/project/src/lib.rs".to_string()]
        );
    }

    // A remote workspace on a Unix host cannot hold a `C:` path, so this needs a Windows host.
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_drive_letter_url_path_reuses_open_remote_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let mut async_cx = cx.to_async();

        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        // As parsed from `ssh://host/C:/project/src/lib.rs`.
        open_remote_project(
            opts,
            vec![PathBuf::from("/C:/project/src/lib.rs")],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "a drive-letter URL path into the open project should reuse its window"
        );
        let opened = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .map(|project_path| project_path.path.as_unix_str().to_owned())
            })
            .unwrap();
        assert_eq!(opened.as_deref(), Some("src/lib.rs"));
    }

    #[gpui::test]
    async fn test_open_remote_project_with_mock_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let open_options = workspace::OpenOptions::default();

        let mut async_cx = cx.to_async();
        let result = open_remote_project(opts, paths, app_state, open_options, &mut async_cx).await;

        executor.run_until_parked();

        assert!(result.is_ok(), "open_remote_project should succeed");

        let windows = cx.update(|cx| cx.windows().len());
        assert_eq!(windows, 1, "Should have opened a window");

        let multi_workspace_handle =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        multi_workspace_handle
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let project = workspace.project().read(cx);
                    assert!(project.is_remote(), "Project should be a remote project");
                });
            })
            .unwrap();
    }

    async fn init_remote_server(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (RemoteConnectionOptions, Entity<HeadlessProject>) {
        init_remote_server_with_tree(
            cx,
            server_cx,
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                    "lib.rs": "pub fn hello() {}",
                },
                "README.md": "# Test Project",
            }),
        )
        .await
    }

    async fn init_remote_server_with_tree(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
        project_tree: serde_json::Value,
    ) -> (RemoteConnectionOptions, Entity<HeadlessProject>) {
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs.insert_tree(path!("/project"), project_tree).await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        (opts, headless)
    }

    #[gpui::test]
    async fn test_find_existing_workspace_does_not_reuse_workspace_from_another_remote(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        let (opts, _headless) = init_remote_server(cx, server_cx).await;

        // First open: create a new window for the remote project.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("first open_remote_project should succeed");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "First open should create exactly one window"
        );

        let first_window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let first_workspace = first_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (other_opts, other_server_session, other_connect_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let ping_handler = server_cx.new(|_| ());
        other_server_session.add_request_handler::<proto::Ping, _, _, _>(
            ping_handler.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        drop(other_connect_guard);
        let other_remote_client = RemoteClient::connect_mock(other_opts.clone(), cx).await;
        let other_project = cx.update(|cx| {
            Project::remote(
                other_remote_client,
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                false,
                cx,
            )
        });
        first_window
            .update(cx, |multi_workspace, window, cx| {
                let other_workspace =
                    cx.new(|cx| Workspace::new(None, other_project, app_state.clone(), window, cx));
                multi_workspace.add(other_workspace, window, cx);
            })
            .unwrap();

        let search_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        let found = find_existing_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&other_opts),
            &mut async_cx,
        );

        assert!(
            found.is_none(),
            "a matching path on another remote must not satisfy the request"
        );

        // Verify find_existing_workspace discovers the remote workspace.
        let found = find_existing_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&opts),
            &mut async_cx,
        );

        assert!(
            found.is_some(),
            "find_existing_workspace should locate the existing remote workspace"
        );
        let found = found.unwrap();
        assert_eq!(
            found.window, first_window,
            "find_existing_workspace should return the same window"
        );
        assert_eq!(
            found.workspace, first_workspace,
            "find_existing_workspace should return the workspace for the requested remote"
        );

        // Second open with the same connection options should reuse the window.
        let second_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        open_remote_project(
            opts.clone(),
            second_paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("second open_remote_project should succeed via reuse");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Second open should reuse the existing window, not create a new one"
        );

        let still_first_window =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        assert_eq!(
            still_first_window, first_window,
            "The window handle should be the same after reuse"
        );
    }

    #[gpui::test]
    async fn test_local_file_reuses_local_workspace_when_remote_workspace_is_active(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "src": { "lib.rs": "" } }))
            .await;
        let local_workspace = window
            .update(cx, |multi_workspace, window, cx| {
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .project()
                        .read(cx)
                        .is_via_remote_server()
                );
                window.activate_window();
                multi_workspace
                    .workspaces()
                    .find(|workspace| workspace.read(cx).project().read(cx).is_local())
                    .cloned()
                    .expect("remote connection setup should retain the initial local workspace")
            })
            .unwrap();

        let result = cx
            .update(|cx| {
                workspace::open_paths(
                    &[PathBuf::from(path!("/project/src/lib.rs"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(result.window, window);
        assert_eq!(result.workspace, local_workspace);
        assert_eq!(cx.windows().len(), 1);
        assert!(matches!(result.opened_items.as_slice(), [Some(Ok(_))]));
    }

    #[gpui::test]
    async fn test_reopen_existing_remote_root_treats_root_as_directory(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        let remote_home = paths::home_dir();
        let canonical_project_path = remote_home.join("remote-reopen-root-project");
        remote_fs
            .insert_tree(
                &canonical_project_path,
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![canonical_project_path.clone()],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open_remote_project should succeed");

        executor.run_until_parked();

        let open_results = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![canonical_project_path.clone()],
                        workspace::OpenOptions {
                            visible: Some(workspace::OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert_eq!(open_results.len(), 1, "should return one open result");
        assert!(
            open_results[0].is_none(),
            "reopening a remote root directory should not try to open it as a file"
        );
    }

    #[gpui::test]
    async fn test_reconnect_when_server_not_running(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            AgentSettings::register(cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.threads_sidebar.auto_open = true;
            AgentSettings::override_global(settings, cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: http_client.clone(),
                    node_runtime: node_runtime.clone(),
                    languages: languages.clone(),
                    extension_host_proxy: proxy.clone(),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        // Open the remote project normally.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");

        executor.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.close_sidebar(window, cx);
            })
            .unwrap();

        // Force the remote client into ServerNotRunning state (simulates the
        // scenario where the remote server died and reconnection failed).
        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let client = workspace
                        .project()
                        .read(cx)
                        .remote_client()
                        .expect("should have remote client");
                    client.update(cx, |client, cx| {
                        client.force_server_not_running(cx);
                    });
                });
            })
            .unwrap();

        executor.run_until_parked();

        // Clicking "Reconnect" finishes the overlay before calling
        // `open_remote_project`; do the same here so the target window is free
        // to host the connection prompt.
        let disconnected_overlay = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.active_modal::<DisconnectedOverlay>(cx)
            })
            .unwrap()
            .expect("server failure should show the disconnected overlay");
        disconnected_overlay.update(cx, |overlay, cx| overlay.finish(cx));
        cx.run_until_parked();

        // Register a new mock server under the same options so the reconnect
        // path can establish a fresh connection.
        let (server_session_2, connect_guard_2) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);

        let _headless_2 = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session_2,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard_2);

        // Simulate clicking "Reconnect": calls open_remote_project with
        // replace_window pointing to the existing window.
        let result = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut async_cx,
        )
        .await;

        executor.run_until_parked();

        assert!(
            result.is_ok(),
            "reconnect should succeed but got: {:?}",
            result.err()
        );

        // Should still be a single window with a working remote project.
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    assert!(
                        workspace.project().read(cx).is_remote(),
                        "project should be remote after reconnect"
                    );
                });
            })
            .unwrap();
        assert!(
            !window
                .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                .unwrap(),
            "reconnecting an existing project must not reopen the sidebar"
        );
    }

    #[gpui::test]
    async fn test_open_waits_for_reconnecting_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let client = window_remote_client(window, cx);
        client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Reconnecting
        );

        let opened_window = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_eq!(opened_window, window);
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn test_new_connection_stops_reconnecting_client_of_same_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let old_client = window_remote_client(window, cx);
        old_client.update(cx, |client, cx| client.force_heartbeat_timeout(0, cx));

        let new_window = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_ne!(new_window, window);
        assert_eq!(
            old_client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Disconnected
        );
        assert_eq!(
            window_remote_client(new_window, cx)
                .read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn test_remote_open_leaves_blocking_modal_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            project::trusted_worktrees::init(Default::default(), cx);
        });

        let untrusted_root = Path::new(path!("/untrusted"));
        app_state
            .fs
            .as_fake()
            .insert_tree(untrusted_root, json!({ "main.rs": "fn main() {}" }))
            .await;
        let local_project =
            Project::test_with_worktree_trust(app_state.fs.clone(), [untrusted_root], cx).await;

        let blocked_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        let blocked_workspace = blocked_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        // Leave the "Unrecognized Project" prompt unanswered. It refuses to be
        // dismissed, so it must not steal the remote connection prompt.
        blocked_window
            .update(cx, |_, window, cx| {
                blocked_workspace.update(cx, |workspace, cx| {
                    workspace.show_worktree_trust_security_modal(true, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            blocked_workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<workspace::security_modal::SecurityModal>(cx)
                    .is_some()
            }),
            "untrusted local project should show a dismiss-refusing security modal"
        );

        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let opened_window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(blocked_window),
                add_dirs_to_sidebar: true,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .expect("remote project should open instead of being dropped by the blocked window");

        cx.executor().run_until_parked();

        assert_ne!(
            opened_window, blocked_window,
            "the remote project must not be silently dropped by the blocked window"
        );
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
        assert!(
            blocked_workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<workspace::security_modal::SecurityModal>(cx)
                    .is_some()
            }),
            "the unanswered security modal should stay open"
        );
        opened_window
            .read_with(cx, |multi_workspace, cx| {
                assert!(
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .project()
                        .read(cx)
                        .is_remote(),
                    "remote project should open in the fallback window"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_remote_disable_ai_setting_preserves_original_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({ "file.txt": "" }))
            .await;
        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let local_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();
        let local_workspace = local_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (opts, _headless) = init_remote_server_with_tree(
            cx,
            server_cx,
            json!({
                "src": { "main.rs": "" },
                ".zed": { "settings.json": r#"{"disable_ai": true}"# },
            }),
        )
        .await;
        open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(local_window),
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        cx.run_until_parked();

        let retained_instances = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .map(|window| {
                    window
                        .read(cx)
                        .map(|multi_workspace| {
                            multi_workspace
                                .workspaces()
                                .filter(|workspace| *workspace == &local_workspace)
                                .count()
                        })
                        .unwrap_or(0)
                })
                .sum::<usize>()
        });
        assert_eq!(
            retained_instances, 1,
            "remote project settings that disable AI should preserve the original workspace"
        );
    }

    #[gpui::test]
    async fn test_retrying_into_ordinary_window_releases_temporary_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            project::trusted_worktrees::init(Default::default(), cx);
        });

        let untrusted_root = Path::new(path!("/untrusted"));
        app_state
            .fs
            .as_fake()
            .insert_tree(untrusted_root, json!({ "main.rs": "fn main() {}" }))
            .await;
        let local_project =
            Project::test_with_worktree_trust(app_state.fs.clone(), [untrusted_root], cx).await;
        let blocked_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        let blocked_workspace = blocked_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        blocked_window
            .update(cx, |_, window, cx| {
                blocked_workspace.update(cx, |workspace, cx| {
                    workspace.show_worktree_trust_security_modal(true, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();

        let first_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX }),
                    vec![PathBuf::from(path!("/first"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(blocked_window),
                        auto_open_sidebar: true,
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(cx.update(|cx| cx.windows().len()), 2);
        let temporary_window = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .find(|window| *window != blocked_window)
                .expect("the blocked window should force a temporary window")
        });

        blocked_window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(workspace::ToggleWorktreeSecurity), cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(
            blocked_window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .workspace()
                        .read(cx)
                        .active_modal::<workspace::security_modal::SecurityModal>(cx)
                        .is_none()
                })
                .unwrap()
        );

        let (pending_options, _pending_session, _pending_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let pending_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    pending_options,
                    vec![PathBuf::from(path!("/pending"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(temporary_window),
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(
            temporary_window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .is_some()
                })
                .unwrap()
        );

        cx.simulate_prompt_answer("Retry");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());

        temporary_window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(menu::Cancel), cx);
            })
            .unwrap();
        let _ = pending_task.await;
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "moving the first request to another window should release the temporary window"
        );
        assert_eq!(
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap()),
            blocked_window
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = first_task.await;
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    }

    #[gpui::test]
    async fn test_remote_open_applies_sidebar_auto_open_only_when_adding_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({ "file.txt": "" }))
            .await;
        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();

        cx.update(|cx| {
            AgentSettings::register(cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.threads_sidebar.auto_open = true;
            AgentSettings::override_global(settings, cx);
        });
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.close_sidebar(window, cx);
            })
            .unwrap();

        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let paths = vec![PathBuf::from(path!("/project"))];
        let opened_window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions {
                requesting_window: Some(window),
                auto_open_sidebar: true,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_eq!(opened_window, window);
        assert!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                .unwrap(),
            "adding a remote project should honor `threads_sidebar.auto_open`"
        );

        // Merely focusing an already-open remote project must not open it.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.close_sidebar(window, cx);
            })
            .unwrap();
        open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                auto_open_sidebar: true,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        assert!(
            !window
                .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                .unwrap(),
            "focusing an already-open project should not open the sidebar"
        );
    }

    #[gpui::test]
    async fn test_retry_does_not_hijack_pending_connection_modal(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        for root in [path!("/local"), path!("/first"), path!("/second")] {
            app_state
                .fs
                .as_fake()
                .insert_tree(root, json!({ "file.txt": "" }))
                .await;
        }

        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();

        let failing_options =
            RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX });
        let failing_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    failing_options,
                    vec![PathBuf::from(path!("/first"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(
            cx.has_pending_prompt(),
            "the failing connection should show its Retry / Cancel prompt"
        );

        let (pending_options, _pending_session, _pending_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let pending_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    pending_options,
                    vec![PathBuf::from(path!("/second"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        let pending_modal = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.active_modal::<RemoteConnectionModal>(cx)
            })
            .unwrap()
            .expect("the second open should install its connection modal");
        assert!(cx.has_pending_prompt());

        // Retry the first connection while the second one is still waiting for
        // its connection. The retry must move to another window instead of
        // reusing the second request's prompt.
        cx.simulate_prompt_answer("Retry");
        cx.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            2,
            "the retry should move to a new window"
        );
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .map(|modal| modal.entity_id())
                })
                .unwrap(),
            Some(pending_modal.entity_id()),
            "the retry must not replace the pending connection's prompt"
        );
        assert!(
            cx.has_pending_prompt(),
            "the retried connection should show its own Retry / Cancel prompt"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = failing_task.await;
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .map(|modal| modal.entity_id())
                })
                .unwrap(),
            Some(pending_modal.entity_id()),
            "cancelling the retry must leave the pending connection alone"
        );

        drop(pending_task);
    }

    #[gpui::test]
    async fn test_retry_cancel_closes_request_created_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let failing_options =
            RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX });
        let task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    failing_options,
                    vec![PathBuf::from(path!("/closed"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    &mut cx,
                )
                .await
            })
        };

        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        cx.simulate_prompt_answer("Retry");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "retrying must reuse the window created for the request"
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = task.await;
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            0,
            "cancelling after a retry must close the request-created window"
        );
    }

    #[gpui::test]
    async fn test_remote_replacement_retains_no_workspace_when_multi_workspace_disabled(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(true.into());
                });
            });
        });

        let (first_opts, _first_headless) = init_remote_server(cx, server_cx).await;
        let paths = vec![PathBuf::from(path!("/project"))];
        let window = open_remote_project(
            first_opts,
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace
                    .workspaces()
                    .count())
                .unwrap(),
            1
        );

        let (replacement_opts, _replacement_headless) = init_remote_server(cx, server_cx).await;
        open_remote_project(
            replacement_opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor().run_until_parked();

        assert!(
            !window
                .read_with(cx, |multi_workspace, cx| multi_workspace
                    .multi_workspace_enabled(cx))
                .unwrap()
        );
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace
                    .workspaces()
                    .count())
                .unwrap(),
            1,
            "replacing a remote project should not retain the previous workspace"
        );
    }

    #[gpui::test]
    async fn test_failed_remote_open_does_not_open_sidebar(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({ "file.txt": "" }))
            .await;
        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            AgentSettings::register(cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.threads_sidebar.auto_open = true;
            AgentSettings::override_global(settings, cx);
        });
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.close_sidebar(window, cx);
            })
            .unwrap();

        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    opts,
                    Vec::new(),
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        auto_open_sidebar: true,
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };

        cx.run_until_parked();
        if cx.has_pending_prompt() {
            assert!(
                !window
                    .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                    .unwrap(),
                "a remote open that failed before creating a workspace must not open the sidebar"
            );
            cx.simulate_prompt_answer("Cancel");
            cx.run_until_parked();
        }
        let _ = task.await;
        assert!(
            !window
                .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                .unwrap()
        );
    }

    #[gpui::test]
    async fn test_cancel_does_not_close_request_created_window_with_pending_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let failing_options =
            RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX });
        let failing_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    failing_options,
                    vec![PathBuf::from(path!("/closed"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        let (pending_options, _pending_session, _pending_guard) =
            RemoteClient::fake_server(cx, server_cx);
        let pending_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    pending_options,
                    vec![PathBuf::from(path!("/pending"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        let pending_modal = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.active_modal::<RemoteConnectionModal>(cx)
            })
            .unwrap()
            .expect("the second open should install its connection modal");

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = failing_task.await;

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "cancelling must not close a window with a pending connection modal"
        );
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace
                        .active_modal::<RemoteConnectionModal>(cx)
                        .map(|modal| modal.entity_id())
                })
                .unwrap(),
            Some(pending_modal.entity_id())
        );

        // Cancel the second request and verify the reused temporary window is
        // now cleaned up by that request.
        window
            .update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(menu::Cancel), cx);
            })
            .unwrap();
        cx.run_until_parked();
        let _ = pending_task.await;
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            0,
            "the last request should clean up the temporary window"
        );
    }

    #[gpui::test]
    async fn test_temporary_window_lasts_until_last_error_dialog_is_dismissed(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let first_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX }),
                    vec![PathBuf::from(path!("/first"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        let second_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    RemoteConnectionOptions::Mock(remote::MockConnectionOptions {
                        id: u64::MAX - 1,
                    }),
                    vec![PathBuf::from(path!("/second"))],
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        auto_open_sidebar: true,
                        ..Default::default()
                    },
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        // Both requests are waiting on their own error dialog. Dismissing the
        // first one must not close the shared temporary window.
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "an outstanding request should keep the temporary window alive"
        );
        assert!(cx.has_pending_prompt());

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = first_task.await;
        let _ = second_task.await;
        assert_eq!(cx.update(|cx| cx.windows().len()), 0);
    }

    #[gpui::test]
    async fn test_in_app_remote_open_does_not_auto_open_sidebar(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({ "file.txt": "" }))
            .await;
        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            AgentSettings::register(cx);
            let mut settings = AgentSettings::get_global(cx).clone();
            settings.threads_sidebar.auto_open = true;
            AgentSettings::override_global(settings, cx);
        });
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.close_sidebar(window, cx);
            })
            .unwrap();

        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let opened_window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();

        assert_eq!(opened_window, window);
        assert!(
            !window
                .read_with(cx, |multi_workspace, _| multi_workspace.sidebar_open())
                .unwrap(),
            "in-app callers with default OpenOptions must not open the sidebar"
        );
    }

    #[gpui::test]
    async fn test_cancel_does_not_close_request_created_window_with_other_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let failing_options =
            RemoteConnectionOptions::Mock(remote::MockConnectionOptions { id: u64::MAX });
        let failing_task = {
            let app_state = app_state.clone();
            cx.spawn(async move |mut cx| {
                open_remote_project(
                    failing_options,
                    vec![PathBuf::from(path!("/closed"))],
                    app_state,
                    workspace::OpenOptions::default(),
                    &mut cx,
                )
                .await
            })
        };
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        let (working_opts, _headless) = init_remote_server(cx, server_cx).await;
        open_remote_project(
            working_opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace
                    .workspaces()
                    .count())
                .unwrap(),
            2
        );

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        let _ = failing_task.await;

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "cancelling must not close a window that now hosts another project"
        );
        assert_eq!(
            window
                .read_with(cx, |multi_workspace, _| multi_workspace
                    .workspaces()
                    .count())
                .unwrap(),
            2
        );
    }

    #[gpui::test]
    async fn test_disable_ai_preserves_original_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/local"), json!({ "file.txt": "" }))
            .await;
        let local_project =
            Project::test(app_state.fs.clone(), [path!("/local").as_ref()], cx).await;
        let local_window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(local_project, window, cx));
        cx.run_until_parked();
        let local_workspace = local_window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let (opts, _headless) = init_remote_server(cx, server_cx).await;
        let opened_window = open_remote_project(
            opts,
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(local_window),
                ..Default::default()
            },
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        assert_eq!(opened_window, local_window);
        cx.run_until_parked();

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.disable_ai = Some(true.into());
                });
            });
        });
        cx.run_until_parked();

        let retained_instances = cx.update(|cx| {
            cx.windows()
                .into_iter()
                .filter_map(|window| window.downcast::<MultiWorkspace>())
                .map(|window| {
                    window
                        .read(cx)
                        .map(|multi_workspace| {
                            multi_workspace
                                .workspaces()
                                .filter(|workspace| *workspace == &local_workspace)
                                .count()
                        })
                        .unwrap_or(0)
                })
                .sum::<usize>()
        });

        assert_eq!(
            retained_instances, 1,
            "the original workspace should move to its own window when remote settings disable AI"
        );
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    async fn open_connected_remote_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> (
        RemoteConnectionOptions,
        Vec<PathBuf>,
        Arc<AppState>,
        WindowHandle<MultiWorkspace>,
        Entity<HeadlessProject>,
    ) {
        let app_state = init_test(cx);
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({ "src": { "main.rs": "fn main() {}" } }),
            )
            .await;
        server_cx.update(HeadlessProject::init);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs,
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages,
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        (opts, paths, app_state, window, headless)
    }

    fn window_remote_client(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Entity<RemoteClient> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_client()
                    .unwrap()
            })
            .unwrap()
    }
}
