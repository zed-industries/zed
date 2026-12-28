use anyhow::{Context as _, Result};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, StreamExt as _,
    channel::mpsc::{self},
    io::BufReader,
};
use gpui::{App, Entity, EntityId, Task, Window};
use jupyter_protocol::{
    ExecutionState, JupyterKernelspec, JupyterMessage, KernelInfoReply,
    connection_info::{ConnectionInfo, Transport},
};
use jupyter_zmq_client::dirs;
use project::{Fs, Project, WorktreeId};
use smol::net::TcpListener;
use std::{
    env,
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
};

use uuid::Uuid;

use super::{KernelSession, PythonEnvKernelSpecification, RunningKernel, start_kernel_tasks};

#[derive(Debug, Clone)]
pub struct LocalKernelSpecification {
    pub name: String,
    pub path: PathBuf,
    pub kernelspec: JupyterKernelspec,
}

pub enum NativeKernelSpecification {
    Jupyter(LocalKernelSpecification),
    PythonEnv(PythonEnvKernelSpecification),
}

impl NativeKernelSpecification {
    fn name(&self) -> &str {
        match self {
            Self::Jupyter(spec) => &spec.name,
            Self::PythonEnv(spec) => &spec.name,
        }
    }

    async fn command(
        &self,
        connection_path: &PathBuf,
        working_directory: &Path,
        executor: &gpui::BackgroundExecutor,
        project_environment: &HashMap<String, String>,
    ) -> Result<std::process::Command> {
        let mut cmd = match self {
            Self::Jupyter(spec) => spec.command(connection_path, project_environment)?,
            Self::PythonEnv(spec) => spec.as_local_spec().launch_command(connection_path)?,
        };
        cmd.current_dir(working_directory);

        if let Self::PythonEnv(spec) = self {
            spec.configure_launch_environment(&mut cmd, project_environment, executor)
                .await;
        } else if let Self::Jupyter(spec) = self
            && spec
                .kernelspec
                .language
                .to_ascii_lowercase()
                .starts_with("python")
        {
            cmd.env_remove("PYTHONEXECUTABLE");
            cmd.env_remove("__PYVENV_LAUNCHER__");
        }
        Ok(cmd)
    }
}

impl PartialEq for LocalKernelSpecification {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.path == other.path
    }
}

impl Eq for LocalKernelSpecification {}

impl LocalKernelSpecification {
    #[must_use]
    fn command(
        &self,
        connection_path: &PathBuf,
        project_environment: &HashMap<String, String>,
    ) -> Result<std::process::Command> {
        let mut cmd = self.launch_command(connection_path)?;
        cmd.envs(project_environment);
        if let Some(env) = &self.kernelspec.env {
            log::info!(
                "LocalKernelSpecification: applying env to command: {:?}",
                env.keys()
            );
            cmd.envs(env);
        }
        Ok(cmd)
    }

    fn launch_command(&self, connection_path: &Path) -> Result<std::process::Command> {
        let argv = &self.kernelspec.argv;

        anyhow::ensure!(!argv.is_empty(), "Empty argv in kernelspec {}", self.name);
        anyhow::ensure!(argv.len() >= 2, "Invalid argv in kernelspec {}", self.name);
        anyhow::ensure!(
            argv.iter().any(|arg| arg == "{connection_file}"),
            "Missing 'connection_file' in argv in kernelspec {}",
            self.name
        );

        let mut cmd = util::command::new_std_command(&argv[0]);

        for arg in &argv[1..] {
            if arg == "{connection_file}" {
                cmd.arg(connection_path);
            } else {
                cmd.arg(arg);
            }
        }

        Ok(cmd)
    }
}

fn spawn_kernel(command: std::process::Command) -> Result<util::process::Child> {
    let executable = command.get_program().to_owned();
    util::process::Child::spawn(
        command,
        std::process::Stdio::piped(),
        std::process::Stdio::piped(),
        std::process::Stdio::piped(),
    )
    .map_err(|error| {
        // The original context includes the command's environment, so don't retain its error chain.
        anyhow::anyhow!(
            "Failed to start kernel {executable:?}: {}",
            error.root_cause()
        )
    })
}

// Find a set of open ports. This creates a listener with port set to 0. The listener will be closed at the end when it goes out of scope.
// There's a race condition between closing the ports and usage by a kernel, but it's inherent to the Jupyter protocol.
async fn peek_ports(ip: IpAddr) -> Result<[u16; 5]> {
    let mut addr_zeroport: SocketAddr = SocketAddr::new(ip, 0);
    addr_zeroport.set_port(0);
    let mut ports: [u16; 5] = [0; 5];
    for i in 0..5 {
        let listener = TcpListener::bind(addr_zeroport).await?;
        let addr = listener.local_addr()?;
        ports[i] = addr.port();
    }
    Ok(ports)
}

