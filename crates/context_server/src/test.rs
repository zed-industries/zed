use anyhow::Context as _;
use collections::HashMap;
use futures::{FutureExt, Stream, StreamExt as _, future::BoxFuture, lock::Mutex};
use gpui::BackgroundExecutor;
use std::{pin::Pin, sync::Arc};

use crate::{
    client::{self, RequestId},
    transport::Transport,
    types::{
        self, Implementation, InitializeResponse, ProtocolVersion, Request as _, ServerCapabilities,
    },
};

/// A fake transport for a server speaking the legacy (`initialize`-based)
/// protocol.
pub fn create_fake_transport(
    name: impl Into<String>,
    executor: BackgroundExecutor,
) -> FakeTransport {
    let name = name.into();
    FakeTransport::new(executor).on_request::<types::requests::Initialize, _>(move |_params| {
        let name = name.clone();
        async move { create_initialize_response(name.clone()) }
    })
}

/// A fake transport for a server speaking the modern MCP 2026-07-28 protocol,
/// which answers `server/discover`.
pub fn create_modern_fake_transport(
    name: impl Into<String>,
    capabilities: ServerCapabilities,
    executor: BackgroundExecutor,
) -> FakeTransport {
    let name = name.into();
    let capabilities = Arc::new(capabilities);
    FakeTransport::new(executor).on_raw_request(
        types::requests::ServerDiscover::METHOD,
        move |_params| {
            let name = name.clone();
            let capabilities = capabilities.clone();
            async move {
                Ok(serde_json::json!({
                    "resultType": "complete",
                    "supportedVersions": [types::VERSION_2026_07_28],
                    "capabilities": capabilities.as_ref(),
                    "_meta": {
                        types::meta_keys::SERVER_INFO: server_info(name),
                    },
                    "ttlMs": 0,
                    "cacheScope": "private",
                }))
            }
        },
    )
}

fn server_info(server_name: String) -> Implementation {
    Implementation {
        name: server_name,
        title: None,
        version: "1.0.0".to_string(),
        description: None,
    }
}

fn create_initialize_response(server_name: String) -> InitializeResponse {
    InitializeResponse {
        protocol_version: ProtocolVersion(types::LATEST_LEGACY_PROTOCOL_VERSION.to_string()),
        server_info: server_info(server_name),
        capabilities: ServerCapabilities::default(),
        meta: None,
    }
}

type RawRequestHandler = Arc<
    dyn Send
        + Sync
        + Fn(serde_json::Value) -> BoxFuture<'static, Result<serde_json::Value, client::Error>>,
>;

pub struct FakeTransport {
    request_handlers: HashMap<&'static str, RawRequestHandler>,
    ignored_methods: Vec<&'static str>,
    closing_methods: Vec<&'static str>,
    tx: futures::channel::mpsc::UnboundedSender<String>,
    rx: Arc<Mutex<futures::channel::mpsc::UnboundedReceiver<String>>>,
    sent_messages: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    executor: BackgroundExecutor,
}

impl FakeTransport {
    pub fn new(executor: BackgroundExecutor) -> Self {
        let (tx, rx) = futures::channel::mpsc::unbounded();
        Self {
            request_handlers: Default::default(),
            ignored_methods: Vec::new(),
            closing_methods: Vec::new(),
            tx,
            rx: Arc::new(Mutex::new(rx)),
            sent_messages: Default::default(),
            executor,
        }
    }

    pub fn on_request<T, Fut>(
        self,
        handler: impl 'static + Send + Sync + Fn(T::Params) -> Fut,
    ) -> Self
    where
        T: types::Request,
        Fut: 'static + Send + Future<Output = T::Response>,
    {
        self.on_raw_request(T::METHOD, move |params| {
            let params: T::Params =
                serde_json::from_value(params).expect("Invalid parameters received");
            let response = handler(params);
            async move { Ok(serde_json::to_value(response.await).expect("serializable response")) }
        })
    }

    /// Registers a handler receiving the request's raw `params` and returning
    /// either a raw `result` or a JSON-RPC error.
    pub fn on_raw_request<Fut>(
        mut self,
        method: &'static str,
        handler: impl 'static + Send + Sync + Fn(serde_json::Value) -> Fut,
    ) -> Self
    where
        Fut: 'static + Send + Future<Output = Result<serde_json::Value, client::Error>>,
    {
        self.request_handlers
            .insert(method, Arc::new(move |params| handler(params).boxed()));
        self
    }

    /// Never answers requests with this method, like a server that silently
    /// drops requests it does not understand.
    pub fn ignore_requests(mut self, method: &'static str) -> Self {
        self.ignored_methods.push(method);
        self
    }

    /// Closes the connection instead of answering requests with this method,
    /// like a stdio server that exits on a request it does not expect.
    pub fn close_on_request(mut self, method: &'static str) -> Self {
        self.closing_methods.push(method);
        self
    }

    /// Every JSON-RPC message sent through this transport, in order.
    pub fn sent_messages(&self) -> Arc<parking_lot::Mutex<Vec<serde_json::Value>>> {
        self.sent_messages.clone()
    }

    /// Delivers a message to the client as if the server had sent it on its
    /// own, such as a change notification.
    pub fn send_to_client(&self, message: serde_json::Value) -> anyhow::Result<()> {
        self.tx
            .unbounded_send(message.to_string())
            .context("sending a message")
    }
}

#[async_trait::async_trait]
impl Transport for FakeTransport {
    async fn send(&self, message: String) -> anyhow::Result<()> {
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&message) else {
            return Ok(());
        };
        self.sent_messages.lock().push(message.clone());

        let Some(id) = message.get("id").cloned() else {
            return Ok(());
        };
        let method = message
            .get("method")
            .and_then(|method| method.as_str())
            .context("request without a method")?;
        let params = message
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        if self.ignored_methods.contains(&method) {
            return Ok(());
        }
        if self.closing_methods.contains(&method) {
            self.tx.close_channel();
            return Ok(());
        }
        let response = match self.request_handlers.get(method) {
            Some(handler) => match handler(params).await {
                Ok(result) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(error) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": error }),
            },
            // Answer unknown methods the way real servers do, which is also
            // how a legacy server rejects the `server/discover` probe.
            None => {
                log::debug!("No handler registered for MCP request '{method}'");
                if method == types::requests::Initialize::METHOD {
                    // Modern-only servers do not implement the handshake.
                    return Ok(());
                }
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": client::METHOD_NOT_FOUND, "message": "Method not found" },
                })
            }
        };
        self.tx
            .unbounded_send(response.to_string())
            .context("sending a message")?;
        Ok(())
    }

    fn receive(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        let rx = self.rx.clone();
        let executor = self.executor.clone();
        Box::pin(futures::stream::unfold(rx, move |rx| {
            let executor = executor.clone();
            async move {
                let mut rx_guard = rx.lock().await;
                executor.simulate_random_delay().await;
                if let Some(message) = rx_guard.next().await {
                    drop(rx_guard);
                    Some((message, rx))
                } else {
                    None
                }
            }
        }))
    }

    fn receive_err(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        Box::pin(futures::stream::empty())
    }
}

/// The JSON-RPC id of a sent message.
pub fn message_id(message: &serde_json::Value) -> Option<RequestId> {
    serde_json::from_value(message.get("id")?.clone()).ok()
}

/// The sent messages with the given method.
pub fn messages_with_method(
    messages: &[serde_json::Value],
    method: &str,
) -> Vec<serde_json::Value> {
    messages
        .iter()
        .filter(|message| message.get("method").and_then(|value| value.as_str()) == Some(method))
        .cloned()
        .collect()
}
