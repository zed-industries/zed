use crate::handle_open_request;
use crate::restore_or_create_workspace;
use agent_ui::ExternalSourcePrompt;
use anyhow::{Context as _, Result, anyhow};
use cli::{CliRequest, CliResponse, CliResponseSink};
use cli::{IpcHandshake, ipc};
use client::{ZedLink, parse_zed_link};
use db::kvp::KeyValueStore;
use editor::Editor;
use fs::Fs;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures::channel::{mpsc, oneshot};
use futures::future;

use futures::{FutureExt, StreamExt};
use git_ui::multi_diff_view::MultiDiffView;
use git_ui_core::file_diff_view::FileDiffView;
use gpui::{App, AsyncApp, Entity, Global, TaskExt, WindowHandle};
use onboarding::FIRST_OPEN;
use onboarding::show_onboarding_view;
use recent_projects::{RemoteSettings, navigate_to_positions, open_remote_project};
use remote::{RemoteConnectionOptions, WslConnectionOptions};
use settings::Settings;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use terminal::TaskStatus;
use terminal_view::{TerminalView, terminal_panel::TerminalPanel};
use ui::SharedString;
use util::ResultExt;
use util::debug_panic;
use util::paths::{PathStyle, PathWithPosition, url_path_to_path};
use workspace::PathList;
use workspace::item::ItemHandle;
use workspace::{
    AppState, MultiWorkspace, OpenOptions, OpenResult, Pane, SerializedWorkspaceLocation, Workspace,
};

#[derive(Default, Debug)]
pub struct OpenRequest {
    pub kind: Option<OpenRequestKind>,
    pub open_paths: Vec<String>,
    pub diff_paths: Vec<[String; 2]>,
    pub diff_all: bool,
    pub dev_container: bool,
    pub open_channel_notes: Vec<(u64, Option<String>)>,
    pub join_channel: Option<u64>,
    pub remote_connection: Option<RemoteConnectionOptions>,
    pub open_behavior: Option<cli::OpenBehavior>,
}

pub enum OpenRequestKind {
    CliConnection(
        (
            mpsc::UnboundedReceiver<CliRequest>,
            Box<dyn CliResponseSink>,
        ),
    ),
    FocusApp,
    Extension {
        extension_id: String,
    },
    AgentPanel {
        external_source_prompt: Option<ExternalSourcePrompt>,
    },
    InstallSkill {
        /// Full `SKILL.md` contents embedded in a `zed://skill` share link.
        content: String,
    },
    DockMenuAction {
        index: usize,
    },
    BuiltinJsonSchema {
        schema_path: String,
    },
    Setting {
        /// `None` opens settings without navigating to a specific path.
        setting_path: Option<String>,
    },
    GitClone {
        repo_url: SharedString,
    },
    GitCommit {
        sha: String,
    },
}

impl std::fmt::Debug for OpenRequestKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CliConnection(_) => write!(f, "CliConnection(..)"),
            Self::FocusApp => write!(f, "FocusApp"),
            Self::Extension { extension_id } => f
                .debug_struct("Extension")
                .field("extension_id", extension_id)
                .finish(),
            Self::AgentPanel {
                external_source_prompt,
            } => f
                .debug_struct("AgentPanel")
                .field("external_source_prompt", external_source_prompt)
                .finish(),
            Self::InstallSkill { content } => f
                .debug_struct("InstallSkill")
                .field("content_len", &content.len())
                .finish(),
            Self::DockMenuAction { index } => f
                .debug_struct("DockMenuAction")
                .field("index", index)
                .finish(),
            Self::BuiltinJsonSchema { schema_path } => f
                .debug_struct("BuiltinJsonSchema")
                .field("schema_path", schema_path)
                .finish(),
            Self::Setting { setting_path } => f
                .debug_struct("Setting")
                .field("setting_path", setting_path)
                .finish(),
            Self::GitClone { repo_url } => f
                .debug_struct("GitClone")
                .field("repo_url", repo_url)
                .finish(),
            Self::GitCommit { sha } => f.debug_struct("GitCommit").field("sha", sha).finish(),
        }
    }
}

impl OpenRequest {
    pub fn is_focus_app_only(&self) -> bool {
        matches!(self.kind, Some(OpenRequestKind::FocusApp))
            && self.open_paths.is_empty()
            && self.diff_paths.is_empty()
            && self.remote_connection.is_none()
            && self.join_channel.is_none()
            && self.open_channel_notes.is_empty()
    }

    pub fn parse(request: RawOpenRequest, cx: &App) -> Result<Self> {
        let mut this = Self::default();

        this.diff_paths = request.diff_paths;
        this.diff_all = request.diff_all;
        this.dev_container = request.dev_container;
        this.open_behavior = request.open_behavior;
        if let Some(wsl) = request.wsl {
            let (user, distro_name) = if let Some((user, distro)) = wsl.split_once('@') {
                if user.is_empty() {
                    anyhow::bail!("user is empty in wsl argument");
                }
                (Some(user.to_string()), distro.to_string())
            } else {
                (None, wsl)
            };
            this.remote_connection = Some(RemoteConnectionOptions::Wsl(WslConnectionOptions {
                distro_name,
                user,
            }));
        }

        for url in request.urls {
            if let Some(server_name) = url.strip_prefix("zed-cli://") {
                this.kind = Some(OpenRequestKind::CliConnection(connect_to_cli(server_name)?));
            } else if let Some(action_index) = url.strip_prefix("zed-dock-action://") {
                this.kind = Some(OpenRequestKind::DockMenuAction {
                    index: action_index.parse()?,
                });
            } else if let Some(file) = url.strip_prefix("file://") {
                this.parse_local_file_path(file)
            } else if let Some(file) = url.strip_prefix("zed://file") {
                this.parse_local_file_path(file)
            } else if let Some(file) = url.strip_prefix("zed://ssh") {
                let ssh_url = "ssh:/".to_string() + file;
                this.parse_ssh_file_path(&ssh_url, cx)?
            } else if let Some(extension_id) = url.strip_prefix("zed://extension/") {
                this.kind = Some(OpenRequestKind::Extension {
                    extension_id: extension_id.to_string(),
                });
            } else if url.starts_with(agent_skills::SKILL_SHARE_LINK_PREFIX) {
                this.parse_skill_install_url(&url)?
            } else if let Some(agent_path) = url.strip_prefix("zed://agent") {
                this.parse_agent_url(agent_path)
            } else if url == "zed://" || url == "zed://open" || url == "zed://open/" {
                this.kind = Some(OpenRequestKind::FocusApp);
            } else if let Some(schema_path) = url.strip_prefix("zed://schemas/") {
                this.kind = Some(OpenRequestKind::BuiltinJsonSchema {
                    schema_path: schema_path.to_string(),
                });
            } else if url == "zed://settings" || url == "zed://settings/" {
                this.kind = Some(OpenRequestKind::Setting { setting_path: None });
            } else if let Some(setting_path) = url.strip_prefix("zed://settings/") {
                this.kind = Some(OpenRequestKind::Setting {
                    setting_path: Some(setting_path.to_string()),
                });
            } else if let Some(clone_path) = url.strip_prefix("zed://git/clone") {
                this.parse_git_clone_url(clone_path)?
            } else if let Some(commit_path) = url.strip_prefix("zed://git/commit/") {
                this.parse_git_commit_url(commit_path)?
            } else if url.starts_with("ssh://") {
                this.parse_ssh_file_path(&url, cx)?
            } else if let Some(zed_link) = parse_zed_link(&url, cx) {
                match zed_link {
                    ZedLink::Channel { channel_id } => {
                        this.join_channel = Some(channel_id);
                    }
                    ZedLink::ChannelNotes {
                        channel_id,
                        heading,
                    } => {
                        this.open_channel_notes.push((channel_id, heading));
                    }
                }
            } else {
                log::error!("unhandled url: {}", url);
            }
        }

        Ok(this)
    }

    fn parse_file_path(&mut self, file: &str) {
        if let Some(decoded) = urlencoding::decode(file).log_err() {
            self.open_paths.push(decoded.into_owned())
        }
    }

    fn parse_local_file_path(&mut self, file: &str) {
        if let Some(decoded) = urlencoding::decode(file).log_err() {
            self.open_paths
                .push(url_path_to_path(&decoded, PathStyle::local()).to_owned())
        }
    }

    fn parse_agent_url(&mut self, agent_path: &str) {
        // Format: "" or "?prompt=<text>".
        let agent_path = agent_path.trim_prefix('/');
        let external_source_prompt = agent_path.strip_prefix('?').and_then(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .find_map(|(key, value)| (key == "prompt").then_some(value))
                .and_then(|prompt| ExternalSourcePrompt::new(prompt.as_ref()))
        });
        self.kind = Some(OpenRequestKind::AgentPanel {
            external_source_prompt,
        });
    }

    fn parse_skill_install_url(&mut self, url: &str) -> Result<()> {
        // Format: zed://skill?data=<base64url of SKILL.md contents>
        let content = agent_skills::decode_skill_share_link(url)?;
        self.kind = Some(OpenRequestKind::InstallSkill { content });
        Ok(())
    }

    fn parse_git_clone_url(&mut self, clone_path: &str) -> Result<()> {
        // Format: /?repo=<url> or ?repo=<url>
        let clone_path = clone_path.trim_prefix('/');

        let query = clone_path
            .strip_prefix('?')
            .context("invalid git clone url: missing query string")?;

        let repo_url = url::form_urlencoded::parse(query.as_bytes())
            .find_map(|(key, value)| (key == "repo").then_some(value))
            .filter(|s| !s.is_empty())
            .context("invalid git clone url: missing repo query parameter")?
            .to_string()
            .into();

        self.kind = Some(OpenRequestKind::GitClone { repo_url });

        Ok(())
    }

    fn parse_git_commit_url(&mut self, commit_path: &str) -> Result<()> {
        // Format: <revision>?repo=<path>
        let (sha, query) = commit_path
            .split_once('?')
            .context("invalid git commit url: missing query string")?;
        let sha = urlencoding::decode(sha)
            .context("invalid git commit url: revision is not valid UTF-8")?;
        anyhow::ensure!(!sha.is_empty(), "invalid git commit url: missing sha");
        anyhow::ensure!(
            !sha.starts_with('-'),
            "invalid git commit url: revision cannot start with '-'"
        );

        let repo = url::form_urlencoded::parse(query.as_bytes())
            .find_map(|(key, value)| (key == "repo").then_some(value))
            .filter(|s| !s.is_empty())
            .context("invalid git commit url: missing repo query parameter")?
            .to_string();

        self.open_paths.push(repo);

        self.kind = Some(OpenRequestKind::GitCommit {
            sha: sha.into_owned(),
        });

        Ok(())
    }

    fn parse_ssh_file_path(&mut self, file: &str, cx: &App) -> Result<()> {
        let url = parse_ssh_url(file)?;
        let host = match url
            .host()
            .with_context(|| format!("missing host in ssh url: {url}"))?
        {
            url::Host::Domain(host) => host.to_string(),
            url::Host::Ipv4(host) => host.to_string(),
            url::Host::Ipv6(host) => host.to_string(),
        };
        let username = if url.username().is_empty() {
            None
        } else {
            Some(urlencoding::decode(url.username())?.into_owned())
        };
        let port = url.port();
        // Refuse earlier local paths; earlier ssh paths are left to the connection check below.
        anyhow::ensure!(
            self.open_paths.is_empty() || self.remote_connection.is_some(),
            "cannot open both local and ssh paths"
        );
        let mut connection_options =
            RemoteSettings::get_global(cx).connection_options_for(host, port, username);
        if let Some(password) = url.password() {
            connection_options.password = Some(urlencoding::decode(password)?.into_owned());
        }

        let connection_options = RemoteConnectionOptions::Ssh(connection_options);
        if let Some(ssh_connection) = &self.remote_connection {
            anyhow::ensure!(
                *ssh_connection == connection_options,
                "cannot open multiple different remote connections"
            );
        }
        self.remote_connection = Some(connection_options);
        self.parse_file_path(url.path());
        Ok(())
    }
}

fn parse_ssh_url(url: &str) -> Result<url::Url> {
    if let Ok(url) = url::Url::parse(url) {
        return Ok(url);
    }
    // SCP/git style urls use ':' to separate from Authority and Path.
    // They are unsupported by Url::parse, but can be normalized into a Url.
    //   SCPUrl("ssh://user@host:~/relpath") => Url("ssh://user@host/~/relpath")
    //   SCPUrl("ssh://user@host:/abs/path") => Url("ssh://user@host/abs/path")
    //   SCPUrl("ssh://[2600::]:~/foo") => Url("ssh://[2600::]/~/foo")
    let ssh_target = url
        .strip_prefix("ssh://")
        .with_context(|| format!("invalid ssh url: {url}"))?;

    let (authority, path) = if let Some((authority, path)) = ssh_target.rsplit_once(":~/") {
        (authority, format!("/~/{path}"))
    } else if let Some((authority, path)) = ssh_target.rsplit_once(":/") {
        (authority, format!("/{path}"))
    } else {
        anyhow::bail!("invalid ssh url: {url}");
    };

    let (userinfo, host) = authority
        .rsplit_once('@')
        .map_or((None, authority), |(userinfo, host)| (Some(userinfo), host));
    anyhow::ensure!(
        !host.is_empty() && url::Host::parse(host).is_ok(),
        "invalid ssh url: {url}"
    );

    let normalized_authority = if let Some(userinfo) = userinfo {
        let (username, colon_password) =
            if let Some((username, password)) = userinfo.split_once(':') {
                (
                    urlencoding::encode(&urlencoding::decode(username)?).into_owned(),
                    format!(
                        ":{}",
                        urlencoding::encode(&urlencoding::decode(password)?).into_owned()
                    ),
                )
            } else {
                (
                    urlencoding::encode(&urlencoding::decode(userinfo)?).into_owned(),
                    String::new(),
                )
            };
        format!("{username}{colon_password}@{host}")
    } else {
        authority.to_string()
    };

    Ok(url::Url::parse(&format!(
        "ssh://{normalized_authority}{path}"
    ))?)
}

