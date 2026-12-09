//! This module implements parts of the Model Context Protocol.
//!
//! It handles connection establishment for both protocol eras and provides a
//! general interface to interacting with an MCP server. It uses the generic
//! JSON-RPC client to read/write messages and the types from types.rs for
//! serialization/deserialization of messages.
//!
//! Servers implementing MCP 2026-07-28 or later ("modern") are stateless:
//! every request carries the protocol version, client identity, and client
//! capabilities in its `_meta`. Older servers ("legacy") require the
//! `initialize` handshake. Connecting probes with `server/discover` and falls
//! back to the handshake when the server does not answer like a modern one.

use std::time::Duration;

use anyhow::{Context as _, Result};
use futures::{channel::oneshot, future::BoxFuture};
use gpui::AsyncApp;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::client::{self, Client, ConnectionClosed, NotificationSubscription, RequestTimedOut};
use crate::oauth::WwwAuthenticate;
use crate::types::{self, Notification, Request, error_codes, meta_keys};

/// A server may keep answering `input_required`; give up eventually rather
/// than retrying forever.
const MAX_INPUT_REQUIRED_ROUNDS: usize = 10;

pub struct ModelContextProtocol {
    inner: Client,
}

/// The server closed the connection in response to the `server/discover`
/// probe. Some legacy stdio servers (for example those built on `rmcp` 1.x)
/// exit on any request before `initialize` instead of answering it. The
/// connection cannot be reused, so the caller has to start the server again
/// and connect with [`ModelContextProtocol::initialize_legacy`].
#[derive(Debug)]
pub struct ConnectionClosedDuringProbe;

impl std::fmt::Display for ConnectionClosedDuringProbe {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "MCP server closed the connection in response to server/discover"
        )
    }
}

impl std::error::Error for ConnectionClosedDuringProbe {}

/// How the probe classified the server.
enum ProbeOutcome {
    Modern {
        protocol_version: String,
        discover: types::DiscoverResponse,
    },
    Legacy {
        protocol_version: String,
    },
}

impl ModelContextProtocol {
    pub(crate) fn new(inner: Client) -> Self {
        Self { inner }
    }

    pub async fn initialize(
        self,
        client_info: types::Implementation,
    ) -> Result<InitializedContextServerProtocol> {
        match self.probe(&client_info).await? {
            ProbeOutcome::Modern {
                protocol_version,
                discover,
            } => {
                log::trace!("mcp server info {:?}", discover.server_info());
                self.inner.set_protocol_version(&protocol_version);
                Ok(InitializedContextServerProtocol {
                    request_meta: Some(request_meta(&protocol_version, &client_info)?),
                    server_info: discover.server_info(),
                    capabilities: discover.capabilities,
                    protocol_version,
                    inner: self.inner,
                })
            }
            ProbeOutcome::Legacy { protocol_version } => {
                self.legacy_initialize(client_info, protocol_version).await
            }
        }
    }

    /// Connects with the legacy `initialize` handshake without probing first.
    pub async fn initialize_legacy(
        self,
        client_info: types::Implementation,
    ) -> Result<InitializedContextServerProtocol> {
        self.legacy_initialize(
            client_info,
            types::LATEST_LEGACY_PROTOCOL_VERSION.to_string(),
        )
        .await
    }

