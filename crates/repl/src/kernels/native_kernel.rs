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
use project::{Fs, Project};
use runtimelib::dirs;
use smol::net::TcpListener;
use std::{
    env,
    fmt::Debug,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use uuid::Uuid;

use super::{KernelSession, RunningKernel, start_kernel_tasks};

#[derive(Debug, Clone)]
pub struct LocalKernelSpecification {
    pub name: String,
    pub path: PathBuf,
    /// Only generated Python toolchain kernels prepend their interpreter directory to PATH.
    pub python_bin_dir: Option<PathBuf>,
    pub kernelspec: JupyterKernelspec,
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

        cmd.envs(project_environment);

        if let Some(python_bin_dir) = &self.python_bin_dir {
            let current_path = cmd
                .get_envs()
                .find_map(|(name, value)| {
                    if name == "PATH" || (cfg!(windows) && name.eq_ignore_ascii_case("PATH")) {
                        value.map(ToOwned::to_owned)
                    } else {
                        None
                    }
                })
                .or_else(|| env::var_os("PATH"));
            let mut paths = vec![python_bin_dir.clone()];
            if let Some(current_path) = current_path {
                paths.extend(env::split_paths(&current_path));
            }
            cmd.env(
                "PATH",
                env::join_paths(paths).context("Failed to construct Python kernel PATH")?,
            );
        }

        if let Some(env) = &self.kernelspec.env {
            log::info!(
                "LocalKernelSpecification: applying env to command: {:?}",
                env.keys()
            );
            cmd.envs(env);
        } else {
            log::info!("LocalKernelSpecification: no env in kernelspec");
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
        kernel_specification: LocalKernelSpecification,
        entity_id: EntityId,
        working_directory: PathBuf,
        project: Option<Entity<Project>>,
        fs: Arc<dyn Fs>,
        // todo: convert to weak view
        session: Entity<S>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Box<dyn RunningKernel>>> {
        // Native kernels run on this machine, even when selected from a remote project.
        let project_environment = project.and_then(|project| {
            let project = project.read(cx);
            project.is_local().then(|| project.environment().clone())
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
                kernel_name: Some(format!("zed-{}", kernel_specification.name)),
            };

            let runtime_dir = dirs::runtime_dir();
            fs.create_dir(&runtime_dir)
                .await
                .with_context(|| format!("Failed to create jupyter runtime dir {runtime_dir:?}"))?;
            let connection_path = runtime_dir.join(format!("kernel-zed-{entity_id}.json"));
            let content = serde_json::to_string(&connection_info)?;
            fs.atomic_write(connection_path.clone(), content).await?;

            let project_environment = if let Some(project_environment) = project_environment {
                project_environment
                    .update(cx, |environment, cx| {
                        environment.directory_environment(working_directory.clone().into(), cx)
                    })
                    .await
                    .unwrap_or_default()
            } else {
                HashMap::default()
            };

            let mut cmd = kernel_specification.command(&connection_path, &project_environment)?;
            cmd.current_dir(&working_directory);

            let mut process = spawn_kernel(cmd)?;

            let session_id = Uuid::new_v4().to_string();

            let iopub_socket =
                runtimelib::create_client_iopub_connection(&connection_info, "", &session_id)
                    .await?;
            let control_socket =
                runtimelib::create_client_control_connection(&connection_info, &session_id).await?;

            let peer_identity = runtimelib::peer_identity_for_session(&session_id)?;
            let shell_socket = runtimelib::create_client_shell_connection_with_identity(
                &connection_info,
                &session_id,
                peer_identity.clone(),
            )
            .await?;
            let stdin_socket = runtimelib::create_client_stdin_connection_with_identity(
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
        python_bin_dir: None,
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
    use std::{ffi::OsStr, path::PathBuf};

    use gpui::TestAppContext;
    use project::{FakeFs, Project};
    use serde_json::json;

    fn command_environment_value<'a>(
        command: &'a std::process::Command,
        name: &str,
    ) -> Option<&'a OsStr> {
        command.get_envs().find_map(|(key, value)| {
            if key == OsStr::new(name) || (cfg!(windows) && key.eq_ignore_ascii_case(name)) {
                value
            } else {
                None
            }
        })
    }

    #[test]
    fn test_spawn_error_does_not_expose_environment_or_arguments() {
        let executable_name = format!("zed-missing-interpreter-{}.exe", Uuid::new_v4());
        let executable = env::temp_dir().join(&executable_name);
        let expected_os_error = util::command::new_std_command(&executable)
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

    #[test]
    fn test_command_applies_project_environment() -> Result<()> {
        let kernel_specification = LocalKernelSpecification {
            name: "python".to_string(),
            path: PathBuf::from("/jupyter/kernels/python"),
            python_bin_dir: None,
            kernelspec: JupyterKernelspec {
                argv: vec![
                    "python".to_string(),
                    "-m".to_string(),
                    "ipykernel_launcher".to_string(),
                    "-f".to_string(),
                    "{connection_file}".to_string(),
                ],
                display_name: "Python".to_string(),
                language: "python".to_string(),
                interrupt_mode: None,
                metadata: None,
                env: Some(
                    [
                        ("KERNEL_ONLY".to_string(), "from-kernel".to_string()),
                        ("SHARED_VALUE".to_string(), "from-kernel".to_string()),
                        ("PATH".to_string(), "from-kernel-path".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                ),
            },
        };

        let project_environment = [
            ("PROJECT_ONLY".to_string(), "from-project".to_string()),
            ("SHARED_VALUE".to_string(), "from-project".to_string()),
            ("PATH".to_string(), "from-project-path".to_string()),
        ]
        .into_iter()
        .collect::<HashMap<_, _>>();

        let command = kernel_specification
            .command(&PathBuf::from("connection.json"), &project_environment)?;

        assert_eq!(
            command_environment_value(&command, "PROJECT_ONLY"),
            Some(OsStr::new("from-project"))
        );
        assert_eq!(
            command_environment_value(&command, "KERNEL_ONLY"),
            Some(OsStr::new("from-kernel"))
        );
        assert_eq!(
            command_environment_value(&command, "SHARED_VALUE"),
            Some(OsStr::new("from-kernel"))
        );
        assert_eq!(
            command_environment_value(&command, "PATH"),
            Some(OsStr::new("from-kernel-path"))
        );

        Ok(())
    }

    async fn python_toolchain_specification(
        python_path: PathBuf,
        cx: &mut TestAppContext,
    ) -> super::super::PythonEnvKernelSpecification {
        use language::{
            Language, LanguageConfig, ManifestName, Toolchain, ToolchainList, ToolchainLister,
            ToolchainMetadata,
        };
        use util::rel_path::RelPath;

        struct PythonToolchain(PathBuf);

        #[async_trait::async_trait]
        impl ToolchainLister for PythonToolchain {
            async fn list(
                &self,
                _: PathBuf,
                _: Arc<RelPath>,
                _: Option<HashMap<String, String>>,
            ) -> ToolchainList {
                ToolchainList {
                    toolchains: vec![Toolchain {
                        name: "Test Python".into(),
                        path: self.0.to_string_lossy().into_owned().into(),
                        language_name: "Python".into(),
                        as_json: serde_json::Value::Null,
                    }],
                    ..Default::default()
                }
            }

            async fn resolve(
                &self,
                _: PathBuf,
                _: Option<HashMap<String, String>>,
            ) -> Result<Toolchain> {
                anyhow::bail!("test toolchains are supplied by list")
            }

            fn activation_script(
                &self,
                _: &Toolchain,
                _: task::ShellKind,
                _: &App,
            ) -> futures::future::BoxFuture<'static, Vec<String>> {
                Box::pin(async { Vec::new() })
            }

            fn meta(&self) -> ToolchainMetadata {
                ToolchainMetadata {
                    term: "Python Environment".into(),
                    new_toolchain_placeholder: "Python executable".into(),
                    manifest_name: ManifestName::from(gpui::SharedString::new_static(
                        "pyproject.toml",
                    )),
                }
            }
        }

        cx.update(settings::init);
        let root = std::env::temp_dir();
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(&root, json!({ "pyproject.toml": "" })).await;
        let project = Project::test(fs, [root.as_path()], cx).await;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.languages().add(Arc::new(
                Language::new(
                    LanguageConfig {
                        name: "Python".into(),
                        ..Default::default()
                    },
                    None,
                )
                .with_toolchain_lister(Some(Arc::new(PythonToolchain(python_path)))),
            ));
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        cx.executor().allow_parking();
        let specifications = cx
            .update(|cx| super::super::python_env_kernel_specifications(&project, worktree_id, cx))
            .await
            .unwrap();
        specifications
            .into_iter()
            .find_map(|specification| match specification {
                super::super::KernelSpecification::PythonEnv(specification) => Some(specification),
                _ => None,
            })
            .expect("the Python toolchain should produce a local kernel")
    }

    #[gpui::test]
    async fn test_generated_python_kernel_preserves_project_path(cx: &mut TestAppContext) {
        let root = std::env::temp_dir();
        let python_bin_dir = root.join("zed-test-venv").join("bin");
        let specification = python_toolchain_specification(python_bin_dir.join("python"), cx).await;
        let project_bin_dir = root.join("zed-test-project-tools");
        let project_path = env::join_paths([&project_bin_dir]).unwrap();
        let environment = [(
            "PATH".to_string(),
            project_path.to_string_lossy().into_owned(),
        )]
        .into_iter()
        .collect();
        let command = specification
            .as_local_spec()
            .command(&root.join("connection.json"), &environment)
            .unwrap();
        let path = command_environment_value(&command, "PATH").expect("kernel should have a PATH");
        assert_eq!(
            env::split_paths(path).collect::<Vec<_>>(),
            vec![python_bin_dir, project_bin_dir],
            "generated kernels must prepend Python's directory without replacing the project PATH"
        );
    }

    #[gpui::test]
    async fn test_generated_python_kernel_preserves_process_path(cx: &mut TestAppContext) {
        let root = std::env::temp_dir();
        let python_bin_dir = root.join("zed-test-venv").join("bin");
        let specification = python_toolchain_specification(python_bin_dir.join("python"), cx).await;
        let command = specification
            .as_local_spec()
            .command(&root.join("connection.json"), &HashMap::default())
            .unwrap();
        let path = command_environment_value(&command, "PATH").expect("kernel should have a PATH");
        let mut expected_paths = vec![python_bin_dir];
        if let Some(process_path) = env::var_os("PATH") {
            expected_paths.extend(env::split_paths(&process_path));
        }
        assert_eq!(env::split_paths(path).collect::<Vec<_>>(), expected_paths);
    }

    #[cfg(windows)]
    #[gpui::test]
    async fn test_generated_python_kernel_uses_case_insensitive_project_path(
        cx: &mut TestAppContext,
    ) {
        let root = std::env::temp_dir();
        let python_bin_dir = root.join("zed-test-venv").join("bin");
        let project_bin_dir = root.join("zed-test-project-tools");
        let specification = python_toolchain_specification(python_bin_dir.join("python"), cx).await;
        let expected_paths = vec![python_bin_dir.clone(), project_bin_dir.clone()];
        for name in ["PATH", "Path", "pAtH"] {
            let environment = [(
                name.to_string(),
                env::join_paths([&project_bin_dir])
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            )]
            .into_iter()
            .collect();
            let command = specification
                .as_local_spec()
                .command(&root.join("connection.json"), &environment)
                .unwrap();
            let path = command_environment_value(&command, "PATH").unwrap();
            assert_eq!(
                env::split_paths(path).collect::<Vec<_>>(),
                expected_paths,
                "Windows project PATH must be respected regardless of the key's casing: {name}"
            );
        }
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