pub struct NativeRunningKernel {
    pub process: util::process::Child,
    connection_path: PathBuf,
    _process_status_task: Option<Task<()>>,
    pub working_directory: PathBuf,
    pub request_tx: mpsc::Sender<JupyterMessage>,
    pub stdin_tx: mpsc::Sender<JupyterMessage>,
    pub execution_state: ExecutionState,
    pub kernel_info: Option<KernelInfoReply>,
}

impl Debug for NativeRunningKernel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningKernel")
            .field("process", &*self.process)
            .finish()
    }
}

impl NativeRunningKernel {
    pub fn new<S: KernelSession + 'static>(
        kernel_specification: NativeKernelSpecification,
        entity_id: EntityId,
        working_directory: PathBuf,
        project: Option<Entity<Project>>,
        worktree_id: Option<WorktreeId>,
        fs: Arc<dyn Fs>,
        // todo: convert to weak view
        session: Entity<S>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Box<dyn RunningKernel>>> {
        // Native kernels run on this machine, even when selected from a remote project.
        let project_environment = project.and_then(|project| {
            super::local_kernel_environment(&project, worktree_id, &working_directory, cx)
        });
        window.spawn(cx, async move |cx| {
            let ip = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
            let ports = peek_ports(ip).await?;

            let connection_info = ConnectionInfo {
                transport: Transport::TCP,
                ip: ip.to_string(),
                stdin_port: ports[0],
                control_port: ports[1],
                hb_port: ports[2],
                shell_port: ports[3],
                iopub_port: ports[4],
                signature_scheme: "hmac-sha256".to_string(),
                key: uuid::Uuid::new_v4().to_string(),
                kernel_name: Some(format!("zed-{}", kernel_specification.name())),
            };

            let runtime_dir = dirs::runtime_dir();
            fs.create_dir(&runtime_dir)
                .await
                .with_context(|| format!("Failed to create jupyter runtime dir {runtime_dir:?}"))?;
            let connection_path = runtime_dir.join(format!("kernel-zed-{entity_id}.json"));
            let content = serde_json::to_string(&connection_info)?;
            fs.atomic_write(connection_path.clone(), content).await?;

            let project_environment = if let Some(project_environment) = project_environment {
                project_environment.await.unwrap_or_default()
            } else {
                HashMap::default()
            };

            let cmd = kernel_specification
                .command(
                    &connection_path,
                    &working_directory,
                    cx.background_executor(),
                    &project_environment,
                )
                .await?;

            let mut process = spawn_kernel(cmd)?;

            let session_id = Uuid::new_v4().to_string();

            let iopub_socket = jupyter_zmq_client::create_client_iopub_connection(
                &connection_info,
                "",
                &session_id,
            )
            .await?;
            let control_socket =
                jupyter_zmq_client::create_client_control_connection(&connection_info, &session_id)
                    .await?;

            let peer_identity = jupyter_zmq_client::peer_identity_for_session(&session_id)?;
            let shell_socket = jupyter_zmq_client::create_client_shell_connection_with_identity(
                &connection_info,
                &session_id,
                peer_identity.clone(),
            )
            .await?;
            let stdin_socket = jupyter_zmq_client::create_client_stdin_connection_with_identity(
                &connection_info,
                &session_id,
                peer_identity,
            )
            .await?;

            let (request_tx, stdin_tx) = start_kernel_tasks(
                session.clone(),
                iopub_socket,
                shell_socket,
                control_socket,
                stdin_socket,
                cx,
            );

            let stderr = process.stderr.take();
            let stdout = process.stdout.take();

            cx.spawn(async move |_cx| {
                use futures::future::Either;

                let stderr_lines = match stderr {
                    Some(s) => Either::Left(
                        BufReader::new(s)
                            .lines()
                            .map(|line| (log::Level::Error, line)),
                    ),
                    None => Either::Right(futures::stream::empty()),
                };
                let stdout_lines = match stdout {
                    Some(s) => Either::Left(
                        BufReader::new(s)
                            .lines()
                            .map(|line| (log::Level::Info, line)),
                    ),
                    None => Either::Right(futures::stream::empty()),
                };
                let mut lines = futures::stream::select(stderr_lines, stdout_lines);
                while let Some((level, Ok(line))) = lines.next().await {
                    log::log!(level, "kernel: {}", line);
                }
            })
            .detach();

            let status = process.status();

            let process_status_task = cx.spawn(async move |cx| {
                let error_message = match status.await {
                    Ok(status) => {
                        if status.success() {
                            log::info!("kernel process exited successfully");
                            return;
                        }

                        format!("kernel process exited with status: {:?}", status)
                    }
                    Err(err) => {
                        format!("kernel process exited with error: {:?}", err)
                    }
                };

                log::error!("{}", error_message);

                session.update(cx, |session, cx| {
                    session.kernel_errored(error_message, cx);

                    cx.notify();
                });
            });

            anyhow::Ok(Box::new(Self {
                process,
                request_tx,
                stdin_tx,
                working_directory,
                _process_status_task: Some(process_status_task),
                connection_path,
                execution_state: ExecutionState::Idle,
                kernel_info: None,
            }) as Box<dyn RunningKernel>)
        })
    }
}

