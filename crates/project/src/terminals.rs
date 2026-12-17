use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Task, WeakEntity};

use futures::{FutureExt, future::Shared};
use itertools::Itertools as _;
use language::{LanguageName, Toolchain};
use remote::{Interactive, RemoteClient, StagedCommandReservation, StagedLaunch};
use rpc::proto;
use settings::{Settings, SettingsLocation};
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use task::{Shell, ShellBuilder, ShellKind, SpawnInTerminal};
use terminal::{
    Terminal, TerminalBuilder, TerminalMode, insert_zed_terminal_env,
    terminal_settings::TerminalSettings,
};
use util::{
    command::new_std_command, get_default_system_shell, get_system_shell, maybe, rel_path::RelPath,
};

use crate::{Project, ProjectPath, WorktreeId, trusted_worktrees::TrustedWorktrees};

#[derive(Default)]
pub struct Terminals {
    pub(crate) local_handles: Vec<WeakEntity<terminal::Terminal>>,
    activation_worktrees: HashMap<WeakEntity<Terminal>, WorktreeId>,
}

impl Project {
    pub fn active_entry_directory(&self, cx: &App) -> Option<PathBuf> {
        let entry_id = self.active_entry()?;
        let worktree = self.worktree_for_entry(entry_id, cx)?;
        let worktree = worktree.read(cx);
        let entry = worktree.entry_for_id(entry_id)?;

        let absolute_path = worktree.absolutize(entry.path.as_ref());
        if entry.is_dir() {
            Some(absolute_path)
        } else {
            absolute_path.parent().map(|p| p.to_path_buf())
        }
    }

    pub fn active_project_directory(&self, cx: &App) -> Option<Arc<Path>> {
        self.active_entry()
            .and_then(|entry_id| self.worktree_for_entry(entry_id, cx))
            .into_iter()
            .chain(self.worktrees(cx))
            .find_map(|tree| tree.read(cx).root_dir())
    }

    pub fn first_project_directory(&self, cx: &App) -> Option<PathBuf> {
        let worktree = self.worktrees(cx).next()?;
        let worktree = worktree.read(cx);
        if worktree.root_entry()?.is_dir() {
            Some(worktree.abs_path().to_path_buf())
        } else {
            None
        }
    }

    pub fn create_terminal_task(
        &mut self,
        spawn_task: SpawnInTerminal,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let is_via_remote = self.remote_client.is_some();

        let path: Option<Arc<Path>> = if let Some(cwd) = &spawn_task.cwd {
            if is_via_remote {
                Some(Arc::from(cwd.as_ref()))
            } else {
                let cwd = cwd.to_string_lossy();
                let tilde_substituted = shellexpand::tilde(&cwd);
                Some(Arc::from(Path::new(tilde_substituted.as_ref())))
            }
        } else {
            self.active_project_directory(cx)
        };

        let project_path = path
            .as_deref()
            .and_then(|path| self.project_path_for_absolute_path(path, cx));
        let worktree_id = project_path.as_ref().map(|path| path.worktree_id);
        let settings_location = worktree_id.map(|worktree_id| SettingsLocation {
            worktree_id,
            path: RelPath::empty(),
        });
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();

        let terminal_mode = TerminalMode::task(spawn_task.clone());

        let local_path = if is_via_remote { None } else { path.clone() };
        let remote_client = self.remote_client.clone();
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => get_system_shell(),
        };
        let path_style = self.path_style(cx);
        let shell_kind = ShellKind::new(&shell, path_style.is_windows());

        // Prepare a task for resolving the environment
        let env_task =
            self.resolve_directory_environment(&shell, path.clone(), remote_client.clone(), cx);

        let toolchain = self.terminal_python_toolchain(project_path, detect_venv, cx);
        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            let mut activation_script = maybe!(async {
                let toolchain = toolchain?.await?;
                let language = lang_registry
                    .language_for_name(&toolchain.language_name.0)
                    .await
                    .ok()?;
                let lister = language.toolchain_lister()?;
                let future = cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                Some(future.await)
            })
            .await
            .unwrap_or_default();