    /// Detects the server's era by sending `server/discover`.
    ///
    /// A `DiscoverResult` or a well-formed `UnsupportedProtocolVersionError`
    /// identifies a modern server. Any other JSON-RPC error, or no answer in
    /// time, identifies a legacy server: those answer unknown requests before
    /// `initialize` with implementation-defined errors or not at all, so the
    /// fallback must not depend on a specific error code. Transport failures
    /// (such as an authentication challenge) say nothing about the era and
    /// fail the connection.
    ///
    /// The probe waits as long as any other request. A shorter timeout would
    /// only speed up legacy servers that ignore unknown requests, and it would
    /// misclassify modern servers that are slow to start (common for stdio
    /// servers launched via a package manager) as legacy servers, which then
    /// fail the `initialize` handshake they do not implement.
    async fn probe(&self, client_info: &types::Implementation) -> Result<ProbeOutcome> {
        let mut requested_version = types::LATEST_PROTOCOL_VERSION.to_string();
        // A modern server may reject the requested version while supporting a
        // different modern one, so allow a second probe with that version.
        for _ in 0..2 {
            let params = ParamsWithMeta {
                meta: request_meta(&requested_version, client_info)?,
            };
            let response = self
                .inner
                .request_with::<Value>(
                    types::requests::ServerDiscover::METHOD,
                    params,
                    None,
                    Some(self.inner.request_timeout()),
                )
                .await;

            let result = match response {
                Ok(result) => result,
                Err(error) => {
                    if error.is::<RequestTimedOut>() {
                        log::debug!("server/discover timed out, assuming a legacy server");
                        return Ok(legacy_outcome(types::LATEST_LEGACY_PROTOCOL_VERSION));
                    }
                    if error.is::<ConnectionClosed>() {
                        log::debug!(
                            "server/discover closed the connection, assuming a legacy server"
                        );
                        return Err(anyhow::Error::new(ConnectionClosedDuringProbe));
                    }
                    let Some(rpc_error) = error.downcast_ref::<client::Error>() else {
                        return Err(error);
                    };
                    let Some(supported) = unsupported_protocol_versions(rpc_error) else {
                        log::debug!(
                            "server/discover failed ({}: {}), assuming a legacy server",
                            rpc_error.code,
                            rpc_error.message
                        );
                        return Ok(legacy_outcome(types::LATEST_LEGACY_PROTOCOL_VERSION));
                    };
                    let version = select_protocol_version(&supported)?;
                    if types::is_modern_protocol_version(version) {
                        anyhow::ensure!(
                            version != requested_version,
                            "MCP server rejected protocol version {requested_version} although it \
                             lists it as supported"
                        );
                        requested_version = version.to_string();
                        continue;
                    }
                    return Ok(legacy_outcome(version));
                }
            };

            // Legacy servers may answer unknown requests leniently, but only a
            // modern server includes `resultType`.
            if result.get("resultType").is_none() {
                log::debug!("server/discover result has no resultType, assuming a legacy server");
                return Ok(legacy_outcome(types::LATEST_LEGACY_PROTOCOL_VERSION));
            }
            anyhow::ensure!(
                result_type(&result, true)? == types::ResultType::Complete,
                "MCP server answered server/discover with an input_required result"
            );
            let discover: types::DiscoverResponse =
                serde_json::from_value(result).context("invalid server/discover result")?;
            let version = select_protocol_version(&discover.supported_versions)?;
            if types::is_modern_protocol_version(version) {
                return Ok(ProbeOutcome::Modern {
                    protocol_version: version.to_string(),
                    discover,
                });
            }
            return Ok(legacy_outcome(version));
        }
        anyhow::bail!("MCP server rejected every protocol version it claims to support")
    }

    async fn legacy_initialize(
        self,
        client_info: types::Implementation,
        protocol_version: String,
    ) -> Result<InitializedContextServerProtocol> {
        let params = types::InitializeParams {
            protocol_version: types::ProtocolVersion(protocol_version),
            capabilities: types::ClientCapabilities::default(),
            meta: None,
            client_info,
        };

        let response: types::InitializeResponse = self
            .inner
            .request(types::requests::Initialize::METHOD, params)
            .await?;

        anyhow::ensure!(
            types::LEGACY_PROTOCOL_VERSIONS.contains(&response.protocol_version.0.as_str()),
            "Unsupported protocol version: {:?}",
            response.protocol_version
        );

        log::trace!("mcp server info {:?}", response.server_info);

        // Per MCP 2025-06-18, HTTP transport must attach the negotiated version
        // as `MCP-Protocol-Version` on every post-initialize request.
        self.inner
            .set_protocol_version(&response.protocol_version.0);

        let initialized_protocol = InitializedContextServerProtocol {
            inner: self.inner,
            protocol_version: response.protocol_version.0,
            capabilities: response.capabilities,
            server_info: Some(response.server_info),
            request_meta: None,
        };

        initialized_protocol.notify::<types::notifications::Initialized>(())?;

        Ok(initialized_protocol)
    }
}

fn legacy_outcome(protocol_version: &str) -> ProbeOutcome {
    ProbeOutcome::Legacy {
        protocol_version: protocol_version.to_string(),
    }
}

/// The versions advertised by a well-formed `UnsupportedProtocolVersionError`.
fn unsupported_protocol_versions(error: &client::Error) -> Option<Vec<String>> {
    if error.code != error_codes::UNSUPPORTED_PROTOCOL_VERSION {
        return None;
    }
    let data: types::UnsupportedProtocolVersionData =
        serde_json::from_value(error.data.clone()?).ok()?;
    Some(data.supported)
}