impl RunningKernel for NativeRunningKernel {
    fn request_tx(&self) -> mpsc::Sender<JupyterMessage> {
        self.request_tx.clone()
    }

    fn stdin_tx(&self) -> mpsc::Sender<JupyterMessage> {
        self.stdin_tx.clone()
    }

    fn working_directory(&self) -> &PathBuf {
        &self.working_directory
    }

    fn execution_state(&self) -> &ExecutionState {
        &self.execution_state
    }

    fn set_execution_state(&mut self, state: ExecutionState) {
        self.execution_state = state;
    }

    fn kernel_info(&self) -> Option<&KernelInfoReply> {
        self.kernel_info.as_ref()
    }

    fn set_kernel_info(&mut self, info: KernelInfoReply) {
        self.kernel_info = Some(info);
    }

    fn force_shutdown(&mut self, _window: &mut Window, _cx: &mut App) -> Task<anyhow::Result<()>> {
        self.kill();
        Task::ready(Ok(()))
    }

    fn kill(&mut self) {
        self._process_status_task.take();
        self.request_tx.close_channel();
        self.stdin_tx.close_channel();
        self.process.kill().ok();
    }
}

impl Drop for NativeRunningKernel {
    fn drop(&mut self) {
        std::fs::remove_file(&self.connection_path).ok();
        self.kill();
    }
}

async fn read_kernelspec_at(
    // Path should be a directory to a jupyter kernelspec, as in
    // /usr/local/share/jupyter/kernels/python3
    kernel_dir: PathBuf,
    fs: &dyn Fs,
) -> Result<LocalKernelSpecification> {
    let path = kernel_dir;
    let kernel_name = if let Some(kernel_name) = path.file_name() {
        kernel_name.to_string_lossy().into_owned()
    } else {
        anyhow::bail!("Invalid kernelspec directory: {path:?}");
    };

    if !fs.is_dir(path.as_path()).await {
        anyhow::bail!("Not a directory: {path:?}");
    }

    let expected_kernel_json = path.join("kernel.json");
    let spec = fs.load(expected_kernel_json.as_path()).await?;
    let spec = serde_json::from_str::<JupyterKernelspec>(&spec)?;

    Ok(LocalKernelSpecification {
        name: kernel_name,
        path,
        kernelspec: spec,
    })
}

/// Read a directory of kernelspec directories
async fn read_kernels_dir(path: PathBuf, fs: &dyn Fs) -> Result<Vec<LocalKernelSpecification>> {
    let mut kernelspec_dirs = fs.read_dir(&path).await?;

    let mut valid_kernelspecs = Vec::new();
    while let Some(path) = kernelspec_dirs.next().await {
        match path {
            Ok(path) => {
                if fs.is_dir(path.as_path()).await
                    && let Ok(kernelspec) = read_kernelspec_at(path, fs).await
                {
                    valid_kernelspecs.push(kernelspec);
                }
            }
            Err(err) => log::warn!("Error reading kernelspec directory: {err:?}"),
        }
    }

    Ok(valid_kernelspecs)
}

