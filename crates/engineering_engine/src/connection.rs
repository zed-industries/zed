use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use anyhow::{Context as _, Result, anyhow, bail};
use collections::HashMap;
use futures::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, channel::oneshot,
    io::BufReader,
};
use gpui::BackgroundExecutor;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use util::{
    ResultExt as _,
    command::{Child, Command, Stdio},
};

type Reply = oneshot::Sender<Result<Box<RawValue>>>;

/// A JSON-RPC connection to an engine over its standard input and output.
///
/// This is separate from `context_server::Client`, which parses replies on the
/// foreground thread and only notices that a server has exited when it next
/// writes to it. An engine returns whole designs, and a person needs to know
/// right away when it stops.
pub struct Connection {
    requests: Requests,
    stopped: Mutex<Option<oneshot::Receiver<String>>>,
    process_id: Option<u32>,
}

/// Sends requests to an engine, also from work that outlives a borrow of its
/// [`Connection`].
#[derive(Clone)]
pub struct Requests {
    outgoing: async_channel::Sender<String>,
    pending: Arc<Mutex<Option<HashMap<u64, Reply>>>>,
    next_id: Arc<AtomicU64>,
}

#[derive(Serialize)]
struct Outgoing<'a> {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: &'a str,
    params: Value,
}

#[derive(Deserialize)]
struct Incoming {
    id: Option<u64>,
    result: Option<Box<RawValue>>,
    error: Option<IncomingError>,
}

#[derive(Deserialize)]
struct IncomingError {
    message: String,
}

impl Connection {
    pub fn spawn(mut command: Command, executor: &BackgroundExecutor) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("could not start {:?}", command.get_program()))?;
        let stdin = child.stdin.take().context("the engine has no input")?;
        let stdout = child.stdout.take().context("the engine has no output")?;
        let stderr = child
            .stderr
            .take()
            .context("the engine has no error output")?;

        let process_id = child.id();
        let last_message = Arc::new(Mutex::new(None));
        executor
            .spawn({
                let last_message = last_message.clone();
                async move {
                    let mut lines = BufReader::new(stderr);
                    let mut line = String::new();
                    while matches!(lines.read_line(&mut line).await, Ok(count) if count > 0) {
                        log::info!("engine: {}", line.trim_end());
                        *last_message.lock() = Some(line.trim_end().to_owned());
                        line.clear();
                    }
                }
            })
            .detach();

        let mut connection = Self::with_exit(stdin, stdout, executor, async move {
            let last_message = last_message.lock().take();
            exit_reason(child, last_message).await
        });
        connection.process_id = Some(process_id);
        Ok(connection)
    }

    /// The engine's process, or none for an engine inside this process.
    pub fn process_id(&self) -> Option<u32> {
        self.process_id
    }

    /// Connects to an engine that runs inside this process, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        input: impl AsyncWrite + Unpin + Send + 'static,
        output: impl AsyncRead + Unpin + Send + 'static,
        executor: &BackgroundExecutor,
    ) -> Self {
        Self::with_exit(input, output, executor, async {
            "the engine stopped".to_owned()
        })
    }

    fn with_exit(
        mut input: impl AsyncWrite + Unpin + Send + 'static,
        output: impl AsyncRead + Unpin + Send + 'static,
        executor: &BackgroundExecutor,
        exit_reason: impl Future<Output = String> + Send + 'static,
    ) -> Self {
        let (outgoing, messages) = async_channel::unbounded::<String>();
        let (stopped_sender, stopped) = oneshot::channel();
        let pending = Arc::new(Mutex::new(Some(HashMap::<u64, Reply>::default())));

        // These tasks are detached so that dropping the connection closes the
        // engine's input and lets it exit by itself. Kelvin writes its last
        // recovery copy at that point, which a kill would prevent.
        executor
            .spawn(async move {
                while let Ok(message) = messages.recv().await {
                    input.write_all(message.as_bytes()).await?;
                    input.write_all(b"\n").await?;
                    input.flush().await?;
                }
                anyhow::Ok(())
            })
            .detach();
        executor
            .spawn({
                let pending = pending.clone();
                async move {
                    read_replies(output, &pending).await.log_err();
                    // Dropping the senders fails every request in flight.
                    pending.lock().take();
                    let reason = exit_reason.await;
                    if stopped_sender.send(reason).is_err() {
                        log::debug!("an engine stopped after its session closed");
                    }
                }
            })
            .detach();

        Self {
            requests: Requests {
                outgoing,
                pending,
                next_id: Arc::new(AtomicU64::new(1)),
            },
            stopped: Mutex::new(Some(stopped)),
            process_id: None,
        }
    }

    /// Resolves with the reason once the engine has stopped. Only the first
    /// caller gets a receiver.
    pub fn stopped(&self) -> Option<oneshot::Receiver<String>> {
        self.stopped.lock().take()
    }

    pub fn requests(&self) -> &Requests {
        &self.requests
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.requests.send(None, method, params)
    }

    /// See [`Requests::request`].
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Box<RawValue>>> + Send + 'static {
        self.requests.request(method, params)
    }
}

impl Requests {
    /// Sends a request. The request is queued before this returns, so requests
    /// reach the engine in the order of the calls.
    pub fn request(
        &self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Box<RawValue>>> + Send + 'static {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        let sent = match self.pending.lock().as_mut() {
            Some(pending) => {
                pending.insert(id, sender);
                Ok(())
            }
            None => Err(anyhow!("the engine is not running")),
        }
        .and_then(|()| self.send(Some(id), method, params));
        async move {
            sent?;
            receiver
                .await
                .map_err(|_| anyhow!("the engine stopped before it replied"))?
        }
    }

    fn send(&self, id: Option<u64>, method: &str, params: Value) -> Result<()> {
        let message = serde_json::to_string(&Outgoing {
            jsonrpc: "2.0",
            id,
            method,
            params,
        })?;
        self.outgoing
            .try_send(message)
            .map_err(|_| anyhow!("the engine is not running"))
    }
}

async fn read_replies(
    output: impl AsyncRead + Unpin,
    pending: &Mutex<Option<HashMap<u64, Reply>>>,
) -> Result<()> {
    let mut output = BufReader::new(output);
    let mut line = Vec::new();
    loop {
        line.clear();
        if output.read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let incoming: Incoming = match serde_json::from_slice(&line) {
            Ok(incoming) => incoming,
            Err(error) => {
                log::error!("the engine sent a line that is not a reply: {error}");
                continue;
            }
        };
        let Some(id) = incoming.id else {
            continue;
        };
        let reply = match (incoming.result, incoming.error) {
            (_, Some(error)) => Err(anyhow!(error.message)),
            (Some(result), None) => Ok(result),
            (None, None) => Err(anyhow!("the engine sent an empty reply")),
        };
        let sender = match pending.lock().as_mut() {
            Some(pending) => pending.remove(&id),
            None => bail!("the engine replied after its connection closed"),
        };
        if let Some(sender) = sender
            && sender.send(reply).is_err()
        {
            log::trace!("the caller no longer waits for engine reply {id}");
        }
    }
}

async fn exit_reason(mut child: Child, last_message: Option<String>) -> String {
    let status = match child.status().await {
        Ok(status) => format!("the engine stopped ({status})"),
        Err(error) => format!("the engine stopped ({error})"),
    };
    match last_message {
        Some(message) => format!("{status}: {message}"),
        None => status,
    }
}