            let LaunchShell {
                shell,
                env,
                reservation,
            } = project
                .update(cx, |this, cx| {
                    // Trust can change while the environment and toolchain are resolving.
                    if !activation_script.is_empty()
                        && !worktree_id.is_some_and(|id| {
                            TrustedWorktrees::can_trust_worktree(&this.worktree_store, id, cx)
                        })
                    {
                        activation_script.clear();
                    }
                    let format_to_run = |spawn_task: &SpawnInTerminal| {
                        format_task_for_activation(
                            spawn_task,
                            shell_kind,
                            &shell,
                            path_style.is_windows(),
                        )
                    };

                    let to_run =
                        (!activation_script.is_empty()).then(|| format_to_run(&spawn_task));
                    env.extend(spawn_task.env);
                    match remote_client {
                        Some(remote_client) => match activation_script.clone() {
                            activation_script if !activation_script.is_empty() => {
                                let separator = shell_kind.sequential_commands_separator();
                                let activation_script =
                                    activation_script.join(&format!("{separator} "));
                                let to_run = to_run.expect("activation command was formatted");

                                let arg = format!("{activation_script}{separator} {to_run}");
                                let args = shell_kind.args_for_shell(true, arg);
                                create_remote_shell(
                                    RemoteShellLaunch {
                                        program: Some(shell),
                                        args,
                                        env,
                                        working_directory: path,
                                        activation_script: Vec::new(),
                                    },
                                    &remote_client,
                                    cx,
                                )
                            }
                            _ => create_remote_shell(
                                RemoteShellLaunch {
                                    program: spawn_task.command,
                                    args: spawn_task.args,
                                    env,
                                    working_directory: path,
                                    activation_script: Vec::new(),
                                },
                                &remote_client,
                                cx,
                            ),
                        },
                        None => Task::ready(Ok(match activation_script.clone() {
                            activation_script if !activation_script.is_empty() => {
                                let separator = shell_kind.sequential_commands_separator();
                                let activation_script =
                                    activation_script.join(&format!("{separator} "));
                                let to_run = to_run.expect("activation command was formatted");

                                let arg = format!("{activation_script}{separator} {to_run}");
                                let args = shell_kind.args_for_shell(true, arg);

                                LaunchShell {
                                    shell: Shell::WithArguments {
                                        program: shell,
                                        args,
                                        title_override: None,
                                    },
                                    env,
                                    reservation: None,
                                }
                            }
                            _ => LaunchShell {
                                shell: if let Some(program) = spawn_task.command {
                                    Shell::WithArguments {
                                        program,
                                        args: spawn_task.args,
                                        title_override: None,
                                    }
                                } else {
                                    Shell::System
                                },
                                env,
                                reservation: None,
                            },
                        })),
                    }
                })?
                .await?;
            let builder = project
                .update(cx, |_, cx| {
                    TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        terminal_mode,
                        shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        is_via_remote,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    )
                })?
                .await?;
            project.update(cx, move |project, cx| {
                project.add_terminal(builder, reservation, cx)
            })
        })
    }

    pub fn create_terminal_shell(
        &mut self,
        cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        self.create_terminal_shell_internal(cwd, false, cx)
    }

    /// Creates a local terminal even if the project is remote.
    /// In remote projects: opens in Zed's launch directory (bypasses SSH).
    /// In local projects: opens in the project directory (same as regular terminals).
    pub fn create_local_terminal(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let working_directory = if self.remote_client.is_some() {
            // Remote project: don't use remote paths, let shell use Zed's cwd
            None
        } else {
            // Local project: use project directory like normal terminals
            self.active_project_directory(cx).map(|p| p.to_path_buf())
        };
        self.create_terminal_shell_internal(working_directory, true, cx)
    }

    /// Internal method for creating terminal shells.
    /// If force_local is true, creates a local terminal even if the project has a remote client.
    /// This allows "breaking out" to a local shell in remote projects.
    fn create_terminal_shell_internal(
        &mut self,
        cwd: Option<PathBuf>,
        force_local: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let path: Option<Arc<Path>> = cwd.map(Arc::from);
        let is_via_remote = !force_local && self.remote_client.is_some();

        let project_path = path
            .as_deref()
            .and_then(|path| self.project_path_for_absolute_path(path, cx));
        let worktree_id = project_path.as_ref().map(|path| path.worktree_id);
        let settings_location = worktree_id.map(|worktree_id| SettingsLocation {
            worktree_id,
            path: RelPath::empty(),
        });
        let settings = TerminalSettings::get(settings_location, cx).clone();
        let detect_venv = settings.detect_venv.as_option().is_some();
        let local_path = if is_via_remote { None } else { path.clone() };

        let toolchain = self.terminal_python_toolchain(project_path, detect_venv, cx);
        let remote_client = if force_local {
            None
        } else {
            self.remote_client.clone()
        };
        let remote_shell_request = remote_client.as_ref().map(|remote_client| {
            remote_client
                .read(cx)
                .proto_client()
                .request(proto::GetTerminalShell {
                    project_id: proto::REMOTE_SERVER_PROJECT_ID,
                    worktree_id: worktree_id.map(|id| id.to_proto()),
                })
        });
        let shell = match &remote_client {
            Some(remote_client) => remote_client
                .read(cx)
                .shell()
                .unwrap_or_else(get_default_system_shell),
            None => settings.shell.program(),
        };
        let env_shell = match &remote_client {
            Some(_) => shell.clone(),
            None => get_system_shell(),
        };

        let path_style = self.path_style(cx);

        // Prepare a task for resolving the environment
        let env_task =
            self.resolve_directory_environment(&env_shell, path.clone(), remote_client.clone(), cx);

        let lang_registry = self.languages.clone();
        cx.spawn(async move |project, cx| {
            let remote_shell = if let Some(remote_shell_request) = remote_shell_request {
                let response = remote_shell_request
                    .await
                    .context("failed to get terminal shell settings from remote server")?;
                let shell = response
                    .shell
                    .context("remote server returned no terminal shell")?;
                let shell = task::shell_from_proto(shell)
                    .context("remote server returned an invalid terminal shell")?;
                log::debug!(
                    "create_terminal_shell_internal: using remote terminal shell setting: {shell:?}"
                );
                Some(shell)
            } else {
                None
            };
            let shell_program = remote_shell.as_ref().map(Shell::program).unwrap_or(shell);
            let shell_kind = ShellKind::new(&shell_program, path_style.is_windows());
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            let mut activation_script = maybe!(async {
                let toolchain = toolchain?.await?;
                let language = lang_registry
                    .language_for_name(&toolchain.language_name.0)
                    .await
                    .ok()?;
                let lister = language.toolchain_lister()?;
                let future = cx.update(|cx| lister.activation_script(&toolchain, shell_kind, cx));
                Some(future.await)
            })
            .await
            .unwrap_or_default();

            let activation_worktree = project.update(cx, |this, cx| {
                if !activation_script.is_empty()
                    && !worktree_id.is_some_and(|id| {
                        TrustedWorktrees::can_trust_worktree(&this.worktree_store, id, cx)
                    })
                {
                    activation_script.clear();
                }
                worktree_id.filter(|_| !activation_script.is_empty())
            })?;
            if let Some(remote_client) = remote_client {
                let (program, args) = match remote_shell {
                    Some(Shell::System) | None => (None, Vec::new()),
                    Some(Shell::Program(program)) => (Some(program), Vec::new()),
                    Some(Shell::WithArguments { program, args, .. }) => (Some(program), args),
                };
                let remote_launch = RemoteShellLaunch {
                    program,
                    args,
                    env,
                    working_directory: path,
                    activation_script,
                };
                return project
                    .update(cx, |project, cx| {
                        project.spawn_remote_terminal(
                            remote_launch,
                            remote_client,
                            activation_worktree,
                            cx,
                        )
                    })?
                    .await;
            }
            let builder = project
                .update(cx, move |_, cx| {
                    TerminalBuilder::new(
                        local_path.map(|path| path.to_path_buf()),
                        TerminalMode::interactive(),
                        settings.shell,
                        env,
                        settings.cursor_shape,
                        settings.alternate_scroll,
                        settings.max_scroll_history_lines,
                        settings.path_hyperlink_regexes,
                        Duration::from_millis(settings.path_hyperlink_timeout_ms),
                        false,
                        cx.entity_id().as_u64(),
                        cx,
                        activation_script,
                        path_style,
                    )
                })?
                .await?;
            project.update(cx, move |project, cx| {
                let terminal = project.add_terminal(builder, None, cx);
                project.record_terminal_activation(&terminal, activation_worktree);
                terminal
            })
        })
    }

    pub fn clone_terminal(
        &mut self,
        terminal: &Entity<Terminal>,
        cx: &mut Context<'_, Project>,
        cwd: Option<PathBuf>,
    ) -> Task<Result<Entity<Terminal>>> {
        // We cannot clone the task's terminal, as it will effectively re-spawn the task, which might not be desirable.
        // For now, create a new shell instead.
        if terminal.read(cx).task().is_some() {
            return self.create_terminal_shell(cwd, cx);
        }
        let source = terminal.read(cx);
        let is_remote = source.is_remote_terminal();
        let working_directory = source.working_directory().or_else(|| {
            if self.is_via_remote_server() {
                None
            } else {
                cwd
            }
        });
        // The shell's current directory can differ from the one that supplied its activation.
        let activation_worktree = self
            .terminals
            .activation_worktrees
            .get(&terminal.downgrade())
            .copied()
            .filter(|&worktree_id| {
                // The cloned remote command starts in the original remote directory.
                (is_remote
                    || working_directory
                        .as_deref()
                        .and_then(|path| self.project_path_for_absolute_path(path, cx))
                        .is_some_and(|path| path.worktree_id == worktree_id))
                    && TrustedWorktrees::can_trust_worktree(&self.worktree_store, worktree_id, cx)
            });
        let replay_activation = activation_worktree.is_some();
        if let Some((remote_client, remote_launch)) = cx
            .try_global::<RemoteTerminalLaunches>()
            .and_then(|launches| launches.0.get(&terminal.entity_id()).cloned())
        {
            let Some(remote_client) = remote_client.upgrade() else {
                return Task::ready(Err(anyhow!(
                    "The remote connection of this terminal is closed"
                )));
            };
            let shell = create_remote_shell(remote_launch.clone(), &remote_client, cx);
            let template = terminal.read(cx).clone_template();
            return cx.spawn(async move |project, cx| {
                let mut remote_launch = remote_launch;
                let LaunchShell {
                    shell,
                    env,
                    reservation,
                } = shell.await?;
                let (builder, activation_worktree) = project.update(cx, |project, cx| {
                    let activation_worktree = project.recheck_remote_activation(
                        &mut remote_launch,
                        activation_worktree,
                        cx,
                    );
                    let builder =
                        template.build(None, shell, env, activation_worktree.is_some(), cx);
                    (builder, activation_worktree)
                })?;
                let builder = builder.await?;
                project.update(cx, |project, cx| {
                    let terminal = project.add_remote_terminal(
                        builder,
                        remote_launch,
                        &remote_client,
                        reservation,
                        cx,
                    );
                    project.record_terminal_activation(&terminal, activation_worktree);
                    terminal
                })
            });
        }
        let builder = terminal
            .read(cx)
            .clone_builder(cx, working_directory, replay_activation);
        cx.spawn(async move |project, cx| {
            let builder = builder.await?;
            project.update(cx, |project, cx| {
                let terminal = project.add_terminal(builder, None, cx);
                project.record_terminal_activation(&terminal, activation_worktree);
                terminal
            })
        })
    }

    fn record_terminal_activation(
        &mut self,
        terminal: &Entity<Terminal>,
        activation_worktree: Option<WorktreeId>,
    ) {
        if let Some(worktree_id) = activation_worktree {
            self.terminals
                .activation_worktrees
                .insert(terminal.downgrade(), worktree_id);
        }
    }

    pub fn terminal_settings<'a>(
        &'a self,
        path: &'a Option<PathBuf>,
        cx: &'a App,
    ) -> &'a TerminalSettings {
        let mut settings_location = None;
        if let Some(path) = path.as_ref()
            && let Some((worktree, _)) = self.find_worktree(path, cx)
        {
            settings_location = Some(SettingsLocation {
                worktree_id: worktree.read(cx).id(),
                path: RelPath::empty(),
            });
        }
        TerminalSettings::get(settings_location, cx)
    }

    pub fn exec_in_shell(
        &self,
        command: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<smol::process::Command>> {
        let path = self.first_project_directory(cx);
        let remote_client = self.remote_client.clone();
        let settings = self.terminal_settings(&path, cx).clone();
        let shell = remote_client
            .as_ref()
            .and_then(|remote_client| remote_client.read(cx).shell())
            .map(Shell::Program)
            .unwrap_or(Shell::System);
        let is_windows = self.path_style(cx).is_windows();
        let builder = ShellBuilder::new(&shell, is_windows).non_interactive();
        let (command, args) = builder.build(Some(command), &Vec::new());

        let env_task = self.resolve_directory_environment(
            &shell.program(),
            path.as_ref().map(|p| Arc::from(&**p)),
            remote_client.clone(),
            cx,
        );

        cx.spawn(async move |project, cx| {
            let mut env = env_task.await.unwrap_or_default();
            env.extend(settings.env);

            project.update(cx, move |_, cx| {
                match remote_client {
                    Some(remote_client) => {
                        let command_template = remote_client.read(cx).build_command(
                            Some(command),
                            &args,
                            &env,
                            None,
                            None,
                            Interactive::No,
                        )?;
                        let mut command = new_std_command(command_template.program);
                        command.args(command_template.args);
                        command.envs(command_template.env);
                        Ok(command)
                    }
                    None => {
                        let mut command = new_std_command(command);
                        command.args(args);
                        command.envs(env);
                        if let Some(path) = path {
                            command.current_dir(path);
                        }
                        Ok(command)
                    }
                }
                .map(|mut process| {
                    util::set_pre_exec_to_start_new_session(&mut process);
                    smol::process::Command::from(process)
                })
            })?
        })
    }

    fn terminal_python_toolchain(
        &self,
        path: Option<ProjectPath>,
        detect_venv: bool,
        cx: &mut App,
    ) -> Option<Task<Option<Toolchain>>> {
        if !detect_venv {
            return None;
        }
        let path = path?;
        if !TrustedWorktrees::can_trust_worktree(&self.worktree_store, path.worktree_id, cx) {
            return None;
        }
        Some(self.active_toolchain(path, LanguageName::new_static("Python"), cx))
    }

    fn resolve_directory_environment(
        &self,
        shell: &str,
        path: Option<Arc<Path>>,
        remote_client: Option<Entity<RemoteClient>>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(path) = &path {
            let shell = Shell::Program(shell.to_string());
            self.environment
                .update(cx, |project_env, cx| match &remote_client {
                    Some(remote_client) => project_env.remote_directory_environment(
                        &shell,
                        path.clone(),
                        remote_client.clone(),
                        cx,
                    ),
                    None => project_env.local_directory_environment(&shell, path.clone(), cx),
                })
        } else {
            Task::ready(None).shared()
        }
    }

    fn add_terminal(
        &mut self,
        builder: TerminalBuilder,
        reservation: Option<StagedCommandReservation>,
        cx: &mut Context<Self>,
    ) -> Entity<Terminal> {
        let terminal_handle = cx.new(|cx| builder.subscribe(cx));
        let weak_terminal = terminal_handle.downgrade();

        self.terminals.local_handles.push(weak_terminal.clone());

        if let Some(reservation) = reservation {
            terminal_handle.update(cx, |terminal, _| {
                terminal.hold_until_exit(Box::new(reservation))
            });
        }
        cx.observe_release(&terminal_handle, move |project, _terminal, cx| {
            project
                .terminals
                .activation_worktrees
                .remove(&weak_terminal);
            let handles = &mut project.terminals.local_handles;

            if let Some(index) = handles
                .iter()
                .position(|terminal| *terminal == weak_terminal)
            {
                handles.remove(index);
                cx.notify();
            }
        })
        .detach();

        terminal_handle
    }

    fn spawn_remote_terminal(
        &mut self,
        remote_launch: RemoteShellLaunch,
        remote_client: Entity<RemoteClient>,
        activation_worktree: Option<WorktreeId>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Terminal>>> {
        let shell = create_remote_shell(remote_launch.clone(), &remote_client, cx);
        cx.spawn(async move |project, cx| {
            let mut remote_launch = remote_launch;
            let LaunchShell {
                shell,
                env,
                reservation,
            } = shell.await?;
            let (builder, activation_worktree) = project.update(cx, |project, cx| {
                let activation_worktree =
                    project.recheck_remote_activation(&mut remote_launch, activation_worktree, cx);
                let settings = project.remote_terminal_settings(&remote_launch, cx);
                let builder = TerminalBuilder::new(
                    None,
                    TerminalMode::interactive(),
                    shell,
                    env,
                    settings.cursor_shape,
                    settings.alternate_scroll,
                    settings.max_scroll_history_lines,
                    settings.path_hyperlink_regexes,
                    Duration::from_millis(settings.path_hyperlink_timeout_ms),
                    true,
                    cx.entity_id().as_u64(),
                    cx,
                    remote_launch.activation_script.clone(),
                    project.path_style(cx),
                );
                (builder, activation_worktree)
            })?;
            let builder = builder.await?;
            project.update(cx, |project, cx| {
                let terminal = project.add_remote_terminal(
                    builder,
                    remote_launch,
                    &remote_client,
                    reservation,
                    cx,
                );
                project.record_terminal_activation(&terminal, activation_worktree);
                terminal
            })
        })
    }

    fn recheck_remote_activation(
        &self,
        launch: &mut RemoteShellLaunch,
        activation_worktree: Option<WorktreeId>,
        cx: &mut App,
    ) -> Option<WorktreeId> {
        let activation_worktree = activation_worktree
            .filter(|&id| TrustedWorktrees::can_trust_worktree(&self.worktree_store, id, cx));
        if activation_worktree.is_none() {
            launch.activation_script.clear();
        }
        activation_worktree
    }

    fn add_remote_terminal(
        &mut self,
        builder: TerminalBuilder,
        remote_launch: RemoteShellLaunch,
        remote_client: &Entity<RemoteClient>,
        reservation: Option<StagedCommandReservation>,
        cx: &mut Context<Self>,
    ) -> Entity<Terminal> {
        let terminal = self.add_terminal(builder, reservation, cx);
        let id = terminal.entity_id();
        cx.default_global::<RemoteTerminalLaunches>()
            .0
            .insert(id, (remote_client.downgrade(), remote_launch));
        App::observe_release(cx, &terminal, move |_, cx| {
            cx.default_global::<RemoteTerminalLaunches>().0.remove(&id);
        })
        .detach();
        terminal
    }

    fn remote_terminal_settings(
        &self,
        remote_launch: &RemoteShellLaunch,
        cx: &App,
    ) -> TerminalSettings {
        let working_directory = remote_launch
            .working_directory
            .as_ref()
            .map(|path| path.to_path_buf());
        self.terminal_settings(&working_directory, cx).clone()
    }
}

#[derive(Default)]
struct RemoteTerminalLaunches(HashMap<EntityId, (WeakEntity<RemoteClient>, RemoteShellLaunch)>);

impl Global for RemoteTerminalLaunches {}

#[derive(Clone)]
struct RemoteShellLaunch {
    program: Option<String>,
    args: Vec<String>,
    env: HashMap<String, String>,
    working_directory: Option<Arc<Path>>,
    activation_script: Vec<String>,
}

struct LaunchShell {
    shell: Shell,
    env: HashMap<String, String>,
    reservation: Option<StagedCommandReservation>,
}

fn create_remote_shell(
    launch: RemoteShellLaunch,
    remote_client: &Entity<RemoteClient>,
    cx: &mut App,
) -> Task<Result<LaunchShell>> {
    let RemoteShellLaunch {
        program,
        args,
        mut env,
        working_directory,
        activation_script: _,
    } = launch;
    insert_zed_terminal_env(&mut env, &release_channel::AppVersion::global(cx));

    let host = remote_client.read(cx).connection_options().display_name();
    let command = remote_client.update(cx, |remote_client, cx| {
        remote_client.build_staged_command(
            program,
            args,
            env,
            working_directory.map(|path| path.display().to_string()),
            Interactive::Yes,
            cx,
        )
    });

    cx.background_spawn(async move {
        let StagedLaunch {
            command,
            reservation,
        } = command.await?;
        log::debug!("Connecting to a remote server: {:?}", command.program);
        Ok(LaunchShell {
            shell: Shell::WithArguments {
                program: command.program,
                args: command.args,
                title_override: Some(format!("{host} — Terminal")),
            },
            env: command.env,
            reservation,
        })
    })
}

fn format_task_for_activation(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    shell: &str,
    is_windows: bool,
) -> String {
    if let Some(command) = &spawn_task.command {
        let command = shell_kind.prepend_command_prefix(command);
        let command = shell_kind.try_quote_prefix_aware(&command);
        let args = spawn_task
            .args
            .iter()
            .enumerate()
            .filter_map(|(index, arg)| {
                quote_prepared_task_arg_for_activation(
                    spawn_task, shell_kind, arg, index, is_windows,
                )
            });

        command.into_iter().chain(args).join(" ")
    } else {
        // todo: this breaks for remotes to windows
        format!("exec {shell} -l")
    }
}

fn quote_prepared_task_arg_for_activation<'a>(
    spawn_task: &SpawnInTerminal,
    shell_kind: ShellKind,
    arg: &'a str,
    index: usize,
    is_windows: bool,
) -> Option<Cow<'a, str>> {
    if spawn_task.shell.shell_kind(is_windows) == ShellKind::Cmd
        && index >= 2
        && spawn_task
            .args
            .get(index - 2)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/S"))
        && spawn_task
            .args
            .get(index - 1)
            .is_some_and(|arg| arg.eq_ignore_ascii_case("/C"))
    {
        // The /C argument is already a cmd command string from prepare_task_for_spawn.
        // Quoting it again for venv activation makes cmd see the quotes as literals.
        return quote_cmd_command_arg_for_outer_shell(arg, shell_kind).map(Cow::Owned);
    }

    shell_kind.try_quote(arg)
}