#[derive(Clone)]
pub struct OpenListener(UnboundedSender<RawOpenRequest>);

#[derive(Default)]
pub struct RawOpenRequest {
    pub urls: Vec<String>,
    pub diff_paths: Vec<[String; 2]>,
    pub diff_all: bool,
    pub dev_container: bool,
    pub wsl: Option<String>,
    pub open_behavior: Option<cli::OpenBehavior>,
}

impl Global for OpenListener {}

impl OpenListener {
    pub fn new() -> (Self, UnboundedReceiver<RawOpenRequest>) {
        let (tx, rx) = mpsc::unbounded();
        (OpenListener(tx), rx)
    }

    pub fn open(&self, request: RawOpenRequest) {
        self.0
            .unbounded_send(request)
            .context("no listener for open requests")
            .log_err();
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn listen_for_cli_connections(opener: OpenListener) -> Result<()> {
    use release_channel::RELEASE_CHANNEL_NAME;
    use std::os::unix::net::UnixDatagram;

    let sock_path = paths::data_dir().join(format!("zed-{}.sock", *RELEASE_CHANNEL_NAME));
    // remove the socket if the process listening on it has died
    if let Err(e) = UnixDatagram::unbound()?.connect(&sock_path)
        && e.kind() == std::io::ErrorKind::ConnectionRefused
    {
        std::fs::remove_file(&sock_path)?;
    }
    let listener = UnixDatagram::bind(&sock_path)?;
    thread::spawn(move || {
        let mut buf = [0u8; 1024];
        while let Ok(len) = listener.recv(&mut buf) {
            opener.open(RawOpenRequest {
                urls: vec![String::from_utf8_lossy(&buf[..len]).to_string()],
                ..Default::default()
            });
        }
    });
    Ok(())
}

fn connect_to_cli(
    server_name: &str,
) -> Result<(
    mpsc::UnboundedReceiver<CliRequest>,
    Box<dyn CliResponseSink>,
)> {
    let handshake_tx = ipc::IpcSender::<IpcHandshake>::connect(server_name.to_string())
        .context("error connecting to cli")?;
    let (request_tx, request_rx) = ipc::channel::<CliRequest>()?;
    let (response_tx, response_rx) = ipc::channel::<CliResponse>()?;

    handshake_tx
        .send(IpcHandshake {
            requests: request_tx,
            responses: response_rx,
        })
        .context("error sending ipc handshake")?;

    let (async_request_tx, async_request_rx) = futures::channel::mpsc::unbounded::<CliRequest>();
    thread::spawn(move || {
        while let Ok(cli_request) = request_rx.recv() {
            if async_request_tx.unbounded_send(cli_request).is_err() {
                break;
            }
        }
        anyhow::Ok(())
    });

    Ok((async_request_rx, Box::new(response_tx)))
}

pub async fn open_paths_with_positions(
    path_positions: &[PathWithPosition],
    diff_paths: &[[String; 2]],
    diff_all: bool,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<(
    WindowHandle<MultiWorkspace>,
    Vec<Option<Result<Box<dyn ItemHandle>>>>,
)> {
    let paths = path_positions
        .iter()
        .map(|path_with_position| path_with_position.path.clone())
        .collect::<Vec<_>>();

    let OpenResult {
        window: multi_workspace,
        opened_items: mut items,
        ..
    } = cx
        .update(|cx| workspace::open_paths(&paths, app_state.clone(), open_options, cx))
        .await?;

    if diff_all && !diff_paths.is_empty() {
        let mut diff_pairs = Vec::with_capacity(diff_paths.len());
        for diff_pair in diff_paths {
            let parsed = derive_paths_with_position(app_state.fs.as_ref(), diff_pair).await;
            let (Some(old_parsed), Some(new_parsed)) = (parsed.first(), parsed.get(1)) else {
                continue;
            };
            diff_pairs.push([
                old_parsed.path.to_string_lossy().into_owned(),
                new_parsed.path.to_string_lossy().into_owned(),
            ]);
        }
        if let Ok(diff_view) = multi_workspace.update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                MultiDiffView::open(diff_pairs, workspace, window, cx)
            })
        }) {
            if let Some(diff_view) = diff_view.await.log_err() {
                items.push(Some(Ok(Box::new(diff_view))));
            }
        }
    } else {
        let workspace_weak = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().downgrade()
        })?;
        let canonicalize = async |parsed: &PathWithPosition| {
            app_state
                .fs
                .canonicalize(&parsed.path)
                .await
                .with_context(|| format!("opening --diff path {:?}", parsed.path))
        };
        for diff_pair in diff_paths {
            let parsed = derive_paths_with_position(app_state.fs.as_ref(), diff_pair).await;
            let (Some(old_parsed), Some(new_parsed)) = (parsed.first(), parsed.get(1)) else {
                continue;
            };
            let (old_path, new_path) =
                match futures::join!(canonicalize(old_parsed), canonicalize(new_parsed)) {
                    (Ok(old), Ok(new)) => (old, new),
                    (old, new) => {
                        for result in [old, new] {
                            if let Err(err) = result {
                                items.push(Some(Err(err)));
                            }
                        }
                        continue;
                    }
                };
            let target_position = new_parsed.row.map(|row| {
                language::Point::new(
                    row.saturating_sub(1),
                    new_parsed.column.unwrap_or(0).saturating_sub(1),
                )
            });
            if let Ok(diff_view) = multi_workspace.update(cx, |_multi_workspace, window, cx| {
                FileDiffView::open(
                    old_path,
                    new_path,
                    target_position,
                    workspace_weak.clone(),
                    window,
                    cx,
                )
            }) {
                if let Some(diff_view) = diff_view.await.log_err() {
                    items.push(Some(Ok(Box::new(diff_view))))
                }
            }
        }
    }

    for (item, path) in items.iter_mut().zip(&paths) {
        if let Some(Err(error)) = item {
            *error = anyhow!("error opening {path:?}: {error:#}");
        }
    }

    let items_for_navigation = items
        .iter()
        .map(|item| item.as_ref().and_then(|r| r.as_ref().ok()).cloned())
        .collect::<Vec<_>>();
    navigate_to_positions(&multi_workspace, items_for_navigation, path_positions, cx);

    Ok((multi_workspace, items))
}

pub async fn handle_cli_connection(
    (mut requests, responses): (
        mpsc::UnboundedReceiver<CliRequest>,
        Box<dyn CliResponseSink>,
    ),
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) {
    if let Some(request) = requests.next().await {
        handle_cli_request(request, requests, responses, app_state, cx).await;
    }
}

pub async fn handle_cli_request(
    request: CliRequest,
    mut requests: mpsc::UnboundedReceiver<CliRequest>,
    responses: Box<dyn CliResponseSink>,
    app_state: Arc<AppState>,
    cx: &mut AsyncApp,
) {
    match request {
        CliRequest::Open {
            urls,
            paths,
            diff_paths,
            diff_all,
            wait,
            wsl,
            mut open_behavior,
            env,
            user_data_dir: _,
            dev_container,
            cwd,
        } => {
            if !urls.is_empty() {
                cx.update(|cx| {
                    match OpenRequest::parse(
                        RawOpenRequest {
                            urls,
                            diff_paths,
                            diff_all,
                            dev_container,
                            wsl,
                            open_behavior: Some(open_behavior),
                        },
                        cx,
                    ) {
                        Ok(open_request) => {
                            cx.activate(true);
                            handle_open_request(open_request, app_state.clone(), cx);
                            responses.send(CliResponse::Exit { status: 0 }).log_err();
                        }
                        Err(e) => {
                            responses
                                .send(CliResponse::Stderr {
                                    message: format!("{e}"),
                                })
                                .log_err();
                            responses.send(CliResponse::Exit { status: 1 }).log_err();
                        }
                    };
                });
                return;
            }

            if open_behavior == cli::OpenBehavior::Default {
                match resolve_open_behavior(
                    &paths,
                    &app_state,
                    responses.as_ref(),
                    &mut requests,
                    cx,
                )
                .await
                {
                    Some(settings::CliDefaultOpenBehavior::ExistingWindow) => {
                        open_behavior = cli::OpenBehavior::ExistingWindow;
                    }
                    Some(settings::CliDefaultOpenBehavior::NewWindow) => {
                        open_behavior = cli::OpenBehavior::PreferNewWindow;
                    }
                    None => {}
                }
            }

            if open_behavior == cli::OpenBehavior::Default {
                open_behavior = cx.update(|cx| open_behavior_for_default_setting(cx));
            }

            cx.update(|cx| cx.activate(true));

            let open_workspace_result = open_workspaces(
                paths,
                diff_paths,
                diff_all,
                open_behavior,
                responses.as_ref(),
                wait,
                dev_container,
                app_state.clone(),
                env,
                cwd,
                cx,
            )
            .await;

            let status = if open_workspace_result.is_err() { 1 } else { 0 };
            responses.send(CliResponse::Exit { status }).log_err();
        }
        CliRequest::SetOpenBehavior { .. } => {
            // We handle this case in a situation-specific way in
            // resolve_open_behavior
            debug_panic!("unexpected SetOpenBehavior message");
        }
        CliRequest::DebugState => {
            // Deliberately does not activate the app: activation redraws
            // windows and would disturb the state being inspected.
            let state = cx.update(|cx| cx.debug_state());
            let response = match serde_json::to_string_pretty(&state) {
                Ok(message) => CliResponse::Stdout { message },
                Err(error) => CliResponse::Stderr {
                    message: format!("failed to serialize debug state: {error}"),
                },
            };
            let status = match response {
                CliResponse::Stdout { .. } => 0,
                _ => 1,
            };
            responses.send(response).log_err();
            responses.send(CliResponse::Exit { status }).log_err();
        }
        CliRequest::FocusTerminal { pid } => {
            let status = match cx.update(|cx| focus_terminal_for_pid(pid, cx)) {
                Ok(()) => 0,
                Err(error) => {
                    responses
                        .send(CliResponse::Stderr {
                            message: format!("{error:#}"),
                        })
                        .log_err();
                    1
                }
            };
            responses.send(CliResponse::Exit { status }).log_err();
        }
    }
}

/// The process `pid` and its ancestors, nearest first.
fn process_ancestors(pid: u32) -> Vec<sysinfo::Pid> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    // A pid reused while the walk runs can link the parents into a cycle, and the
    // `parent != current` check below catches only a process that is its own parent.
    const MAX_ANCESTORS: usize = 64;

    let mut system = System::new();
    let mut ancestors = Vec::new();
    let mut current = Pid::from_u32(pid);
    while ancestors.len() < MAX_ANCESTORS {
        ancestors.push(current);
        // `nothing()` still lists every thread of the process, and the walk reads only the
        // parent.
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[current]),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        match system.process(current).and_then(|process| process.parent()) {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    ancestors
}

enum TerminalLocation {
    Center(Entity<TerminalView>),
    Dock {
        pane: Entity<Pane>,
        item_index: usize,
    },
}

fn find_terminal(
    workspace: &Entity<Workspace>,
    pids: &[sysinfo::Pid],
    cx: &App,
) -> Option<TerminalLocation> {
    // `pid` is the terminal's foreground process and `fallback_pid` its shell. A finished task's
    // tab stays open after its PTY is closed, and `pid` then asks whichever later PTY reuses the
    // descriptor, so such a tab is never a match.
    let runs_one_of = |terminal_view: &Entity<TerminalView>| {
        let terminal = terminal_view.read(cx).terminal().read(cx);
        if terminal
            .task()
            .is_some_and(|task| task.status != TaskStatus::Running)
        {
            return false;
        }
        terminal.pid().is_some_and(|pid| pids.contains(&pid))
            || terminal
                .pid_getter()
                .is_some_and(|getter| pids.contains(&getter.fallback_pid()))
    };

    let workspace = workspace.read(cx);
    if let Some(terminal_panel) = workspace.panel::<TerminalPanel>(cx) {
        for pane in terminal_panel.read(cx).panes() {
            let item_index = pane.read(cx).items().enumerate().find_map(|(index, item)| {
                item.act_as::<TerminalView>(cx)
                    .filter(runs_one_of)
                    .map(|_| index)
            });
            if let Some(item_index) = item_index {
                return Some(TerminalLocation::Dock {
                    pane: pane.clone(),
                    item_index,
                });
            }
        }
    }
    workspace
        .items_of_type::<TerminalView>(cx)
        .find(runs_one_of)
        .map(TerminalLocation::Center)
}

/// Brings the user to the terminal in which the process `pid` runs: activates its window,
/// workspace and tab. The terminal is recognized by its shell or foreground process, which is
/// `pid` or one of its ancestors.
fn focus_terminal_for_pid(pid: u32, cx: &mut App) -> Result<()> {
    let pids = process_ancestors(pid);
    for window in cx.windows() {
        let Some(multi_workspace) = window.downcast::<MultiWorkspace>() else {
            continue;
        };
        let focused = multi_workspace.update(cx, |multi_workspace, window, cx| {
            let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
            for workspace in workspaces {
                let Some(location) = find_terminal(&workspace, &pids, cx) else {
                    continue;
                };
                cx.activate(true);
                window.activate_window();
                multi_workspace.activate(workspace.clone(), None, window, cx);
                match location {
                    TerminalLocation::Center(terminal_view) => {
                        workspace.update(cx, |workspace, cx| {
                            if let Some(pane) = workspace.pane_for(&terminal_view) {
                                workspace.reveal_center_pane(&pane, cx);
                            }
                            workspace.activate_item(&terminal_view, true, true, window, cx);
                        });
                    }
                    TerminalLocation::Dock { pane, item_index } => {
                        // Focusing the panel focuses its active pane, which need not hold the
                        // terminal, so the tab is activated last to leave the keyboard on it.
                        workspace.update(cx, |workspace, cx| {
                            workspace.focus_panel::<TerminalPanel>(window, cx);
                        });
                        pane.update(cx, |pane, cx| {
                            pane.activate_item(item_index, true, true, window, cx);
                        });
                    }
                }
                return true;
            }
            false
        })?;
        if focused {
            return Ok(());
        }
    }
    anyhow::bail!("no terminal is running process {pid}")
}