/// Picks our most preferred version among those the server supports.
fn select_protocol_version(supported: &[String]) -> Result<&'static str> {
    types::MODERN_PROTOCOL_VERSIONS
        .iter()
        .chain(types::LEGACY_PROTOCOL_VERSIONS)
        .copied()
        .find(|version| supported.iter().any(|supported| supported == version))
        .with_context(|| {
            format!(
                "MCP server supports none of Zed's protocol versions (server supports: {})",
                supported.join(", ")
            )
        })
}

fn request_meta(
    protocol_version: &str,
    client_info: &types::Implementation,
) -> Result<Map<String, Value>> {
    let mut meta = Map::new();
    meta.insert(
        meta_keys::PROTOCOL_VERSION.to_string(),
        Value::String(protocol_version.to_string()),
    );
    meta.insert(
        meta_keys::CLIENT_INFO.to_string(),
        serde_json::to_value(client_info)?,
    );
    // Zed declares no optional client capabilities: it cannot answer
    // sampling, elicitation, or roots requests.
    meta.insert(
        meta_keys::CLIENT_CAPABILITIES.to_string(),
        serde_json::to_value(types::ClientCapabilities::default())?,
    );
    Ok(meta)
}

#[derive(Serialize)]
struct ParamsWithMeta {
    #[serde(rename = "_meta")]
    meta: Map<String, Value>,
}

/// Reads a result's `resultType`. Modern servers must include it; results
/// from legacy servers omit it and are always complete.
fn result_type(result: &Value, required: bool) -> Result<types::ResultType> {
    match result.get("resultType") {
        Some(result_type) => serde_json::from_value(result_type.clone())
            .with_context(|| format!("invalid resultType {result_type} in MCP result")),
        None => {
            anyhow::ensure!(!required, "MCP result is missing the required resultType");
            Ok(types::ResultType::Complete)
        }
    }
}

pub struct InitializedContextServerProtocol {
    inner: Client,
    protocol_version: String,
    capabilities: types::ServerCapabilities,
    server_info: Option<types::Implementation>,
    /// The `_meta` fields stamped on every request. Only set for modern
    /// servers, which have no handshake to establish them once.
    request_meta: Option<Map<String, Value>>,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum ServerCapability {
    Experimental,
    Logging,
    Prompts,
    Resources,
    Tools,
}

impl InitializedContextServerProtocol {
    /// Check if the server supports a specific capability
    pub fn capable(&self, capability: ServerCapability) -> bool {
        match capability {
            ServerCapability::Experimental => self.capabilities.experimental.is_some(),
            ServerCapability::Logging => self.capabilities.logging.is_some(),
            ServerCapability::Prompts => self.capabilities.prompts.is_some(),
            ServerCapability::Resources => self.capabilities.resources.is_some(),
            ServerCapability::Tools => self.capabilities.tools.is_some(),
        }
    }

    pub fn capabilities(&self) -> &types::ServerCapabilities {
        &self.capabilities
    }

    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// The server's self-reported identity, for display and logging only.
    pub fn server_info(&self) -> Option<&types::Implementation> {
        self.server_info.as_ref()
    }

    /// Whether the server speaks a modern (2026-07-28 or later) protocol
    /// version.
    pub fn is_modern(&self) -> bool {
        self.request_meta.is_some()
    }

    pub async fn request<T: Request>(&self, params: T::Params) -> Result<T::Response> {
        self.request_with::<T>(params, None, Some(self.inner.request_timeout()))
            .await
    }

    pub async fn request_with<T: Request>(
        &self,
        params: T::Params,
        mut cancel_rx: Option<oneshot::Receiver<()>>,
        timeout: Option<Duration>,
    ) -> Result<T::Response> {
        let mut params = self.params_with_meta(params)?;
        let mut refreshed_tool_headers = false;
        for _ in 0..MAX_INPUT_REQUIRED_ROUNDS {
            let result = self
                .inner
                .request_with::<Value>(T::METHOD, &params, cancel_rx.as_mut(), timeout)
                .await;
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    // The server expects `Mcp-Param-*` headers we did not send,
                    // most likely because the tool's schema changed since we
                    // last listed tools. Listing them again refreshes the
                    // annotations the transport mirrors into headers.
                    let header_mismatch = error
                        .downcast_ref::<client::Error>()
                        .is_some_and(|error| error.code == error_codes::HEADER_MISMATCH);
                    if header_mismatch
                        && self.is_modern()
                        && T::METHOD == types::requests::CallTool::METHOD
                        && !refreshed_tool_headers
                    {
                        refreshed_tool_headers = true;
                        self.inner
                            .request_with::<Value>(
                                types::requests::ListTools::METHOD,
                                self.params_with_meta(())?,
                                cancel_rx.as_mut(),
                                timeout,
                            )
                            .await?;
                        continue;
                    }
                    return Err(error);
                }
            };

