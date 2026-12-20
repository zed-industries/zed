//! Runtime-agnostic sidecar process manager speaking newline-delimited JSON-RPC 2.0 over stdio.

use crate::protocol::{
    HOST_COMMAND_METHOD, HostCommand, JsonRpcId, JsonRpcMessage, JsonRpcNotification,
    JsonRpcRequest, VIEW_EVENT_METHOD, ViewEvent,
};
use anyhow::{Context as _, Result, anyhow};
use futures::channel::{mpsc, oneshot};
use futures::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use futures::stream::StreamExt as _;
use parking_lot::Mutex;
use smol::process::{Child, Command, Stdio};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

type PendingMap = Arc<Mutex<HashMap<JsonRpcId, oneshot::Sender<Result<serde_json::Value>>>>>;

/// Configuration for spawning a sidecar child process.
#[derive(Debug, Clone)]
pub struct SidecarConfig {
    /// Path or name of the executable to spawn.
    pub program: PathBuf,
    /// Command-line arguments passed to the executable.
    pub args: Vec<String>,
    /// Additional environment variables set for the child process.
    pub env: Vec<(String, String)>,
    /// Optional working directory for the child process.
    pub cwd: Option<PathBuf>,
}

impl SidecarConfig {
    /// Creates a new configuration targeting `program`.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
        }
    }

    /// Appends a single command-line argument.
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends multiple command-line arguments.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets an environment variable for the sidecar process.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// Sets the working directory for the sidecar process.
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

/// Cloneable async client for sending JSON-RPC 2.0 requests and notifications
/// to a running [`SidecarProcess`].
///
/// Uses `futures` channels and background I/O threads backed by `smol::block_on`,
/// so it can be called from Tokio, GPUI/smol, or any other async runtime without
/// runtime mismatch.
#[derive(Clone)]
pub struct SidecarClient {
    stdin_tx: mpsc::UnboundedSender<String>,
    next_id: Arc<AtomicU64>,
    pending: PendingMap,
    terminated: Arc<AtomicBool>,
}

impl SidecarClient {
    /// Sends a JSON-RPC 2.0 notification (fire-and-forget).
    pub fn notify(&self, method: impl Into<String>, params: serde_json::Value) -> Result<()> {
        let notification = JsonRpcNotification::new(method, params);
        let line = serde_json::to_string(&notification)
            .context("failed to serialize JSON-RPC notification")?;
        self.stdin_tx
            .unbounded_send(line)
            .map_err(|_| anyhow!("sidecar stdin channel is closed"))
    }

    /// Sends a [`ViewEvent`] to the sidecar as a `view/event` notification.
    pub fn send_view_event(&self, event: &ViewEvent) -> Result<()> {
        let params = serde_json::to_value(event).context("failed to serialize ViewEvent")?;
        self.notify(VIEW_EVENT_METHOD, params)
    }

    /// Sends a JSON-RPC 2.0 request and awaits the correlated response.
    pub async fn request(
        &self,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        if self.is_closed() {
            return Err(anyhow!("sidecar process has terminated"));
        }

        let id = JsonRpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = JsonRpcRequest::new(id.clone(), method, params);
        let line =
            serde_json::to_string(&request).context("failed to serialize JSON-RPC request")?;

        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(id.clone(), tx);

        let guard = PendingRequestGuard {
            id: Some(id),
            pending: Arc::clone(&self.pending),
        };

        if self.is_closed() {
            return Err(anyhow!("sidecar process has terminated"));
        }

        if self.stdin_tx.unbounded_send(line).is_err() {
            return Err(anyhow!("sidecar stdin channel is closed"));
        }

        let response = rx
            .await
            .map_err(|_| anyhow!("sidecar closed before replying to request"))?;
        guard.disarm();
        response
    }

    /// Returns `true` if the sidecar process has terminated or its stdin transport has closed.
    pub fn is_closed(&self) -> bool {
        self.terminated.load(Ordering::SeqCst) || self.stdin_tx.is_closed()
    }
}

struct PendingRequestGuard {
    id: Option<JsonRpcId>,
    pending: PendingMap,
}

impl PendingRequestGuard {
    fn disarm(mut self) {
        self.id = None;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pending.lock().remove(&id);
        }
    }
}

/// Manages the lifecycle of a spawned sidecar process and its JSON-RPC 2.0 stdio transport.
///
/// The child process is terminated and reaped automatically on [`Drop`].
pub struct SidecarProcess {
    child: Option<Child>,
    pid: u32,
    client: SidecarClient,
    host_commands_rx: Option<mpsc::UnboundedReceiver<HostCommand>>,
    notifications_rx: Option<mpsc::UnboundedReceiver<JsonRpcNotification>>,
}