pub async fn local_kernel_specifications(fs: Arc<dyn Fs>) -> Result<Vec<LocalKernelSpecification>> {
    let mut data_dirs = dirs::data_dirs();

    // Pick up any kernels from conda or conda environment
    if let Ok(conda_prefix) = env::var("CONDA_PREFIX") {
        let conda_prefix = PathBuf::from(conda_prefix);
        let conda_data_dir = conda_prefix.join("share").join("jupyter");
        data_dirs.push(conda_data_dir);
    }

    // Search for kernels inside the base python environment
    let command = util::command::new_command("python")
        .arg("-c")
        .arg("import sys; print(sys.prefix)")
        .output()
        .await;

    if let Ok(command) = command
        && command.status.success()
    {
        let python_prefix = String::from_utf8(command.stdout);
        if let Ok(python_prefix) = python_prefix {
            let python_prefix = PathBuf::from(python_prefix.trim());
            let python_data_dir = python_prefix.join("share").join("jupyter");
            data_dirs.push(python_data_dir);
        }
    }

    let kernel_dirs = data_dirs
        .iter()
        .map(|dir| dir.join("kernels"))
        .map(|path| read_kernels_dir(path, fs.as_ref()))
        .collect::<Vec<_>>();

    let kernel_dirs = futures::future::join_all(kernel_dirs).await;
    let kernel_dirs = kernel_dirs
        .into_iter()
        .filter_map(Result::ok)
        .flatten()
        .collect::<Vec<_>>();

    Ok(kernel_dirs)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::kernels::IpykernelAvailability;

    use gpui::TestAppContext;
    use project::FakeFs;
    use serde_json::json;

    #[gpui::test]
    async fn test_native_command_python_launcher_variables(cx: &mut TestAppContext) {
        let root = std::env::temp_dir();
        let environment: collections::HashMap<_, _> = [
            ("PYTHONEXECUTABLE".into(), "project".into()),
            ("__PYVENV_LAUNCHER__".into(), "project".into()),
        ]
        .into_iter()
        .collect();
        for (language, python) in [
            ("python", true),
            ("Python3", true),
            ("PYTHON", true),
            ("r", false),
        ] {
            let specification = LocalKernelSpecification {
                name: "Test kernel".into(),
                path: root.join("missing-python"),
                kernelspec: JupyterKernelspec {
                    argv: vec!["missing-python".into(), "{connection_file}".into()],
                    display_name: "Test kernel".into(),
                    language: language.into(),
                    interrupt_mode: None,
                    metadata: None,
                    env: Some(std::collections::HashMap::from([
                        ("PYTHONEXECUTABLE".into(), "kernel".into()),
                        ("__PYVENV_LAUNCHER__".into(), "kernel".into()),
                    ])),
                },
            };
            let command = NativeKernelSpecification::Jupyter(specification)
                .command(
                    &root.join("connection.json"),
                    &root,
                    &cx.executor(),
                    &environment,
                )
                .await
                .unwrap();
            let variables: HashMap<_, _> = command.get_envs().collect();
            for key in ["PYTHONEXECUTABLE", "__PYVENV_LAUNCHER__"] {
                assert_eq!(
                    variables.get(std::ffi::OsStr::new(key)).copied(),
                    Some(if python {
                        None
                    } else {
                        Some(std::ffi::OsStr::new("kernel"))
                    }),
                    "{language}: {key}"
                );
            }
        }
    }

    #[test]
    fn test_command_applies_project_environment() {
        let specification = LocalKernelSpecification {
            name: "Python".into(),
            path: PathBuf::from("python"),
            kernelspec: JupyterKernelspec {
                argv: vec!["python".into(), "{connection_file}".into()],
                display_name: "Python".into(),
                language: "python".into(),
                interrupt_mode: None,
                metadata: None,
                env: Some(std::collections::HashMap::from([
                    ("KERNEL_ONLY".into(), "kernel".into()),
                    ("SHARED".into(), "kernel".into()),
                ])),
            },
        };
        let project_environment = [
            ("PROJECT_ONLY".into(), "project".into()),
            ("SHARED".into(), "project".into()),
        ]
        .into_iter()
        .collect();
        let command = specification
            .command(&PathBuf::from("connection.json"), &project_environment)
            .unwrap();
        let environment: HashMap<_, _> = command.get_envs().collect();
        assert_eq!(
            environment
                .get(std::ffi::OsStr::new("PROJECT_ONLY"))
                .copied()
                .flatten(),
            Some(std::ffi::OsStr::new("project"))
        );
        assert_eq!(
            environment
                .get(std::ffi::OsStr::new("KERNEL_ONLY"))
                .copied()
                .flatten(),
            Some(std::ffi::OsStr::new("kernel"))
        );
        assert_eq!(
            environment
                .get(std::ffi::OsStr::new("SHARED"))
                .copied()
                .flatten(),
            Some(std::ffi::OsStr::new("kernel"))
        );
    }

    #[gpui::test]
    async fn test_python_project_path(cx: &mut TestAppContext) {
        let root = std::env::temp_dir();
        let interpreter = root.join("zed-test-venv").join("python");
        let project_bin = root.join("zed-test-project-tools");
        let project_path = env::join_paths([&project_bin]).unwrap();
        let project_environment: collections::HashMap<_, _> = [(
            if cfg!(windows) { "Path" } else { "PATH" }.to_owned(),
            project_path.to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect();
        let specification = NativeKernelSpecification::PythonEnv(PythonEnvKernelSpecification {
            venv_path: Some(std::ffi::OsString::from("stale-discovery-path")),
            name: "Test Python".to_owned(),
            path: interpreter.clone(),
            ipykernel: IpykernelAvailability::Available,
            environment_kind: None,
            kernelspec: JupyterKernelspec {
                argv: vec![
                    interpreter.to_string_lossy().into_owned(),
                    "{connection_file}".into(),
                ],
                display_name: "Test Python".into(),
                language: "python".into(),
                interrupt_mode: None,
                metadata: None,
                env: None,
            },
        });
        let command = specification
            .command(
                &root.join("connection.json"),
                &root,
                &cx.executor(),
                &project_environment,
            )
            .await
            .unwrap();
        assert_eq!(command.get_current_dir(), Some(root.as_path()));
        let path = command
            .get_envs()
            .find_map(|(key, value)| {
                (key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH")))
                    .then_some(value)
                    .flatten()
            })
            .unwrap();
        assert_eq!(
            env::split_paths(path).collect::<Vec<_>>(),
            vec![interpreter.parent().unwrap().to_owned(), project_bin]
        );
    }

    #[test]
    fn test_spawn_error_does_not_expose_environment_or_arguments() {
        let executable_name = format!("zed-missing-interpreter-{}.exe", Uuid::new_v4());
        let executable = env::temp_dir().join(&executable_name);
        let expected_os_error =
            smol::process::Command::from(util::command::new_std_command(&executable))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .err()
                .expect("the test interpreter must not exist")
                .to_string();
        let mut command = util::command::new_std_command(&executable);
        command.env("PROJECT_VALUE", "private-project-environment-value");
        command.env("KERNEL_VALUE", "private-kernel-environment-value");
        command.arg("private-kernel-argument");

        let error = spawn_kernel(command)
            .err()
            .expect("launching the missing interpreter must fail");
        for message in [
            format!("{error}"),
            format!("{error:#}"),
            format!("{error:?}"),
        ] {
            assert!(message.contains(&executable_name));
            assert!(message.contains(&expected_os_error));
            for private_value in [
                "private-project-environment-value",
                "private-kernel-environment-value",
                "private-kernel-argument",
            ] {
                assert!(
                    !message.contains(private_value),
                    "kernel launch errors must not expose environment values or arguments"
                );
            }
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    fn test_ipykernel_availability_uses_launch_environment(cx: &mut TestAppContext) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let interpreter = root.join("python");
        fs::write(
            &interpreter,
            r#"#!/bin/sh
if [ "$1" = "-s" ]; then
    [ "$PYTHONHOME" = "alternate-home" ] && [ -z "${PYTHONPATH+x}" ] || exit 1
    printf '%s\n' 'ZED_KERNEL_ENV:{"PYTHONPATH":"shared"}'
elif [ "$1" = "-I" ]; then
    printf '%s\n' "ZED_KERNEL_ENV:{\"PYTHONPATH\":\"\${KERNEL_PATH}\"}"
elif [ "$1" = "-c" ]; then
    [ . -ef "$PROJECT_DIR" ] && [ -z "${PYTHONEXECUTABLE+x}${__PYVENV_LAUNCHER__+x}" ] || exit 1
    case "$PYTHONPATH" in
        shared) exit 0 ;;
        src) exit 10 ;;
        *) exit 1 ;;
    esac
else
    exit 1
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o700)).unwrap();
        let spec = PythonEnvKernelSpecification {
            name: "Test Python".into(),
            path: interpreter.clone(),
            venv_path: None,
            ipykernel: IpykernelAvailability::Unknown,
            environment_kind: None,
            kernelspec: JupyterKernelspec {
                argv: vec![
                    interpreter.to_string_lossy().into_owned(),
                    "{connection_file}".into(),
                ],
                display_name: "Test Python".into(),
                language: "python".into(),
                interrupt_mode: None,
                metadata: None,
                env: None,
            },
        };
        let executor = cx.executor();
        smol::block_on(async {
            for (path, home, effective_path, available) in [
                ("shared", "", "shared", IpykernelAvailability::Available),
                ("src", "", "src", IpykernelAvailability::Missing),
                ("broken", "", "broken", IpykernelAvailability::Unknown),
                (
                    "src",
                    "alternate-home",
                    "shared",
                    IpykernelAvailability::Available,
                ),
                (
                    "src",
                    "incompatible-home",
                    "src",
                    IpykernelAvailability::Missing,
                ),
            ] {
                let environment = HashMap::from_iter([
                    ("PROJECT_DIR".into(), root.to_string_lossy().into_owned()),
                    ("PYTHONHOME".into(), home.into()),
                    (
                        "PYTHONPATH".into(),
                        "inherited-by-the-launch-command".into(),
                    ),
                    ("KERNEL_PATH".into(), path.into()),
                    ("PYTHONEXECUTABLE".into(), "ignored".into()),
                    ("__PYVENV_LAUNCHER__".into(), "ignored".into()),
                ]);
                assert_eq!(
                    spec.check_ipykernel(Some(root), &environment, &executor)
                        .await,
                    available
                );
                let command = NativeKernelSpecification::PythonEnv(spec.clone())
                    .command(&root.join("connection.json"), root, &executor, &environment)
                    .await
                    .unwrap();
                assert_eq!(
                    command.get_envs().find(|(key, _)| *key == "PYTHONPATH"),
                    Some((
                        std::ffi::OsStr::new("PYTHONPATH"),
                        Some(std::ffi::OsStr::new(effective_path))
                    ))
                );
            }
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn test_python_kernel_launch_environment(cx: &mut TestAppContext) {
        use std::collections::HashMap;
        use std::fs;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let executor = cx.executor();
        smol::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let python_path = directory.path().join("python");
            let probe_output = directory.path().join("probe-output");
            let connection_path = directory.path().join("connection.json");

            fs::write(
                &python_path,
                r#"#!/bin/sh
if [ "$1" = "-I" ]; then
    if [ "${PYTHONEXECUTABLE+x}" = x ] || [ "$#" -ne 3 ] || [ "$2" != "-c" ]; then
        exit 1
    fi
    if [ "${__PYVENV_LAUNCHER__+x}" = x ]; then
        exit 1
    fi
    # A Python startup hook is allowed to consume stdin. There must be no
    # environment payload on it, and the inherited environment may change.
    if IFS= read -r input || [ -n "$input" ]; then
        exit 1
    fi
    if [ "$MARKER" != "inherited" ]; then
        exit 1
    fi
    export MARKER=startup

    printf '%s' "$PATH" > "$ZED_TEST_PROBE_OUTPUT.path"
    record=$(/bin/cat "$ZED_TEST_PROBE_OUTPUT")

case "$record" in
    probe-timeout)
        printf '%s\n' 'ZED_KERNEL_ENV:{"MARKER":"unexpected"}'
        exec /bin/sleep 5
        ;;
    probe-failure)
        printf '%s\n' 'ZED_KERNEL_ENV:{"MARKER":"unexpected"}'
        exit 1
        ;;
esac

printf '%s\n' "$record"
elif [ "$MARKER" = "check-path" ]; then
    printf '%s\n%s' "$PATH" "$COPY"
else
    printf '%s\n' "$MARKER" "${PYTHONEXECUTABLE-unset}" "${__PYVENV_LAUNCHER__-unset}"
fi
"#,
            )
            .unwrap();

            fs::set_permissions(&python_path, fs::Permissions::from_mode(0o700)).unwrap();

            let inherited = std::ffi::OsStr::from_bytes(b"/tmp/\xff:/usr/bin");
            let spec = NativeKernelSpecification::PythonEnv(PythonEnvKernelSpecification {
                venv_path: super::super::python_venv_path(&python_path, inherited),
                name: "Test Python".to_string(),
                path: python_path.clone(),
                ipykernel: IpykernelAvailability::Available,
                environment_kind: None,
                kernelspec: JupyterKernelspec {
                    argv: vec![
                        python_path.to_string_lossy().into_owned(),
                        "-m".to_string(),
                        "ipykernel_launcher".to_string(),
                        "-f".to_string(),
                        "{connection_file}".to_string(),
                    ],
                    display_name: "Test Python".to_string(),
                    language: "python".to_string(),
                    interrupt_mode: None,
                    metadata: None,
                    env: Some(HashMap::from([
                        ("MARKER".to_string(), "inherited".to_string()),
                        ("PYTHONEXECUTABLE".to_string(), "base-python".to_string()),
                        (
                            "__PYVENV_LAUNCHER__".to_string(),
                            "conflicting-python".to_string(),
                        ),
                        (
                            "ZED_TEST_PROBE_OUTPUT".to_string(),
                            probe_output.to_string_lossy().into_owned(),
                        ),
                    ])),
                },
            });

            for (record, expected) in [
                (
                    "Python ready\nZED_KERNEL_ENV:{\"MARKER\":\"configured\"}",
                    "configured",
                ),
                ("ZED_KERNEL_ENV:{\"MARKER\":\"updated\"}", "updated"),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"${MARKER}/$PYTHONEXECUTABLE","PYTHONEXECUTABLE":"other-python"}"#,
                    "inherited/base-python",
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"${__PYVENV_LAUNCHER__}"}"#,
                    "conflicting-python",
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"configured","BAD=KEY":"value"}"#,
                    "inherited",
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"configured","BAD":"value\u0000"}"#,
                    "inherited",
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"configured","__PYVENV_LAUNCHER__":"other-python"}"#,
                    "configured",
                ),
                ("ZED_KERNEL_ENV:{}", "inherited"),
                ("ZED_KERNEL_ENV:invalid json", "inherited"),
                ("Python ready", "inherited"),
                ("probe-failure", "inherited"),
                (
                    "ZED_KERNEL_ENV:{\"MARKER\":\"old\"}\nZED_KERNEL_ENV:{\"MARKER\":\"new\"}",
                    "new",
                ),
            ] {
                fs::write(&probe_output, record).unwrap();

                let command = spec
                    .command(
                        &connection_path,
                        directory.path(),
                        &executor,
                        &collections::HashMap::default(),
                    )
                    .await
                    .unwrap();

                let output = smol::process::Command::from(command)
                    .output()
                    .await
                    .unwrap();

                assert!(output.status.success());
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    format!("{expected}\nunset\nunset\n"),
                );
            }

            let python_path_environment: collections::HashMap<_, _> =
                [("PYTHONPATH".to_owned(), "src".to_owned())]
                    .into_iter()
                    .collect();

            for (record, expected_python_path) in [
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"configured","PYTHONPATH":"","COPY":"${PYTHONPATH}"}"#,
                    "",
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"configured","COPY":"${PYTHONPATH}"}"#,
                    "src",
                ),
            ] {
                fs::write(&probe_output, record).unwrap();

                let command = spec
                    .command(
                        &connection_path,
                        directory.path(),
                        &executor,
                        &python_path_environment,
                    )
                    .await
                    .unwrap();

                let command_environment: HashMap<_, _> = command.get_envs().collect();
                assert_eq!(
                    command_environment
                        .get(std::ffi::OsStr::new("PYTHONPATH"))
                        .copied()
                        .flatten(),
                    Some(std::ffi::OsStr::new(expected_python_path)),
                    "kernel PYTHONPATH for probe record {record}"
                );
                assert_eq!(
                    command_environment
                        .get(std::ffi::OsStr::new("COPY"))
                        .copied()
                        .flatten(),
                    Some(std::ffi::OsStr::new("src")),
                    "substitution must retain the project PYTHONPATH"
                );
            }

            let expected_path = [
                directory.path().as_os_str().as_bytes(),
                b":/tmp/\xff:/usr/bin",
            ]
            .concat();
            for (record, launch_path) in [
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"check-path","COPY":"${PATH}/cache"}"#,
                    expected_path.as_slice(),
                ),
                (
                    r#"ZED_KERNEL_ENV:{"MARKER":"check-path","PATH":"/custom","COPY":"${PATH}/cache"}"#,
                    b"/custom".as_slice(),
                ),
            ] {
                fs::write(&probe_output, record).unwrap();
                let command = spec
                    .command(
                        &connection_path,
                        directory.path(),
                        &executor,
                        &collections::HashMap::default(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    fs::read(probe_output.with_extension("path")).unwrap(),
                    expected_path
                );
                let output = smol::process::Command::from(command)
                    .output()
                    .await
                    .unwrap();
                assert!(output.status.success());
                assert_eq!(
                    output.stdout,
                    [launch_path, b"\n", &expected_path, b"/cache"].concat()
                );
            }

            let project_environment: collections::HashMap<_, _> = [
                ("PATH".to_owned(), "/project/bin:/usr/bin".to_owned()),
                ("MARKER".to_owned(), "inherited".to_owned()),
            ]
            .into_iter()
            .collect();
            fs::write(
                &probe_output,
                r#"ZED_KERNEL_ENV:{"MARKER":"check-path","COPY":"${PATH}/cache"}"#,
            )
            .unwrap();
            let command = spec
                .command(
                    &connection_path,
                    directory.path(),
                    &executor,
                    &project_environment,
                )
                .await
                .unwrap();
            let expected_project_path = [
                directory.path().as_os_str().as_bytes(),
                b":/project/bin:/usr/bin",
            ]
            .concat();
            assert_eq!(
                fs::read(probe_output.with_extension("path")).unwrap(),
                expected_project_path
            );
            let output = smol::process::Command::from(command)
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            assert_eq!(
                output.stdout,
                [
                    &expected_project_path[..],
                    b"\n",
                    &expected_project_path,
                    b"/cache"
                ]
                .concat()
            );

            let NativeKernelSpecification::PythonEnv(python_specification) = &spec else {
                panic!("expected a generated Python kernel");
            };

            // Relative resources must resolve from the kernel directory during the probe too.
            let mut relative_specification = python_specification.clone();
            relative_specification
                .kernelspec
                .env
                .as_mut()
                .unwrap()
                .insert("ZED_TEST_PROBE_OUTPUT".into(), "probe-output".into());
            let relative_specification =
                NativeKernelSpecification::PythonEnv(relative_specification);
            fs::write(&probe_output, r#"ZED_KERNEL_ENV:{"MARKER":"configured"}"#).unwrap();
            let command = relative_specification
                .command(
                    &connection_path,
                    directory.path(),
                    &executor,
                    &collections::HashMap::default(),
                )
                .await
                .unwrap();
            assert_eq!(command.get_current_dir(), Some(directory.path()));
            let output = smol::process::Command::from(command)
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            assert_eq!(
                output.stdout, b"configured\nunset\nunset\n",
                "the probe must resolve relative files from the kernel's working directory"
            );

            let colon_directory = directory.path().join("work:copy");
            fs::create_dir(&colon_directory).unwrap();
            let colon_python = colon_directory.join("python");
            fs::copy(&python_path, &colon_python).unwrap();
            let mut colon_specification = python_specification.clone();
            colon_specification.path = colon_python.clone();
            colon_specification.kernelspec.argv[0] = colon_python.to_string_lossy().into_owned();
            colon_specification.venv_path =
                super::super::python_venv_path(&colon_python, inherited);
            let colon_specification = NativeKernelSpecification::PythonEnv(colon_specification);
            fs::write(
                &probe_output,
                r#"ZED_KERNEL_ENV:{"MARKER":"check-path","COPY":"${PATH}/cache"}"#,
            )
            .unwrap();
            let command = colon_specification
                .command(
                    &connection_path,
                    directory.path(),
                    &executor,
                    &project_environment,
                )
                .await
                .expect("a colon in the interpreter directory must not prevent kernel launch");
            assert_eq!(
                fs::read(probe_output.with_extension("path")).unwrap(),
                b"/project/bin:/usr/bin",
                "the probe must retain the project PATH when prepending fails"
            );
            let output = smol::process::Command::from(command)
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            assert_eq!(
                output.stdout, b"/project/bin:/usr/bin\n/project/bin:/usr/bin/cache",
                "the kernel must retain the project PATH when prepending fails"
            );

            fs::write(&probe_output, "probe-timeout").unwrap();
            let empty_environment = collections::HashMap::default();
            let mut launch = std::pin::pin!(spec.command(
                &connection_path,
                directory.path(),
                &executor,
                &empty_environment
            ));
            assert!(futures::poll!(&mut launch).is_pending());
            executor.advance_clock(PythonEnvKernelSpecification::PROBE_TIMEOUT);
            executor.run_until_parked();
            let command = futures::FutureExt::now_or_never(launch)
                .expect("kernel launch should resume at the probe deadline")
                .unwrap();
            let output = smol::process::Command::from(command)
                .output()
                .await
                .unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"inherited\nunset\nunset\n");
        });
    }

    #[gpui::test]
    async fn test_get_kernelspecs(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/jupyter",
            json!({
                ".zed": {
                    "settings.json": r#"{ "tab_size": 8 }"#,
                    "tasks.json": r#"[{
                        "label": "cargo check",
                        "command": "cargo",
                        "args": ["check", "--all"]
                    },]"#,
                },
                "kernels": {
                    "python": {
                        "kernel.json": r#"{
                            "display_name": "Python 3",
                            "language": "python",
                            "argv": ["python3", "-m", "ipykernel_launcher", "-f", "{connection_file}"],
                            "env": {}
                        }"#
                    },
                    "deno": {
                        "kernel.json": r#"{
                            "display_name": "Deno",
                            "language": "typescript",
                            "argv": ["deno", "run", "--unstable", "--allow-net", "--allow-read", "https://deno.land/std/http/file_server.ts", "{connection_file}"],
                            "env": {}
                        }"#
                    }
                },
            }),
        )
        .await;

        let mut kernels = read_kernels_dir(PathBuf::from("/jupyter/kernels"), fs.as_ref())
            .await
            .unwrap();

        kernels.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(
            kernels.iter().map(|c| c.name.clone()).collect::<Vec<_>>(),
            vec!["deno", "python"]
        );
    }
}
