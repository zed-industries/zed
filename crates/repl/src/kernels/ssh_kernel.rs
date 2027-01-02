use super::{KernelSession, RunningKernel, SshRemoteKernelSpecification, start_kernel_tasks};
use anyhow::{Context as _, Result};
use client::{AnyProtoClient, proto};

use futures::{
    AsyncBufReadExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    io::BufReader,
};
use gpui::{App, BackgroundExecutor, Entity, Task, WeakEntity, Window};
use jupyter_protocol::{ExecutionState, JupyterMessage, KernelInfoReply};
use project::Project;
use std::{fmt::Debug, path::PathBuf};
use util::ResultExt;

/// Kills the kernel on the remote host even if its launch is cancelled before there is
/// an `SshRunningKernel` to do so, e.g. because the notebook was closed.
struct RemoteKernelProcess {
    client: AnyProtoClient,
    project_id: u64,
    kernel_id: Option<String>,
    executor: BackgroundExecutor,
}

impl Debug for RemoteKernelProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteKernelProcess")
            .field("project_id", &self.project_id)
            .field("kernel_id", &self.kernel_id)
            .finish()
    }
}

impl RemoteKernelProcess {
    fn kill(&mut self) -> Task<Result<()>> {
        let Some(kernel_id) = self.kernel_id.take() else {
            return Task::ready(Ok(()));
        };
        let request = self.client.request(proto::KillKernel {
            kernel_id,
            project_id: self.project_id,
        });
        self.executor.spawn(async move {
            request.await?;
            Ok(())
        })
    }
}

impl Drop for RemoteKernelProcess {
    fn drop(&mut self) {
        if self.kernel_id.is_some() {
            let kill = self.kill();
            self.executor
                .spawn(async move {
                    kill.await.log_err();
                })
                .detach();
        }
    }
}

#[derive(Debug)]
pub struct SshRunningKernel {
    request_tx: mpsc::Sender<JupyterMessage>,
    stdin_tx: mpsc::Sender<JupyterMessage>,
    execution_state: ExecutionState,
    kernel_info: Option<KernelInfoReply>,
    working_directory: PathBuf,
    _ssh_tunnel_process: util::command::Child,
    _local_connection_file: PathBuf,
    process: RemoteKernelProcess,
}

