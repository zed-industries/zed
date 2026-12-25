pub mod client;
pub mod listener;
pub mod oauth;
pub mod protocol;
#[cfg(any(test, feature = "test-support"))]
pub mod test;
pub mod transport;
pub mod types;

use collections::HashMap;
use http_client::HttpClient;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::{fmt::Display, path::PathBuf};

use anyhow::Result;
use client::{Client, StdinPrefix};
use futures::{FutureExt as _, StreamExt as _};
use gpui::{AsyncApp, Task};
use parking_lot::{Mutex, RwLock};
pub use settings::ContextServerCommand;
use url::Url;

use crate::oauth::WwwAuthenticate;
use crate::transport::HttpTransport;
use crate::types::{Notification as _, notifications};

/// How long to wait before subscribing to tool list changes again after the
/// subscription was interrupted. The delay doubles with every interruption in
/// a row, up to [`MAX_RESUBSCRIBE_DELAY`].
const MIN_RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);
const MAX_RESUBSCRIBE_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContextServerId(pub Arc<str>);

impl Display for ContextServerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

enum ContextServerTransport {
    Stdio(ContextServerCommand, Option<PathBuf>, Option<StdinPrefix>),
    Custom(Arc<dyn crate::transport::Transport>),
}

pub struct ContextServer {
    id: ContextServerId,
    client: RwLock<Option<Arc<crate::protocol::InitializedContextServerProtocol>>>,
    /// The `subscriptions/listen` stream for tool list changes. It belongs to
    /// the server rather than to the consumers of its notifications: every
    /// handler registered on the client receives every notification, so a
    /// stream per consumer would deliver each change once per consumer and
    /// stream.
    tool_changes_listener: Mutex<Option<Task<()>>>,
    configuration: ContextServerTransport,
    request_timeout: Option<Duration>,
}

impl ContextServer {
    pub fn stdio(
        id: ContextServerId,
        command: ContextServerCommand,
        working_directory: Option<Arc<Path>>,
        stdin_prefix: Option<StdinPrefix>,
    ) -> Self {
        Self {
            id,
            client: RwLock::new(None),
            tool_changes_listener: Mutex::new(None),
            configuration: ContextServerTransport::Stdio(
                command,
                working_directory.map(|directory| directory.to_path_buf()),
                stdin_prefix,
            ),
            request_timeout: None,
        }
    }

    pub fn http(
        id: ContextServerId,
        endpoint: &Url,
        headers: HashMap<String, String>,
        http_client: Arc<dyn HttpClient>,
        executor: gpui::BackgroundExecutor,
        request_timeout: Option<Duration>,
    ) -> Result<Self> {
        let transport = match endpoint.scheme() {
            "http" | "https" => {
                log::info!("Using HTTP transport for {}", endpoint);
                let transport =
                    HttpTransport::new(http_client, endpoint.to_string(), headers, executor);
                Arc::new(transport) as _
            }
            _ => anyhow::bail!("unsupported MCP url scheme {}", endpoint.scheme()),
        };
        Ok(Self::new_with_timeout(id, transport, request_timeout))
    }

    pub fn new(id: ContextServerId, transport: Arc<dyn crate::transport::Transport>) -> Self {
        Self::new_with_timeout(id, transport, None)
    }

    pub fn new_with_timeout(
        id: ContextServerId,
        transport: Arc<dyn crate::transport::Transport>,
        request_timeout: Option<Duration>,
    ) -> Self {
        Self {
            id,
            client: RwLock::new(None),
            tool_changes_listener: Mutex::new(None),
            configuration: ContextServerTransport::Custom(transport),
            request_timeout,
        }
    }

    pub fn id(&self) -> ContextServerId {
        self.id.clone()
    }

    pub fn client(&self) -> Option<Arc<crate::protocol::InitializedContextServerProtocol>> {
        self.client.read().clone()
    }

    /// The authentication challenge from the last `401 Unauthorized` response
    /// this server's transport gave up on, if any. See
    /// [`crate::transport::Transport::auth_challenge`].
    pub fn auth_challenge(&self) -> Option<WwwAuthenticate> {
        match &self.configuration {
            ContextServerTransport::Stdio(..) => None,
            ContextServerTransport::Custom(transport) => transport.auth_challenge(),
        }
    }