/// Resolves the CLI open behavior when no explicit open behavior flag was given.
/// May prompt the user interactively on first run.
///
/// Returns `Some(behavior)` to override the default, or `None` if no override
/// is needed (e.g. no existing windows, paths already in a workspace, or the
/// user has already configured `cli_default_open_behavior` in settings).
async fn resolve_open_behavior(
    paths: &[String],
    app_state: &Arc<AppState>,
    responses: &dyn CliResponseSink,
    requests: &mut mpsc::UnboundedReceiver<CliRequest>,
    cx: &mut AsyncApp,
) -> Option<settings::CliDefaultOpenBehavior> {
    let has_existing_windows = cx.update(|cx| {
        cx.windows()
            .iter()
            .any(|window| window.downcast::<MultiWorkspace>().is_some())
    });

    if !has_existing_windows {
        return None;
    }

    if !paths.is_empty() {
        let paths_in_existing_workspace = cx.update(|cx| {
            for window in cx.windows() {
                if let Some(multi_workspace) = window.downcast::<MultiWorkspace>()
                    && let Ok(multi_workspace) = multi_workspace.read(cx)
                {
                    for workspace in multi_workspace.workspaces() {
                        let project = workspace.read(cx).project().read(cx);
                        if project.visibility_for_paths(&paths, false, cx).is_some() {
                            return true;
                        }
                    }
                }
            }
            false
        });

        if paths_in_existing_workspace {
            return None;
        }

        let has_directory = paths
            .iter()
            .map(|path| app_state.fs.is_dir(Path::new(path)))
            .collect::<futures::stream::FuturesUnordered<_>>()
            .any(|is_dir| async move { is_dir })
            .await;

        if !has_directory {
            return None;
        }
    }

    let settings_text = app_state
        .fs
        .load(paths::settings_file())
        .await
        .unwrap_or_default();

    if settings_text.contains("cli_default_open_behavior") {
        return None;
    }

    responses.send(CliResponse::PromptOpenBehavior).log_err()?;

    if let Some(CliRequest::SetOpenBehavior { behavior }) = requests.next().await {
        let behavior = match behavior {
            cli::CliBehaviorSetting::ExistingWindow => {
                settings::CliDefaultOpenBehavior::ExistingWindow
            }
            cli::CliBehaviorSetting::NewWindow => settings::CliDefaultOpenBehavior::NewWindow,
        };

        let fs = app_state.fs.clone();
        cx.update(|cx| {
            settings::update_settings_file(fs, cx, move |content, _cx| {
                content.workspace.cli_default_open_behavior = Some(behavior);
            });
        });

        return Some(behavior);
    }

    None
}

pub(crate) fn open_options_for_request(
    open_behavior: Option<cli::OpenBehavior>,
    location: &SerializedWorkspaceLocation,
    cx: &App,
) -> workspace::OpenOptions {
    let open_behavior = open_behavior.unwrap_or_else(|| {
        match workspace::WorkspaceSettings::get_global(cx).default_open_behavior {
            settings::DefaultOpenBehavior::ExistingWindow => cli::OpenBehavior::ExistingWindow,
            settings::DefaultOpenBehavior::NewWindow => cli::OpenBehavior::PreferNewWindow,
        }
    });
    open_options_for_behavior(open_behavior, location, cx)
}

pub(crate) fn open_options_for_behavior(
    open_behavior: cli::OpenBehavior,
    location: &SerializedWorkspaceLocation,
    cx: &App,
) -> workspace::OpenOptions {
    let open_behavior = if open_behavior == cli::OpenBehavior::Default {
        open_behavior_for_default_setting(cx)
    } else {
        open_behavior
    };

    // If reuse flag is passed, open a new workspace in an existing window.
    let requesting_window = if open_behavior == cli::OpenBehavior::Reuse {
        workspace::workspace_windows_for_location(location, cx).next()
    } else {
        None
    };
    workspace::OpenOptions {
        workspace_matching: match open_behavior {
            cli::OpenBehavior::AlwaysNew | cli::OpenBehavior::Reuse => {
                workspace::WorkspaceMatching::None
            }
            cli::OpenBehavior::PreferNewWindow => workspace::WorkspaceMatching::MatchSubpaths,
            cli::OpenBehavior::Add => workspace::WorkspaceMatching::MatchSubdirectory,
            _ => workspace::WorkspaceMatching::MatchExact,
        },
        add_dirs_to_sidebar: match open_behavior {
            cli::OpenBehavior::ExistingWindow => true,
            _ => false,
        },
        requesting_window,
        ..Default::default()
    }
}

fn open_behavior_for_default_setting(cx: &App) -> cli::OpenBehavior {
    match workspace::WorkspaceSettings::get_global(cx).cli_default_open_behavior {
        settings::CliDefaultOpenBehavior::ExistingWindow => cli::OpenBehavior::ExistingWindow,
        settings::CliDefaultOpenBehavior::NewWindow => cli::OpenBehavior::PreferNewWindow,
    }
}

async fn open_workspaces(
    paths: Vec<String>,
    diff_paths: Vec<[String; 2]>,
    diff_all: bool,
    open_behavior: cli::OpenBehavior,
    responses: &dyn CliResponseSink,
    wait: bool,
    dev_container: bool,
    app_state: Arc<AppState>,
    env: Option<collections::HashMap<String, String>>,
    cwd: Option<PathBuf>,
    cx: &mut AsyncApp,
) -> Result<()> {
    if paths.is_empty()
        && diff_paths.is_empty()
        && !matches!(open_behavior, cli::OpenBehavior::AlwaysNew)
    {
        return restore_or_create_workspace(app_state, cx).await;
    }

    let grouped_locations: Vec<(SerializedWorkspaceLocation, PathList)> =
        if paths.is_empty() && diff_paths.is_empty() {
            Vec::new()
        } else {
            vec![(
                SerializedWorkspaceLocation::Local,
                PathList::new(&paths.into_iter().map(PathBuf::from).collect::<Vec<_>>()),
            )]
        };

    if grouped_locations.is_empty() {
        // If we have no paths to open, show the welcome screen if this is the first launch
        let kvp = cx.update(|cx| KeyValueStore::global(cx));
        if matches!(kvp.read_kvp(FIRST_OPEN), Ok(None)) {
            cx.update(|cx| show_onboarding_view(app_state, cx).detach());
        }
        // If not the first launch, show an empty window with empty editor
        else {
            cx.update(|cx| {
                let open_options = OpenOptions {
                    env,
                    ..Default::default()
                };
                workspace::open_new(open_options, app_state, cx, |workspace, window, cx| {
                    Editor::new_file(workspace, &Default::default(), window, cx)
                })
                .detach_and_log_err(cx);
            });
        }
        return Ok(());
    }
    // If there are paths to open, open a workspace for each grouping of paths
    let mut errored = false;

    for (location, workspace_paths) in grouped_locations {
        let base_open_options =
            cx.update(|cx| open_options_for_behavior(open_behavior, &location, cx));
        let open_options = workspace::OpenOptions {
            wait,
            env: env.clone(),
            open_in_dev_container: dev_container,
            ..base_open_options
        };

        match location {
            SerializedWorkspaceLocation::Local => {
                let workspace_paths = workspace_paths
                    .paths()
                    .iter()
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect();

                let workspace_failed_to_open = open_local_workspace(
                    workspace_paths,
                    diff_paths.clone(),
                    diff_all,
                    open_options,
                    cwd.clone(),
                    responses,
                    &app_state,
                    cx,
                )
                .await;

                if workspace_failed_to_open {
                    errored = true
                }
            }
            SerializedWorkspaceLocation::Remote(mut connection) => {
                let app_state = app_state.clone();
                if let RemoteConnectionOptions::Ssh(options) = &mut connection {
                    cx.update(|cx| {
                        RemoteSettings::get_global(cx)
                            .fill_connection_options_from_settings(options)
                    });
                }
                cx.spawn(async move |cx| {
                    open_remote_project(
                        connection,
                        workspace_paths.paths().to_vec(),
                        app_state,
                        open_options,
                        cx,
                    )
                    .await
                    .log_err();
                })
                .detach();
            }
        }
    }

    anyhow::ensure!(!errored, "failed to open a workspace");

    Ok(())
}

async fn open_local_workspace(
    mut workspace_paths: Vec<String>,
    diff_paths: Vec<[String; 2]>,
    diff_all: bool,
    open_options: workspace::OpenOptions,
    cwd: Option<PathBuf>,
    responses: &dyn CliResponseSink,
    app_state: &Arc<AppState>,
    cx: &mut AsyncApp,
) -> bool {
    let user_provided_paths = !workspace_paths.is_empty();

    // When only diff paths are provided (no regular paths), add the CLI's
    // working directory so the workspace opens with the right context.
    // Note: must use the CLI process's cwd (forwarded via `cli_cwd`), not
    // `std::env::current_dir()`, since the Zed app process's cwd is typically
    // `/` on macOS bundles or the launch dir of an already-running instance.
    if !user_provided_paths
        && !diff_paths.is_empty()
        && let Some(cwd) = cwd
    {
        // Avoid adding cwd as a root to the focused window with `--add`.
        // Without a focused local window, retain cwd for workspace matching.
        let add_to_active_window = open_options.workspace_matching
            == workspace::WorkspaceMatching::MatchSubdirectory
            && cx.update(|cx| {
                let active_window = cx.active_window();
                workspace::workspace_windows_for_location(&SerializedWorkspaceLocation::Local, cx)
                    .any(|window| Some(window.into()) == active_window)
            });
        if !add_to_active_window {
            workspace_paths.push(cwd.to_string_lossy().to_string());
        }
    }

    let paths_with_position =
        derive_paths_with_position(app_state.fs.as_ref(), workspace_paths).await;

    let (workspace, items) = match open_paths_with_positions(
        &paths_with_position,
        &diff_paths,
        diff_all,
        app_state.clone(),
        open_options.clone(),
        cx,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            let paths = paths_with_position
                .iter()
                .map(|p| p.path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            log::error!("failed to open workspace [{paths}]: {error:#}");
            responses
                .send(CliResponse::Stderr {
                    message: format!("error opening [{paths}]: {error:#}"),
                })
                .log_err();
            return true;
        }
    };

    let mut errored = false;
    let mut item_release_futures = Vec::new();
    let mut subscriptions = Vec::new();
    // If --wait flag is used with no paths, or a directory, then wait until
    // the entire workspace is closed.
    if open_options.wait {
        let mut wait_for_window_close = paths_with_position.is_empty() && diff_paths.is_empty();
        if user_provided_paths {
            for path_with_position in &paths_with_position {
                if app_state.fs.is_dir(&path_with_position.path).await {
                    wait_for_window_close = true;
                    break;
                }
            }
        }

        if wait_for_window_close {
            let (release_tx, release_rx) = oneshot::channel();
            item_release_futures.push(release_rx);
            subscriptions.push(workspace.update(cx, |_, _, cx| {
                cx.on_release(move |_, _| {
                    let _ = release_tx.send(());
                })
            }));
        }
    }

    for item in items {
        match item {
            Some(Ok(item)) => {
                if open_options.wait {
                    let (release_tx, release_rx) = oneshot::channel();
                    item_release_futures.push(release_rx);
                    subscriptions.push(Ok(cx.update(|cx| {
                        item.on_release(
                            cx,
                            Box::new(move |_| {
                                release_tx.send(()).ok();
                            }),
                        )
                    })));
                }
            }
            Some(Err(err)) => {
                log::error!("{err:#}");
                responses
                    .send(CliResponse::Stderr {
                        message: format!("{err:#}"),
                    })
                    .log_err();
                errored = true;
            }
            None => {}
        }
    }

    if open_options.wait {
        let wait = async move {
            let _subscriptions = subscriptions;
            let _ = future::try_join_all(item_release_futures).await;
        }
        .fuse();
        futures::pin_mut!(wait);

        let background = cx.background_executor().clone();
        loop {
            // Repeatedly check if CLI is still open to avoid wasting resources
            // waiting for files or workspaces to close.
            let mut timer = background.timer(Duration::from_secs(1)).fuse();
            futures::select_biased! {
                _ = wait => break,
                _ = timer => {
                    if responses.send(CliResponse::Ping).is_err() {
                        break;
                    }
                }
            }
        }
    }

    errored
}