impl SidecarProcess {
    /// Spawns a new sidecar process using `config` and starts its stdio I/O pumps.
    pub fn spawn(config: SidecarConfig) -> Result<Self> {
        let mut command = Command::new(&config.program);
        command
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        for (key, value) in &config.env {
            command.env(key, value);
        }

        let mut child = command
            .spawn()
            .with_context(|| format!("failed to spawn sidecar '{}'", config.program.display()))?;
        let pid = child.id();

        let stdin = child
            .stdin
            .take()
            .context("sidecar child did not provide stdin pipe")?;
        let stdout = child
            .stdout
            .take()
            .context("sidecar child did not provide stdout pipe")?;
        let stderr = child
            .stderr
            .take()
            .context("sidecar child did not provide stderr pipe")?;

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded::<String>();
        let (host_commands_tx, host_commands_rx) = mpsc::unbounded::<HostCommand>();
        let (notifications_tx, notifications_rx) = mpsc::unbounded::<JsonRpcNotification>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let terminated = Arc::new(AtomicBool::new(false));

        thread::Builder::new()
            .name(format!("sidecar-stdin-{pid}"))
            .spawn(move || {
                smol::block_on(async move {
                    let mut stdin = stdin;
                    while let Some(line) = stdin_rx.next().await {
                        if let Err(err) = stdin.write_all(line.as_bytes()).await {
                            log::debug!("sidecar {pid} stdin write failed: {err}");
                            break;
                        }
                        if let Err(err) = stdin.write_all(b"\n").await {
                            log::debug!("sidecar {pid} stdin newline write failed: {err}");
                            break;
                        }
                        if let Err(err) = stdin.flush().await {
                            log::debug!("sidecar {pid} stdin flush failed: {err}");
                            break;
                        }
                    }
                });
            })
            .context("failed to spawn sidecar stdin thread")?;

        let reader_pending = Arc::clone(&pending);
        let reader_terminated = Arc::clone(&terminated);
        thread::Builder::new()
            .name(format!("sidecar-stdout-{pid}"))
            .spawn(move || {
                smol::block_on(async move {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) => break,
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                match serde_json::from_str::<JsonRpcMessage>(trimmed) {
                                    Ok(JsonRpcMessage::Response(response)) => {
                                        if let Some(tx) = reader_pending.lock().remove(&response.id)
                                        {
                                            let result = response
                                                .into_result()
                                                .map_err(|err| anyhow!("{err}"));
                                            let _ = tx.send(result);
                                        } else {
                                            log::warn!(
                                                "sidecar {pid} returned response for unknown id {}",
                                                response.id
                                            );
                                        }
                                    }
                                    Ok(JsonRpcMessage::Notification(notification)) => {
                                        if notification.method == HOST_COMMAND_METHOD
                                            && let Ok(command) = serde_json::from_value::<
                                                HostCommand,
                                            >(
                                                notification.params.clone()
                                            )
                                            && host_commands_tx.unbounded_send(command).is_ok()
                                        {
                                            continue;
                                        }
                                        let _ = notifications_tx.unbounded_send(notification);
                                    }
                                    Ok(JsonRpcMessage::Request(request)) => {
                                        log::warn!(
                                            "sidecar {pid} sent unhandled server request '{}' (id={})",
                                            request.method,
                                            request.id
                                        );
                                    }
                                    Err(err) => {
                                        log::warn!(
                                            "sidecar {pid} emitted invalid JSON-RPC line: {err}"
                                        );
                                    }
                                }
                            }
                            Err(err) => {
                                log::debug!("sidecar {pid} stdout read error: {err}");
                                break;
                            }
                        }
                    }

                    reader_terminated.store(true, Ordering::SeqCst);
                    let drained: Vec<_> = reader_pending.lock().drain().collect();
                    for (_, tx) in drained {
                        let _ = tx.send(Err(anyhow!(
                            "sidecar process exited before responding to request"
                        )));
                    }
                });
            })
            .context("failed to spawn sidecar stdout thread")?;

        thread::Builder::new()
            .name(format!("sidecar-stderr-{pid}"))
            .spawn(move || {
                smol::block_on(async move {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim_end();
                                if !trimmed.is_empty() {
                                    log::warn!("sidecar {pid} stderr: {trimmed}");
                                }
                            }
                        }
                    }
                });
            })
            .context("failed to spawn sidecar stderr thread")?;

        let client = SidecarClient {
            stdin_tx,
            next_id: Arc::new(AtomicU64::new(1)),
            pending,
            terminated,
        };

        Ok(Self {
            child: Some(child),
            pid,
            client,
            host_commands_rx: Some(host_commands_rx),
            notifications_rx: Some(notifications_rx),
        })
    }

    /// Returns the OS process ID of the sidecar.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Returns a cloneable [`SidecarClient`] connected to this process.
    pub fn client(&self) -> SidecarClient {
        self.client.clone()
    }

    /// Takes the receiver for parsed [`HostCommand`] notifications (`method == "host/command"`).
    ///
    /// Returns `None` if the receiver has already been taken.
    pub fn take_host_commands(&mut self) -> Option<mpsc::UnboundedReceiver<HostCommand>> {
        self.host_commands_rx.take()
    }

    /// Takes the receiver for all other [`JsonRpcNotification`]s from the sidecar.
    ///
    /// Returns `None` if the receiver has already been taken.
    pub fn take_notifications(&mut self) -> Option<mpsc::UnboundedReceiver<JsonRpcNotification>> {
        self.notifications_rx.take()
    }

    /// Gracefully closes stdin and hands off child termination/reaping to a background thread
    /// so callers (including UI threads on [`Drop`]) never block.
    pub fn shutdown(&mut self) -> Result<()> {
        self.client.stdin_tx.close_channel();
        self.client.terminated.store(true, Ordering::SeqCst);
        if let Some(child) = self.child.take() {
            let pid = self.pid;
            let child_slot = Arc::new(Mutex::new(Some(child)));
            let child_for_thread = Arc::clone(&child_slot);
            let spawn_result = thread::Builder::new()
                .name(format!("sidecar-reaper-{pid}"))
                .spawn(move || {
                    let Some(mut child) = child_for_thread.lock().take() else {
                        return;
                    };
                    let deadline = Instant::now() + Duration::from_millis(100);
                    let mut exited = false;
                    loop {
                        match child.try_status() {
                            Ok(Some(_)) => {
                                exited = true;
                                break;
                            }
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                    if !exited {
                        let _ = child.kill();
                        let _ = smol::block_on(child.status());
                    }
                });
            if let Err(err) = spawn_result {
                log::warn!(
                    "failed to spawn sidecar reaper thread for pid {pid}: {err}; killing immediately"
                );
                if let Some(mut child) = child_slot.lock().take() {
                    let _ = child.kill();
                }
            }
        }
        Ok(())
    }
}

impl Drop for SidecarProcess {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::UiTone;
    use serde_json::json;

    #[test]
    fn round_trip_notifications_via_cat() {
        smol::block_on(async {
            let config = SidecarConfig::new("/bin/sh").args(["-c", "cat"]);
            let mut process = SidecarProcess::spawn(config).unwrap();
            let client = process.client();
            let mut host_commands = process.take_host_commands().unwrap();
            let mut notifications = process.take_notifications().unwrap();

            // Send a host/command notification through `cat` and verify it is parsed as HostCommand.
            let cmd = HostCommand::ShowStatus {
                message: "Compiled".into(),
                tone: UiTone::Success,
            };
            client
                .notify(HOST_COMMAND_METHOD, serde_json::to_value(&cmd).unwrap())
                .unwrap();

            let received_cmd = host_commands.next().await.expect("expected host command");
            assert_eq!(received_cmd, cmd);

            // Send a ViewEvent through `cat` and verify it arrives on the generic notification channel.
            let event = ViewEvent::Zoom { scale: 1.5 };
            client.send_view_event(&event).unwrap();

            let received_notif = notifications.next().await.expect("expected notification");
            assert_eq!(received_notif.method, VIEW_EVENT_METHOD);
            let parsed_event: ViewEvent = serde_json::from_value(received_notif.params).unwrap();
            assert_eq!(parsed_event, event);

            process.shutdown().unwrap();
        });
    }

    #[test]
    fn request_response_correlation_and_error_handling() {
        smol::block_on(async {
            // Tiny shell responder that echoes a JSON-RPC success response for id=1
            // and an error response for id=2.
            let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"id":1'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"pong":true}}\n'
      ;;
    *'"id":2'*)
      printf '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"unknown method"}}\n'
      ;;
  esac
done
"#;
            let config = SidecarConfig::new("/bin/sh").args(["-c", script]);
            let mut process = SidecarProcess::spawn(config).unwrap();
            let client = process.client();

            let ok = client.request("ping", json!({})).await.unwrap();
            assert_eq!(ok, json!({"pong": true}));

            let err = client.request("does_not_exist", json!({})).await.unwrap_err();
            assert!(err.to_string().contains("unknown method"));

            process.shutdown().unwrap();
        });
    }

    #[test]
    fn pending_request_fails_cleanly_when_sidecar_exits() {
        smol::block_on(async {
            let config = SidecarConfig::new("/bin/sh").args(["-c", "exit 0"]);
            let process = SidecarProcess::spawn(config).unwrap();
            let client = process.client();

            let err = client.request("slow", json!({})).await.unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("closed") || msg.contains("exited") || msg.contains("terminated"),
                "unexpected error message: {msg}"
            );
            drop(process);
        });
    }

    #[test]
    fn request_after_eof_fails_immediately_and_is_closed_is_true() {
        smol::block_on(async {
            let config = SidecarConfig::new("/bin/sh").args(["-c", "exit 0"]);
            let process = SidecarProcess::spawn(config).unwrap();
            let client = process.client();

            let deadline = Instant::now() + Duration::from_secs(2);
            while !client.is_closed() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(
                client.is_closed(),
                "client should report closed once child stdout reaches EOF"
            );

            let err = client.request("after_eof", json!({})).await.unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("terminated") || msg.contains("closed") || msg.contains("exited"),
                "unexpected error message: {msg}"
            );
            drop(process);
        });
    }
}