            match result_type(&result, self.is_modern())? {
                types::ResultType::Complete => return Ok(serde_json::from_value(result)?),
                types::ResultType::InputRequired => {
                    anyhow::ensure!(
                        self.is_modern() && types::INPUT_REQUIRED_METHODS.contains(&T::METHOD),
                        "MCP server returned an input_required result for {}, which does not \
                         support it",
                        T::METHOD
                    );
                    let request_state = request_state_for_retry(result)?;
                    if let Value::Object(params) = &mut params {
                        params.insert("requestState".to_string(), Value::String(request_state));
                    }
                }
            }
        }
        anyhow::bail!(
            "MCP server kept requesting more input for {} after {MAX_INPUT_REQUIRED_ROUNDS} attempts",
            T::METHOD
        )
    }

    /// Serializes request params, adding the per-request `_meta` fields modern
    /// servers require. Fields the caller already put in `_meta` are kept.
    fn params_with_meta(&self, params: impl Serialize) -> Result<Value> {
        let mut params = serde_json::to_value(params)?;
        let Some(request_meta) = &self.request_meta else {
            return Ok(params);
        };
        if params.is_null() {
            params = Value::Object(Map::new());
        }
        let Value::Object(object) = &mut params else {
            anyhow::bail!("MCP request params must be an object");
        };
        let meta = object
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if meta.is_null() {
            *meta = Value::Object(Map::new());
        }
        let Value::Object(meta) = meta else {
            anyhow::bail!("MCP request _meta must be an object");
        };
        for (key, value) in request_meta {
            meta.insert(key.clone(), value.clone());
        }
        Ok(params)
    }

    pub fn notify<T: Notification>(&self, params: T::Params) -> Result<()> {
        self.inner.notify(T::METHOD, params)
    }

    /// Opens a `subscriptions/listen` stream for the given notification types
    /// and resolves when the server ends the subscription.
    ///
    /// Subscribed notifications are delivered to the handlers registered with
    /// [`Self::on_notification`]. Dropping the future cancels the
    /// subscription. Legacy servers push notifications without a
    /// subscription, so for them this resolves immediately.
    pub async fn listen_to_notifications(&self, filter: types::SubscriptionFilter) -> Result<()> {
        if !self.is_modern() {
            return Ok(());
        }
        self.request_with::<types::requests::SubscriptionsListen>(
            types::SubscriptionsListenParams {
                notifications: filter,
            },
            None,
            None,
        )
        .await?;
        Ok(())
    }

    /// A future that resolves once the underlying transport's output loop has
    /// terminated — after a send failure, or when the client is dropped —
    /// yielding the authentication challenge recorded by the transport if it
    /// shut down on a `401 Unauthorized` response.
    ///
    /// Servers may accept the first request unauthenticated and only
    /// challenge a later request or notification. Awaiting this is what lets
    /// the owner of the connection notice such a challenge even when no
    /// request was in flight to carry a typed error back. Returns `None` if
    /// the shutdown signal was already claimed: there is a single signal per
    /// client.
    pub fn wait_for_shutdown(&self) -> Option<BoxFuture<'static, Option<WwwAuthenticate>>> {
        self.inner.wait_for_shutdown()
    }

    pub fn on_notification(
        &self,
        method: &'static str,
        f: Box<dyn 'static + Send + FnMut(Value, AsyncApp)>,
    ) -> NotificationSubscription {
        self.inner.on_notification(method, f)
    }

    /// Delivers a notification to the handlers registered with
    /// [`Self::on_notification`] as if the server had sent it.
    pub(crate) fn dispatch_notification(&self, method: &str, params: Value, cx: &mut AsyncApp) {
        self.inner.dispatch_notification(method, params, cx)
    }
}

