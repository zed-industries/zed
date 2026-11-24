use anyhow::{Context as _, bail};
use futures::{FutureExt, StreamExt as _, channel::mpsc, future::Shared};
use language::Buffer;
use remote::RemoteClient;
use rpc::proto::{self, REMOTE_SERVER_PROJECT_ID};
use std::{
    cell::Cell,
    collections::VecDeque,
    path::Path,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use task::{Shell, shell_to_proto};
use util::{ResultExt, command::new_command};
use worktree::Worktree;

use collections::HashMap;
use gpui::{App, AppContext as _, Context, Entity, EventEmitter, Task, WeakEntity};
use settings::Settings as _;

use crate::{
    project_settings::{DirenvSettings, ProjectSettings},
    worktree_store::WorktreeStore,
};

type EnvironmentTask = Shared<Task<Option<HashMap<String, String>>>>;

// Each consecutive retryable failure doubles the cooldown, so a shell that always hangs doesn't
// stall a caller for the full capture timeout every time the cooldown expires.
const INITIAL_ENVIRONMENT_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_ENVIRONMENT_RETRY_COOLDOWN: Duration = Duration::from_secs(10 * 60);

struct CachedEnvironment {
    task: EnvironmentTask,
    retry_at: Rc<Cell<Option<Instant>>>,
    /// Applied if `task` fails with a retryable error.
    cooldown: Duration,
}

#[derive(Default)]
struct EnvironmentCache(HashMap<(Shell, Arc<Path>), CachedEnvironment>);

impl EnvironmentCache {
    fn get_or_load<F>(
        &mut self,
        shell: &Shell,
        directory: &Arc<Path>,
        cx: &mut App,
        is_retryable: fn(&anyhow::Error) -> bool,
        load: impl FnOnce(&mut App) -> F,
    ) -> EnvironmentTask
    where
        F: Future<Output = anyhow::Result<HashMap<String, String>>> + 'static,
    {
        let key = (shell.clone(), directory.clone());
        let mut cooldown = INITIAL_ENVIRONMENT_RETRY_COOLDOWN;
        if let Some(entry) = self.0.get(&key) {
            match entry.retry_at.get() {
                Some(deadline) if cx.background_executor().now() >= deadline => {
                    cooldown = entry
                        .cooldown
                        .saturating_mul(2)
                        .min(MAX_ENVIRONMENT_RETRY_COOLDOWN);
                }
                _ => return entry.task.clone(),
            }
        }

        let future = load(cx);
        let directory = directory.clone();
        let retry_at = Rc::new(Cell::new(None));
        let on_failure = retry_at.clone();
        let task = cx
            .spawn(async move |cx| match future.await {
                Ok(environment) => Some(environment),
                Err(error) => {
                    if is_retryable(&error) {
                        on_failure.set(Some(cx.background_executor().now() + cooldown));
                    }
                    log::error!(
                        "Failed to load shell environment for directory {directory:?}: {error:#}"
                    );
                    None
                }
            })
            .shared();
        self.0.insert(
            key,
            CachedEnvironment {
                task: task.clone(),
                retry_at,
                cooldown,
            },
        );
        task
    }
}

pub struct ProjectEnvironment {
    cli_environment: Option<HashMap<String, String>>,
    local_environments: EnvironmentCache,
    remote_environments: EnvironmentCache,
    environment_error_messages: VecDeque<String>,
    environment_error_messages_tx: mpsc::UnboundedSender<String>,
    worktree_store: WeakEntity<WorktreeStore>,
    remote_client: Option<WeakEntity<RemoteClient>>,
    is_remote_project: bool,
    _tasks: Vec<Task<()>>,
}

pub enum ProjectEnvironmentEvent {
    ErrorsUpdated,
}

impl EventEmitter<ProjectEnvironmentEvent> for ProjectEnvironment {}

impl ProjectEnvironment {
    pub fn new(
        cli_environment: Option<HashMap<String, String>>,
        worktree_store: WeakEntity<WorktreeStore>,
        remote_client: Option<WeakEntity<RemoteClient>>,
        is_remote_project: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded();
        let task = cx.spawn(async move |this, cx| {
            while let Some(message) = rx.next().await {
                this.update(cx, |this, cx| {
                    this.environment_error_messages.push_back(message);
                    cx.emit(ProjectEnvironmentEvent::ErrorsUpdated);
                })
                .ok();
            }
        });
        Self {
            cli_environment,
            local_environments: Default::default(),
            remote_environments: Default::default(),
            environment_error_messages: Default::default(),
            environment_error_messages_tx: tx,
            worktree_store,
            remote_client,
            is_remote_project,
            _tasks: vec![task],
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn inherited_cli_environment(&self) -> Option<&HashMap<String, String>> {
        self.cli_environment.as_ref()
    }

    /// Returns the inherited CLI environment, if this project was opened from the Zed CLI.
    pub(crate) fn get_cli_environment(&self) -> Option<HashMap<String, String>> {
        if cfg!(any(test, feature = "test-support")) {
            return Some(HashMap::default());
        }
        if let Some(mut env) = self.cli_environment.clone() {
            set_origin_marker(&mut env, EnvironmentOrigin::Cli);
            Some(env)
        } else {
            None
        }
    }

    pub fn buffer_environment(
        &mut self,
        buffer: &Entity<Buffer>,
        worktree_store: &Entity<WorktreeStore>,
        cx: &mut Context<Self>,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        let Some(worktree) = buffer
            .read(cx)
            .file()
            .map(|f| f.worktree_id(cx))
            .and_then(|worktree_id| worktree_store.read(cx).worktree_for_id(worktree_id, cx))
        else {
            return Task::ready(None).shared();
        };
        self.worktree_environment(worktree, cx)
    }

    pub fn worktree_environment(
        &mut self,
        worktree: Entity<Worktree>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        let worktree = worktree.read(cx);
        let mut abs_path = worktree.abs_path();
        if worktree.is_single_file() {
            let Some(parent) = abs_path.parent() else {
                return Task::ready(None).shared();
            };
            abs_path = parent.into();
        }

        let remote_client = self.remote_client.as_ref().and_then(|it| it.upgrade());
        match remote_client {
            Some(remote_client) => remote_client.read(cx).shell().map(|shell| {
                self.remote_directory_environment(
                    &Shell::Program(shell),
                    abs_path,
                    remote_client,
                    cx,
                )
            }),
            None if self.is_remote_project => {
                Some(self.local_directory_environment(&Shell::System, abs_path, cx))
            }
            None => Some(self.local_directory_environment(&Shell::System, abs_path, cx)),
        }
        .unwrap_or_else(|| Task::ready(None).shared())
    }

    pub fn directory_environment(
        &mut self,
        abs_path: Arc<Path>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        let remote_client = self.remote_client.as_ref().and_then(|it| it.upgrade());
        match remote_client {
            Some(remote_client) => remote_client.read(cx).shell().map(|shell| {
                self.remote_directory_environment(
                    &Shell::Program(shell),
                    abs_path,
                    remote_client,
                    cx,
                )
            }),
            None if self.is_remote_project => {
                Some(self.local_directory_environment(&Shell::System, abs_path, cx))
            }
            None => self
                .worktree_store
                .read_with(cx, |worktree_store, cx| {
                    worktree_store.find_worktree(&abs_path, cx)
                })
                .ok()
                .map(|_| self.local_directory_environment(&Shell::System, abs_path, cx)),
        }
        .unwrap_or_else(|| Task::ready(None).shared())
    }

    /// Returns the project environment using the default worktree path.
    /// This ensures that project-specific environment variables (e.g. from `.envrc`)
    /// are loaded from the project directory rather than the home directory.
    pub fn default_environment(
        &mut self,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        let abs_path = self
            .worktree_store
            .read_with(cx, |worktree_store, cx| {
                crate::Project::default_visible_worktree_paths(worktree_store, cx)
                    .into_iter()
                    .next()
            })
            .ok()
            .flatten()
            .map(|path| Arc::<Path>::from(path))
            .unwrap_or_else(|| paths::home_dir().as_path().into());
        self.local_directory_environment(&Shell::System, abs_path, cx)
    }

    /// Returns the project environment, if possible.
    /// If the project was opened from the CLI, then the inherited CLI environment is returned.
    /// If it wasn't opened from the CLI, and an absolute path is given, then a shell is spawned in
    /// that directory, to get environment variables as if the user has `cd`'d there.
    pub fn local_directory_environment(
        &mut self,
        shell: &Shell,
        abs_path: Arc<Path>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if let Some(cli_environment) = self.get_cli_environment() {
            log::debug!("using project environment variables from CLI");
            return Task::ready(Some(cli_environment)).shared();
        }

        self.local_environments.get_or_load(
            shell,
            &abs_path,
            cx,
            |error| error.is::<util::shell_env::CaptureTimedOut>(),
            |cx| {
                let load_direnv = ProjectSettings::get_global(cx).load_direnv.clone();
                let capture = cx.background_spawn(load_directory_shell_environment(
                    shell.clone(),
                    abs_path.clone(),
                    load_direnv,
                    self.environment_error_messages_tx.clone(),
                ));
                let directory = abs_path.clone();
                async move {
                    let mut environment = capture.await?;
                    let path = environment.get("PATH").map(String::as_str).unwrap_or_default();
                    log::debug!("using project environment variables shell launched in {directory:?}. PATH={path:?}");
                    set_origin_marker(&mut environment, EnvironmentOrigin::WorktreeShell);
                    Ok(environment)
                }
            },
        )
    }

    pub fn remote_directory_environment(
        &mut self,
        shell: &Shell,
        abs_path: Arc<Path>,
        remote_client: Entity<RemoteClient>,
        cx: &mut App,
    ) -> Shared<Task<Option<HashMap<String, String>>>> {
        if cfg!(any(test, feature = "test-support")) {
            return Task::ready(Some(HashMap::default())).shared();
        }

        // The RPC doesn't distinguish a server-side capture timeout from other failures.
        self.remote_environments.get_or_load(
            shell,
            &abs_path,
            cx,
            |_| true,
            |cx| {
                let response =
                    remote_client
                        .read(cx)
                        .proto_client()
                        .request(proto::GetDirectoryEnvironment {
                            project_id: REMOTE_SERVER_PROJECT_ID,
                            shell: Some(shell_to_proto(shell.clone())),
                            directory: abs_path.to_string_lossy().to_string(),
                        });
                cx.background_spawn(
                    async move { Ok(response.await?.environment.into_iter().collect()) },
                )
            },
        )
    }

    pub fn peek_environment_error(&self) -> Option<&String> {
        self.environment_error_messages.front()
    }

    pub fn pop_environment_error(&mut self) -> Option<String> {
        self.environment_error_messages.pop_front()
    }
}

fn set_origin_marker(env: &mut HashMap<String, String>, origin: EnvironmentOrigin) {
    env.insert(ZED_ENVIRONMENT_ORIGIN_MARKER.to_string(), origin.into());
}

const ZED_ENVIRONMENT_ORIGIN_MARKER: &str = "ZED_ENVIRONMENT";

enum EnvironmentOrigin {
    Cli,
    WorktreeShell,
}

impl From<EnvironmentOrigin> for String {
    fn from(val: EnvironmentOrigin) -> Self {
        match val {
            EnvironmentOrigin::Cli => "cli".into(),
            EnvironmentOrigin::WorktreeShell => "worktree-shell".into(),
        }
    }
}

async fn load_directory_shell_environment(
    shell: Shell,
    abs_path: Arc<Path>,
    load_direnv: DirenvSettings,
    tx: mpsc::UnboundedSender<String>,
) -> anyhow::Result<HashMap<String, String>> {
    if let DirenvSettings::Disabled = load_direnv {
        return Ok(HashMap::default());
    }

    let meta = smol::fs::metadata(&abs_path).await.with_context(|| {
        tx.unbounded_send(format!("Failed to open {}", abs_path.display()))
            .ok();
        format!("stat {abs_path:?}")
    })?;

    let dir = if meta.is_dir() {
        abs_path.clone()
    } else {
        abs_path
            .parent()
            .with_context(|| {
                tx.unbounded_send(format!("Failed to open {}", abs_path.display()))
                    .ok();
                format!("getting parent of {abs_path:?}")
            })?
            .into()
    };

    let (shell, args) = shell.program_and_args();
    let mut envs = util::shell_env::capture(shell.clone(), args, abs_path)
        .await
        .map_err(|error| {
            // Other capture errors can include shell output, which may contain environment values.
            let message = match error.downcast_ref::<util::shell_env::CaptureTimedOut>() {
                Some(timed_out) => timed_out.to_string(),
                None => "Failed to load environment variables".to_string(),
            };
            tx.unbounded_send(message).ok();
            error.context(format!("capturing shell environment with {shell:?}"))
        })?;

    if cfg!(target_os = "windows")
        && let Some(path) = envs.remove("Path")
    {
        // windows env vars are case-insensitive, so normalize the path var
        // so we can just assume `PATH` in other places
        envs.insert("PATH".into(), path);
    }
    // If the user selects `Direct` for direnv, it would set an environment
    // variable that later uses to know that it should not run the hook.
    // We would include in `.envs` call so it is okay to run the hook
    // even if direnv direct mode is enabled.
    let direnv_environment = match load_direnv {
        DirenvSettings::ShellHook => None,
        DirenvSettings::Disabled => bail!("direnv integration is disabled"),
        // Note: direnv is not available on Windows, so we skip direnv processing
        // and just return the shell environment
        DirenvSettings::Direct if cfg!(target_os = "windows") => None,
        DirenvSettings::Direct => load_direnv_environment(&envs, &dir)
            .await
            .with_context(|| {
                tx.unbounded_send("Failed to load direnv environment".into())
                    .ok();
                "load direnv environment"
            })
            .log_err(),
    };
    if let Some(direnv_environment) = direnv_environment {
        for (key, value) in direnv_environment {
            if let Some(value) = value {
                envs.insert(key, value);
            } else {
                envs.remove(&key);
            }
        }
    }

    Ok(envs)
}

async fn load_direnv_environment(
    env: &HashMap<String, String>,
    dir: &Path,
) -> anyhow::Result<HashMap<String, Option<String>>> {
    let Some(direnv_path) = which::which("direnv").ok() else {
        return Ok(HashMap::default());
    };

    let args = &["export", "json"];
    let direnv_output = new_command(&direnv_path)
        .args(args)
        .envs(env)
        .env("TERM", "dumb")
        .current_dir(dir)
        .output()
        .await
        .context("running direnv")?;

    if !direnv_output.status.success() {
        bail!(
            "Loading direnv environment failed ({}), stderr: {}",
            direnv_output.status,
            String::from_utf8_lossy(&direnv_output.stderr)
        );
    }

    let output = String::from_utf8_lossy(&direnv_output.stdout);
    if output.is_empty() {
        // direnv outputs nothing when it has no changes to apply to environment variables
        return Ok(HashMap::default());
    }

    serde_json::from_str(&output).context("parsing direnv json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn timed_out_environment_is_retried_on_demand_after_cooldown(cx: &mut TestAppContext) {
        let mut cache = EnvironmentCache::default();
        let directory: Arc<Path> = Path::new("worktree").into();
        let (finish, capture) = futures::channel::oneshot::channel();
        let first = cx.update(|cx| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| true,
                |_| async move { capture.await? },
            )
        });
        let cached = |cache: &mut EnvironmentCache, cx: &mut App| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| true,
                |_| async { panic!("unexpected environment reload") },
            )
        };

        // A long-running attempt is shared; its cooldown starts at failure, not at spawn.
        cx.executor()
            .advance_clock(INITIAL_ENVIRONMENT_RETRY_COOLDOWN);
        assert!(first.ptr_eq(&cx.update(|cx| cached(&mut cache, cx))));
        finish
            .send(Err(anyhow::anyhow!("capture timed out")))
            .expect("cache dropped the in-flight capture");
        assert_eq!(first.await, None);
        cx.executor()
            .advance_clock(INITIAL_ENVIRONMENT_RETRY_COOLDOWN - Duration::from_millis(1));
        assert_eq!(cx.update(|cx| cached(&mut cache, cx)).await, None);

        cx.executor().advance_clock(Duration::from_millis(1));
        let retry = cx.update(|cx| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| true,
                |_| async { Ok(HashMap::default()) },
            )
        });
        assert!(retry.ptr_eq(&cx.update(|cx| cached(&mut cache, cx))));
        assert_eq!(retry.await, Some(HashMap::default()));
        cx.executor()
            .advance_clock(INITIAL_ENVIRONMENT_RETRY_COOLDOWN);
        assert_eq!(
            cx.update(|cx| cached(&mut cache, cx)).await,
            Some(HashMap::default())
        );
    }

    #[gpui::test]
    async fn consecutive_retryable_failures_back_off_up_to_a_cap(cx: &mut TestAppContext) {
        let mut cache = EnvironmentCache::default();
        let directory: Arc<Path> = Path::new("worktree").into();
        let attempts = Rc::new(Cell::new(0));
        let fail = |cache: &mut EnvironmentCache, cx: &mut App| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| true,
                |_| {
                    attempts.set(attempts.get() + 1);
                    async { bail!("capture timed out") }
                },
            )
        };

        assert_eq!(cx.update(|cx| fail(&mut cache, cx)).await, None);
        for (failures, seconds) in [30, 60, 120, 240, 480, 600, 600].into_iter().enumerate() {
            let cooldown = Duration::from_secs(seconds);
            cx.executor()
                .advance_clock(cooldown - Duration::from_millis(1));
            assert_eq!(cx.update(|cx| fail(&mut cache, cx)).await, None);
            assert_eq!(attempts.get(), failures + 1, "retried before {cooldown:?}");

            cx.executor().advance_clock(Duration::from_millis(1));
            assert_eq!(cx.update(|cx| fail(&mut cache, cx)).await, None);
            assert_eq!(
                attempts.get(),
                failures + 2,
                "did not retry after {cooldown:?}"
            );
        }
    }

    #[gpui::test]
    async fn permanent_environment_errors_stay_cached(cx: &mut TestAppContext) {
        let mut cache = EnvironmentCache::default();
        let directory: Arc<Path> = Path::new("worktree").into();
        let first = cx.update(|cx| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| false,
                |_| async { bail!("invalid shell") },
            )
        });
        assert_eq!(first.await, None);
        cx.executor()
            .advance_clock(INITIAL_ENVIRONMENT_RETRY_COOLDOWN);
        let next = cx.update(|cx| {
            cache.get_or_load(
                &Shell::System,
                &directory,
                cx,
                |_| false,
                |_| async { Ok(HashMap::default()) },
            )
        });
        assert_eq!(next.await, None);
    }
}