    pub async fn start(&self, cx: &AsyncApp) -> Result<()> {
        match self.initialize(self.new_client(cx)?, cx).await {
            Err(error) if error.is::<crate::protocol::ConnectionClosedDuringProbe>() => {
                log::info!(
                    "context server {} exited on server/discover, restarting it with the legacy handshake",
                    self.id
                );
                self.initialize_legacy(self.new_client(cx)?, cx).await
            }
            result => result,
        }
    }

    fn new_client(&self, cx: &AsyncApp) -> Result<Client> {
        Ok(match &self.configuration {
            ContextServerTransport::Stdio(command, working_directory, stdin_prefix) => {
                Client::stdio(
                    client::ContextServerId(self.id.0.clone()),
                    client::ModelContextServerBinary {
                        executable: Path::new(&command.path).to_path_buf(),
                        args: command.args.clone(),
                        env: command.env.clone(),
                        timeout: command.timeout,
                        stdin_prefix: stdin_prefix.clone(),
                    },
                    working_directory,
                    cx.clone(),
                )?
            }
            ContextServerTransport::Custom(transport) => Client::new(
                client::ContextServerId(self.id.0.clone()),
                self.id().0,
                transport.clone(),
                self.request_timeout,
                cx.clone(),
            )?,
        })
    }

    async fn initialize(&self, client: Client, cx: &AsyncApp) -> Result<()> {
        log::debug!("starting context server {}", self.id);
        let initialized_protocol = crate::protocol::ModelContextProtocol::new(client)
            .initialize(Self::client_info())
            .await?;
        self.set_initialized(initialized_protocol, cx);
        Ok(())
    }

    async fn initialize_legacy(&self, client: Client, cx: &AsyncApp) -> Result<()> {
        let initialized_protocol = crate::protocol::ModelContextProtocol::new(client)
            .initialize_legacy(Self::client_info())
            .await?;
        self.set_initialized(initialized_protocol, cx);
        Ok(())
    }

    fn client_info() -> types::Implementation {
        types::Implementation {
            name: "Zed".to_string(),
            title: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: None,
        }
    }

    fn set_initialized(
        &self,
        initialized_protocol: crate::protocol::InitializedContextServerProtocol,
        cx: &AsyncApp,
    ) {
        log::debug!(
            "context server {} initialized: protocol version {}, server {:?}, capabilities {:?}",
            self.id,
            initialized_protocol.protocol_version(),
            initialized_protocol.server_info(),
            initialized_protocol.capabilities(),
        );

        let protocol = Arc::new(initialized_protocol);
        *self.tool_changes_listener.lock() = self.listen_for_tool_changes(&protocol, cx);
        *self.client.write() = Some(protocol);
    }

    /// Servers speaking MCP 2026-07-28 only send change notifications on a
    /// `subscriptions/listen` stream, while legacy servers push them
    /// unsolicited. Subscribing to a server that does not announce tool list
    /// changes would only have it end the stream right away.
    ///
    /// A subscription the server ends gracefully, or rejects, is not renewed.
    /// One that is interrupted, for example by a proxy closing an idle HTTP
    /// connection, is renewed with backoff. Changes made while it was down
    /// are caught up on by announcing a tool list change once the renewed
    /// subscription is acknowledged.
    fn listen_for_tool_changes(
        &self,
        protocol: &Arc<crate::protocol::InitializedContextServerProtocol>,
        cx: &AsyncApp,
    ) -> Option<Task<()>> {
        let announces_tool_changes = protocol
            .capabilities()
            .tools
            .as_ref()
            .and_then(|tools| tools.list_changed)
            == Some(true);
        if !protocol.is_modern() || !announces_tool_changes {
            return None;
        }
        let id = self.id.clone();
        let protocol = protocol.clone();
        Some(cx.spawn(async move |cx| {
            let (acknowledged_tx, mut acknowledged_rx) = futures::channel::mpsc::unbounded();
            let _acknowledgments = protocol.on_notification(
                notifications::SubscriptionsAcknowledged::METHOD,
                Box::new(move |_params, _cx| {
                    acknowledged_tx.unbounded_send(()).ok();
                }),
            );

            let mut delay = MIN_RESUBSCRIBE_DELAY;
            let mut renewed = false;
            loop {
                let listen = protocol
                    .listen_to_notifications(types::SubscriptionFilter {
                        tools_list_changed: Some(true),
                        ..Default::default()
                    })
                    .fuse();
                let mut listen = std::pin::pin!(listen);
                let result = loop {
                    futures::select_biased! {
                        result = listen => break result,
                        _ = acknowledged_rx.select_next_some() => {
                            delay = MIN_RESUBSCRIBE_DELAY;
                            if std::mem::take(&mut renewed) {
                                log::debug!(
                                    "context server {id} renewed its tools/list_changed subscription"
                                );
                                protocol.dispatch_notification(
                                    notifications::ToolsListChanged::METHOD,
                                    serde_json::Value::Null,
                                    cx,
                                );
                            }
                        }
                    }
                };

                match result {
                    Ok(()) => {
                        log::debug!("context server {id} ended its tools/list_changed subscription");
                        return;
                    }
                    Err(error) if is_interruption(&error) => {
                        log::info!(
                            "tools/list_changed subscription for context server {id} was \
                             interrupted, subscribing again in {delay:?}: {error:#}"
                        );
                        cx.background_executor().timer(delay).await;
                        delay = (delay * 2).min(MAX_RESUBSCRIBE_DELAY);
                        renewed = true;
                    }
                    Err(error) => {
                        log::warn!(
                            "failed to subscribe to tools/list_changed for context server {id}: {error:#}"
                        );
                        return;
                    }
                }
            }
        }))
    }