impl SshRunningKernel {
    pub fn new<S: KernelSession + 'static>(
        kernel_spec: SshRemoteKernelSpecification,
        working_directory: PathBuf,
        project: Entity<Project>,
        session: WeakEntity<S>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Box<dyn RunningKernel>>> {
        let client = project.read(cx).client();
        let remote_client = project.read(cx).remote_client();
        let project_id = project
            .read(cx)
            .remote_id()
            .unwrap_or(proto::REMOTE_SERVER_PROJECT_ID);

        window.spawn(cx, async move |cx| {
            let command = kernel_spec
                .kernelspec
                .argv
                .first()
                .cloned()
                .unwrap_or_default();
            let args = kernel_spec
                .kernelspec
                .argv
                .iter()
                .skip(1)
                .cloned()
                .collect();

            let request = proto::SpawnKernel {
                kernel_name: kernel_spec.name.clone(),
                working_directory: working_directory.to_string_lossy().to_string(),
                project_id,
                command,
                args,
            };
            let client = if let Some(remote_client) = remote_client.as_ref() {
                remote_client.read_with(cx, |client, _| client.proto_client())
            } else {
                client.into()
            };

            // The remote host spawns the kernel even if we stop waiting for its response,
            // so the response has to be handled when the launch is cancelled, too. Sending
            // to the dropped receiver then drops the process, which kills the kernel.
            let (process_tx, process_rx) = oneshot::channel();
            let executor = cx.background_executor().clone();
            cx.background_executor()
                .spawn(async move {
                    let result = client.request(request).await.map(|response| {
                        let process = RemoteKernelProcess {
                            client,
                            project_id,
                            kernel_id: Some(response.kernel_id.clone()),
                            executor,
                        };
                        (process, response)
                    });
                    process_tx.send(result).ok();
                })
                .detach();
            let (process, response) = process_rx.await??;

            let kernel_id = response.kernel_id;
            let connection_info: serde_json::Value =
                serde_json::from_str(&response.connection_file)?;

            // Setup SSH Tunneling - allocate local ports
            let mut local_ports = Vec::new();
            for _ in 0..5 {
                let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
                let port = listener.local_addr()?.port();
                drop(listener);
                local_ports.push(port);
            }

            let remote_shell_port = connection_info["shell_port"]
                .as_u64()
                .context("missing shell_port")? as u16;
            let remote_iopub_port = connection_info["iopub_port"]
                .as_u64()
                .context("missing iopub_port")? as u16;
            let remote_stdin_port = connection_info["stdin_port"]
                .as_u64()
                .context("missing stdin_port")? as u16;
            let remote_control_port = connection_info["control_port"]
                .as_u64()
                .context("missing control_port")? as u16;
            let remote_hb_port = connection_info["hb_port"]
                .as_u64()
                .context("missing hb_port")? as u16;

            let forwards = vec![
                (local_ports[0], "127.0.0.1".to_string(), remote_shell_port),
                (local_ports[1], "127.0.0.1".to_string(), remote_iopub_port),
                (local_ports[2], "127.0.0.1".to_string(), remote_stdin_port),
                (local_ports[3], "127.0.0.1".to_string(), remote_control_port),
                (local_ports[4], "127.0.0.1".to_string(), remote_hb_port),
            ];

            let remote_client = remote_client.ok_or_else(|| anyhow::anyhow!("no remote client"))?;
            let command_template = cx.update(|_window, cx| {
                remote_client.read(cx).build_forward_ports_command(forwards)
            })??;

            let mut command = util::command::new_command(&command_template.program);
            command.args(&command_template.args);
            command.envs(&command_template.env);
            command.kill_on_drop(true);

            let mut ssh_tunnel_process = command.spawn().context("failed to spawn ssh tunnel")?;

            let stderr = ssh_tunnel_process.stderr.take();
            cx.spawn(async move |_cx| {
                if let Some(stderr) = stderr {
                    let reader = BufReader::new(stderr);
                    let mut lines = reader.lines();
                    while let Some(Ok(line)) = lines.next().await {
                        log::warn!("ssh tunnel stderr: {}", line);
                    }
                }
            })
            .detach();

            let stdout = ssh_tunnel_process.stdout.take();
            cx.spawn(async move |_cx| {
                if let Some(stdout) = stdout {
                    let reader = BufReader::new(stdout);
                    let mut lines = reader.lines();
                    while let Some(Ok(line)) = lines.next().await {
                        log::debug!("ssh tunnel stdout: {}", line);
                    }
                }
            })
            .detach();

            // We might or might not need this, perhaps we can just wait for a second or test it this way
            let shell_port = local_ports[0];
            let max_attempts = 100;
            let mut connected = false;
            for attempt in 0..max_attempts {
                match smol::net::TcpStream::connect(format!("127.0.0.1:{}", shell_port)).await {
                    Ok(_) => {
                        connected = true;
                        log::info!(
                            "SSH tunnel established for kernel {} on attempt {}",
                            kernel_id,
                            attempt + 1
                        );
                        // giving the tunnel a moment to fully establish forwarding
                        // waiting same as WSL
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(2))
                            .await;
                        break;
                    }
                    Err(err) => {
                        if attempt % 10 == 0 {
                            log::debug!(
                                "Waiting for SSH tunnel (attempt {}/{}): {}",
                                attempt + 1,
                                max_attempts,
                                err
                            );
                        }
                        if attempt < max_attempts - 1 {
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(100))
                                .await;
                        }
                    }
                }
            }
            if !connected {
                anyhow::bail!(
                    "SSH tunnel failed to establish after {} attempts",
                    max_attempts
                );
            }

            let mut local_connection_info = connection_info.clone();
            local_connection_info["shell_port"] = serde_json::json!(local_ports[0]);
            local_connection_info["iopub_port"] = serde_json::json!(local_ports[1]);
            local_connection_info["stdin_port"] = serde_json::json!(local_ports[2]);
            local_connection_info["control_port"] = serde_json::json!(local_ports[3]);
            local_connection_info["hb_port"] = serde_json::json!(local_ports[4]);
            local_connection_info["ip"] = serde_json::json!("127.0.0.1");

            let local_connection_file =
                std::env::temp_dir().join(format!("zed_ssh_kernel_{}.json", kernel_id));
            std::fs::write(
                &local_connection_file,
                serde_json::to_string_pretty(&local_connection_info)?,
            )?;

            // Parse connection info and create ZMQ connections
            let connection_info_struct: jupyter_protocol::ConnectionInfo =
                serde_json::from_value(local_connection_info)?;
            let session_id = uuid::Uuid::new_v4().to_string();

            let output_socket = {
                let max_retries = 5;
                let mut retry = 0;
                loop {
                    match jupyter_zmq_client::create_client_iopub_connection(
                        &connection_info_struct,
                        "",
                        &session_id,
                    )
                    .await
                    {
                        Ok(socket) => break socket,
                        Err(err) => {
                            if retry >= max_retries {
                                anyhow::bail!(
                                    "Failed to create iopub connection: {}. Is `ipykernel` installed in the remote environment? Try running `pip install ipykernel` on the remote host.",
                                    err
                                );
                            }
                            log::debug!(
                                "Retrying iopub connection (attempt {}/{})",
                                retry + 1,
                                max_retries
                            );
                            cx.background_executor()
                                .timer(std::time::Duration::from_millis(200 << retry))
                                .await;
                            retry += 1;
                        }
                    }
                }
            };

            let peer_identity = jupyter_zmq_client::peer_identity_for_session(&session_id)?;
            let shell_socket = jupyter_zmq_client::create_client_shell_connection_with_identity(
                &connection_info_struct,
                &session_id,
                peer_identity.clone(),
            )
            .await
            .context("failed to create shell connection")?;
            let control_socket =
                jupyter_zmq_client::create_client_control_connection(&connection_info_struct, &session_id)
                    .await
                    .context("failed to create control connection")?;
            let stdin_socket = jupyter_zmq_client::create_client_stdin_connection_with_identity(
                &connection_info_struct,
                &session_id,
                peer_identity,
            )
            .await
            .context("failed to create stdin connection")?;

            let (request_tx, stdin_tx) = start_kernel_tasks(
                session.clone(),
                output_socket,
                shell_socket,
                control_socket,
                stdin_socket,
                cx,
            );

            Ok(Box::new(SshRunningKernel {
                request_tx,
                stdin_tx,
                execution_state: ExecutionState::Idle,
                kernel_info: None,
                working_directory,
                _ssh_tunnel_process: ssh_tunnel_process,
                _local_connection_file: local_connection_file,
                process,
            }) as Box<dyn RunningKernel>)
        })
    }
}

impl RunningKernel for SshRunningKernel {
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

    fn force_shutdown(&mut self, _window: &mut Window, _cx: &mut App) -> Task<Result<()>> {
        self.process.kill()
    }

    fn kill(&mut self) {
        self._ssh_tunnel_process.kill().log_err();
    }
}