fn quote_cmd_command_arg_for_outer_shell(arg: &str, shell_kind: ShellKind) -> Option<String> {
    match shell_kind {
        ShellKind::PowerShell | ShellKind::Pwsh => Some(format!("'{}'", arg.replace('\'', "''"))),
        ShellKind::Cmd => Some(arg.to_string()),
        ShellKind::Posix
        | ShellKind::Csh
        | ShellKind::Tcsh
        | ShellKind::Fish
        | ShellKind::Nushell
        | ShellKind::Rc
        | ShellKind::Xonsh
        | ShellKind::Elvish => shell_kind.try_quote(arg).map(Cow::into_owned),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::channel::oneshot;
    use gpui::TestAppContext;
    use parking_lot::Mutex;
    use pretty_assertions::assert_eq;
    use remote::{ConnectionState, RemoteConnectionOptions};
    use rpc::TypedEnvelope;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn prepared_cmd_task(command_arg: &str) -> SpawnInTerminal {
        SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec!["/S".to_string(), "/C".to_string(), command_arg.to_string()],
            shell: Shell::Program("cmd.exe".to_string()),
            ..SpawnInTerminal::default()
        }
    }

    #[test]
    fn formats_prepared_cmd_task_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_for_cmd_activation() {
        let task = prepared_cmd_task("\"echo Hi there\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::Cmd, "cmd.exe", true),
            "cmd.exe /S /C \"echo Hi there\""
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_shell_args_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cmd.exe".to_string()),
            args: vec![
                "/D".to_string(),
                "/S".to_string(),
                "/C".to_string(),
                "\"echo Hi there\"".to_string(),
            ],
            shell: Shell::WithArguments {
                program: "cmd.exe".to_string(),
                args: vec!["/D".to_string()],
                title_override: None,
            },
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /D /S /C '\"echo Hi there\"'"
        );
    }

    #[test]
    fn formats_prepared_cmd_task_with_single_quote_for_powershell_activation() {
        let task = prepared_cmd_task("\"echo It's fine\"");

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cmd.exe /S /C '\"echo It''s fine\"'"
        );
    }

    #[test]
    fn formats_non_cmd_task_for_activation() {
        let task = SpawnInTerminal {
            command: Some("cargo".to_string()),
            args: vec!["test".to_string(), "some test".to_string()],
            shell: Shell::System,
            ..SpawnInTerminal::default()
        };

        assert_eq!(
            format_task_for_activation(&task, ShellKind::PowerShell, "powershell.exe", true),
            "&cargo test 'some test'"
        );
    }

    #[gpui::test]
    async fn remote_terminal_launch_validates_and_execs_in_shell(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (remote_client, staged_requests) = init_remote_client(cx, server_cx, |_, _| {}).await;
        let project = remote_project(remote_client.clone(), cx);

        let exec_command = project
            .update(cx, |project, cx| {
                project.exec_in_shell(String::from("echo hello"), cx)
            })
            .await
            .unwrap();
        assert_eq!(exec_command.get_program(), "mock");
        assert_eq!(
            exec_command
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            ["-T", "sh", "-c", "echo hello"],
        );

        for (key, value, expected) in [
            (
                "SECRET",
                String::from("a\0b"),
                "Environment variable SECRET contains a NUL byte",
            ),
            (
                "ZED_SELECTED_TEXT",
                "x".repeat(16 * 1024 * 1024 + 1),
                "Remote command exceeds 16 MiB",
            ),
        ] {
            let result = remote_client
                .update(cx, |client, cx| {
                    client.build_staged_command(
                        None,
                        Vec::new(),
                        HashMap::from_iter([(String::from(key), value)]),
                        None,
                        Interactive::Yes,
                        cx,
                    )
                })
                .await
                .map(|_| ())
                .map_err(|error| error.to_string());
            assert_eq!(result, Err(String::from(expected)));
        }
        assert_eq!(
            staged_requests.read_with(server_cx, |requests, _| requests.len()),
            0
        );
    }

    #[gpui::test]
    async fn remote_terminal_stages_clones_and_releases(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(|cx| cx.set_global(terminal::HeadlessTerminal(true)));
        let sent_messages = Arc::new(Mutex::new(Vec::new()));
        let staging_gate = Arc::new(Mutex::new(None));
        let (remote_client, staged_requests) =
            init_gated_remote_client(cx, server_cx, staging_gate.clone(), {
                let sent_messages = sent_messages.clone();
                move |options, cx| record_client_messages(options, sent_messages, cx)
            })
            .await;
        let source_project = remote_project(remote_client.clone(), cx);
        let remote_launch = test_remote_launch("/repo/subdir");
        let expected_title = cx.update(|cx| {
            format!(
                "{} — Terminal",
                remote_client.read(cx).connection_options().display_name()
            )
        });
        let LaunchShell {
            shell,
            env,
            reservation,
        } = cx
            .update(|cx| create_remote_shell(remote_launch.clone(), &remote_client, cx))
            .await
            .unwrap();
        let requests = take_staged_requests(&staged_requests, server_cx);
        let token = requests[0].token.clone();
        assert_eq!(
            (shell, env),
            (
                expected_mock_staged_shell("/repo/subdir", &token, expected_title),
                HashMap::default(),
            )
        );
        assert_eq!(
            requests,
            [proto::StageRemoteCommand {
                token: token.clone(),
                program: String::from("sh"),
                args: vec![String::from("-l")],
                env: [
                    ("ZED_ENV_TEST", "zed-terminal-canary"),
                    ("ZED_TERM", "true"),
                    ("TERM_PROGRAM", "zed"),
                    ("TERM", "xterm-256color"),
                    ("COLORTERM", "truecolor"),
                    ("TERM_PROGRAM_VERSION", "0.0.0"),
                ]
                .into_iter()
                .map(|(name, value)| (String::from(name), String::from(value)))
                .collect(),
            }]
        );

        let terminal = add_test_remote_terminal(
            &source_project,
            remote_launch,
            &remote_client,
            reservation,
            cx,
        );
        cx.run_until_parked();
        assert_eq!(released_tokens(&sent_messages), Vec::<String>::new());

        let other_project = Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let cloned = other_project
            .update(cx, |project, cx| {
                project.clone_terminal(&terminal, cx, Some(PathBuf::from("/elsewhere")))
            })
            .await
            .unwrap();
        let clone_requests = take_staged_requests(&staged_requests, server_cx);
        assert_eq!(clone_requests.len(), 1);
        let clone_token = clone_requests[0].token.clone();
        assert_ne!(clone_token, token);
        assert_eq!(
            clone_requests,
            [proto::StageRemoteCommand {
                token: clone_token.clone(),
                ..requests[0].clone()
            }]
        );

        let (release_reply, gate_rx) = oneshot::channel();
        *staging_gate.lock() = Some(gate_rx.shared());
        let weak_cloned = cloned.downgrade();
        let gated_clone =
            other_project.update(cx, |project, cx| project.clone_terminal(&cloned, cx, None));
        cx.run_until_parked();
        assert_eq!(
            staged_requests.read_with(server_cx, |requests, _| requests.len()),
            1
        );
        cx.update(|_| drop(cloned));
        cx.run_until_parked();
        assert!(weak_cloned.upgrade().is_none());
        assert_eq!(
            released_tokens(&sent_messages),
            std::slice::from_ref(&clone_token)
        );

        *staging_gate.lock() = None;
        release_reply.send(()).ok();
        let cloned_again = gated_clone.await.unwrap();
        let third_token = take_staged_requests(&staged_requests, server_cx)[0]
            .token
            .clone();
        cx.update(|_| drop(cloned_again));
        cx.run_until_parked();

        cx.update(|_| drop(source_project));
        cx.run_until_parked();
        assert_eq!(
            other_project
                .update(cx, |project, cx| {
                    project.clone_terminal(&terminal, cx, Some(PathBuf::from("/elsewhere")))
                })
                .await
                .map(|_| ())
                .map_err(|error| format!("{error:#}")),
            Err(String::from("no remote connection"))
        );
        cx.update(|_| drop(terminal));
        cx.run_until_parked();
        assert_eq!(
            released_tokens(&sent_messages),
            [clone_token, third_token, token]
        );
    }

    #[gpui::test]
    async fn remote_terminal_launch_fails_on_shutdown(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (_release_reply, staging_gate) = oneshot::channel();
        let (remote_client, staged_requests) = init_gated_remote_client(
            cx,
            server_cx,
            Arc::new(Mutex::new(Some(staging_gate.shared()))),
            |_, _| {},
        )
        .await;
        let launch = remote_client.update(cx, stage_login_shell);
        cx.run_until_parked();
        assert_eq!(
            staged_requests.read_with(server_cx, |requests, _| requests.len()),
            1
        );

        let shutdown = remote_client.update(cx, |client, cx| {
            client.shutdown_processes(
                None::<proto::ShutdownRemoteServer>,
                cx.background_executor().clone(),
            )
        });
        if let Some(shutdown) = shutdown {
            shutdown.await;
        }
        cx.run_until_parked();
        assert_eq!(
            launch.now_or_never().map(|launch| launch
                .map(|launch| launch.command.args)
                .map_err(|error| error.to_string())),
            Some(Err(String::from(
                "Failed to stage the remote command: connection lost: oneshot canceled"
            )))
        );
    }

    #[gpui::test]
    async fn remote_client_shutdown_during_pending_heartbeat_does_not_panic(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let ping_count = Arc::new(AtomicUsize::new(0));
        let (_release_ping, ping_gate) = oneshot::channel::<()>();
        let ping_gate = ping_gate.shared();
        let handler_entity = server_cx.new(|_| ());
        server_session.add_request_handler::<proto::Ping, _, _, _>(handler_entity.downgrade(), {
            let ping_count = ping_count.clone();
            move |_, _, _| {
                let count = ping_count.fetch_add(1, Ordering::SeqCst);
                let ping_gate = ping_gate.clone();
                async move {
                    if count >= 1 {
                        ping_gate.await.ok();
                    }
                    Ok(proto::Ack {})
                }
            }
        });
        drop(connect_guard);
        let remote_client = RemoteClient::connect_mock(opts, cx).await;
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
        assert!(ping_count.load(Ordering::SeqCst) >= 2);

        let shutdown = remote_client.update(cx, |client, cx| {
            client.shutdown_processes(
                Some(proto::ShutdownRemoteServer {}),
                cx.background_executor().clone(),
            )
        });
        let shutdown_task = cx.background_spawn(async move {
            if let Some(shutdown) = shutdown {
                shutdown.await;
            }
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(60));
        shutdown_task.await;
        cx.run_until_parked();
        drop(remote_client);
    }

    #[gpui::test]
    async fn remote_terminal_staging_survives_reconnect(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(|cx| cx.set_global(terminal::HeadlessTerminal(true)));
        let (release_reply, gate_rx) = oneshot::channel();
        let staging_gate = Arc::new(Mutex::new(Some(gate_rx.shared())));
        let flush_id = Arc::new(AtomicUsize::new(0));
        let flush_ack_seen = Arc::new(AtomicBool::new(false));
        let replayed_before_flush_ack = Arc::new(AtomicBool::new(false));
        let (remote_client, staged_requests) =
            init_gated_remote_client(cx, server_cx, staging_gate.clone(), {
                let flush_id = flush_id.clone();
                let flush_ack_seen = flush_ack_seen.clone();
                let replayed_before_flush_ack = replayed_before_flush_ack.clone();
                move |options, cx| {
                    remote::MockConnection::intercept_messages(
                        options,
                        cx,
                        {
                            let flush_id = flush_id.clone();
                            move |envelope| {
                                if matches!(
                                    envelope.payload,
                                    Some(proto::envelope::Payload::FlushBufferedMessages(_))
                                ) {
                                    flush_id.store(envelope.id as usize, Ordering::SeqCst);
                                }
                            }
                        },
                        move |envelope| {
                            let expected_flush_id = flush_id.load(Ordering::SeqCst);
                            if expected_flush_id != 0
                                && envelope.responding_to == Some(expected_flush_id as u32)
                            {
                                flush_ack_seen.store(true, Ordering::SeqCst);
                            }
                            if matches!(
                                envelope.payload,
                                Some(proto::envelope::Payload::StageRemoteCommandResponse(_))
                            ) && expected_flush_id != 0
                                && !flush_ack_seen.load(Ordering::SeqCst)
                            {
                                replayed_before_flush_ack.store(true, Ordering::SeqCst);
                            }
                        },
                    );
                }
            })
            .await;

        let launch = remote_client.update(cx, stage_login_shell);
        cx.run_until_parked();
        assert_eq!(
            staged_requests.read_with(server_cx, |requests, _| requests.len()),
            1
        );
        remote_client
            .update(cx, |client, cx| client.simulate_disconnect(cx))
            .await;
        *staging_gate.lock() = None;
        release_reply.send(()).ok();
        server_cx.run_until_parked();
        cx.run_until_parked();
        assert!(replayed_before_flush_ack.load(Ordering::SeqCst));
        let staged = launch.await.unwrap();
        let initial_token = take_staged_requests(&staged_requests, server_cx)[0]
            .token
            .clone();
        assert_eq!(
            staged.command.args.last().map(String::as_str),
            Some(initial_token.as_str())
        );

        let project = remote_project(remote_client.clone(), cx);
        let terminal = add_test_remote_terminal(
            &project,
            test_remote_launch("/repo/subdir"),
            &remote_client,
            staged.reservation,
            cx,
        );
        let (reconnect_slot, _observe_reconnect) = on_next_reconnect(&remote_client, cx, {
            let project = project.clone();
            let terminal = terminal.clone();
            move |client, cx| {
                let shells = (
                    client.read(cx).shell(),
                    client.read(cx).default_system_shell(),
                );
                let task = project.update(cx, |project, cx| {
                    project.clone_terminal(&terminal, cx, None)
                });
                (shells, task)
            }
        });
        remote_client
            .update(cx, |client, cx| client.simulate_disconnect(cx))
            .await;
        server_cx.run_until_parked();
        cx.run_until_parked();
        drop(_observe_reconnect);
        let ((shell, default_shell), clone_task) = reconnect_slot
            .lock()
            .take()
            .expect("clone_terminal should start while reconnecting");
        assert_eq!(
            (shell, default_shell),
            (Some(String::from("sh")), Some(String::from("sh")))
        );
        let cloned = clone_task.await.unwrap();
        let clone_requests = take_staged_requests(&staged_requests, server_cx);
        assert_eq!(clone_requests.len(), 1);
        assert_ne!(clone_requests[0].token, initial_token);

        let (shutdown_slot, _observe_shutdown) =
            on_next_reconnect(&remote_client, cx, |client, cx| {
                let launch = client.update(cx, stage_login_shell);
                let shutdown = client.update(cx, |client, cx| {
                    client.shutdown_processes(
                        None::<proto::ShutdownRemoteServer>,
                        cx.background_executor().clone(),
                    )
                });
                (launch, shutdown)
            });
        remote_client
            .update(cx, |client, cx| client.simulate_disconnect(cx))
            .await;
        cx.run_until_parked();
        let (shutdown_launch, shutdown_task) = shutdown_slot
            .lock()
            .take()
            .expect("stage_login_shell should start while reconnecting");
        if let Some(shutdown) = shutdown_task {
            shutdown.await;
        }
        server_cx.run_until_parked();
        cx.run_until_parked();
        drop(_observe_shutdown);
        assert_eq!(
            shutdown_launch
                .now_or_never()
                .map(|result| result.map(|_| ()).map_err(|error| error.to_string())),
            Some(Err(String::from("no remote connection")))
        );

        cx.update(|_| {
            drop(cloned);
            drop(terminal);
            drop(project);
        });
        cx.run_until_parked();
    }

    async fn init_remote_client(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
        configure_connection: impl FnOnce(&RemoteConnectionOptions, &mut App),
    ) -> (Entity<RemoteClient>, Entity<Vec<proto::StageRemoteCommand>>) {
        init_gated_remote_client(
            cx,
            server_cx,
            Arc::new(Mutex::new(None)),
            configure_connection,
        )
        .await
    }

    async fn init_gated_remote_client(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
        staging_gate: Arc<Mutex<Option<Shared<oneshot::Receiver<()>>>>>,
        configure_connection: impl FnOnce(&RemoteConnectionOptions, &mut App),
    ) -> (Entity<RemoteClient>, Entity<Vec<proto::StageRemoteCommand>>) {
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let staged_requests = server_cx.new(|_| Vec::new());
        server_session.add_request_handler::<proto::Ping, _, _, _>(
            staged_requests.downgrade(),
            |_, _, _| async { Ok(proto::Ack {}) },
        );
        server_session.add_request_handler(
            staged_requests.downgrade(),
            move |staged_requests, envelope: TypedEnvelope<proto::StageRemoteCommand>, mut cx| {
                staged_requests.update(&mut cx, |requests, _| requests.push(envelope.payload));
                let gate = staging_gate.lock().clone();
                async move {
                    if let Some(gate) = gate {
                        gate.await.ok();
                    }
                    Ok(proto::StageRemoteCommandResponse {
                        socket_path: String::from("/state/exec.sock"),
                    })
                }
            },
        );
        cx.update(|cx| configure_connection(&opts, cx));
        drop(connect_guard);
        (RemoteClient::connect_mock(opts, cx).await, staged_requests)
    }

    fn take_staged_requests(
        staged_requests: &Entity<Vec<proto::StageRemoteCommand>>,
        server_cx: &mut TestAppContext,
    ) -> Vec<proto::StageRemoteCommand> {
        staged_requests.update(server_cx, |requests, _| std::mem::take(requests))
    }

    fn test_remote_launch(working_dir: &str) -> RemoteShellLaunch {
        RemoteShellLaunch {
            program: None,
            args: Vec::new(),
            env: HashMap::from_iter([(
                String::from("ZED_ENV_TEST"),
                String::from("zed-terminal-canary"),
            )]),
            working_directory: Some(Arc::from(Path::new(working_dir))),
            activation_script: Vec::new(),
        }
    }

    fn add_test_remote_terminal(
        project: &Entity<Project>,
        remote_launch: RemoteShellLaunch,
        remote_client: &Entity<RemoteClient>,
        reservation: Option<StagedCommandReservation>,
        cx: &mut TestAppContext,
    ) -> Entity<Terminal> {
        project.update(cx, |project, cx| {
            project.add_remote_terminal(
                display_only_builder(cx),
                remote_launch,
                remote_client,
                reservation,
                cx,
            )
        })
    }

    fn on_next_reconnect<T: 'static>(
        remote_client: &Entity<RemoteClient>,
        cx: &mut TestAppContext,
        mut callback: impl FnMut(&Entity<RemoteClient>, &mut App) -> T + 'static,
    ) -> (Arc<Mutex<Option<T>>>, gpui::Subscription) {
        let slot = Arc::new(Mutex::new(None));
        let subscription = cx.update(|cx| {
            let slot = slot.clone();
            cx.observe(remote_client, move |client, cx| {
                if client.read(cx).connection_state() == ConnectionState::Reconnecting {
                    let mut slot = slot.lock();
                    if slot.is_none() {
                        *slot = Some(callback(&client, cx));
                    }
                }
            })
        });
        (slot, subscription)
    }

    fn remote_project(
        remote_client: Entity<RemoteClient>,
        cx: &mut TestAppContext,
    ) -> Entity<Project> {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            let client = client::Client::new(
                Arc::new(clock::FakeSystemClock::new()),
                http_client::FakeHttpClient::with_404_response(),
                cx,
            );
            let user_store = cx.new(|cx| client::UserStore::new(client.clone(), cx));
            Project::remote(
                remote_client,
                client,
                cx.new(|_| managed_resources::ManagedResourceStore::default()),
                user_store,
                Arc::new(language::LanguageRegistry::test(
                    cx.background_executor().clone(),
                )),
                fs::FakeFs::new(cx.background_executor().clone()),
                false,
                cx,
            )
        })
    }

    fn stage_login_shell(
        remote_client: &mut RemoteClient,
        cx: &mut Context<RemoteClient>,
    ) -> Task<Result<StagedLaunch>> {
        remote_client.build_staged_command(
            None,
            Vec::new(),
            HashMap::default(),
            None,
            Interactive::Yes,
            cx,
        )
    }

    fn record_client_messages(
        options: &RemoteConnectionOptions,
        sent_messages: Arc<Mutex<Vec<proto::envelope::Payload>>>,
        cx: &mut App,
    ) {
        remote::MockConnection::intercept_messages(
            options,
            cx,
            move |envelope| {
                if let Some(payload) = &envelope.payload {
                    sent_messages.lock().push(payload.clone());
                }
            },
            |_| {},
        )
    }

    fn released_tokens(sent_messages: &Mutex<Vec<proto::envelope::Payload>>) -> Vec<String> {
        sent_messages
            .lock()
            .iter()
            .filter_map(|payload| match payload {
                proto::envelope::Payload::ReleaseStagedCommand(release) => {
                    Some(release.token.clone())
                }
                _ => None,
            })
            .collect()
    }

    fn expected_mock_staged_shell(working_dir: &str, token: &str, title: String) -> Shell {
        #[cfg(unix)]
        let (program, prefix) = ("/bin/sh", &["-c", "exit 0", "mock"][..]);
        #[cfg(not(unix))]
        let (program, prefix) = ("cmd.exe", &["/C", "exit", "0", "mock"][..]);
        let args = prefix
            .iter()
            .copied()
            .chain([
                "-t",
                "-w",
                working_dir,
                "remote-server",
                "exec",
                "--socket",
                "/state/exec.sock",
                "--token",
                token,
            ])
            .map(String::from)
            .collect::<Vec<_>>();
        Shell::WithArguments {
            program: String::from(program),
            args,
            title_override: Some(title),
        }
    }

    fn display_only_builder(cx: &App) -> TerminalBuilder {
        TerminalBuilder::new_display_only(
            terminal::terminal_settings::CursorShape::default(),
            terminal::terminal_settings::AlternateScroll::On,
            None,
            0,
            cx.background_executor(),
            util::paths::PathStyle::Unix,
        )
    }
}