    pub fn stop(&self) -> Result<()> {
        // The subscription holds on to the client, and cancelling it needs the
        // client's connection, so it is cancelled first.
        self.tool_changes_listener.lock().take();
        let mut client = self.client.write();
        if let Some(protocol) = client.take() {
            drop(protocol);
        }
        // The transport is reused by the next start. Long-lived requests of
        // the stopped client, such as `subscriptions/listen`, must not keep
        // running on it until then.
        if let ContextServerTransport::Custom(transport) = &self.configuration {
            transport.reset();
        }
        Ok(())
    }
}

/// Whether a subscription ended because its stream was cut rather than because
/// the server rejected it. The HTTP transport reports a response stream that
/// closes before responding, and an HTTP error without a JSON-RPC error body,
/// as an internal error.
fn is_interruption(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<client::Error>()
        .is_some_and(|error| error.code == client::INTERNAL_ERROR)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test::{
        FakeTransport, create_fake_transport, create_modern_fake_transport, messages_with_method,
    };
    use crate::types::{Request as _, requests};
    use gpui::TestAppContext;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn tools_capabilities(list_changed: Option<bool>) -> types::ServerCapabilities {
        types::ServerCapabilities {
            tools: Some(types::ToolsCapabilities { list_changed }),
            ..Default::default()
        }
    }

    fn legacy_transport(list_changed: Option<bool>, cx: &TestAppContext) -> FakeTransport {
        create_fake_transport("legacy", cx.executor()).on_request::<requests::Initialize, _>(
            move |_params| async move {
                types::InitializeResponse {
                    protocol_version: types::ProtocolVersion(
                        types::LATEST_LEGACY_PROTOCOL_VERSION.to_string(),
                    ),
                    server_info: ContextServer::client_info(),
                    capabilities: tools_capabilities(list_changed),
                    meta: None,
                }
            },
        )
    }

    #[gpui::test]
    async fn test_listens_for_tool_changes_only_when_announced(cx: &mut TestAppContext) {
        for (modern, list_changed, expected_subscriptions) in [
            (true, Some(true), 1),
            (true, Some(false), 0),
            (true, None, 0),
            // Legacy servers push change notifications without a subscription.
            (false, Some(true), 0),
        ] {
            let transport = if modern {
                create_modern_fake_transport(
                    "modern",
                    tools_capabilities(list_changed),
                    cx.executor(),
                )
            } else {
                legacy_transport(list_changed, cx)
            };
            // An unanswered subscription stays open.
            let transport = transport.ignore_requests(requests::SubscriptionsListen::METHOD);
            let sent_messages = transport.sent_messages();
            let server = ContextServer::new(ContextServerId("test".into()), Arc::new(transport));
            server
                .start(&cx.to_async())
                .await
                .expect("server should start");
            cx.run_until_parked();

            assert_eq!(
                messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD)
                    .len(),
                expected_subscriptions,
                "modern={modern}, list_changed={list_changed:?}"
            );
        }
    }

    #[gpui::test]
    async fn test_stop_ends_the_tool_changes_subscription(cx: &mut TestAppContext) {
        let transport =
            create_modern_fake_transport("modern", tools_capabilities(Some(true)), cx.executor())
                .ignore_requests(requests::SubscriptionsListen::METHOD);
        let sent_messages = transport.sent_messages();
        let server = ContextServer::new(ContextServerId("test".into()), Arc::new(transport));

        server
            .start(&cx.to_async())
            .await
            .expect("server should start");
        cx.run_until_parked();
        let client = Arc::downgrade(&server.client().expect("server should be running"));
        server.stop().expect("server should stop");
        cx.run_until_parked();
        // The open subscription must not keep the stopped client alive.
        assert!(client.upgrade().is_none());

        // A restarted server subscribes again.
        server
            .start(&cx.to_async())
            .await
            .expect("server should restart");
        cx.run_until_parked();
        assert_eq!(
            messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD)
                .len(),
            2
        );
    }

    #[gpui::test]
    async fn test_interrupted_tool_changes_subscription_is_renewed(cx: &mut TestAppContext) {
        let transport = Arc::new(
            create_modern_fake_transport("modern", tools_capabilities(Some(true)), cx.executor())
                .ignore_requests(requests::SubscriptionsListen::METHOD),
        );
        let sent_messages = transport.sent_messages();
        let server = ContextServer::new(ContextServerId("test".into()), transport.clone());
        server
            .start(&cx.to_async())
            .await
            .expect("server should start");
        cx.run_until_parked();

        let announced_changes = Arc::new(AtomicUsize::new(0));
        let _tool_changes = server
            .client()
            .expect("server should be running")
            .on_notification(
                notifications::ToolsListChanged::METHOD,
                Box::new({
                    let announced_changes = announced_changes.clone();
                    move |_params, _cx| {
                        announced_changes.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            );
        let subscriptions =
            || messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD);
        let acknowledge = |subscription: &serde_json::Value| {
            transport
                .send_to_client(json!({
                    "jsonrpc": "2.0",
                    "method": notifications::SubscriptionsAcknowledged::METHOD,
                    "params": {
                        "_meta": { types::meta_keys::SUBSCRIPTION_ID: subscription["id"] },
                        "notifications": { "toolsListChanged": true },
                    },
                }))
                .expect("acknowledgment should be delivered");
        };

        // The tools were just loaded, so the first subscription needs no catch-up.
        acknowledge(&subscriptions()[0]);
        cx.run_until_parked();
        assert_eq!(announced_changes.load(Ordering::SeqCst), 0);

        // Cut the stream the way the HTTP transport reports it.
        transport
            .send_to_client(json!({
                "jsonrpc": "2.0",
                "id": subscriptions()[0]["id"],
                "error": {
                    "code": client::INTERNAL_ERROR,
                    "message": "MCP server closed the response stream before responding",
                },
            }))
            .expect("error should be delivered");
        cx.run_until_parked();
        assert_eq!(subscriptions().len(), 1, "renewal waits for its delay");

        cx.executor().advance_clock(MIN_RESUBSCRIBE_DELAY);
        cx.run_until_parked();
        assert_eq!(subscriptions().len(), 2);

        // Changes made while the subscription was down are caught up on.
        acknowledge(&subscriptions()[1]);
        cx.run_until_parked();
        assert_eq!(announced_changes.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn test_tool_changes_subscription_is_not_renewed_when_ended_or_rejected(
        cx: &mut TestAppContext,
    ) {
        for (case, outcome) in [
            ("ended gracefully", Ok(json!({ "resultType": "complete" }))),
            (
                "rejected",
                Err(client::Error {
                    message: "Method not found".to_string(),
                    code: client::METHOD_NOT_FOUND,
                    data: None,
                }),
            ),
        ] {
            let transport = create_modern_fake_transport(
                "modern",
                tools_capabilities(Some(true)),
                cx.executor(),
            )
            .on_raw_request(requests::SubscriptionsListen::METHOD, move |_params| {
                let outcome = outcome.clone();
                async move { outcome }
            });
            let sent_messages = transport.sent_messages();
            let server = ContextServer::new(ContextServerId("test".into()), Arc::new(transport));
            server.start(&cx.to_async()).await.expect(case);
            cx.run_until_parked();
            cx.executor().advance_clock(MAX_RESUBSCRIBE_DELAY * 2);
            cx.run_until_parked();

            assert_eq!(
                messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD)
                    .len(),
                1,
                "{case}"
            );
        }
    }
}
