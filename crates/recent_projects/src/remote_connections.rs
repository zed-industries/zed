use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use askpass::EncryptedPassword;
use editor::Editor;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{AppContext, AsyncApp, Entity, PromptLevel, WindowHandle};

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

pub async fn open_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    let created_new_window = open_options.requesting_window.is_none();

    let existing = find_existing_workspace(
        &paths,
        &open_options,
        &ProjectHost::Remote(&connection_options),
        cx,
    );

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
        log::info!(
            "existing remote workspace found but connection is dead, starting fresh connection"
        );
    }

    let (window, initial_workspace) = if let Some(window) = open_options.requesting_window {
        let workspace = window.update(cx, |multi_workspace, _, _| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    } else {
        let workspace_position = cx
            .update(|cx| {
                workspace::remote_workspace_position_from_db(connection_options.clone(), &paths, cx)
            })
            .await
            .context("fetching remote workspace position from db")?;

        let mut options =
            cx.update(|cx| (app_state.build_window_options)(workspace_position.display, cx));
        options.window_bounds = workspace_position.window_bounds;

        let centered_layout = workspace_position.centered_layout;
        let app_state_for_window = app_state.clone();
        let window = cx
            .open_window(options, move |window, cx| {
                let project = project::Project::local(
                    app_state_for_window.client.clone(),
                    app_state_for_window.managed_resources.clone(),
                    app_state_for_window.user_store.clone(),
                    app_state_for_window.languages.clone(),
                    app_state_for_window.fs.clone(),
                    None,
                    project::LocalProjectFlags {
                        init_worktree_trust: false,
                        ..Default::default()
                    },
                    cx,
                );
                let workspace = cx.new(|cx| {
                    let mut workspace =
                        Workspace::new(None, project, app_state_for_window.clone(), window, cx);
                    workspace.centered_layout = centered_layout;
                    workspace
                });
                cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
            })
            .await?;
        let workspace = window.update(cx, |multi_workspace, _, _cx| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    };

    loop {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let delegate = window.update(cx, {
            let paths = paths.clone();
            let connection_options = connection_options.clone();
            let initial_workspace = initial_workspace.clone();
            move |_multi_workspace: &mut MultiWorkspace, window, cx| {
                window.activate_window();
                initial_workspace.update(cx, |workspace, cx| {
                    workspace.hide_modal(window, cx);
                    workspace.replace_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&connection_options, paths, window, cx)
                    });

                    let ui = workspace
                        .active_modal::<RemoteConnectionModal>(cx)?
                        .read(cx)
                        .prompt
                        .clone();

                    ui.update(cx, |ui, _cx| {
                        ui.set_cancellation_tx(cancel_tx);
                    });

                    Some(Arc::new(RemoteClientDelegate::new(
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
                    )))
                })
            }
        })?;

        let Some(delegate) = delegate else { break };

        let connection = remote::connect(connection_options.clone(), delegate.clone(), cx);
        let connection = select! {
            _ = cancel_rx => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });

                break;
            },
            result = connection.fuse() => result,
        };
        let remote_connection = match connection {
            Ok(connection) => connection,
            Err(e) => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;

                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                return Ok(window);
            }
        };

        let (paths, paths_with_positions) =
            determine_paths_with_positions(&remote_connection, paths.clone()).await;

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

        initial_workspace.update(cx, |workspace, cx| {
            if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                ui.update(cx, |modal, cx| modal.finished(cx))
            }
        });

        match opened {
            Err(e) => {
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;
                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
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

            Ok((_, items)) => {
                navigate_to_positions(&window, items, &paths_with_positions, cx);
            }
        }

        break;
    }

    Ok(window)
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
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{AppContext, Entity, Focusable as _, TestAppContext, UpdateGlobal as _};
    use http_client::BlockedHttpClient;
    use picker::PickerDelegate as _;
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
                app_state.managed_resources.clone(),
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
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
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
                        "lib.rs": "pub fn hello() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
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
                app_state.managed_resources.clone(),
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
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs.clone(),
                    http_client,
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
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
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected]
        );

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let overlay = active_overlay(window, cx).expect("the dialog should be open");
        window
            .update(cx, |_, window, cx| {
                overlay.update(cx, |overlay, cx| {
                    overlay.handle_reconnect(&gpui::ClickEvent::default(), window, cx)
                });
            })
            .unwrap();
        cx.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_workspace_paths(window, cx), paths);
    }

    #[gpui::test]
    async fn test_switch_to_disconnected_workspace_reconnects_and_restores_edits(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        edit_main_file(window, cx).await;
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        // The "Disconnected" dialog is still open here.
        switch_to_paths(window, &opts, &paths, cx).await.unwrap();

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_editor_text(window, cx), "unsaved fn main() {}");
    }

    #[gpui::test]
    async fn test_disconnected_workspace_with_unstored_edits_stays_open(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(false);
                });
            });
        });
        edit_main_file(window, cx).await;
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &paths, cx).await.unwrap();

        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected, ConnectionState::Connected]
        );
        let connected = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let found_in_window = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace_for_paths(
                    &util::path_list::PathList::new(&paths),
                    Some(&opts),
                    cx,
                )
            })
            .unwrap();
        assert_eq!(found_in_window, Some(connected.clone()));

        // Show the disconnected one, so that being active doesn't decide the match.
        window
            .update(cx, |multi_workspace, window, cx| {
                let disconnected = multi_workspace
                    .workspaces()
                    .find(|workspace| **workspace != connected)
                    .unwrap()
                    .clone();
                multi_workspace.activate(disconnected, None, window, cx);
            })
            .unwrap();
        let found_to_open = find_existing_workspace(
            &paths,
            &workspace::OpenOptions::default(),
            &ProjectHost::Remote(&opts),
            &mut cx.to_async(),
        )
        .map(|target| target.workspace);
        assert_eq!(found_to_open, Some(connected.clone()));

        // Losing the connection again replaces the copy without edits, so that only one
        // disconnected workspace is left.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.activate(connected, None, window, cx);
            })
            .unwrap();
        stop_active_server(window, cx);
        let _third_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &paths, cx).await.unwrap();
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected, ConnectionState::Connected]
        );
    }

    #[gpui::test]
    async fn test_lost_project_reopened_in_another_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        edit_main_file(window, cx).await;
        let disconnected_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let workspace_id = disconnected_workspace
            .read_with(cx, |workspace, _| workspace.database_id())
            .unwrap();
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let connected_window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        cx.run_until_parked();
        assert_ne!(connected_window, window);

        // Only the connected workspace is stored from now on, also when the disconnected
        // one is the last to be flushed.
        edit_main_file(connected_window, cx).await;
        let newer_text = active_editor_text(connected_window, cx);
        assert_eq!(newer_text, "unsaved unsaved fn main() {}");
        for window in [connected_window, window] {
            let flush_task = window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.workspace().update(cx, |workspace, cx| {
                        workspace.flush_serialization(window, cx)
                    })
                })
                .unwrap();
            flush_task.await;
        }
        // The connected workspace also keeps its saved state when the project is opened in
        // the first window too.
        let _second_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &paths, cx).await.unwrap();
        for window in [window, connected_window] {
            assert_eq!(active_editor_text(window, cx), newer_text);
            let database_id = window
                .read_with(cx, |multi_workspace, cx| {
                    multi_workspace.workspace().read(cx).database_id()
                })
                .unwrap();
            assert_eq!(database_id, Some(workspace_id));
        }

        // The disconnected one stays there, as its edits can no longer be stored.
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected, ConnectionState::Connected]
        );

        // Closing the disconnected one leaves the saved state in the session.
        let remove_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.remove(
                    [disconnected_workspace],
                    workspace::RemovalIntent::KeepProject,
                    window,
                    cx,
                )
            })
            .unwrap();
        assert!(remove_task.await.unwrap());
        cx.run_until_parked();
        let (session_id, database) = cx.update(|cx| {
            (
                app_state.session.read(cx).id().to_owned(),
                workspace::WorkspaceDb::global(cx),
            )
        });
        let saved_workspaces = database
            .last_session_workspace_locations(&session_id, None, app_state.fs.as_ref())
            .await
            .unwrap();
        assert!(
            saved_workspaces
                .iter()
                .any(|workspace| workspace.workspace_id == workspace_id)
        );
    }

    #[gpui::test]
    async fn test_lost_project_without_edits_is_replaced_after_reopening_elsewhere(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);
        let _new_headless = start_server(&opts, cx, server_cx).await;
        let other_window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state,
            workspace::OpenOptions::default(),
            &mut cx.to_async(),
        )
        .await
        .unwrap();
        assert_ne!(other_window, window);

        let _third_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &paths, cx).await.unwrap();
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
    }

    #[gpui::test]
    async fn test_reconnecting_keeps_nested_roots(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);

        // A folder only stays a root next to its parent when it is opened first.
        let roots = vec![
            PathBuf::from(path!("/project/src")),
            PathBuf::from(path!("/project")),
        ];
        let _nested_headless = start_server(&opts, cx, server_cx).await;
        switch_to_paths(window, &opts, &roots, cx).await.unwrap();
        assert_eq!(active_workspace_paths(window, cx), roots);
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
        stop_active_server(window, cx);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        let sorted_roots = [roots[1].clone(), roots[0].clone()];
        switch_to_paths(window, &opts, &sorted_roots, cx)
            .await
            .unwrap();
        assert_eq!(active_workspace_paths(window, cx), roots);
    }

    #[gpui::test]
    async fn test_concurrent_switches_share_the_reconnected_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        edit_main_file(window, cx).await;
        stop_active_server(window, cx);

        let mut headless_projects = Vec::new();
        let mut sessions = Vec::new();
        for _ in 0..2 {
            headless_projects.push(start_server(&opts, cx, server_cx).await);
            let session = cx
                .update(|cx| remote_connection::connect_reusing_pool(opts.clone(), cx))
                .await
                .unwrap();
            sessions.push(session);
        }
        let switch_tasks = sessions.into_iter().map(|session| {
            window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.find_or_create_workspace(
                        util::path_list::PathList::new(&paths),
                        Some(opts.clone()),
                        None,
                        move |_, _, _| gpui::Task::ready(Ok(session)),
                        None,
                        workspace::OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })
                .unwrap()
        });
        let opened = futures::future::try_join_all(switch_tasks).await.unwrap();
        cx.run_until_parked();

        assert_eq!(opened[0], opened[1]);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_editor_text(window, cx), "unsaved fn main() {}");
    }

    #[gpui::test]
    async fn test_missing_root_is_reported_in_the_already_open_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let open_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        let _second_headless = start_server(&opts, cx, server_cx).await;
        let saved_roots = [paths[0].clone(), PathBuf::from(path!("/missing/folder"))];
        let opened = switch_to_paths(window, &opts, &saved_roots, cx)
            .await
            .unwrap();

        assert_eq!(opened, open_workspace);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        let notification_count =
            open_workspace.read_with(cx, |workspace, _| workspace.notification_ids().len());
        assert_eq!(notification_count, 1);
    }

    #[gpui::test]
    async fn test_failed_reconnect_does_not_take_over_the_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, paths, app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        let disconnected_workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        stop_active_server(window, cx);
        let fs = app_state.fs.as_fake();
        let mut local_workspaces = Vec::new();
        for path in [path!("/first"), path!("/second")] {
            fs.insert_tree(path, json!({})).await;
            let open_task = window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.open_project(
                        vec![path.into()],
                        workspace::OpenMode::Activate,
                        window,
                        cx,
                    )
                })
                .unwrap();
            local_workspaces.push(open_task.await.unwrap());
        }

        let [first, second] = &local_workspaces[..] else {
            unreachable!()
        };
        for (activated_meanwhile, expected) in
            [(Some(first), first), (None, &disconnected_workspace)]
        {
            window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.activate(second.clone(), None, window, cx);
                })
                .unwrap();
            let (fail_tx, fail_rx) = oneshot::channel::<()>();
            let switch_task = window
                .update(cx, |multi_workspace, window, cx| {
                    multi_workspace.find_or_create_workspace(
                        util::path_list::PathList::new(&paths),
                        Some(opts.clone()),
                        None,
                        move |_, _, cx| {
                            cx.spawn(async move |_, _| {
                                fail_rx.await?;
                                anyhow::bail!("the host is unreachable")
                            })
                        },
                        None,
                        workspace::OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })
                .unwrap();
            cx.run_until_parked();
            if let Some(workspace) = activated_meanwhile {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                    })
                    .unwrap();
            }
            fail_tx.send(()).unwrap();
            assert!(switch_task.await.is_err());
            cx.run_until_parked();
            window
                .read_with(cx, |multi_workspace, _| {
                    assert_eq!(multi_workspace.workspace(), expected);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    async fn test_project_picker_reconnects_disconnected_project(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (opts, _paths, _app_state, window, _headless) =
            open_connected_remote_project(cx, server_cx).await;
        stop_active_server(window, cx);
        let overlay = active_overlay(window, cx);
        assert!(overlay.is_some());

        // No server is registered yet, so connecting fails.
        pick_only_project(window, cx);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Disconnected]
        );
        assert_eq!(active_overlay(window, cx), overlay);

        let _new_headless = start_server(&opts, cx, server_cx).await;
        pick_only_project(window, cx);
        assert_eq!(
            remote_connection_states(window, cx),
            vec![ConnectionState::Connected]
        );
        assert_eq!(active_overlay(window, cx), None);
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

    fn active_overlay(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Option<Entity<DisconnectedOverlay>> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).active_modal(cx)
            })
            .unwrap()
    }

    fn pick_only_project(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        let picker = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let focus_handle = workspace.read(cx).focus_handle(cx);
                let groups = multi_workspace.project_group_keys();
                assert_eq!(groups.len(), 1);
                let popover = crate::RecentProjects::popover(
                    workspace.downgrade(),
                    groups,
                    Some(false),
                    focus_handle,
                    window,
                    cx,
                );
                popover.read(cx).picker.clone()
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                picker.update(cx, |picker, cx| {
                    let index = picker
                        .delegate
                        .filtered_entries
                        .iter()
                        .position(|entry| {
                            matches!(entry, crate::ProjectPickerEntry::ProjectGroup(_))
                        })
                        .expect("the project should be listed");
                    picker.delegate.set_selected_index(index, window, cx);
                    picker.delegate.confirm(false, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// Registers a server that the next connection to `opts` reaches.
    async fn start_server(
        opts: &RemoteConnectionOptions,
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(opts, cx, server_cx);
        drop(connect_guard);
        new_headless_project(server_session, server_cx).await
    }

    async fn new_headless_project(
        server_session: rpc::AnyProtoClient,
        server_cx: &mut TestAppContext,
    ) -> Entity<HeadlessProject> {
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({ "src": { "main.rs": "fn main() {}" } }),
            )
            .await;
        server_cx.update(HeadlessProject::init);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session.clone(),
                    fs: remote_fs,
                    http_client: Arc::new(BlockedHttpClient),
                    managed_resources: HeadlessProject::create_managed_resources(
                        server_session,
                        cx,
                    ),
                    languages,
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        })
    }

    fn stop_active_server(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        window_remote_client(window, cx)
            .update(cx, |client, cx| client.force_server_not_running(cx));
        cx.run_until_parked();
    }

    fn remote_connection_states(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Vec<ConnectionState> {
        window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace
                    .workspaces()
                    .filter_map(|workspace| {
                        let client = workspace.read(cx).project().read(cx).remote_client()?;
                        Some(client.read(cx).connection_state())
                    })
                    .collect()
            })
            .unwrap()
    }

    fn active_workspace_paths(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Vec<PathBuf> {
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let root_paths = workspace.root_paths(cx);
                root_paths.iter().map(|path| path.to_path_buf()).collect()
            })
            .unwrap()
    }

    /// Opens `paths` the way switching to a worktree does.
    async fn switch_to_paths(
        window: WindowHandle<MultiWorkspace>,
        opts: &RemoteConnectionOptions,
        paths: &[PathBuf],
        cx: &mut TestAppContext,
    ) -> Result<Entity<Workspace>> {
        let switch_task = window
            .update(cx, |multi_workspace, window, cx| {
                let active_workspace = multi_workspace.workspace().clone();
                multi_workspace.find_or_create_workspace(
                    util::path_list::PathList::new(paths),
                    Some(opts.clone()),
                    None,
                    move |options, window, cx| {
                        remote_connection::connect_with_modal(
                            &active_workspace,
                            options,
                            window,
                            cx,
                        )
                    },
                    None,
                    workspace::OpenMode::Add,
                    None,
                    window,
                    cx,
                )
            })
            .unwrap();
        let workspace = switch_task.await;
        cx.run_until_parked();
        workspace
    }

    async fn edit_main_file(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        let open_task = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_abs_path(
                        PathBuf::from(path!("/project/src/main.rs")),
                        workspace::OpenOptions::default(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap();
        let editor = open_task
            .await
            .unwrap()
            .downcast::<editor::Editor>()
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        cx.executor()
            .advance_clock(workspace::SERIALIZATION_THROTTLE_TIME);
        cx.run_until_parked();
    }

    fn active_editor_text(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) -> String {
        window
            .read_with(cx, |multi_workspace, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                let editor = workspace.active_item_as::<editor::Editor>(cx).unwrap();
                editor.read(cx).text(cx)
            })
            .unwrap()
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Saved workspaces are looked up by path, which these tests share.
            cx.set_global(db::AppDatabase::test_new());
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
        let headless = new_headless_project(server_session, server_cx).await;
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