pub async fn derive_paths_with_position(
    fs: &dyn Fs,
    path_strings: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<PathWithPosition> {
    let path_strings: Vec<_> = path_strings.into_iter().collect();
    let mut result = Vec::with_capacity(path_strings.len());
    for path_str in path_strings {
        let original_path = Path::new(path_str.as_ref());
        let mut parsed = PathWithPosition::parse_str(path_str.as_ref());

        // If the unparsed path string actually points to an existing file or directory, use it
        // instead of parsing out the line/col number. This matters for paths whose final
        // component looks like a position suffix, e.g. a folder named `Test (3)` would
        // otherwise be parsed as `Test ` at row 3.
        // Colon : is not valid in NTFS file names, so skip this logic if colon on windows.
        let has_colon = original_path
            .file_name()
            .and_then(|name| name.to_str())
            .is_none_or(|name| name.contains(':'));

        if (!has_colon || !cfg!(windows))
            && parsed.row.is_some()
            && parsed.path != original_path
            && (fs.is_file(original_path).await || fs.is_dir(original_path).await)
        {
            parsed = PathWithPosition::from_path(original_path.to_path_buf());
        }

        if let Ok(canonicalized) = fs.canonicalize(&parsed.path).await {
            parsed.path = canonicalized;
        }

        result.push(parsed);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zed::{open_listener::open_local_workspace, tests::init_test};
    use cli::CliResponse;
    use editor::Editor;
    use futures::poll;
    use gpui::{
        AnyWindowHandle, AppContext as _, EntityId, FocusHandle, Focusable as _, TestAppContext,
        UpdateGlobal as _,
    };
    use language::LineEnding;
    use remote::SshConnectionOptions;
    use rope::Rope;
    use serde_json::json;
    use session::Session;
    use std::{path::Path, sync::Arc, task::Poll};
    use util::path;
    use workspace::{
        AppState, MultiWorkspace, Panel as _, SplitDirection, SplitMode, ToggleEditorZoom,
        Workspace,
    };

    struct DiscardResponseSink;

    impl CliResponseSink for DiscardResponseSink {
        fn send(&self, _response: CliResponse) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct SyncResponseSender(std::sync::mpsc::Sender<CliResponse>);

    impl CliResponseSink for SyncResponseSender {
        fn send(&self, response: CliResponse) -> anyhow::Result<()> {
            self.0
                .send(response)
                .map_err(|error| anyhow::anyhow!("{error}"))
        }
    }

    fn assert_ssh_parse(
        cx: &mut TestAppContext,
        input: &str,
        expected_url: Option<&str>,
        host: &str,
        username: Option<&str>,
        port: Option<u16>,
        path: &str,
    ) {
        if let Some(expected_url) = expected_url {
            assert_eq!(parse_ssh_url(input).unwrap().as_str(), expected_url);
        }

        let request = cx.update(|cx| {
            let rq = RawOpenRequest {
                urls: vec![input.into()],
                ..Default::default()
            };
            OpenRequest::parse(rq, cx).unwrap()
        });
        assert_eq!(
            request.remote_connection.unwrap(),
            RemoteConnectionOptions::Ssh(SshConnectionOptions {
                host: host.into(),
                username: username.map(str::to_string),
                port,
                ..Default::default()
            })
        );
        assert_eq!(request.open_paths, vec![path]);
    }

    #[gpui::test]
    fn test_parse_ssh_urls(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);
        let cases = [
            ("ssh://me@host:/", None, "host", Some("me"), None, "/"),
            (
                "ssh://me@host:~/code",
                None,
                "host",
                Some("me"),
                None,
                "/~/code",
            ),
            (
                "ssh://me@host:22/tmp",
                None,
                "host",
                Some("me"),
                Some(22),
                "/tmp",
            ),
            (
                "ssh://user@domain.tld@host:22/tmp",
                None,
                "host",
                Some("user@domain.tld"),
                Some(22),
                "/tmp",
            ),
            (
                "ssh://domain\\user@host/dir",
                Some("ssh://domain%5Cuser@host/dir"),
                "host",
                Some("domain\\user"),
                None,
                "/dir",
            ),
            (
                r"ssh://domain\\user@localhost/project",
                Some("ssh://domain%5C%5Cuser@localhost/project"),
                "localhost",
                Some(r"domain\\user"),
                None,
                "/project",
            ),
            (
                "ssh://[2600::]:~/foo",
                Some("ssh://[2600::]/~/foo"),
                "2600::",
                None,
                None,
                "/~/foo",
            ),
            (
                "ssh://me@[2001:db8::1]:~/project",
                Some("ssh://me@[2001:db8::1]/~/project"),
                "2001:db8::1",
                Some("me"),
                None,
                "/~/project",
            ),
            (
                "ssh://me@[::1]:/tmp/file",
                Some("ssh://me@[::1]/tmp/file"),
                "::1",
                Some("me"),
                None,
                "/tmp/file",
            ),
            (
                "ssh://[2001:db8::2]:2222/tmp",
                Some("ssh://[2001:db8::2]:2222/tmp"),
                "2001:db8::2",
                None,
                Some(2222),
                "/tmp",
            ),
        ];

        for (input, expected_url, host, username, port, path) in cases {
            assert_ssh_parse(cx, input, expected_url, host, username, port, path);
        }
    }

    #[gpui::test]
    async fn test_derive_paths_with_position_directory_with_position_like_name(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let fs = app_state.fs.as_fake();

        // A folder whose name ends in `(N)` or `(row,col)` would otherwise be parsed as a
        // path with a row/column suffix (e.g. the MSVC-style `file.c(22)`), truncating the name.
        fs.insert_tree(
            path!("/root"),
            json!({
                "TEST (1)": {},
                "Project (2,3)": {},
                "test 123": {},
            }),
        )
        .await;

        let inputs = vec![
            path!("/root/TEST (1)").to_string(),
            path!("/root/Project (2,3)").to_string(),
            path!("/root/test 123").to_string(),
        ];
        let result = derive_paths_with_position(fs.as_ref(), inputs).await;

        let paths: Vec<_> = result
            .iter()
            .map(|p| (p.path.to_string_lossy().to_string(), p.row, p.column))
            .collect();
        assert_eq!(
            paths,
            vec![
                (path!("/root/TEST (1)").to_string(), None, None),
                (path!("/root/Project (2,3)").to_string(), None, None),
                (path!("/root/test 123").to_string(), None, None),
            ]
        );
    }

    // Test file with colon (`:`) in the name on non-Windows platforms,
    // as it is valid for file names on Unix-like systems.
    #[cfg(not(target_os = "windows"))]
    #[gpui::test]
    async fn test_derive_paths_with_position_colon_in_name_reverts_on_unix(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let fs = app_state.fs.as_fake();

        fs.insert_tree(path!("/root"), json!({ "test.txt:10": "" }))
            .await;

        let result =
            derive_paths_with_position(fs.as_ref(), vec![path!("/root/test.txt:10").to_string()])
                .await;

        let paths: Vec<_> = result
            .iter()
            .map(|p| (p.path.to_string_lossy().to_string(), p.row, p.column))
            .collect();
        assert_eq!(
            paths,
            vec![(path!("/root/test.txt:10").to_string(), None, None)]
        );
    }

    // On Windows `:` is used to delimit NTFS alternate data streams,
    // `notes.txt:10` should be parsed as `notes.txt` at row 10
    #[cfg(target_os = "windows")]
    #[gpui::test]
    async fn test_derive_paths_with_position_colon_in_name_parsed_as_position_on_windows(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let fs = app_state.fs.as_fake();

        fs.insert_tree(path!("/root"), json!({ "test.txt": "" }))
            .await;

        let result =
            derive_paths_with_position(fs.as_ref(), vec![path!("/root/test.txt:10").to_string()])
                .await;

        let paths: Vec<_> = result
            .iter()
            .map(|p| (p.path.to_string_lossy().to_string(), p.row, p.column))
            .collect();
        assert_eq!(
            paths,
            vec![(path!("/root/test.txt").to_string(), Some(10), None)]
        );
    }

    // The path part of `file://` and `zed://file` URLs starts with `/` before the drive letter,
    // `/C:/root/test.txt` should be parsed as `C:/root/test.txt`
    #[cfg(target_os = "windows")]
    #[gpui::test]
    fn test_parse_file_urls_with_drive_letter_on_windows(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        for (input, expected) in [
            ("zed://file/C:/root/test.txt:10", "C:/root/test.txt:10"),
            ("zed://file/C%3A/root/test.txt", "C:/root/test.txt"),
            ("file:///C:/root/test.txt", "C:/root/test.txt"),
        ] {
            let request = cx.update(|cx| {
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec![input.into()],
                        ..Default::default()
                    },
                    cx,
                )
                .unwrap()
            });
            assert_eq!(request.open_paths, vec![expected], "{input}");
        }
    }

    #[gpui::test]
    fn test_parse_ssh_url_preserves_open_behavior(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["ssh://me@host:/".into()],
                    open_behavior: Some(cli::OpenBehavior::AlwaysNew),
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        assert_eq!(request.open_behavior, Some(cli::OpenBehavior::AlwaysNew));
    }

    #[gpui::test]
    fn test_reject_ssh_urls(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        for input in [
            "ssh://me@localhost:code/vibes/mine-bot",
            "ssh://me@localhost:2222:~/project",
            "ssh://2600:::~/foo",
            "ssh://[2600::]:2222:~/foo",
        ] {
            let result = cx.update(|cx| {
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec![input.into()],
                        ..Default::default()
                    },
                    cx,
                )
            });
            assert!(result.is_err(), "{input} should be rejected");
        }
    }

    #[gpui::test]
    fn test_parse_ssh_urls_of_one_connection(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![
                        "ssh://me@host/project".into(),
                        "ssh://me@host/project/README.md".into(),
                    ],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });
        assert_eq!(
            request.remote_connection.unwrap(),
            RemoteConnectionOptions::Ssh(SshConnectionOptions {
                host: "host".into(),
                username: Some("me".into()),
                ..Default::default()
            })
        );
        assert_eq!(request.open_paths, vec!["/project", "/project/README.md"]);
    }

    #[gpui::test]
    fn test_reject_ssh_urls_with_other_paths(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        for (wsl, urls, expected) in [
            (
                None,
                ["file:///tmp/local", "ssh://me@host/project"],
                "cannot open both local and ssh paths",
            ),
            (
                None,
                ["ssh://me@host/project", "ssh://me@other/project"],
                "cannot open multiple different remote connections",
            ),
            (
                None,
                ["ssh://me@host/project", "ssh://you@host/project"],
                "cannot open multiple different remote connections",
            ),
            (
                Some("Ubuntu"),
                ["file:///home/me/project", "ssh://me@host/project"],
                "cannot open multiple different remote connections",
            ),
        ] {
            let error = cx
                .update(|cx| {
                    OpenRequest::parse(
                        RawOpenRequest {
                            urls: urls.iter().map(|url| url.to_string()).collect(),
                            wsl: wsl.map(str::to_string),
                            ..Default::default()
                        },
                        cx,
                    )
                })
                .unwrap_err();
            assert_eq!(error.to_string(), expected, "{urls:?}");
        }
    }

    #[gpui::test]
    fn test_open_options_for_behavior_always_new(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);
        let options = cx.update(|cx| {
            open_options_for_behavior(
                cli::OpenBehavior::AlwaysNew,
                &SerializedWorkspaceLocation::Local,
                cx,
            )
        });
        assert_eq!(
            options.workspace_matching,
            workspace::WorkspaceMatching::None
        );
        assert!(!options.add_dirs_to_sidebar);
        assert!(options.requesting_window.is_none());
    }

    #[gpui::test]
    fn test_open_options_for_request_respects_default_open_behavior(cx: &mut TestAppContext) {
        use gpui::UpdateGlobal as _;

        let _app_state = init_test(cx);

        // A `None` behavior (e.g. a Finder or URL open) consults the UI-level
        // `default_open_behavior` setting rather than falling back to fixed
        // defaults.
        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.default_open_behavior =
                        Some(settings::DefaultOpenBehavior::NewWindow);
                });
            });
        });
        let options =
            cx.update(|cx| open_options_for_request(None, &SerializedWorkspaceLocation::Local, cx));
        assert_eq!(
            options.workspace_matching,
            workspace::WorkspaceMatching::MatchSubpaths
        );
        assert!(!options.add_dirs_to_sidebar);

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.default_open_behavior =
                        Some(settings::DefaultOpenBehavior::ExistingWindow);
                });
            });
        });
        let options =
            cx.update(|cx| open_options_for_request(None, &SerializedWorkspaceLocation::Local, cx));
        assert_eq!(
            options.workspace_matching,
            workspace::WorkspaceMatching::MatchExact
        );
        assert!(options.add_dirs_to_sidebar);
    }

    #[gpui::test]
    fn test_parse_agent_url(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://agent".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::AgentPanel {
                external_source_prompt,
            }) => {
                assert_eq!(external_source_prompt, None);
            }
            _ => panic!("Expected AgentPanel kind"),
        }
    }

    #[gpui::test]
    fn test_parse_skill_install_url(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let content =
            "---\nname: my-skill\ndescription: Does a thing.\n---\n\nDo the thing.\n".to_string();
        let link = agent_skills::encode_skill_share_link(&content);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![link],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::InstallSkill {
                content: parsed_content,
            }) => {
                assert_eq!(parsed_content, content);
            }
            _ => panic!("Expected InstallSkill kind"),
        }
    }

    #[gpui::test]
    fn test_parse_malformed_skill_install_url_errors(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let result = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://skill?data=!!!notbase64".into()],
                    ..Default::default()
                },
                cx,
            )
        });

        assert!(result.is_err());
    }

    fn agent_url_with_prompt(prompt: &str) -> String {
        let mut serializer = url::form_urlencoded::Serializer::new("zed://agent?".to_string());
        serializer.append_pair("prompt", prompt);
        serializer.finish()
    }

    #[gpui::test]
    fn test_parse_agent_url_with_prompt(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);
        let prompt = "Write me a script\nThanks";

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![agent_url_with_prompt(prompt)],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::AgentPanel {
                external_source_prompt,
            }) => {
                assert_eq!(
                    external_source_prompt
                        .as_ref()
                        .map(ExternalSourcePrompt::as_str),
                    Some("Write me a script\nThanks")
                );
            }
            _ => panic!("Expected AgentPanel kind"),
        }
    }

    #[gpui::test]
    fn test_parse_agent_url_with_trailing_slash(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://agent/?prompt=hello".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::AgentPanel {
                external_source_prompt,
            }) => {
                assert_eq!(
                    external_source_prompt
                        .as_ref()
                        .map(ExternalSourcePrompt::as_str),
                    Some("hello")
                );
            }
            _ => panic!("Expected AgentPanel kind"),
        }
    }

    #[gpui::test]
    fn test_parse_focus_app_url(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        for url in ["zed://", "zed://open", "zed://open/"] {
            let request = cx.update(|cx| {
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec![url.into()],
                        ..Default::default()
                    },
                    cx,
                )
                .unwrap()
            });
            assert!(
                matches!(request.kind, Some(OpenRequestKind::FocusApp)),
                "expected FocusApp for {url}, got {:?}",
                request.kind
            );
            assert!(
                request.is_focus_app_only(),
                "expected is_focus_app_only for {url}"
            );
        }
    }

    #[gpui::test]
    fn test_parse_agent_url_with_empty_prompt(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![agent_url_with_prompt("")],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::AgentPanel {
                external_source_prompt,
            }) => {
                assert_eq!(external_source_prompt, None);
            }
            _ => panic!("Expected AgentPanel kind"),
        }
    }

    #[gpui::test]
    fn test_parse_git_commit_url(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        // Test basic git commit URL
        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://git/commit/abc123?repo=path/to/repo".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind.unwrap() {
            OpenRequestKind::GitCommit { sha } => {
                assert_eq!(sha, "abc123");
            }
            _ => panic!("expected GitCommit variant"),
        }
        // Verify path was added to open_paths for workspace routing
        assert_eq!(request.open_paths, vec!["path/to/repo"]);

        // Test with URL encoded path
        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://git/commit/def456?repo=path%20with%20spaces".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind.unwrap() {
            OpenRequestKind::GitCommit { sha } => {
                assert_eq!(sha, "def456");
            }
            _ => panic!("expected GitCommit variant"),
        }
        assert_eq!(request.open_paths, vec!["path with spaces"]);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://git/commit/HEAD~1?repo=path/to/repo".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind.unwrap() {
            OpenRequestKind::GitCommit { sha } => {
                assert_eq!(sha, "HEAD~1");
            }
            _ => panic!("expected GitCommit variant"),
        }

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://git/commit/topic%231?repo=path/to/repo".into()],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind.unwrap() {
            OpenRequestKind::GitCommit { sha } => {
                assert_eq!(sha, "topic#1");
            }
            _ => panic!("expected GitCommit variant"),
        }

        // Test with empty path
        cx.update(|cx| {
            assert!(
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec!["zed://git/commit/abc123?repo=".into()],
                        ..Default::default()
                    },
                    cx,
                )
                .unwrap_err()
                .to_string()
                .contains("missing repo")
            );
        });

        cx.update(|cx| {
            assert!(
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec![
                            "zed://git/commit/--output=/tmp/victim.txt?repo=path/to/repo".into()
                        ],
                        ..Default::default()
                    },
                    cx,
                )
                .unwrap_err()
                .to_string()
                .contains("revision cannot start with '-'")
            );
        });

        cx.update(|cx| {
            assert!(
                OpenRequest::parse(
                    RawOpenRequest {
                        urls: vec![
                            "zed://git/commit/%2D-output=/tmp/victim.txt?repo=path/to/repo".into()
                        ],
                        ..Default::default()
                    },
                    cx,
                )
                .unwrap_err()
                .to_string()
                .contains("revision cannot start with '-'")
            );
        });

        // Test error case: missing SHA
        let result = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec!["zed://git/commit/abc123?foo=bar".into()],
                    ..Default::default()
                },
                cx,
            )
        });
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing repo query parameter")
        );
    }

    #[gpui::test]
    async fn test_open_workspace_with_directory(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "dir1": {
                        "file1.txt": "content1",
                        "file2.txt": "content2",
                    },
                }),
            )
            .await;

        assert_eq!(cx.windows().len(), 0);

        // First open the workspace directory
        open_workspace_file(path!("/root/dir1"), <_>::default(), app_state.clone(), cx).await;

        assert_eq!(cx.windows().len(), 1);
        let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    assert!(workspace.active_item_as::<Editor>(cx).is_none())
                });
            })
            .unwrap();

        // Now open a file inside that workspace
        open_workspace_file(
            path!("/root/dir1/file1.txt"),
            <_>::default(),
            app_state.clone(),
            cx,
        )
        .await;

        assert_eq!(cx.windows().len(), 1);
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    assert!(workspace.active_item_as::<Editor>(cx).is_some());
                });
            })
            .unwrap();

        // Opening a file inside the existing worktree with -n creates a new window.
        open_workspace_file(
            path!("/root/dir1/file1.txt"),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            app_state.clone(),
            cx,
        )
        .await;

        assert_eq!(cx.windows().len(), 2);
    }

    #[gpui::test]
    async fn test_wait_with_directory_waits_for_window_close(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({
                    "dir1": {
                        "file1.txt": "content1",
                    },
                }),
            )
            .await;

        let response_sink = DiscardResponseSink;
        let workspace_paths = vec![path!("/root/dir1").to_owned()];

        let (done_tx, mut done_rx) = futures::channel::oneshot::channel();
        cx.spawn({
            let app_state = app_state.clone();
            move |mut cx| async move {
                let errored = open_local_workspace(
                    workspace_paths,
                    vec![],
                    false,
                    workspace::OpenOptions {
                        wait: true,
                        ..Default::default()
                    },
                    None,
                    &response_sink,
                    &app_state,
                    &mut cx,
                )
                .await;
                let _ = done_tx.send(errored);
            }
        })
        .detach();

        cx.background_executor.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        assert!(matches!(poll!(&mut done_rx), Poll::Pending));

        let window = cx.windows()[0];
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap();
        cx.background_executor.run_until_parked();

        let errored = done_rx.await.unwrap();
        assert!(!errored);
    }

    #[gpui::test]
    async fn test_open_workspace_with_nonexistent_files(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({}))
            .await;

        assert_eq!(cx.windows().len(), 0);

        // Test case 1: Open a single file that does not exist yet
        open_workspace_file(
            path!("/root/file5.txt"),
            <_>::default(),
            app_state.clone(),
            cx,
        )
        .await;

        assert_eq!(cx.windows().len(), 1);
        let multi_workspace_1 = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        multi_workspace_1
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    assert!(workspace.active_item_as::<Editor>(cx).is_some())
                });
            })
            .unwrap();

        // Test case 2: Open a single file that does not exist yet,
        // but tell Zed to add it to the current workspace
        open_workspace_file(
            path!("/root/file6.txt"),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory,
                ..Default::default()
            },
            app_state.clone(),
            cx,
        )
        .await;

        assert_eq!(cx.windows().len(), 1);
        multi_workspace_1
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let items = workspace.items(cx).collect::<Vec<_>>();
                    assert_eq!(items.len(), 2, "Workspace should have two items");
                });
            })
            .unwrap();

        // Test case 3: Open a single file that does not exist yet,
        // but tell Zed to NOT add it to the current workspace
        open_workspace_file(
            path!("/root/file7.txt"),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            app_state.clone(),
            cx,
        )
        .await;

        assert_eq!(cx.windows().len(), 2);
        let multi_workspace_2 = cx.windows()[1].downcast::<MultiWorkspace>().unwrap();
        multi_workspace_2
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    let items = workspace.items(cx).collect::<Vec<_>>();
                    assert_eq!(items.len(), 1, "Workspace should have two items");
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_add_prefers_focused_window_and_active_workspace(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "project": {}, "other": {} }))
            .await;

        for _ in 0..2 {
            open_workspace_file(
                path!("/root/project"),
                workspace::OpenOptions {
                    workspace_matching: workspace::WorkspaceMatching::None,
                    ..Default::default()
                },
                app_state.clone(),
                cx,
            )
            .await;
        }

        let open_options = workspace::OpenOptions {
            workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory,
            ..Default::default()
        };
        assert_eq!(cx.windows().len(), 2);
        for window in cx.windows() {
            let window = window
                .downcast::<MultiWorkspace>()
                .expect("workspace window");
            let workspaces = window
                .update(cx, |multi_workspace, window, cx| {
                    let original = multi_workspace.workspace().clone();
                    multi_workspace.retain_active_workspace(cx);
                    let project = original.read(cx).project().clone();
                    let added =
                        cx.new(|cx| Workspace::new(None, project, app_state.clone(), window, cx));
                    [added, original]
                })
                .expect("window exists");

            for workspace in workspaces {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        multi_workspace.activate(workspace.clone(), None, window, cx);
                        window.activate_window();
                    })
                    .expect("window exists");

                for paths in [
                    vec![PathBuf::from(path!("/root/project"))],
                    vec![PathBuf::from(path!("/root/other"))],
                    vec![],
                ] {
                    let target = workspace::find_existing_workspace(
                        &paths,
                        &open_options,
                        &project::ProjectHost::Local,
                        &mut cx.to_async(),
                    )
                    .expect("existing local workspace");
                    assert_eq!(target.window, window);
                    assert_eq!(target.workspace, workspace);
                    assert!(matches!(target.visible, workspace::OpenVisible::All));
                }
            }
        }
    }

    #[gpui::test]
    async fn test_add_diff_does_not_add_cwd_to_focused_workspace(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/root"),
                json!({ "project": {}, "cwd": { "before": "old", "after": "new" } }),
            )
            .await;
        open_workspace_file(
            path!("/root/project"),
            Default::default(),
            app_state.clone(),
            cx,
        )
        .await;
        let window = cx
            .windows()
            .pop()
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .expect("workspace window");
        window
            .update(cx, |_, window, _| window.activate_window())
            .expect("window exists");

        let errored = open_local_workspace(
            vec![],
            vec![[
                path!("/root/cwd/before").into(),
                path!("/root/cwd/after").into(),
            ]],
            false,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory,
                ..Default::default()
            },
            Some(PathBuf::from(path!("/root/cwd"))),
            &DiscardResponseSink,
            &app_state,
            &mut cx.to_async(),
        )
        .await;

        assert!(!errored);
        assert_eq!(cx.windows().len(), 1);
        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().read(cx);
                assert_eq!(workspace.items(cx).count(), 1);
                let roots = workspace
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                    .collect::<Vec<_>>();
                assert_eq!(roots, vec![PathBuf::from(path!("/root/project"))]);
            })
            .expect("window exists");
    }

    async fn open_workspace_file(
        path: &str,
        open_options: workspace::OpenOptions,
        app_state: Arc<AppState>,
        cx: &TestAppContext,
    ) {
        let response_sink = DiscardResponseSink;

        let workspace_paths = vec![path.to_owned()];

        let errored = cx
            .spawn(|mut cx| async move {
                open_local_workspace(
                    workspace_paths,
                    vec![],
                    false,
                    open_options,
                    None,
                    &response_sink,
                    &app_state,
                    &mut cx,
                )
                .await
            })
            .await;

        assert!(!errored);
    }

    #[gpui::test]
    async fn test_reuse_flag_functionality(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        let root_dir = if cfg!(windows) { "C:\\root" } else { "/root" };
        let file1_path = if cfg!(windows) {
            "C:\\root\\file1.txt"
        } else {
            "/root/file1.txt"
        };
        let file2_path = if cfg!(windows) {
            "C:\\root\\file2.txt"
        } else {
            "/root/file2.txt"
        };

        app_state.fs.create_dir(Path::new(root_dir)).await.unwrap();
        app_state
            .fs
            .create_file(Path::new(file1_path), Default::default())
            .await
            .unwrap();
        app_state
            .fs
            .save(
                Path::new(file1_path),
                &Rope::from("content1"),
                LineEnding::Unix,
            )
            .await
            .unwrap();
        app_state
            .fs
            .create_file(Path::new(file2_path), Default::default())
            .await
            .unwrap();
        app_state
            .fs
            .save(
                Path::new(file2_path),
                &Rope::from("content2"),
                LineEnding::Unix,
            )
            .await
            .unwrap();

        // First, open a workspace normally
        let response_sink = DiscardResponseSink;
        let workspace_paths = vec![file1_path.to_string()];

        let _errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    open_local_workspace(
                        workspace_paths,
                        vec![],
                        false,
                        workspace::OpenOptions::default(),
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        // Now test the reuse functionality - should replace the existing workspace
        let workspace_paths_reuse = vec![file1_path.to_string()];
        let paths: Vec<_> = workspace_paths_reuse.iter().map(PathBuf::from).collect();
        let window_to_replace = workspace::find_existing_workspace(
            &paths,
            &workspace::OpenOptions::default(),
            &project::ProjectHost::Local,
            &mut cx.to_async(),
        )
        .unwrap()
        .window;

        let errored_reuse = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        workspace_paths_reuse,
                        vec![],
                        false,
                        workspace::OpenOptions {
                            requesting_window: Some(window_to_replace),
                            ..Default::default()
                        },
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        assert!(!errored_reuse);
    }

    #[gpui::test]
    fn test_parse_git_clone_url(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![
                        "zed://git/clone/?repo=https://github.com/zed-industries/zed.git".into(),
                    ],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::GitClone { repo_url }) => {
                assert_eq!(repo_url, "https://github.com/zed-industries/zed.git");
            }
            _ => panic!("Expected GitClone kind"),
        }
    }

    #[gpui::test]
    fn test_parse_git_clone_url_without_slash(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![
                        "zed://git/clone?repo=https://github.com/zed-industries/zed.git".into(),
                    ],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::GitClone { repo_url }) => {
                assert_eq!(repo_url, "https://github.com/zed-industries/zed.git");
            }
            _ => panic!("Expected GitClone kind"),
        }
    }

    #[gpui::test]
    fn test_parse_git_clone_url_with_encoding(cx: &mut TestAppContext) {
        let _app_state = init_test(cx);

        let request = cx.update(|cx| {
            OpenRequest::parse(
                RawOpenRequest {
                    urls: vec![
                        "zed://git/clone/?repo=https%3A%2F%2Fgithub.com%2Fzed-industries%2Fzed.git"
                            .into(),
                    ],
                    ..Default::default()
                },
                cx,
            )
            .unwrap()
        });

        match request.kind {
            Some(OpenRequestKind::GitClone { repo_url }) => {
                assert_eq!(repo_url, "https://github.com/zed-industries/zed.git");
            }
            _ => panic!("Expected GitClone kind"),
        }
    }

    #[gpui::test]
    async fn test_add_flag_prefers_focused_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        let root_dir = if cfg!(windows) { "C:\\root" } else { "/root" };
        let file1_path = if cfg!(windows) {
            "C:\\root\\file1.txt"
        } else {
            "/root/file1.txt"
        };
        let file2_path = if cfg!(windows) {
            "C:\\root\\file2.txt"
        } else {
            "/root/file2.txt"
        };

        app_state.fs.create_dir(Path::new(root_dir)).await.unwrap();
        app_state
            .fs
            .create_file(Path::new(file1_path), Default::default())
            .await
            .unwrap();
        app_state
            .fs
            .save(
                Path::new(file1_path),
                &Rope::from("content1"),
                LineEnding::Unix,
            )
            .await
            .unwrap();
        app_state
            .fs
            .create_file(Path::new(file2_path), Default::default())
            .await
            .unwrap();
        app_state
            .fs
            .save(
                Path::new(file2_path),
                &Rope::from("content2"),
                LineEnding::Unix,
            )
            .await
            .unwrap();

        // Open first workspace
        let workspace_paths_1 = vec![file1_path.to_string()];
        let _errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        workspace_paths_1,
                        Vec::new(),
                        false,
                        workspace::OpenOptions::default(),
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        assert_eq!(cx.windows().len(), 1);
        let multi_workspace_1 = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();

        // Open second workspace in a new window
        let workspace_paths_2 = vec![file2_path.to_string()];
        let _errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        workspace_paths_2,
                        Vec::new(),
                        false,
                        workspace::OpenOptions {
                            workspace_matching: workspace::WorkspaceMatching::None, // Force new window
                            ..Default::default()
                        },
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        assert_eq!(cx.windows().len(), 2);
        let multi_workspace_2 = cx.windows()[1].downcast::<MultiWorkspace>().unwrap();

        // Focus window2
        multi_workspace_2
            .update(cx, |_, window, _| {
                window.activate_window();
            })
            .unwrap();

        // Now use --add flag (open_behavior = OpenBehavior::Add) to add a new file
        // It should open in the focused window (window2), not an arbitrary window
        let new_file_path = if cfg!(windows) {
            "C:\\root\\new_file.txt"
        } else {
            "/root/new_file.txt"
        };
        app_state
            .fs
            .create_file(Path::new(new_file_path), Default::default())
            .await
            .unwrap();

        let workspace_paths_add = vec![new_file_path.to_string()];
        let _errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        workspace_paths_add,
                        Vec::new(),
                        false,
                        workspace::OpenOptions {
                            workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory, // --add flag
                            ..Default::default()
                        },
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        // Should still have 2 windows (file added to existing focused window)
        assert_eq!(cx.windows().len(), 2);

        // Verify the file was added to window2 (the focused one)
        multi_workspace_2
            .update(cx, |workspace, _, cx| {
                let items = workspace.workspace().read(cx).items(cx).collect::<Vec<_>>();
                // Should have 2 items now (file2.txt and new_file.txt)
                assert_eq!(items.len(), 2, "Focused window should have 2 items");
            })
            .unwrap();

        // Verify window1 still has only 1 item
        multi_workspace_1
            .update(cx, |workspace, _, cx| {
                let items = workspace.workspace().read(cx).items(cx).collect::<Vec<_>>();
                assert_eq!(items.len(), 1, "Other window should still have 1 item");
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_dev_container_flag_opens_modal(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(|cx| recent_projects::init(cx));

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    ".devcontainer": {
                        "devcontainer.json": "{}"
                    },
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }),
            )
            .await;

        let errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        vec![path!("/project").to_owned()],
                        vec![],
                        false,
                        workspace::OpenOptions {
                            open_in_dev_container: true,
                            ..Default::default()
                        },
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        assert!(!errored);
        cx.run_until_parked();

        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                let flag = multi_workspace.workspace().read(cx).open_in_dev_container();
                assert!(
                    !flag,
                    "open_in_dev_container flag should be consumed by suggest_on_worktree_updated"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_dev_container_flag_cleared_without_config(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        cx.update(|cx| recent_projects::init(cx));

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                }),
            )
            .await;

        let errored = cx
            .spawn({
                let app_state = app_state.clone();
                |mut cx| async move {
                    let response_sink = DiscardResponseSink;
                    open_local_workspace(
                        vec![path!("/project").to_owned()],
                        vec![],
                        false,
                        workspace::OpenOptions {
                            open_in_dev_container: true,
                            ..Default::default()
                        },
                        None,
                        &response_sink,
                        &app_state,
                        &mut cx,
                    )
                    .await
                }
            })
            .await;

        assert!(!errored);

        // Let any pending worktree scan events and updates settle.
        cx.run_until_parked();

        // With no .devcontainer config, the flag should be cleared once the
        // worktree scan completes, rather than persisting on the workspace.
        let multi_workspace = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        multi_workspace
            .update(cx, |multi_workspace, _, cx| {
                let flag = multi_workspace
                    .workspace()
                    .read(cx)
                    .open_in_dev_container();
                assert!(
                    !flag,
                    "open_in_dev_container flag should be cleared when no devcontainer config exists"
                );
            })
            .unwrap();
    }

    fn make_cli_open_request(paths: Vec<String>, open_behavior: cli::OpenBehavior) -> CliRequest {
        CliRequest::Open {
            paths,
            urls: vec![],
            diff_paths: vec![],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: None,
        }
    }

    fn make_cli_url_open_request(
        urls: Vec<String>,
        open_behavior: cli::OpenBehavior,
    ) -> CliRequest {
        CliRequest::Open {
            paths: vec![],
            urls,
            diff_paths: vec![],
            diff_all: false,
            wsl: None,
            wait: false,
            open_behavior,
            env: None,
            user_data_dir: None,
            dev_container: false,
            cwd: None,
        }
    }

    /// Runs the real [`cli::run_cli_response_loop`] on an OS thread against
    /// the Zed-side `handle_cli_connection` on the GPUI foreground executor,
    /// using `allow_parking` so the test scheduler tolerates cross-thread
    /// wakeups.
    ///
    /// Returns `(exit_status, prompt_was_shown)`.
    fn run_cli_with_zed_handler(
        cx: &mut TestAppContext,
        app_state: Arc<AppState>,
        open_request: CliRequest,
        prompt_response: Option<cli::CliBehaviorSetting>,
    ) -> (i32, bool) {
        cx.executor().allow_parking();

        let (request_tx, request_rx) = mpsc::unbounded::<CliRequest>();
        let (response_tx, response_rx) = std::sync::mpsc::channel::<CliResponse>();
        let response_sink: Box<dyn CliResponseSink> = Box::new(SyncResponseSender(response_tx));

        cx.spawn(|mut cx| async move {
            handle_cli_connection((request_rx, response_sink), app_state, &mut cx).await;
        })
        .detach();

        let prompt_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let prompt_called_for_thread = prompt_called.clone();

        let cli_thread = std::thread::spawn(move || -> anyhow::Result<i32> {
            request_tx
                .unbounded_send(open_request)
                .map_err(|error| anyhow::anyhow!("{error}"))?;

            while let Ok(response) = response_rx.recv() {
                match response {
                    CliResponse::Ping => {}
                    CliResponse::Stdout { .. } | CliResponse::Stderr { .. } => {}
                    CliResponse::Exit { status } => return Ok(status),
                    CliResponse::PromptOpenBehavior => {
                        prompt_called_for_thread.store(true, std::sync::atomic::Ordering::SeqCst);
                        let behavior =
                            prompt_response.unwrap_or(cli::CliBehaviorSetting::ExistingWindow);
                        request_tx
                            .unbounded_send(CliRequest::SetOpenBehavior { behavior })
                            .map_err(|error| anyhow::anyhow!("{error}"))?;
                    }
                }
            }

            anyhow::bail!("CLI response channel closed without Exit")
        });

        while !cli_thread.is_finished() {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let exit_status = cli_thread.join().unwrap().expect("CLI loop failed");
        let prompt_shown = prompt_called.load(std::sync::atomic::Ordering::SeqCst);

        // Flush any remaining async work (e.g. settings file writes).
        cx.run_until_parked();

        (exit_status, prompt_shown)
    }

    #[gpui::test]
    async fn test_e2e_no_flags_no_windows_no_prompt(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        assert_eq!(cx.windows().len(), 0);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project/file.txt").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when no windows exist"
        );
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    async fn test_e2e_prompt_user_picks_existing_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_a"), json!({ "file.txt": "content" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_b"), json!({ "file.txt": "content" }))
            .await;

        // Create an existing window so the prompt triggers
        open_workspace_file(
            path!("/project_a"),
            Default::default(),
            app_state.clone(),
            cx,
        )
        .await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state.clone(),
            make_cli_open_request(
                vec![path!("/project_b").to_string()],
                cli::OpenBehavior::Default,
            ),
            Some(cli::CliBehaviorSetting::ExistingWindow),
        );

        assert_eq!(status, 0);
        assert!(prompt_shown, "prompt should be shown");
        assert_eq!(cx.windows().len(), 1);

        let settings_text = app_state
            .fs
            .load(paths::settings_file())
            .await
            .unwrap_or_default();
        assert!(
            settings_text.contains("existing_window"),
            "settings should contain 'existing_window', got: {settings_text}"
        );
    }

    #[gpui::test]
    async fn test_e2e_prompt_user_picks_new_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_a"), json!({ "file.txt": "content" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_b"), json!({ "file.txt": "content" }))
            .await;

        // Create an existing window with project_a
        open_workspace_file(
            path!("/project_a"),
            Default::default(),
            app_state.clone(),
            cx,
        )
        .await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state.clone(),
            make_cli_open_request(
                vec![path!("/project_b").to_string()],
                cli::OpenBehavior::Default,
            ),
            Some(cli::CliBehaviorSetting::NewWindow),
        );

        assert_eq!(status, 0);
        assert!(prompt_shown, "prompt should be shown");
        assert_eq!(cx.windows().len(), 2);

        let settings_text = app_state
            .fs
            .load(paths::settings_file())
            .await
            .unwrap_or_default();
        assert!(
            settings_text.contains("new_window"),
            "settings should contain 'new_window', got: {settings_text}"
        );
    }

    #[gpui::test]
    async fn test_e2e_setting_already_configured_no_prompt(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        // Pre-configure the setting in settings.json
        app_state
            .fs
            .as_fake()
            .insert_tree(
                paths::config_dir(),
                json!({
                    "settings.json": r#"{"cli_default_open_behavior": "existing_window"}"#
                }),
            )
            .await;

        // Create an existing window
        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project/file.txt").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when setting already configured"
        );
    }

    #[gpui::test]
    async fn test_e2e_new_window_setting_restores_workspace_when_no_paths(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });

        let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());

        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        let serialization_tasks = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.flush_all_serialization(window, cx)
            })
            .unwrap();
        futures::future::join_all(serialization_tasks).await;

        multi_workspace
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 0);

        cx.update(|cx| {
            app_state.session.update(cx, |app_session, _cx| {
                app_session.replace_session_for_test(Session::test_with_old_session(session_id));
            });
        });

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(Vec::new(), cli::OpenBehavior::Default),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when no windows exist"
        );
        assert_eq!(cx.windows().len(), 1);

        let restored_window = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
        restored_window
            .read_with(cx, |multi_workspace, cx| {
                let root_paths = multi_workspace.workspace().read(cx).root_paths(cx);
                assert!(
                    root_paths
                        .iter()
                        .any(|path| path.as_ref() == Path::new(path!("/project"))),
                    "expected CLI launch with no paths to restore /project, got {root_paths:?}"
                );
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_e2e_new_window_setting_opens_project_root_in_new_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        app_state
            .fs
            .as_fake()
            .insert_tree(
                paths::config_dir(),
                json!({
                    "settings.json": r#"{"cli_default_open_behavior": "new_window"}"#
                }),
            )
            .await;

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });

        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when setting already configured"
        );
        assert_eq!(cx.windows().len(), 2);
    }

    #[gpui::test]
    async fn test_e2e_new_window_setting_focuses_existing_window_for_subpaths(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    "file.txt": "content",
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                }),
            )
            .await;

        app_state
            .fs
            .as_fake()
            .insert_tree(
                paths::config_dir(),
                json!({
                    "settings.json": r#"{"cli_default_open_behavior": "new_window"}"#
                }),
            )
            .await;

        cx.update(|cx| {
            settings::SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.cli_default_open_behavior =
                        Some(settings::CliDefaultOpenBehavior::NewWindow);
                });
            });
        });

        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state.clone(),
            make_cli_open_request(
                vec![path!("/project/src").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when setting already configured"
        );
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project/file.txt").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when setting already configured"
        );
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    async fn test_e2e_explicit_existing_flag_no_prompt(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        // Create an existing window
        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project/file.txt").to_string()],
                cli::OpenBehavior::ExistingWindow, // -e flag: force existing window
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(!prompt_shown, "no prompt should be shown with -e flag");
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui::test]
    async fn test_e2e_explicit_new_flag_no_prompt(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_a"), json!({ "file.txt": "content" }))
            .await;
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project_b"), json!({ "file.txt": "content" }))
            .await;

        // Create an existing window
        open_workspace_file(
            path!("/project_a"),
            Default::default(),
            app_state.clone(),
            cx,
        )
        .await;
        assert_eq!(cx.windows().len(), 1);

        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project_b/file.txt").to_string()],
                cli::OpenBehavior::AlwaysNew, // -n flag: force new window
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(!prompt_shown, "no prompt should be shown with -n flag");
        assert_eq!(cx.windows().len(), 2);
    }

    #[gpui::test]
    async fn test_e2e_explicit_new_flag_with_file_url_opens_new_window(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/project"), json!({ "file.txt": "content" }))
            .await;

        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        let file_url = format!(
            "file://{}",
            urlencoding::encode(path!("/project/file.txt")).into_owned()
        );
        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_url_open_request(vec![file_url], cli::OpenBehavior::AlwaysNew),
            None,
        );

        assert_eq!(status, 0);
        assert!(!prompt_shown, "no prompt should be shown with -n flag");
        assert_eq!(cx.windows().len(), 2);
    }

    #[gpui::test]
    async fn test_e2e_paths_in_existing_workspace_no_prompt(cx: &mut TestAppContext) {
        let app_state = init_test(cx);

        app_state
            .fs
            .as_fake()
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    }
                }),
            )
            .await;

        // Open the project directory as a workspace
        open_workspace_file(path!("/project"), Default::default(), app_state.clone(), cx).await;
        assert_eq!(cx.windows().len(), 1);

        // Opening a file inside the already-open workspace should not prompt
        let (status, prompt_shown) = run_cli_with_zed_handler(
            cx,
            app_state,
            make_cli_open_request(
                vec![path!("/project/src/main.rs").to_string()],
                cli::OpenBehavior::Default,
            ),
            None,
        );

        assert_eq!(status, 0);
        assert!(
            !prompt_shown,
            "no prompt should be shown when paths are in an existing workspace"
        );
        // File opened in existing window
        assert_eq!(cx.windows().len(), 1);
    }

    struct TerminalFixture {
        window: WindowHandle<MultiWorkspace>,
        workspace: Entity<Workspace>,
        panel: Entity<TerminalPanel>,
        panes: Vec<Entity<Pane>>,
        _directory: util::test::TempTree,
    }

    /// Opens a new window whose terminal panel is split in two panes: the first holds two shell
    /// terminals, the second holds one and is the panel's active pane.
    async fn open_window_with_split_terminal_panel(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> TerminalFixture {
        let directory = util::test::TempTree::new(json!({}));
        let directory_path = directory.path().to_path_buf();
        // The shells start in the real directory, while opening the workspace reads the fake
        // file system, so the path has to exist in both.
        app_state
            .fs
            .as_fake()
            .insert_tree(&directory_path, json!({}))
            .await;

        let windows_before = cx.windows();
        open_workspace_file(
            directory_path
                .to_str()
                .expect("the temporary directory path is UTF-8"),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            app_state.clone(),
            cx,
        )
        .await;
        let window = cx
            .windows()
            .into_iter()
            .find(|window| !windows_before.contains(window))
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .expect("a new workspace window opens");
        let workspace = window
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("the new window is open");

        let panel = run_until(cx, "the terminal panel is loaded", |cx| {
            workspace.read_with(cx, |workspace, cx| workspace.panel::<TerminalPanel>(cx))
        })
        .await;

        let open_terminal = workspace::OpenTerminal {
            working_directory: directory_path.clone(),
            local: false,
        };
        for terminal_count in 1..=2 {
            window
                .update(cx, |_, window, cx| {
                    workspace.update(cx, |workspace, cx| {
                        TerminalPanel::open_terminal(workspace, &open_terminal, window, cx)
                    })
                })
                .expect("the new window is open");
            run_until(cx, "the terminal is added to the panel", |cx| {
                panel.read_with(cx, |panel, cx| {
                    let first_pane = panel.panes().into_iter().next()?;
                    (first_pane.read(cx).items_len() == terminal_count).then_some(())
                })
            })
            .await;
        }

        let first_pane = panel.read_with(cx, |panel, _| {
            panel
                .panes()
                .into_iter()
                .next()
                .cloned()
                .expect("the terminal panel has a pane")
        });
        window
            .update(cx, |_, window, cx| {
                first_pane.update(cx, |pane, cx| {
                    pane.split(SplitDirection::Right, SplitMode::ClonePane, window, cx)
                })
            })
            .expect("the new window is open");

        let panes = run_until(cx, "the terminal panel is split", |cx| {
            panel.read_with(cx, |panel, cx| {
                let panes: Vec<Entity<Pane>> = panel.panes().into_iter().cloned().collect();
                let [first_pane, second_pane] = panes.as_slice() else {
                    return None;
                };
                if first_pane.read(cx).items_len() != 2
                    || second_pane.read(cx).items_len() != 1
                    || panel.pane().as_ref() != Some(second_pane)
                {
                    return None;
                }
                let mut shell_pids = Vec::new();
                for pane in &panes {
                    for item in pane.read(cx).items() {
                        let terminal_view = item.downcast::<TerminalView>()?;
                        let terminal = terminal_view.read(cx).terminal().read(cx);
                        shell_pids.push(terminal.pid_getter()?.fallback_pid().as_u32());
                    }
                }
                let terminal_count = shell_pids.len();
                shell_pids.retain(|pid| *pid != 0);
                shell_pids.sort_unstable();
                shell_pids.dedup();
                (shell_pids.len() == terminal_count).then_some(panes)
            })
        })
        .await;

        TerminalFixture {
            window,
            workspace,
            panel,
            panes,
            _directory: directory,
        }
    }

    /// Runs the app until `condition` returns a value. Shells start and report their pids
    /// outside the test scheduler, so each round waits on a GPUI timer to let real time pass.
    async fn run_until<T>(
        cx: &mut TestAppContext,
        description: &str,
        mut condition: impl FnMut(&mut TestAppContext) -> Option<T>,
    ) -> T {
        for _ in 0..1000 {
            cx.run_until_parked();
            if let Some(value) = condition(cx) {
                return value;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        panic!("timed out waiting until {description}");
    }

    fn terminal_view_at(pane: &Entity<Pane>, index: usize, cx: &App) -> Entity<TerminalView> {
        pane.read(cx)
            .item_for_index(index)
            .and_then(|item| item.downcast::<TerminalView>())
            .expect("the tab is a terminal")
    }

    fn shell_pid(terminal_view: &Entity<TerminalView>, cx: &App) -> u32 {
        terminal_view
            .read(cx)
            .terminal()
            .read(cx)
            .pid_getter()
            .map(|pid_getter| pid_getter.fallback_pid().as_u32())
            .expect("the terminal runs a shell")
    }

    fn terminal_dock_is_open(workspace: &Workspace, cx: &App) -> bool {
        workspace.all_docks().into_iter().any(|dock| {
            let dock = dock.read(cx);
            dock.panel::<TerminalPanel>().is_some() && dock.is_open()
        })
    }

    /// Sends `zed --focus-terminal <pid>` through the Zed-side CLI handler, as
    /// [`run_cli_with_zed_handler`] does, and returns every response up to and including `Exit`.
    fn run_focus_terminal(
        app_state: Arc<AppState>,
        pid: u32,
        cx: &mut TestAppContext,
    ) -> Vec<CliResponse> {
        let (request_sender, request_receiver) = mpsc::unbounded::<CliRequest>();
        let (response_sender, response_receiver) = std::sync::mpsc::channel::<CliResponse>();
        let response_sink: Box<dyn CliResponseSink> = Box::new(SyncResponseSender(response_sender));

        cx.spawn(|mut cx| async move {
            handle_cli_connection((request_receiver, response_sink), app_state, &mut cx).await;
        })
        .detach();

        let cli_thread = std::thread::spawn(move || -> anyhow::Result<Vec<CliResponse>> {
            request_sender
                .unbounded_send(CliRequest::FocusTerminal { pid })
                .map_err(|error| anyhow::anyhow!("{error}"))?;

            let mut responses = Vec::new();
            while let Ok(response) = response_receiver.recv() {
                let is_exit = matches!(response, CliResponse::Exit { .. });
                responses.push(response);
                if is_exit {
                    return Ok(responses);
                }
            }
            anyhow::bail!("CLI response channel closed without Exit, after {responses:?}")
        });

        while !cli_thread.is_finished() {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }

        cli_thread
            .join()
            .expect("the CLI thread does not panic")
            .expect("the CLI loop receives Exit")
    }

    #[gpui::test]
    async fn test_focus_terminal_focuses_tab_in_inactive_panel_pane(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;
        let [first_pane, second_pane] = fixture.panes.as_slice() else {
            panic!("the fixture has two terminal panes");
        };

        fixture
            .window
            .update(cx, |_, window, cx| {
                first_pane.update(cx, |pane, cx| {
                    pane.activate_item(0, false, false, window, cx)
                });
                fixture.workspace.update(cx, |workspace, cx| {
                    workspace.close_panel::<TerminalPanel>(window, cx);
                    let center_focus_handle = workspace.active_pane().focus_handle(cx);
                    window.focus(&center_focus_handle, cx);
                });
            })
            .expect("the window is open");
        cx.run_until_parked();

        let target_view = cx.update(|cx| terminal_view_at(first_pane, 1, cx));
        let target_pid = cx.update(|cx| shell_pid(&target_view, cx));
        fixture
            .window
            .update(cx, |_, window, cx| {
                let workspace = fixture.workspace.read(cx);
                assert!(
                    !terminal_dock_is_open(workspace, cx),
                    "the terminal dock is closed before the request"
                );
                assert!(
                    workspace
                        .active_pane()
                        .focus_handle(cx)
                        .contains_focused(window, cx),
                    "the center pane has the keyboard before the request"
                );
                assert_eq!(first_pane.read(cx).active_item_index(), 0);
                assert_eq!(
                    fixture.panel.read(cx).pane().as_ref(),
                    Some(second_pane),
                    "activating a tab without focus leaves the second pane active"
                );
                assert!(
                    !target_view.focus_handle(cx).contains_focused(window, cx),
                    "the target terminal does not have the keyboard before the request"
                );
            })
            .expect("the window is open");

        let responses = run_focus_terminal(app_state.clone(), target_pid, cx);
        cx.run_until_parked();

        assert!(
            matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
            "unexpected responses: {responses:?}"
        );
        fixture
            .window
            .update(cx, |_, window, cx| {
                assert!(
                    terminal_dock_is_open(fixture.workspace.read(cx), cx),
                    "the terminal dock opens"
                );
                assert_eq!(
                    first_pane.read(cx).active_item().map(|item| item.item_id()),
                    Some(target_view.entity_id()),
                    "the target tab is the first pane's active item"
                );
                assert!(
                    target_view.focus_handle(cx).is_focused(window),
                    "the target terminal has the keyboard"
                );
                assert_eq!(
                    fixture.panel.read(cx).pane().as_ref(),
                    Some(first_pane),
                    "the pane holding the target becomes the panel's active pane"
                );
            })
            .expect("the window is open");
    }

    fn active_item_of_each_pane(
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> Vec<(EntityId, Option<EntityId>)> {
        let workspace = workspace.read(cx);
        let mut panes = workspace.panes().to_vec();
        if let Some(terminal_panel) = workspace.panel::<TerminalPanel>(cx) {
            panes.extend(terminal_panel.read(cx).panes().into_iter().cloned());
        }
        panes
            .iter()
            .map(|pane| {
                let active_item = pane.read(cx).active_item().map(|item| item.item_id());
                (pane.entity_id(), active_item)
            })
            .collect()
    }

    fn window_focus_state(
        cx: &mut TestAppContext,
    ) -> (Option<AnyWindowHandle>, Vec<Option<FocusHandle>>) {
        let focused_elements = cx
            .windows()
            .into_iter()
            .map(|window| {
                window
                    .update(cx, |_, window, cx| window.focused(cx))
                    .expect("the window is open")
            })
            .collect();
        (cx.update(|cx| cx.active_window()), focused_elements)
    }

    fn focus_center_pane(window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext) {
        window
            .update(cx, |multi_workspace, window, cx| {
                let center_focus_handle = multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .focus_handle(cx);
                window.focus(&center_focus_handle, cx);
            })
            .expect("the window is open");
    }

    fn center_pane_has_keyboard(
        window: WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> bool {
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .active_pane()
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            })
            .expect("the window is open")
    }

    /// Asks for the terminal of this test process, which runs in no terminal, and checks the
    /// error response and that neither the active window nor the focus of any window moves.
    fn assert_test_process_request_fails_without_moving_focus(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) {
        let pid = std::process::id();
        let state_before = window_focus_state(cx);

        let responses = run_focus_terminal(app_state.clone(), pid, cx);
        cx.run_until_parked();

        let [
            CliResponse::Stderr { message },
            CliResponse::Exit { status: 1 },
        ] = responses.as_slice()
        else {
            panic!("unexpected responses: {responses:?}");
        };
        assert!(
            message.contains(&pid.to_string()),
            "the error names pid {pid}: {message}"
        );
        assert_eq!(
            window_focus_state(cx),
            state_before,
            "the active window and the focused elements stay as they were"
        );
    }

    #[gpui::test]
    async fn test_focus_terminal_activates_center_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;

        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    let working_directory = terminal_view::default_working_directory(workspace, cx);
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(working_directory, cx)
                    })
                })
            })
            .expect("the window is open")
            .await
            .expect("the center terminal starts");
        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    Editor::new_in_workspace(workspace, window, cx)
                })
            })
            .expect("the window is open")
            .await
            .expect("the editor opens");
        cx.run_until_parked();

        let center_pane = fixture
            .workspace
            .read_with(cx, |workspace, _| workspace.active_pane().clone());
        let target_view = center_pane.read_with(cx, |pane, _| {
            pane.items_of_type::<TerminalView>()
                .next()
                .expect("the center pane holds a terminal")
        });
        let target_pid = cx.update(|cx| shell_pid(&target_view, cx));
        fixture
            .window
            .update(cx, |_, window, cx| {
                let pane = center_pane.read(cx);
                assert_eq!(pane.items_len(), 2, "the center pane holds two tabs");
                assert!(
                    pane.active_item()
                        .and_then(|item| item.downcast::<Editor>())
                        .is_some(),
                    "the editor tab is in front of the terminal before the request"
                );
                assert!(
                    !target_view.focus_handle(cx).is_focused(window),
                    "the target terminal does not have the keyboard before the request"
                );
            })
            .expect("the window is open");

        let responses = run_focus_terminal(app_state.clone(), target_pid, cx);
        cx.run_until_parked();

        assert!(
            matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
            "unexpected responses: {responses:?}"
        );
        fixture
            .window
            .update(cx, |_, window, cx| {
                assert_eq!(
                    center_pane
                        .read(cx)
                        .active_item()
                        .map(|item| item.item_id()),
                    Some(target_view.entity_id()),
                    "the target terminal is the center pane's active item"
                );
                assert!(
                    target_view.focus_handle(cx).is_focused(window),
                    "the target terminal has the keyboard"
                );
            })
            .expect("the window is open");
    }

    #[gpui::test]
    async fn test_focus_terminal_activates_the_window_that_holds_the_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let first_fixture = open_window_with_split_terminal_panel(&app_state, cx).await;
        let second_fixture = open_window_with_split_terminal_panel(&app_state, cx).await;

        for (target_window, this, other) in [
            ("first", &first_fixture, &second_fixture),
            ("second", &second_fixture, &first_fixture),
        ] {
            let target_pane = this.panes.first().expect("the fixture has terminal panes");
            let target_view = cx.update(|cx| terminal_view_at(target_pane, 0, cx));
            let target_pid = cx.update(|cx| shell_pid(&target_view, cx));

            other
                .window
                .update(cx, |_, window, _| window.activate_window())
                .expect("the other window is open");
            cx.run_until_parked();
            assert_eq!(
                cx.update(|cx| cx.active_window()),
                Some(AnyWindowHandle::from(other.window)),
                "target in the {target_window} window: \
                 the other window is the active one before the request"
            );
            let target_focused_before = this
                .window
                .update(cx, |_, window, cx| {
                    target_view.focus_handle(cx).is_focused(window)
                })
                .expect("the window is open");
            assert!(
                !target_focused_before,
                "target in the {target_window} window: \
                 the target terminal does not have the keyboard before the request"
            );
            let other_active_items_before =
                cx.update(|cx| active_item_of_each_pane(&other.workspace, cx));

            let responses = run_focus_terminal(app_state.clone(), target_pid, cx);
            cx.run_until_parked();

            assert!(
                matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
                "target in the {target_window} window: unexpected responses: {responses:?}"
            );
            assert_eq!(
                cx.update(|cx| cx.active_window()),
                Some(AnyWindowHandle::from(this.window)),
                "target in the {target_window} window: \
                 the window that holds the target becomes the active one"
            );
            let target_focused = this
                .window
                .update(cx, |_, window, cx| {
                    target_view.focus_handle(cx).is_focused(window)
                })
                .expect("the window is open");
            assert!(
                target_focused,
                "target in the {target_window} window: the target terminal has the keyboard"
            );
            assert_eq!(
                cx.update(|cx| active_item_of_each_pane(&other.workspace, cx)),
                other_active_items_before,
                "target in the {target_window} window: \
                 no pane of the other window changes its active item"
            );
        }
    }

    #[gpui::test]
    async fn test_focus_terminal_shows_the_workspace_that_holds_the_terminal(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;
        let target_pane = fixture
            .panes
            .first()
            .expect("the fixture has terminal panes");
        let target_view = cx.update(|cx| terminal_view_at(target_pane, 0, cx));
        let target_pid = cx.update(|cx| shell_pid(&target_view, cx));

        let shown_workspace = fixture
            .window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.retain_active_workspace(cx);
                let project = fixture.workspace.read(cx).project().clone();
                let shown_workspace =
                    cx.new(|cx| Workspace::new(None, project, app_state.clone(), window, cx));
                multi_workspace.activate(shown_workspace.clone(), None, window, cx);
                shown_workspace
            })
            .expect("the window is open");
        cx.run_until_parked();
        fixture
            .window
            .update(cx, |multi_workspace, window, cx| {
                assert_eq!(
                    multi_workspace.workspaces().count(),
                    2,
                    "the window holds both workspaces"
                );
                assert_eq!(
                    multi_workspace.workspace(),
                    &shown_workspace,
                    "the workspace without the target is shown before the request"
                );
                assert!(
                    !target_view.focus_handle(cx).is_focused(window),
                    "the target terminal does not have the keyboard before the request"
                );
            })
            .expect("the window is open");

        let responses = run_focus_terminal(app_state.clone(), target_pid, cx);
        cx.run_until_parked();

        assert!(
            matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
            "unexpected responses: {responses:?}"
        );
        fixture
            .window
            .update(cx, |multi_workspace, window, cx| {
                assert_eq!(
                    multi_workspace.workspace(),
                    &fixture.workspace,
                    "the workspace that holds the target is shown"
                );
                assert!(
                    target_view.focus_handle(cx).is_focused(window),
                    "the target terminal has the keyboard"
                );
            })
            .expect("the window is open");
    }

    #[gpui::test]
    async fn test_focus_terminal_reports_a_pid_without_a_terminal(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        app_state
            .fs
            .as_fake()
            .insert_tree(path!("/root"), json!({ "project": {} }))
            .await;
        open_workspace_file(
            path!("/root/project"),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            app_state.clone(),
            cx,
        )
        .await;
        let window_without_terminals = cx
            .windows()
            .first()
            .and_then(|window| window.downcast::<MultiWorkspace>())
            .expect("a workspace window opens");

        window_without_terminals
            .update(cx, |_, window, _| window.activate_window())
            .expect("the window is open");
        focus_center_pane(window_without_terminals, cx);
        cx.run_until_parked();
        assert!(
            center_pane_has_keyboard(window_without_terminals, cx),
            "the center pane has the keyboard before the request"
        );
        assert_eq!(
            cx.update(|cx| cx.active_window()),
            Some(AnyWindowHandle::from(window_without_terminals)),
            "the window without terminals is the active one before the request"
        );
        assert_test_process_request_fails_without_moving_focus(&app_state, cx);

        // The window without terminals stays the active one, so a lookup that activates the
        // window with terminals before it finds no match fails the check of the active window.
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;
        focus_center_pane(fixture.window, cx);
        window_without_terminals
            .update(cx, |_, window, _| window.activate_window())
            .expect("the window is open");
        cx.run_until_parked();
        assert!(
            center_pane_has_keyboard(fixture.window, cx),
            "the center pane of the window with terminals has the keyboard"
        );
        assert_eq!(
            cx.update(|cx| cx.active_window()),
            Some(AnyWindowHandle::from(window_without_terminals)),
            "the window without terminals is the active one before the request"
        );
        assert_test_process_request_fails_without_moving_focus(&app_state, cx);
    }

    #[gpui::test]
    async fn test_focus_terminal_skips_finished_tasks(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;

        let finished_task = task::SpawnInTerminal {
            id: task::TaskId("finished".to_string()),
            full_label: "finished".to_string(),
            label: "finished".to_string(),
            command: Some("true".to_string()),
            hide: task::HideStrategy::Never,
            ..task::SpawnInTerminal::default()
        };
        let task_terminal = fixture
            .window
            .update(cx, |_, window, cx| {
                fixture
                    .panel
                    .update(cx, |panel, cx| panel.spawn_task(&finished_task, window, cx))
            })
            .expect("the window is open")
            .await
            .expect("the task starts")
            .upgrade()
            .expect("the task's terminal is open");
        let task_pid = run_until(cx, "the task finishes", |cx| {
            task_terminal.read_with(cx, |terminal, _| {
                if terminal.task()?.status == TaskStatus::Running {
                    return None;
                }
                Some(terminal.pid_getter()?.fallback_pid().as_u32())
            })
        })
        .await;
        let task_tab_is_open = fixture.panel.read_with(cx, |panel, cx| {
            panel.panes().into_iter().any(|pane| {
                pane.read(cx)
                    .items_of_type::<TerminalView>()
                    .any(|terminal_view| terminal_view.read(cx).terminal() == &task_terminal)
            })
        });
        assert!(task_tab_is_open, "the finished task's tab stays open");

        let responses = run_focus_terminal(app_state.clone(), task_pid, cx);
        cx.run_until_parked();

        assert!(
            matches!(
                responses.as_slice(),
                [CliResponse::Stderr { .. }, CliResponse::Exit { status: 1 }]
            ),
            "the finished task's tab does not match the pid its process had: {responses:?}"
        );
    }

    #[gpui::test]
    async fn test_focus_terminal_reveals_a_center_terminal_behind_a_maximized_pane(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;

        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    let working_directory = terminal_view::default_working_directory(workspace, cx);
                    TerminalPanel::add_center_terminal(workspace, window, cx, |project, cx| {
                        project.create_terminal_shell(working_directory, cx)
                    })
                })
            })
            .expect("the window is open")
            .await
            .expect("the center terminal starts");
        cx.run_until_parked();
        let terminal_pane = fixture
            .workspace
            .read_with(cx, |workspace, _| workspace.active_pane().clone());
        let target_view = terminal_pane.read_with(cx, |pane, _| {
            pane.items_of_type::<TerminalView>()
                .next()
                .expect("the center pane holds a terminal")
        });
        let target_pid = cx.update(|cx| shell_pid(&target_view, cx));

        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    workspace.split_pane(terminal_pane.clone(), SplitDirection::Right, window, cx);
                })
            })
            .expect("the window is open");
        cx.run_until_parked();
        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    Editor::new_in_workspace(workspace, window, cx)
                })
            })
            .expect("the window is open")
            .await
            .expect("the editor opens");
        fixture
            .window
            .update(cx, |_, window, cx| {
                fixture.workspace.update(cx, |workspace, cx| {
                    workspace.toggle_editor_zoom(&ToggleEditorZoom, window, cx);
                })
            })
            .expect("the window is open");
        cx.run_until_parked();
        fixture
            .window
            .update(cx, |_, window, cx| {
                let workspace = fixture.workspace.read(cx);
                assert!(
                    workspace.is_pane_maximized(),
                    "a center pane is maximized before the request"
                );
                assert_ne!(
                    workspace.active_pane(),
                    &terminal_pane,
                    "the maximized pane is the editor's, not the terminal's"
                );
                assert!(
                    !target_view.focus_handle(cx).is_focused(window),
                    "the target terminal does not have the keyboard before the request"
                );
            })
            .expect("the window is open");

        let responses = run_focus_terminal(app_state.clone(), target_pid, cx);
        cx.run_until_parked();

        assert!(
            matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
            "unexpected responses: {responses:?}"
        );
        fixture
            .window
            .update(cx, |_, window, cx| {
                assert!(
                    !fixture.workspace.read(cx).is_pane_maximized(),
                    "no maximized pane hides the target terminal"
                );
                assert!(
                    target_view.focus_handle(cx).is_focused(window),
                    "the target terminal has the keyboard"
                );
            })
            .expect("the window is open");
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn test_focus_terminal_finds_the_terminal_of_a_grandchild_process(
        cx: &mut TestAppContext,
    ) {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

        cx.executor().allow_parking();
        let app_state = init_test(cx);
        let fixture = open_window_with_split_terminal_panel(&app_state, cx).await;
        let first_pane = fixture
            .panes
            .first()
            .expect("the fixture has terminal panes");
        let target_view = cx.update(|cx| terminal_view_at(first_pane, 0, cx));
        let target_shell = Pid::from_u32(cx.update(|cx| shell_pid(&target_view, cx)));

        // The `:` after `sleep` keeps `sh` from replacing itself with `sleep`, so `sleep` is a
        // grandchild of the tab's shell, and the job runs in the background so that the
        // terminal's foreground process stays the shell.
        target_view.update(cx, |terminal_view, cx| {
            terminal_view.terminal().update(cx, |terminal, _| {
                terminal.input(b"sh -c 'sleep 30; :' &\n".as_slice());
            });
        });
        let (sleep, sh) = run_until(cx, "the shell starts a grandchild", |_| {
            let mut system = System::new();
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing().without_tasks(),
            );
            system.processes().iter().find_map(|(pid, process)| {
                let parent = process.parent()?;
                let is_grandchild = process.name() == "sleep"
                    && system.process(parent)?.parent() == Some(target_shell);
                is_grandchild.then_some((*pid, parent))
            })
        })
        .await;
        fixture
            .window
            .update(cx, |_, window, cx| {
                assert!(
                    !target_view.focus_handle(cx).is_focused(window),
                    "the target terminal does not have the keyboard before the request"
                );
            })
            .expect("the window is open");

        let responses = run_focus_terminal(app_state.clone(), sleep.as_u32(), cx);
        cx.run_until_parked();

        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[sleep, sh]),
            true,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        for pid in [sleep, sh] {
            if let Some(process) = system.process(pid) {
                process.kill();
            }
        }
        assert!(
            matches!(responses.as_slice(), [CliResponse::Exit { status: 0 }]),
            "unexpected responses: {responses:?}"
        );
        fixture
            .window
            .update(cx, |_, window, cx| {
                assert!(
                    target_view.focus_handle(cx).is_focused(window),
                    "the terminal whose shell started the grandchild has the keyboard"
                );
            })
            .expect("the window is open");
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test needs a real child process and may block"
    )]
    fn test_process_ancestors_lists_the_parent_chain() {
        struct KillOnDrop(std::process::Child);

        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                self.0.kill().log_err();
                self.0.wait().log_err();
            }
        }

        let child = KillOnDrop(
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("failed to spawn child process"),
        );
        let child_pid = child.0.id();

        let ancestors = process_ancestors(child_pid);

        assert_eq!(
            ancestors.first(),
            Some(&sysinfo::Pid::from_u32(child_pid)),
            "the walk starts at the given process"
        );
        assert_eq!(
            ancestors.get(1),
            Some(&sysinfo::Pid::from_u32(std::process::id())),
            "the next process is the parent of the given one"
        );
    }
}