/// Extracts the state to echo when retrying after an `input_required` result.
///
/// Zed declares no client capabilities, so a conforming server cannot ask it
/// for input and can only use `input_required` to have the request retried
/// with opaque state.
fn request_state_for_retry(result: Value) -> Result<String> {
    let input_required: types::InputRequiredResult =
        serde_json::from_value(result).context("invalid input_required result")?;
    if let Some(input_requests) = &input_required.input_requests
        && !input_requests.is_empty()
    {
        let mut methods = input_requests
            .values()
            .filter_map(|request| request.get("method")?.as_str())
            .collect::<Vec<_>>();
        methods.sort_unstable();
        methods.dedup();
        anyhow::bail!(
            "MCP server requested input Zed cannot provide: {}",
            methods.join(", ")
        );
    }
    input_required
        .request_state
        .context("MCP server returned an input_required result without input requests or state")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::{ContextServerId, METHOD_NOT_FOUND},
        test::{
            FakeTransport, create_fake_transport, create_modern_fake_transport,
            messages_with_method,
        },
        types::requests,
    };
    use gpui::TestAppContext;
    use parking_lot::Mutex;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    type SentMessages = Arc<Mutex<Vec<Value>>>;

    fn client_info() -> types::Implementation {
        types::Implementation {
            name: "Zed".to_string(),
            title: None,
            version: "1.0.0".to_string(),
            description: None,
        }
    }

    async fn connect(
        transport: FakeTransport,
        cx: &mut TestAppContext,
    ) -> (Result<InitializedContextServerProtocol>, SentMessages) {
        let sent_messages = transport.sent_messages();
        let client = Client::new(
            ContextServerId("test".into()),
            "test".into(),
            Arc::new(transport),
            Some(Duration::from_secs(5)),
            cx.to_async(),
        )
        .expect("client should start");
        let protocol = ModelContextProtocol::new(client)
            .initialize(client_info())
            .await;
        (protocol, sent_messages)
    }

    fn rpc_error(code: i32, data: Option<Value>) -> client::Error {
        client::Error {
            message: "error".to_string(),
            code,
            data,
        }
    }

    fn legacy_initialize_response(protocol_version: &str) -> types::InitializeResponse {
        types::InitializeResponse {
            protocol_version: types::ProtocolVersion(protocol_version.to_string()),
            capabilities: types::ServerCapabilities::default(),
            server_info: client_info(),
            meta: None,
        }
    }

    fn tools_capabilities() -> types::ServerCapabilities {
        types::ServerCapabilities {
            tools: Some(types::ToolsCapabilities { list_changed: None }),
            ..Default::default()
        }
    }

    fn empty_tools_result() -> Value {
        serde_json::json!({ "resultType": "complete", "tools": [], "ttlMs": 0, "cacheScope": "private" })
    }

    #[gpui::test]
    async fn test_legacy_server_falls_back_to_initialize(cx: &mut TestAppContext) {
        let (protocol, sent_messages) =
            connect(create_fake_transport("legacy", cx.executor()), cx).await;
        let protocol = protocol.expect("legacy server should connect");
        cx.run_until_parked();

        assert!(!protocol.is_modern());
        assert_eq!(
            protocol.protocol_version(),
            types::LATEST_LEGACY_PROTOCOL_VERSION
        );
        let sent_messages = sent_messages.lock();
        let methods = sent_messages
            .iter()
            .filter_map(|message| message.get("method")?.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            methods,
            [
                requests::ServerDiscover::METHOD,
                requests::Initialize::METHOD,
                types::notifications::Initialized::METHOD
            ]
        );
        let initialize = &messages_with_method(&sent_messages, requests::Initialize::METHOD)[0];
        assert_eq!(
            initialize["params"]["protocolVersion"],
            types::LATEST_LEGACY_PROTOCOL_VERSION
        );
    }

    #[gpui::test]
    async fn test_modern_server_is_used_statelessly(cx: &mut TestAppContext) {
        let transport = create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
            .on_raw_request(requests::ListTools::METHOD, |_params| async {
                Ok(empty_tools_result())
            });
        let (protocol, sent_messages) = connect(transport, cx).await;
        let protocol = protocol.expect("modern server should connect");

        assert!(protocol.is_modern());
        assert!(protocol.capable(ServerCapability::Tools));
        assert_eq!(protocol.protocol_version(), types::VERSION_2026_07_28);
        assert_eq!(
            protocol.server_info().map(|info| info.name.as_str()),
            Some("modern")
        );

        protocol
            .request::<requests::ListTools>(())
            .await
            .expect("tools/list should succeed");

        let sent_messages = sent_messages.lock();
        assert!(messages_with_method(&sent_messages, requests::Initialize::METHOD).is_empty());
        assert!(
            messages_with_method(&sent_messages, types::notifications::Initialized::METHOD)
                .is_empty()
        );
        let list_tools = &messages_with_method(&sent_messages, requests::ListTools::METHOD)[0];
        let meta = &list_tools["params"]["_meta"];
        assert_eq!(meta[meta_keys::PROTOCOL_VERSION], types::VERSION_2026_07_28);
        assert_eq!(meta[meta_keys::CLIENT_INFO]["name"], "Zed");
        assert_eq!(meta[meta_keys::CLIENT_CAPABILITIES], serde_json::json!({}));
    }

    #[gpui::test]
    async fn test_any_probe_error_except_version_negotiation_means_legacy(cx: &mut TestAppContext) {
        // Legacy servers may use any code for their own purposes, including
        // the ones the specification now reserves.
        for code in [
            METHOD_NOT_FOUND,
            client::INVALID_PARAMS,
            error_codes::HEADER_MISMATCH,
            error_codes::MISSING_REQUIRED_CLIENT_CAPABILITY,
            error_codes::UNSUPPORTED_PROTOCOL_VERSION,
        ] {
            let transport = create_fake_transport("legacy", cx.executor()).on_raw_request(
                requests::ServerDiscover::METHOD,
                move |_params| async move { Err(rpc_error(code, None)) },
            );
            let (protocol, _) = connect(transport, cx).await;
            let protocol = protocol.unwrap_or_else(|error| panic!("code {code}: {error}"));
            assert!(!protocol.is_modern(), "code {code}");
        }
    }

    #[gpui::test]
    async fn test_unanswered_probe_means_legacy(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor())
            .ignore_requests(requests::ServerDiscover::METHOD);
        let sent_messages = transport.sent_messages();
        let client = Client::new(
            ContextServerId("test".into()),
            "test".into(),
            Arc::new(transport),
            Some(Duration::from_secs(5)),
            cx.to_async(),
        )
        .expect("client should start");
        let connect = cx
            .background_executor
            .spawn(ModelContextProtocol::new(client).initialize(client_info()));
        cx.run_until_parked();
        cx.background_executor.advance_clock(Duration::from_secs(6));
        let protocol = connect.await;
        cx.run_until_parked();

        assert!(!protocol.expect("legacy server should connect").is_modern());
        // A legacy server must not see anything before `initialize`, not even
        // the cancellation of the probe it ignored.
        let sent_messages = sent_messages.lock();
        assert!(
            messages_with_method(&sent_messages, types::notifications::Cancelled::METHOD)
                .is_empty()
        );
    }

    #[gpui::test]
    async fn test_probe_closing_the_connection_requires_a_restart(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor())
            .close_on_request(requests::ServerDiscover::METHOD);
        let (protocol, sent_messages) = connect(transport, cx).await;

        let error = protocol
            .err()
            .expect("the closed connection cannot be used");
        assert!(error.is::<ConnectionClosedDuringProbe>(), "{error:#}");
        assert!(
            messages_with_method(&sent_messages.lock(), requests::Initialize::METHOD).is_empty()
        );
    }

    #[gpui::test]
    async fn test_initialize_legacy_skips_the_probe(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor());
        let sent_messages = transport.sent_messages();
        let client = Client::new(
            ContextServerId("test".into()),
            "test".into(),
            Arc::new(transport),
            Some(Duration::from_secs(5)),
            cx.to_async(),
        )
        .expect("client should start");
        let protocol = ModelContextProtocol::new(client)
            .initialize_legacy(client_info())
            .await
            .expect("legacy server should connect");
        cx.run_until_parked();

        assert!(!protocol.is_modern());
        let sent_messages = sent_messages.lock();
        assert!(messages_with_method(&sent_messages, requests::ServerDiscover::METHOD).is_empty());
        assert_eq!(
            messages_with_method(&sent_messages, requests::Initialize::METHOD).len(),
            1
        );
    }

    #[gpui::test]
    async fn test_lenient_legacy_discover_result_means_legacy(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor())
            .on_raw_request(requests::ServerDiscover::METHOD, |_params| async {
                Ok(serde_json::json!({}))
            });
        let (protocol, _) = connect(transport, cx).await;
        assert!(!protocol.expect("legacy server should connect").is_modern());
    }

    #[gpui::test]
    async fn test_unsupported_version_error_negotiates_legacy_version(cx: &mut TestAppContext) {
        let transport = FakeTransport::new(cx.executor())
            .on_raw_request(requests::ServerDiscover::METHOD, |_params| async {
                Err(rpc_error(
                    error_codes::UNSUPPORTED_PROTOCOL_VERSION,
                    Some(serde_json::json!({
                        "supported": [types::VERSION_2025_06_18],
                        "requested": types::VERSION_2026_07_28,
                    })),
                ))
            })
            .on_request::<requests::Initialize, _>(|_params| async {
                legacy_initialize_response(types::VERSION_2025_06_18)
            });
        let (protocol, sent_messages) = connect(transport, cx).await;
        let protocol = protocol.expect("server should connect");

        assert!(!protocol.is_modern());
        let sent_messages = sent_messages.lock();
        let initialize = &messages_with_method(&sent_messages, requests::Initialize::METHOD)[0];
        assert_eq!(
            initialize["params"]["protocolVersion"],
            types::VERSION_2025_06_18
        );
    }

    #[gpui::test]
    async fn test_no_mutual_protocol_version_fails(cx: &mut TestAppContext) {
        let transport = create_fake_transport("modern", cx.executor()).on_raw_request(
            requests::ServerDiscover::METHOD,
            |_params| async {
                Err(rpc_error(
                    error_codes::UNSUPPORTED_PROTOCOL_VERSION,
                    Some(serde_json::json!({ "supported": ["2099-01-01"], "requested": types::VERSION_2026_07_28 })),
                ))
            },
        );
        let (protocol, sent_messages) = connect(transport, cx).await;
        let error = protocol.err().expect("connecting should fail");

        assert!(
            error.to_string().contains("2099-01-01"),
            "unexpected error: {error}"
        );
        assert!(
            messages_with_method(&sent_messages.lock(), requests::Initialize::METHOD).is_empty()
        );
    }

    #[gpui::test]
    async fn test_invalid_discover_result_type_fails(cx: &mut TestAppContext) {
        for result_type in ["input_required", "some_future_type"] {
            let transport = create_fake_transport("modern", cx.executor()).on_raw_request(
                requests::ServerDiscover::METHOD,
                move |_params| async move {
                    Ok(serde_json::json!({
                        "resultType": result_type,
                        "supportedVersions": [types::VERSION_2026_07_28],
                        "capabilities": {},
                    }))
                },
            );
            let (protocol, sent_messages) = connect(transport, cx).await;
            assert!(protocol.is_err(), "{result_type} should fail");
            assert!(
                messages_with_method(&sent_messages.lock(), requests::Initialize::METHOD)
                    .is_empty(),
                "{result_type} identifies a modern server"
            );
        }
    }

    #[gpui::test]
    async fn test_modern_results_require_a_known_result_type(cx: &mut TestAppContext) {
        for (result, expected_error) in [
            (
                serde_json::json!({ "tools": [] }),
                "missing the required resultType",
            ),
            (
                serde_json::json!({ "resultType": "some_future_type", "tools": [] }),
                "invalid resultType",
            ),
            (
                serde_json::json!({ "resultType": "input_required", "requestState": "x" }),
                "does not support it",
            ),
        ] {
            let transport =
                create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
                    .on_raw_request(requests::ListTools::METHOD, move |_params| {
                        let result = result.clone();
                        async move { Ok(result) }
                    });
            let (protocol, _) = connect(transport, cx).await;
            let error = protocol
                .expect("modern server should connect")
                .request::<requests::ListTools>(())
                .await
                .err()
                .expect("request should fail");
            assert!(
                error.to_string().contains(expected_error),
                "expected {expected_error:?}, got: {error}"
            );
        }
    }

    #[gpui::test]
    async fn test_legacy_results_without_result_type_are_complete(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor())
            .on_raw_request(requests::ListTools::METHOD, |_params| async {
                Ok(serde_json::json!({ "tools": [] }))
            });
        let (protocol, _) = connect(transport, cx).await;
        protocol
            .expect("legacy server should connect")
            .request::<requests::ListTools>(())
            .await
            .expect("legacy results are complete");
    }

    #[gpui::test]
    async fn test_input_required_retries_with_request_state(cx: &mut TestAppContext) {
        let attempts = Arc::new(AtomicUsize::new(0));
        let transport = create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
            .on_raw_request(requests::CallTool::METHOD, {
                let attempts = attempts.clone();
                move |params| {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if attempt == 0 {
                            assert!(params.get("requestState").is_none());
                            Ok(serde_json::json!({
                                "resultType": "input_required",
                                "requestState": "opaque-state",
                            }))
                        } else {
                            assert_eq!(params["requestState"], "opaque-state");
                            assert_eq!(params["name"], "echo");
                            assert!(params["_meta"].get(meta_keys::PROTOCOL_VERSION).is_some());
                            Ok(serde_json::json!({
                                "resultType": "complete",
                                "content": [{ "type": "text", "text": "done" }],
                            }))
                        }
                    }
                }
            });
        let (protocol, sent_messages) = connect(transport, cx).await;
        let response = protocol
            .expect("modern server should connect")
            .request::<requests::CallTool>(types::CallToolParams {
                name: "echo".to_string(),
                arguments: None,
                meta: None,
            })
            .await
            .expect("tool call should complete");

        assert_eq!(response.text_contents(), "done");
        let calls = messages_with_method(&sent_messages.lock(), requests::CallTool::METHOD);
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0]["id"], calls[1]["id"], "a retry is a new request");
    }

    #[gpui::test]
    async fn test_input_required_with_input_requests_fails(cx: &mut TestAppContext) {
        let transport = create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
            .on_raw_request(requests::CallTool::METHOD, |_params| async {
                Ok(serde_json::json!({
                    "resultType": "input_required",
                    "inputRequests": {
                        "login": { "method": "elicitation/create", "params": {} },
                    },
                }))
            });
        let (protocol, _) = connect(transport, cx).await;
        let error = protocol
            .expect("modern server should connect")
            .request::<requests::CallTool>(types::CallToolParams {
                name: "echo".to_string(),
                arguments: None,
                meta: None,
            })
            .await
            .err()
            .expect("tool call should fail");
        assert!(
            error.to_string().contains("elicitation/create"),
            "unexpected error: {error}"
        );
    }

    #[gpui::test]
    async fn test_input_required_retries_are_bounded(cx: &mut TestAppContext) {
        let transport = create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
            .on_raw_request(requests::CallTool::METHOD, |_params| async {
                Ok(serde_json::json!({ "resultType": "input_required", "requestState": "again" }))
            });
        let (protocol, sent_messages) = connect(transport, cx).await;
        let error = protocol
            .expect("modern server should connect")
            .request::<requests::CallTool>(types::CallToolParams {
                name: "echo".to_string(),
                arguments: None,
                meta: None,
            })
            .await
            .err()
            .expect("tool call should give up");
        assert!(error.to_string().contains("kept requesting more input"));
        assert_eq!(
            messages_with_method(&sent_messages.lock(), requests::CallTool::METHOD).len(),
            MAX_INPUT_REQUIRED_ROUNDS
        );
    }

    #[gpui::test]
    async fn test_listen_to_notifications(cx: &mut TestAppContext) {
        let transport = create_modern_fake_transport("modern", tools_capabilities(), cx.executor())
            .on_raw_request(requests::SubscriptionsListen::METHOD, |params| async move {
                assert_eq!(params["notifications"]["toolsListChanged"], true);
                // End the subscription gracefully right away.
                Ok(serde_json::json!({ "resultType": "complete" }))
            });
        let (protocol, sent_messages) = connect(transport, cx).await;
        protocol
            .expect("modern server should connect")
            .listen_to_notifications(types::SubscriptionFilter {
                tools_list_changed: Some(true),
                ..Default::default()
            })
            .await
            .expect("subscription should end gracefully");
        assert_eq!(
            messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD)
                .len(),
            1
        );

        let (legacy, sent_messages) =
            connect(create_fake_transport("legacy", cx.executor()), cx).await;
        legacy
            .expect("legacy server should connect")
            .listen_to_notifications(types::SubscriptionFilter::default())
            .await
            .expect("legacy servers need no subscription");
        assert!(
            messages_with_method(&sent_messages.lock(), requests::SubscriptionsListen::METHOD)
                .is_empty()
        );
    }

    #[gpui::test]
    async fn test_dropped_request_is_cancelled(cx: &mut TestAppContext) {
        let transport = create_fake_transport("legacy", cx.executor())
            .ignore_requests(requests::ListTools::METHOD);
        let (protocol, sent_messages) = connect(transport, cx).await;
        // The connection must outlive the request so the cancellation can be
        // sent on it.
        let protocol = Arc::new(protocol.expect("legacy server should connect"));

        let request = cx.background_executor.spawn({
            let protocol = protocol.clone();
            async move { protocol.request::<requests::ListTools>(()).await }
        });
        cx.run_until_parked();
        drop(request);
        cx.run_until_parked();
        assert!(!protocol.is_modern());

        let sent_messages = sent_messages.lock();
        let list_tools = &messages_with_method(&sent_messages, requests::ListTools::METHOD)[0];
        let cancelled =
            messages_with_method(&sent_messages, types::notifications::Cancelled::METHOD);
        assert_eq!(cancelled.len(), 1);
        assert_eq!(cancelled[0]["params"]["requestId"], list_tools["id"]);
    }
}
