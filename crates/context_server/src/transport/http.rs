use anyhow::{Result, anyhow};
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    Stream, StreamExt,
    future::{AbortHandle, Abortable},
};
use gpui::BackgroundExecutor;
use http_client::{AsyncBody, HttpClient, Request, Response, http::Method};
use parking_lot::Mutex as SyncMutex;
use serde_json::Value;
use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::client::RequestId;
use crate::oauth::{self, OAuthTokenProvider, WwwAuthenticate};
use crate::transport::Transport;
use crate::types::{self, Request as _};

mod param_headers;

/// Typed errors returned by the HTTP transport that callers can downcast from
/// `anyhow::Error` to handle specific failure modes.
#[derive(Debug)]
pub enum TransportError {
    /// The server returned 401 and token refresh either wasn't possible or
    /// failed. The caller should initiate the OAuth authorization flow.
    AuthRequired { www_authenticate: WwwAuthenticate },
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::AuthRequired { .. } => {
                write!(f, "OAuth authorization required")
            }
        }
    }
}

impl std::error::Error for TransportError {}

// Constants from MCP spec
const HEADER_SESSION_ID: &str = "Mcp-Session-Id";
const HEADER_PROTOCOL_VERSION: &str = "MCP-Protocol-Version";
const HEADER_METHOD: &str = "Mcp-Method";
const HEADER_NAME: &str = "Mcp-Name";
const EVENT_STREAM_MIME_TYPE: &str = "text/event-stream";
const JSON_MIME_TYPE: &str = "application/json";

/// The JSON-RPC fields of an outgoing message the transport needs to look at.
struct OutgoingMessage {
    id: Option<Value>,
    method: Option<String>,
    params: Option<Value>,
}

impl OutgoingMessage {
    fn parse(message: &str) -> Self {
        let Ok(Value::Object(mut object)) = serde_json::from_str::<Value>(message) else {
            return Self {
                id: None,
                method: None,
                params: None,
            };
        };
        Self {
            id: object.remove("id"),
            method: object
                .remove("method")
                .and_then(|method| method.as_str().map(str::to_string)),
            params: object.remove("params"),
        }
    }

    /// The value mirrored into `Mcp-Name` for requests that name a tool,
    /// prompt, or resource.
    fn name(&self) -> Option<&str> {
        let field = match self.method.as_deref()? {
            "tools/call" | "prompts/get" => "name",
            "resources/read" => "uri",
            _ => return None,
        };
        self.params.as_ref()?.get(field)?.as_str()
    }
}

/// Correlates an in-flight request with its abort handle. The generation
/// distinguishes a request from a later one that reuses its id after the
/// client restarted, so a stale stream cannot remove its successor's entry.
struct InFlightRequest {
    generation: u64,
    abort_handle: AbortHandle,
}

/// Mirrors `x-mcp-header` annotated tool parameters into request headers.
///
/// Annotations come from `tools/list` results. Responses are applied in the
/// order their requests were issued, so a late response to an older listing
/// cannot overwrite the annotations from a newer one.
#[derive(Default)]
struct ToolParamHeaders {
    next_sequence: u64,
    pending_listings: HashMap<String, u64>,
    applied_sequence: Option<u64>,
    headers_by_tool: HashMap<String, Vec<param_headers::ParamHeader>>,
}

impl ToolParamHeaders {
    fn note_tools_list_request(&mut self, request_id: &Value) {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.pending_listings
            .insert(request_id.to_string(), sequence);
    }

    /// Validates the tools in a `tools/list` response, removing the ones whose
    /// annotations are invalid, and records the annotations of the others.
    fn process_response(&mut self, message: String) -> String {
        if self.pending_listings.is_empty() {
            return message;
        }
        let Ok(mut response) = serde_json::from_str::<Value>(&message) else {
            return message;
        };
        let Some(id) = response.get("id").map(Value::to_string) else {
            return message;
        };
        let Some(sequence) = self.pending_listings.remove(&id) else {
            return message;
        };
        let Some(result) = response.get_mut("result") else {
            return message;
        };

        let headers = param_headers::filter_tools_list_result(result);
        if self
            .applied_sequence
            .is_none_or(|applied| sequence > applied)
        {
            self.applied_sequence = Some(sequence);
            self.headers_by_tool = headers;
        }
        serde_json::to_string(&response).unwrap_or(message)
    }

    /// Forgets a `tools/list` request that will not get a response.
    fn forget_request(&mut self, request_id: &Value) {
        self.pending_listings.remove(&request_id.to_string());
    }

    fn headers_for_call(&self, outgoing: &OutgoingMessage) -> Vec<(String, String)> {
        let Some(params) = &outgoing.params else {
            return Vec::new();
        };
        let Some(tool_headers) = params
            .get("name")
            .and_then(Value::as_str)
            .and_then(|name| self.headers_by_tool.get(name))
        else {
            return Vec::new();
        };
        param_headers::header_values_for_call(tool_headers, params.get("arguments"))
    }
}

/// HTTP Transport with session management and SSE support
pub struct HttpTransport {
    http_client: Arc<dyn HttpClient>,
    endpoint: String,
    session_id: Arc<SyncMutex<Option<String>>>,
    /// Negotiated MCP protocol version, populated by `set_protocol_version`.
    /// From 2025-06-18 onward servers require it in the
    /// `MCP-Protocol-Version` header. Until a version is negotiated, requests
    /// carry the version from their `_meta`, if any.
    protocol_version: Arc<SyncMutex<Option<String>>>,
    executor: BackgroundExecutor,
    response_tx: async_channel::Sender<String>,
    response_rx: async_channel::Receiver<String>,
    error_tx: async_channel::Sender<String>,
    error_rx: async_channel::Receiver<String>,
    /// Static headers to include in every request (e.g. from server config).
    headers: HashMap<String, String>,
    /// When set, the transport attaches `Authorization: Bearer` headers and
    /// handles 401 responses with token refresh + retry.
    token_provider: Option<Arc<dyn OAuthTokenProvider>>,
    /// The challenge from the last 401 this transport gave up on; cleared at
    /// the start of each send so it always describes the most recent attempt.
    /// See [`Transport::auth_challenge`].
    auth_challenge: SyncMutex<Option<WwwAuthenticate>>,
    /// Requests whose HTTP exchange (sending, and reading the response body or
    /// SSE stream) is still running, keyed by JSON-RPC id. Aborting one closes
    /// its connection, which modern servers treat as cancellation.
    in_flight: Arc<SyncMutex<HashMap<String, InFlightRequest>>>,
    generation: AtomicU64,
    tool_param_headers: Arc<SyncMutex<ToolParamHeaders>>,
}

impl HttpTransport {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        endpoint: String,
        headers: HashMap<String, String>,
        executor: BackgroundExecutor,
    ) -> Self {
        Self::new_with_token_provider(http_client, endpoint, headers, executor, None)
    }

    pub fn new_with_token_provider(
        http_client: Arc<dyn HttpClient>,
        endpoint: String,
        headers: HashMap<String, String>,
        executor: BackgroundExecutor,
        token_provider: Option<Arc<dyn OAuthTokenProvider>>,
    ) -> Self {
        let (response_tx, response_rx) = async_channel::unbounded();
        let (error_tx, error_rx) = async_channel::unbounded();

        Self {
            http_client,
            executor,
            endpoint,
            session_id: Arc::new(SyncMutex::new(None)),
            protocol_version: Arc::new(SyncMutex::new(None)),
            response_tx,
            response_rx,
            error_tx,
            error_rx,
            headers,
            token_provider,
            auth_challenge: SyncMutex::new(None),
            in_flight: Arc::new(SyncMutex::new(HashMap::default())),
            generation: AtomicU64::new(0),
            tool_param_headers: Arc::new(SyncMutex::new(ToolParamHeaders::default())),
        }
    }

    /// The protocol version a message is sent with: the negotiated one, or
    /// the one declared in the message's `_meta` before negotiation finished
    /// (the `server/discover` probe).
    fn protocol_version_for(&self, outgoing: &OutgoingMessage) -> Option<String> {
        if let Some(version) = self.protocol_version.lock().clone() {
            return Some(version);
        }
        outgoing
            .params
            .as_ref()?
            .get("_meta")?
            .get(types::meta_keys::PROTOCOL_VERSION)?
            .as_str()
            .map(str::to_string)
    }

    /// Build a POST request for the given message body, attaching all standard
    /// headers (content-type, accept, session ID, static headers, request
    /// metadata, and bearer token if available).
    fn build_request(
        &self,
        message: &[u8],
        outgoing: &OutgoingMessage,
    ) -> Result<http_client::Request<AsyncBody>> {
        let mut request_builder = Request::builder()
            .method(Method::POST)
            .uri(&self.endpoint)
            .header("Content-Type", JSON_MIME_TYPE)
            .header(
                "Accept",
                format!("{}, {}", JSON_MIME_TYPE, EVENT_STREAM_MIME_TYPE),
            );

        for (key, value) in &self.headers {
            request_builder = request_builder.header(key.as_str(), value.as_str());
        }

        // Attach bearer token when a token provider is present.
        if let Some(token) = self.token_provider.as_ref().and_then(|p| p.access_token()) {
            request_builder = request_builder.header("Authorization", format!("Bearer {}", token));
        }

        let protocol_version = self.protocol_version_for(outgoing);
        let modern = protocol_version
            .as_deref()
            .is_some_and(types::is_modern_protocol_version);

        // Sessions only exist before MCP 2026-07-28.
        if !modern && let Some(ref session_id) = *self.session_id.lock() {
            request_builder = request_builder.header(HEADER_SESSION_ID, session_id.as_str());
        }

        if let Some(version) = &protocol_version
            && types::requires_protocol_version_header(version)
        {
            request_builder = request_builder.header(HEADER_PROTOCOL_VERSION, version.as_str());
        }

        // From MCP 2026-07-28, selected body fields are mirrored into headers
        // so intermediaries can route requests without parsing the body.
        if modern && let Some(method) = &outgoing.method {
            request_builder = request_builder.header(HEADER_METHOD, method.as_str());
            if let Some(name) = outgoing.name() {
                request_builder =
                    request_builder.header(HEADER_NAME, param_headers::encode_header_value(name));
            }
            if method == types::requests::CallTool::METHOD {
                for (name, value) in self.tool_param_headers.lock().headers_for_call(outgoing) {
                    request_builder = request_builder.header(name, value);
                }
            }
        }

        Ok(request_builder.body(AsyncBody::from(message.to_vec()))?)
    }

    /// Record the challenge so it remains observable after the failed send
    /// tears down the client (see [`Transport::auth_challenge`]), and build
    /// the typed error for the send itself.
    fn auth_required(&self, www_authenticate: WwwAuthenticate) -> anyhow::Error {
        *self.auth_challenge.lock() = Some(www_authenticate.clone());
        TransportError::AuthRequired { www_authenticate }.into()
    }

    /// Send a message and handle the response based on content type.
    async fn send_message(&self, message: String) -> Result<()> {
        // The same server instance can be restarted over this transport; a
        // challenge recorded by a previous client generation must not be
        // observed by the current one.
        *self.auth_challenge.lock() = None;

        let outgoing = OutgoingMessage::parse(&message);
        let request_id = outgoing.id.clone();

        if outgoing.method.as_deref() == Some(types::requests::ListTools::METHOD)
            && let Some(request_id) = &request_id
        {
            self.tool_param_headers
                .lock()
                .note_tools_list_request(request_id);
        }

        let Some(request_id) = request_id else {
            return self.send_post(message, outgoing, None).await;
        };

        // Register the request so it can be cancelled for the whole exchange,
        // including while we are still waiting for response headers.
        let (abort_handle, abort_registration) = AbortHandle::new_pair();
        let key = request_key(&request_id);
        let generation = self.generation.load(Ordering::SeqCst);
        self.in_flight.lock().insert(
            key.clone(),
            InFlightRequest {
                generation,
                abort_handle: abort_handle.clone(),
            },
        );

        let send = Abortable::new(
            self.send_post(
                message,
                outgoing,
                Some((key.clone(), generation, abort_handle)),
            ),
            abort_registration,
        );
        match send.await {
            Ok(result) => {
                if result.is_err() {
                    remove_in_flight(&self.in_flight, &key, generation);
                }
                result
            }
            Err(_aborted) => {
                remove_in_flight(&self.in_flight, &key, generation);
                log::debug!("cancelled MCP request {key} before its response arrived");
                Ok(())
            }
        }
    }

    async fn send_post(
        &self,
        message: String,
        outgoing: OutgoingMessage,
        in_flight: Option<(String, u64, AbortHandle)>,
    ) -> Result<()> {
        // If we currently have no access token, try refreshing before sending
        // the request so restored but expired sessions do not need an initial
        // 401 round-trip before they can recover.
        if let Some(ref provider) = self.token_provider {
            if provider.access_token().is_none() {
                provider.try_refresh().await.unwrap_or(false);
            }
        }

        let request = self.build_request(message.as_bytes(), &outgoing)?;
        let mut response = self.http_client.send(request).await?;

        // On 401, try refreshing the token and retry once.
        if response.status().as_u16() == 401 {
            let www_auth_header = response
                .headers()
                .get("www-authenticate")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("Bearer");

            let www_authenticate =
                oauth::parse_www_authenticate(www_auth_header).unwrap_or(WwwAuthenticate {
                    resource_metadata: None,
                    scope: None,
                    error: None,
                    error_description: None,
                });

            if let Some(ref provider) = self.token_provider {
                if provider.try_refresh().await.unwrap_or(false) {
                    // Retry with the refreshed token.
                    let retry_request = self.build_request(message.as_bytes(), &outgoing)?;
                    response = self.http_client.send(retry_request).await?;

                    // If still 401 after refresh, give up.
                    if response.status().as_u16() == 401 {
                        return Err(self.auth_required(www_authenticate));
                    }
                } else {
                    return Err(self.auth_required(www_authenticate));
                }
            } else {
                return Err(self.auth_required(www_authenticate));
            }
        }

        let modern = self
            .protocol_version_for(&outgoing)
            .as_deref()
            .is_some_and(types::is_modern_protocol_version);
        let request_id = outgoing.id;

        // Handle different response types based on status and content-type.
        match response.status() {
            status if status.is_success() => {
                // Check content type
                let content_type = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);

                // Sessions only exist before MCP 2026-07-28; a dual-era
                // server minting one for a modern request must be ignored.
                if !modern
                    && let Some(session_id) = response
                        .headers()
                        .get(HEADER_SESSION_ID)
                        .and_then(|v| v.to_str().ok())
                {
                    *self.session_id.lock() = Some(session_id.to_string());
                    log::debug!("Session ID set: {}", session_id);
                }

                match content_type.as_deref() {
                    Some(ct) if ct.starts_with(JSON_MIME_TYPE) => {
                        // JSON response - read and forward immediately
                        let mut body = String::new();
                        futures::AsyncReadExt::read_to_string(response.body_mut(), &mut body)
                            .await?;
                        if let Some((key, generation, _)) = &in_flight {
                            remove_in_flight(&self.in_flight, key, *generation);
                        }

                        // Only send non-empty responses
                        if !body.is_empty() {
                            let body = self.tool_param_headers.lock().process_response(body);
                            self.response_tx
                                .send(body)
                                .await
                                .map_err(|_| anyhow!("Failed to send JSON response"))?;
                        }
                    }
                    Some(ct) if ct.starts_with(EVENT_STREAM_MIME_TYPE) => {
                        // SSE stream - set up streaming
                        self.setup_sse_stream(response, request_id, in_flight);
                    }
                    _ => {
                        if let Some((key, generation, _)) = &in_flight {
                            remove_in_flight(&self.in_flight, key, *generation);
                        }
                        // For notifications, 202 Accepted with no content type is ok
                        if request_id.is_none() && status.as_u16() == 202 {
                            log::debug!("Notification accepted");
                        } else {
                            return Err(anyhow!("Unexpected content type: {:?}", content_type));
                        }
                    }
                }
            }
            status => {
                let mut error_body = String::new();
                futures::AsyncReadExt::read_to_string(response.body_mut(), &mut error_body).await?;
                if let Some((key, generation, _)) = &in_flight {
                    remove_in_flight(&self.in_flight, key, *generation);
                }

                match request_id {
                    // A request must not be left waiting for its timeout: modern
                    // servers report errors such as an unsupported protocol
                    // version as an HTTP error with a JSON-RPC error body.
                    Some(request_id) => {
                        let response =
                            error_response_for_request(&request_id, status.as_u16(), &error_body);
                        let response = self.tool_param_headers.lock().process_response(response);
                        self.response_tx
                            .send(response)
                            .await
                            .map_err(|_| anyhow!("Failed to send error response"))?;
                    }
                    None => {
                        self.error_tx
                            .send(format!("HTTP {}: {}", status, error_body))
                            .await
                            .map_err(|_| anyhow!("Failed to send error"))?;
                    }
                }
            }
        }

        Ok(())
    }

    /// Set up SSE streaming from the response
    fn setup_sse_stream(
        &self,
        mut response: Response<AsyncBody>,
        request_id: Option<Value>,
        in_flight: Option<(String, u64, AbortHandle)>,
    ) {
        let response_tx = self.response_tx.clone();
        let error_tx = self.error_tx.clone();
        let in_flight_requests = self.in_flight.clone();
        let tool_param_headers = self.tool_param_headers.clone();

        let read_stream = async move {
            let reader = futures::io::BufReader::new(response.body_mut());
            let mut lines = futures::AsyncBufReadExt::lines(reader);

            let mut data_buffer = Vec::new();
            let mut in_message = false;
            let mut received_response = false;

            while let Some(line_result) = lines.next().await {
                match line_result {
                    Ok(line) => {
                        if line.is_empty() {
                            // Empty line signals end of event
                            if !data_buffer.is_empty() {
                                let message = data_buffer.join("\n");

                                // Filter out ping messages and empty data
                                if !message.trim().is_empty() && message != "ping" {
                                    received_response |= request_id
                                        .as_ref()
                                        .is_some_and(|id| is_response_to(&message, id));
                                    let message =
                                        tool_param_headers.lock().process_response(message);
                                    if let Err(e) = response_tx.send(message).await {
                                        log::error!("Failed to send SSE message: {}", e);
                                        break;
                                    }
                                }
                                data_buffer.clear();
                            }
                            in_message = false;
                        } else if let Some(data) = line.strip_prefix("data:") {
                            // Handle data lines
                            let data = data.trim();
                            if !data.is_empty() {
                                // Check if this is a ping message
                                if data == "ping" {
                                    log::trace!("Received SSE ping");
                                    continue;
                                }
                                data_buffer.push(data.to_string());
                                in_message = true;
                            }
                        } else if line.starts_with("event:")
                            || line.starts_with("id:")
                            || line.starts_with("retry:")
                            || line.starts_with(':')
                        {
                            // Ignore other SSE fields and keep-alive comments
                            continue;
                        } else if in_message {
                            // Continuation of data
                            data_buffer.push(line);
                        }
                    }
                    Err(e) => {
                        error_tx.send(format!("SSE stream error: {}", e)).await.ok();
                        break;
                    }
                }
            }

            // Streams cannot be resumed: one that ends before delivering its
            // response has lost the request. Resolve it right away instead of
            // leaving it to its timeout.
            if !received_response && let Some(request_id) = request_id {
                let response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": {
                        "code": crate::client::INTERNAL_ERROR,
                        "message": "MCP server closed the response stream before responding",
                    }
                });
                let response = tool_param_headers
                    .lock()
                    .process_response(response.to_string());
                response_tx.send(response).await.ok();
            }
        };

        let Some((key, generation, abort_handle)) = in_flight else {
            self.executor.spawn(read_stream).detach();
            return;
        };
        // Reading the stream continues the exchange that `send_message`
        // registered, so cancelling the request must stop it too.
        let (stream_abort_handle, abort_registration) = AbortHandle::new_pair();
        let stream_is_current = {
            let mut in_flight = self.in_flight.lock();
            match in_flight.get_mut(&key) {
                Some(entry) if entry.generation == generation => {
                    entry.abort_handle = stream_abort_handle;
                    true
                }
                _ => false,
            }
        };
        if !stream_is_current || abort_handle.is_aborted() {
            return;
        }
        self.executor
            .spawn(async move {
                Abortable::new(read_stream, abort_registration).await.ok();
                remove_in_flight(&in_flight_requests, &key, generation);
            })
            .detach();
    }
}

fn request_key(request_id: &Value) -> String {
    request_id.to_string()
}

fn remove_in_flight(
    in_flight: &SyncMutex<HashMap<String, InFlightRequest>>,
    key: &str,
    generation: u64,
) {
    let mut in_flight = in_flight.lock();
    if in_flight
        .get(key)
        .is_some_and(|entry| entry.generation == generation)
    {
        in_flight.remove(key);
    }
}

fn is_response_to(message: &str, request_id: &Value) -> bool {
    serde_json::from_str::<Value>(message).is_ok_and(|message| {
        message.get("id") == Some(request_id)
            && (message.get("result").is_some() || message.get("error").is_some())
    })
}

/// Turns the body of an HTTP error response to a request into a JSON-RPC
/// error response for that request.
fn error_response_for_request(request_id: &Value, status: u16, body: &str) -> String {
    let error = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|mut body| body.get_mut("error").map(Value::take))
        .filter(|error| error.get("code").is_some_and(Value::is_i64))
        .unwrap_or_else(|| {
            serde_json::json!({
                "code": crate::client::INTERNAL_ERROR,
                "message": format!("HTTP {status}: {body}"),
            })
        });
    // The error belongs to the request just sent even when the server could
    // not correlate it (`"id": null` before the legacy handshake, for example).
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "error": error,
    })
    .to_string()
}

#[async_trait]
impl Transport for HttpTransport {
    async fn send(&self, message: String) -> Result<()> {
        self.send_message(message).await
    }

    fn receive(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        Box::pin(self.response_rx.clone())
    }

    fn receive_err(&self) -> Pin<Box<dyn Stream<Item = String> + Send>> {
        Box::pin(self.error_rx.clone())
    }

    fn set_protocol_version(&self, version: &str) {
        *self.protocol_version.lock() = Some(version.to_string());
    }

    fn auth_challenge(&self) -> Option<WwwAuthenticate> {
        self.auth_challenge.lock().clone()
    }

    fn cancel_request(&self, id: &RequestId) -> bool {
        let modern = self
            .protocol_version
            .lock()
            .as_deref()
            .is_some_and(types::is_modern_protocol_version);
        if !modern {
            return false;
        }
        let Ok(id) = serde_json::to_value(id) else {
            return false;
        };
        self.tool_param_headers.lock().forget_request(&id);
        if let Some(entry) = self.in_flight.lock().remove(&request_key(&id)) {
            entry.abort_handle.abort();
        }
        true
    }

    fn reset(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        for (_, entry) in self.in_flight.lock().drain() {
            entry.abort_handle.abort();
        }
        self.end_session();
        *self.protocol_version.lock() = None;
        *self.auth_challenge.lock() = None;
        *self.tool_param_headers.lock() = ToolParamHeaders::default();
        while self.response_rx.try_recv().is_ok() {}
        while self.error_rx.try_recv().is_ok() {}
    }
}

impl HttpTransport {
    /// Ends a legacy session, if any, by sending `DELETE` to the endpoint.
    fn end_session(&self) {
        let Some(session_id) = self.session_id.lock().take() else {
            return;
        };
        let http_client = self.http_client.clone();
        let endpoint = self.endpoint.clone();
        let protocol_version = self.protocol_version.lock().clone();
        let headers = self.headers.clone();
        let access_token = self.token_provider.as_ref().and_then(|p| p.access_token());

        self.executor
            .spawn(async move {
                let mut request_builder = Request::builder()
                    .method(Method::DELETE)
                    .uri(&endpoint)
                    .header(HEADER_SESSION_ID, &session_id);

                // Add static authentication headers.
                for (key, value) in headers {
                    request_builder = request_builder.header(key.as_str(), value.as_str());
                }

                // Attach bearer token if available.
                if let Some(token) = access_token {
                    request_builder =
                        request_builder.header("Authorization", format!("Bearer {}", token));
                }

                // Stamp the negotiated MCP protocol version on the DELETE
                // too, matching what `build_request` does for POSTs.
                if let Some(ref version) = protocol_version
                    && types::requires_protocol_version_header(version)
                {
                    request_builder =
                        request_builder.header(HEADER_PROTOCOL_VERSION, version.as_str());
                }

                match request_builder.body(AsyncBody::empty()) {
                    Ok(request) => {
                        if let Err(error) = http_client.send(request).await {
                            log::debug!("failed to end MCP session: {error:#}");
                        }
                    }
                    Err(error) => log::debug!("failed to build MCP session DELETE: {error:#}"),
                }
            })
            .detach();
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        for (_, entry) in self.in_flight.lock().drain() {
            entry.abort_handle.abort();
        }
        self.end_session();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::FutureExt as _;
    use gpui::TestAppContext;
    use parking_lot::Mutex as SyncMutex;
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Duration,
    };

    /// A mock token provider that returns a configurable token and tracks
    /// refresh attempts.
    struct FakeTokenProvider {
        token: SyncMutex<Option<String>>,
        refreshed_token: SyncMutex<Option<String>>,
        refresh_succeeds: AtomicBool,
        refresh_count: AtomicUsize,
    }

    impl FakeTokenProvider {
        fn new(token: Option<&str>, refresh_succeeds: bool) -> Arc<Self> {
            Self::with_refreshed_token(token, None, refresh_succeeds)
        }

        fn with_refreshed_token(
            token: Option<&str>,
            refreshed_token: Option<&str>,
            refresh_succeeds: bool,
        ) -> Arc<Self> {
            Arc::new(Self {
                token: SyncMutex::new(token.map(String::from)),
                refreshed_token: SyncMutex::new(refreshed_token.map(String::from)),
                refresh_succeeds: AtomicBool::new(refresh_succeeds),
                refresh_count: AtomicUsize::new(0),
            })
        }

        fn set_token(&self, token: &str) {
            *self.token.lock() = Some(token.to_string());
        }

        fn refresh_count(&self) -> usize {
            self.refresh_count.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl OAuthTokenProvider for FakeTokenProvider {
        fn access_token(&self) -> Option<String> {
            self.token.lock().clone()
        }

        async fn try_refresh(&self) -> Result<bool> {
            self.refresh_count.fetch_add(1, Ordering::SeqCst);

            let refresh_succeeds = self.refresh_succeeds.load(Ordering::SeqCst);
            if refresh_succeeds {
                if let Some(token) = self.refreshed_token.lock().clone() {
                    *self.token.lock() = Some(token);
                }
            }

            Ok(refresh_succeeds)
        }
    }

    fn make_fake_http_client(
        handler: impl Fn(
            http_client::Request<AsyncBody>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<Response<AsyncBody>>> + Send>,
        > + Send
        + Sync
        + 'static,
    ) -> Arc<dyn HttpClient> {
        http_client::FakeHttpClient::create(handler) as Arc<dyn HttpClient>
    }

    fn json_response(status: u16, body: &str) -> anyhow::Result<Response<AsyncBody>> {
        Ok(Response::builder()
            .status(status)
            .header("Content-Type", "application/json")
            .body(AsyncBody::from(body.as_bytes().to_vec()))
            .unwrap())
    }

    #[gpui::test]
    async fn test_sse_data_field(cx: &mut TestAppContext) {
        for data_prefix in ["data:", "data: "] {
            let body = format!(
                "id:1\nevent:message\n{data_prefix}{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}\n\n"
            );
            let client = make_fake_http_client(move |_req| {
                let body = body.clone();
                Box::pin(async move {
                    Ok(Response::builder()
                        .status(200)
                        .header("Content-Type", "text/event-stream;charset=UTF-8")
                        .body(AsyncBody::from(body.into_bytes()))
                        .unwrap())
                })
            });

            let transport = HttpTransport::new(
                client,
                "http://mcp.example.com/mcp".to_string(),
                HashMap::default(),
                cx.background_executor.clone(),
            );

            transport
                .send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#.to_string())
                .await
                .expect("send should succeed");

            let mut responses = transport.receive();
            let next_response = responses.next().fuse();
            let timeout = cx.background_executor.timer(Duration::from_secs(1)).fuse();
            futures::pin_mut!(next_response, timeout);

            let response = futures::select_biased! {
                response = next_response => response.expect("expected SSE response"),
                _ = timeout => panic!("timed out waiting for SSE response with {data_prefix:?}"),
            };

            assert_eq!(
                response, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
                "unexpected SSE response for {data_prefix:?}",
            );
        }
    }

    #[gpui::test]
    async fn test_bearer_token_attached_to_requests(cx: &mut TestAppContext) {
        // Capture the Authorization header from the request.
        let captured_auth = Arc::new(SyncMutex::new(None::<String>));
        let captured_auth_clone = captured_auth.clone();

        let client = make_fake_http_client(move |req| {
            let auth = req
                .headers()
                .get("Authorization")
                .map(|v| v.to_str().unwrap().to_string());
            *captured_auth_clone.lock() = auth;
            Box::pin(async { json_response(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#) })
        });

        let provider = FakeTokenProvider::new(Some("test-access-token"), false);
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider),
        );

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .expect("send should succeed");

        assert_eq!(
            captured_auth.lock().as_deref(),
            Some("Bearer test-access-token"),
        );
    }

    #[gpui::test]
    async fn test_no_bearer_token_without_provider(cx: &mut TestAppContext) {
        let captured_auth = Arc::new(SyncMutex::new(None::<String>));
        let captured_auth_clone = captured_auth.clone();

        let client = make_fake_http_client(move |req| {
            let auth = req
                .headers()
                .get("Authorization")
                .map(|v| v.to_str().unwrap().to_string());
            *captured_auth_clone.lock() = auth;
            Box::pin(async { json_response(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#) })
        });

        let transport = HttpTransport::new(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
        );

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .expect("send should succeed");

        assert!(captured_auth.lock().is_none());
    }

    #[gpui::test]
    async fn test_missing_token_triggers_refresh_before_first_request(cx: &mut TestAppContext) {
        let captured_auth = Arc::new(SyncMutex::new(None::<String>));
        let captured_auth_clone = captured_auth.clone();

        let client = make_fake_http_client(move |req| {
            let auth = req
                .headers()
                .get("Authorization")
                .map(|v| v.to_str().unwrap().to_string());
            *captured_auth_clone.lock() = auth;
            Box::pin(async { json_response(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#) })
        });

        let provider = FakeTokenProvider::with_refreshed_token(None, Some("refreshed-token"), true);
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider.clone()),
        );

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .expect("send should succeed after proactive refresh");

        assert_eq!(provider.refresh_count(), 1);
        assert_eq!(
            captured_auth.lock().as_deref(),
            Some("Bearer refreshed-token"),
        );
    }

    #[gpui::test]
    async fn test_invalid_token_still_triggers_refresh_and_retry(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let request_count_clone = request_count.clone();

        let client = make_fake_http_client(move |_req| {
            let count = request_count_clone.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if count == 0 {
                    Ok(Response::builder()
                        .status(401)
                        .header(
                            "WWW-Authenticate",
                            r#"Bearer error="invalid_token", resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
                        )
                        .body(AsyncBody::from(b"Unauthorized".to_vec()))
                        .unwrap())
                } else {
                    json_response(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
                }
            })
        });

        let provider = FakeTokenProvider::with_refreshed_token(
            Some("old-token"),
            Some("refreshed-token"),
            true,
        );
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider.clone()),
        );

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .expect("send should succeed after refresh");

        assert_eq!(provider.refresh_count(), 1);
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    async fn test_401_triggers_refresh_and_retry(cx: &mut TestAppContext) {
        let request_count = Arc::new(AtomicUsize::new(0));
        let request_count_clone = request_count.clone();

        let client = make_fake_http_client(move |_req| {
            let count = request_count_clone.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if count == 0 {
                    // First request: 401.
                    Ok(Response::builder()
                        .status(401)
                        .header(
                            "WWW-Authenticate",
                            r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource""#,
                        )
                        .body(AsyncBody::from(b"Unauthorized".to_vec()))
                        .unwrap())
                } else {
                    // Retry after refresh: 200.
                    json_response(200, r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
                }
            })
        });

        let provider = FakeTokenProvider::new(Some("old-token"), true);
        // Simulate the refresh updating the token.
        let provider_ref = provider.clone();
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider.clone()),
        );

        // Set the new token that will be used on retry.
        provider_ref.set_token("refreshed-token");

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .expect("send should succeed after refresh");

        assert_eq!(provider_ref.refresh_count(), 1);
        assert_eq!(request_count.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    async fn test_401_returns_auth_required_when_refresh_fails(cx: &mut TestAppContext) {
        let client = make_fake_http_client(|_req| {
            Box::pin(async {
                Ok(Response::builder()
                    .status(401)
                    .header(
                        "WWW-Authenticate",
                        r#"Bearer resource_metadata="https://mcp.example.com/.well-known/oauth-protected-resource", scope="read write""#,
                    )
                    .body(AsyncBody::from(b"Unauthorized".to_vec()))
                    .unwrap())
            })
        });

        // Refresh returns false — no new token available.
        let provider = FakeTokenProvider::new(Some("stale-token"), false);
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider.clone()),
        );

        let err = transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .unwrap_err();

        let transport_err = err
            .downcast_ref::<TransportError>()
            .expect("error should be TransportError");
        match transport_err {
            TransportError::AuthRequired { www_authenticate } => {
                assert_eq!(
                    www_authenticate
                        .resource_metadata
                        .as_ref()
                        .map(|u| u.as_str()),
                    Some("https://mcp.example.com/.well-known/oauth-protected-resource"),
                );
                assert_eq!(
                    www_authenticate.scope,
                    Some(vec!["read".to_string(), "write".to_string()]),
                );
            }
        }
        assert_eq!(provider.refresh_count(), 1);
    }

    #[gpui::test]
    async fn test_401_returns_auth_required_without_provider(cx: &mut TestAppContext) {
        let client = make_fake_http_client(|_req| {
            Box::pin(async {
                Ok(Response::builder()
                    .status(401)
                    .header("WWW-Authenticate", "Bearer")
                    .body(AsyncBody::from(b"Unauthorized".to_vec()))
                    .unwrap())
            })
        });

        // No token provider at all.
        let transport = HttpTransport::new(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
        );

        let err = transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .unwrap_err();

        let transport_err = err
            .downcast_ref::<TransportError>()
            .expect("error should be TransportError");
        match transport_err {
            TransportError::AuthRequired { www_authenticate } => {
                assert!(www_authenticate.resource_metadata.is_none());
                assert!(www_authenticate.scope.is_none());
            }
        }
    }

    #[gpui::test]
    async fn test_401_after_successful_refresh_still_returns_auth_required(
        cx: &mut TestAppContext,
    ) {
        // Both requests return 401 — the server rejects the refreshed token too.
        let client = make_fake_http_client(|_req| {
            Box::pin(async {
                Ok(Response::builder()
                    .status(401)
                    .header("WWW-Authenticate", "Bearer")
                    .body(AsyncBody::from(b"Unauthorized".to_vec()))
                    .unwrap())
            })
        });

        let provider = FakeTokenProvider::new(Some("token"), true);
        let transport = HttpTransport::new_with_token_provider(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
            Some(provider.clone()),
        );

        let err = transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#.to_string())
            .await
            .unwrap_err();

        err.downcast_ref::<TransportError>()
            .expect("error should be TransportError");
        // Refresh was attempted exactly once.
        assert_eq!(provider.refresh_count(), 1);
    }

    type CapturedRequests = Arc<SyncMutex<Vec<http_client::http::HeaderMap>>>;

    /// A fake HTTP client answering every request with `response` and
    /// capturing the request headers.
    fn capturing_client(
        response: impl Fn() -> anyhow::Result<Response<AsyncBody>> + Send + Sync + 'static,
    ) -> (Arc<dyn HttpClient>, CapturedRequests) {
        let captured = CapturedRequests::default();
        let client = make_fake_http_client({
            let captured = captured.clone();
            move |request| {
                captured.lock().push(request.headers().clone());
                let response = response();
                Box::pin(async move { response })
            }
        });
        (client, captured)
    }

    fn new_transport(client: Arc<dyn HttpClient>, cx: &TestAppContext) -> HttpTransport {
        HttpTransport::new(
            client,
            "http://mcp.example.com/mcp".to_string(),
            HashMap::default(),
            cx.background_executor.clone(),
        )
    }

    fn header<'a>(headers: &'a http_client::http::HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|value| value.to_str().ok())
    }

    async fn next_message(transport: &HttpTransport) -> Value {
        let message = transport
            .receive()
            .next()
            .await
            .expect("expected a message");
        serde_json::from_str(&message).expect("message should be JSON")
    }

    fn sse_response(body: &str) -> anyhow::Result<Response<AsyncBody>> {
        Ok(Response::builder()
            .status(200)
            .header("Content-Type", "text/event-stream")
            .body(AsyncBody::from(body.as_bytes().to_vec()))
            .unwrap())
    }

    #[gpui::test]
    async fn test_modern_requests_mirror_metadata_into_headers(cx: &mut TestAppContext) {
        let (client, captured) = capturing_client(|| {
            json_response(
                200,
                r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete"}}"#,
            )
        });
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2026_07_28);

        for message in [
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_weather"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"file:///a b"}}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"prompts/get","params":{"name":"résumé"}}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/list","params":{}}"#,
        ] {
            transport.send(message.to_string()).await.unwrap();
        }

        let captured = captured.lock();
        let expected = [
            ("tools/call", Some("get_weather")),
            ("resources/read", Some("file:///a b")),
            ("prompts/get", Some("=?base64?csOpc3Vtw6k=?=")),
            ("tools/list", None),
        ];
        for (headers, (method, name)) in captured.iter().zip(expected) {
            assert_eq!(header(headers, HEADER_PROTOCOL_VERSION), Some("2026-07-28"));
            assert_eq!(header(headers, HEADER_METHOD), Some(method));
            assert_eq!(header(headers, HEADER_NAME), name, "{method}");
        }
    }

    #[gpui::test]
    async fn test_probe_carries_version_from_meta(cx: &mut TestAppContext) {
        let (client, captured) = capturing_client(|| {
            json_response(
                404,
                r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"Method not found"}}"#,
            )
        });
        let transport = new_transport(client, cx);
        transport
            .send(
                r#"{"jsonrpc":"2.0","id":0,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#
                    .to_string(),
            )
            .await
            .unwrap();

        let headers = &captured.lock()[0];
        assert_eq!(header(headers, HEADER_PROTOCOL_VERSION), Some("2026-07-28"));
        assert_eq!(header(headers, HEADER_METHOD), Some("server/discover"));
    }

    #[gpui::test]
    async fn test_legacy_requests_keep_sessions_and_omit_modern_headers(cx: &mut TestAppContext) {
        let (client, captured) = capturing_client(|| {
            Ok(Response::builder()
                .status(200)
                .header("Content-Type", "application/json")
                .header(HEADER_SESSION_ID, "session-1")
                .body(AsyncBody::from(
                    br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
                ))
                .unwrap())
        });
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2025_11_25);

        for _ in 0..2 {
            transport
                .send(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"t"}}"#
                        .to_string(),
                )
                .await
                .unwrap();
        }

        let captured = captured.lock();
        assert_eq!(header(&captured[0], HEADER_SESSION_ID), None);
        assert_eq!(header(&captured[1], HEADER_SESSION_ID), Some("session-1"));
        assert_eq!(
            header(&captured[1], HEADER_PROTOCOL_VERSION),
            Some("2025-11-25")
        );
        assert_eq!(header(&captured[1], HEADER_METHOD), None);
        assert_eq!(header(&captured[1], HEADER_NAME), None);
    }

    #[gpui::test]
    async fn test_modern_requests_ignore_minted_sessions(cx: &mut TestAppContext) {
        let (client, captured) = capturing_client(|| {
            Ok(Response::builder()
                .status(200)
                .header("Content-Type", "application/json")
                .header(HEADER_SESSION_ID, "session-1")
                .body(AsyncBody::from(
                    br#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete"}}"#.to_vec(),
                ))
                .unwrap())
        });
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2026_07_28);

        for _ in 0..2 {
            transport
                .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_string())
                .await
                .unwrap();
        }

        assert_eq!(header(&captured.lock()[1], HEADER_SESSION_ID), None);
        assert!(transport.session_id.lock().is_none());
    }

    #[gpui::test]
    async fn test_http_errors_resolve_the_request(cx: &mut TestAppContext) {
        for (status, body, expected_code) in [
            // A modern error is forwarded as is.
            (
                400,
                r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32022,"message":"Unsupported","data":{"supported":["2025-11-25"]}}}"#,
                -32022,
            ),
            // An uncorrelated error belongs to the request just sent.
            (
                400,
                r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Bad Request"}}"#,
                -32600,
            ),
            // An error for a different id is not trusted to be about another
            // request; it still resolves the one just sent.
            (
                400,
                r#"{"jsonrpc":"2.0","id":99,"error":{"code":-32600,"message":"Bad Request"}}"#,
                -32600,
            ),
            // A body that is not a JSON-RPC error becomes an internal error.
            (500, "upstream unavailable", crate::client::INTERNAL_ERROR),
        ] {
            let (client, _) = capturing_client(move || json_response(status, body));
            let transport = new_transport(client, cx);
            transport
                .send(r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#.to_string())
                .await
                .unwrap();

            let response = next_message(&transport).await;
            assert_eq!(response["id"], 7, "{body}");
            assert_eq!(response["error"]["code"], expected_code, "{body}");
        }
    }

    #[gpui::test]
    async fn test_error_status_on_notification_goes_to_error_stream(cx: &mut TestAppContext) {
        let (client, _) = capturing_client(|| json_response(400, "nope"));
        let transport = new_transport(client, cx);
        transport
            .send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_string())
            .await
            .unwrap();

        assert!(transport.response_rx.is_empty());
        let error = transport.receive_err().next().await.unwrap();
        assert!(error.contains("400"), "{error}");
    }

    #[gpui::test]
    async fn test_sse_stream_ending_early_fails_the_request(cx: &mut TestAppContext) {
        let (client, _) = capturing_client(|| {
            sse_response(
                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n",
            )
        });
        let transport = new_transport(client, cx);
        transport
            .send(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"t"}}"#
                    .to_string(),
            )
            .await
            .unwrap();

        let notification = next_message(&transport).await;
        assert_eq!(notification["method"], "notifications/progress");
        let response = next_message(&transport).await;
        assert_eq!(response["id"], 5);
        assert_eq!(response["error"]["code"], crate::client::INTERNAL_ERROR);
    }

    #[gpui::test]
    async fn test_completed_sse_stream_does_not_add_an_error(cx: &mut TestAppContext) {
        let (client, _) = capturing_client(|| {
            sse_response(
                ": keep-alive\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{\"resultType\":\"complete\"}}\n\n",
            )
        });
        let transport = new_transport(client, cx);
        transport
            .send(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"t"}}"#
                    .to_string(),
            )
            .await
            .unwrap();

        let response = next_message(&transport).await;
        assert_eq!(response["result"]["resultType"], "complete");
        cx.run_until_parked();
        assert!(
            transport.receive().next().now_or_never().is_none(),
            "a completed stream must not be followed by a synthesized error"
        );
    }

    /// A response body that never ends, like a long-lived SSE stream.
    fn endless_sse_response() -> anyhow::Result<Response<AsyncBody>> {
        let (_sender, receiver) = async_channel::unbounded::<std::io::Result<Vec<u8>>>();
        let body = futures::TryStreamExt::into_async_read(receiver.map(|chunk| {
            chunk.map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))
        }));
        // Keep the sender alive so the stream stays open.
        std::mem::forget(_sender);
        Ok(Response::builder()
            .status(200)
            .header("Content-Type", "text/event-stream")
            .body(AsyncBody::from_reader(body))
            .unwrap())
    }

    #[gpui::test]
    async fn test_modern_cancellation_closes_the_stream(cx: &mut TestAppContext) {
        let (client, captured) = capturing_client(endless_sse_response);
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2026_07_28);
        transport
            .send(
                r#"{"jsonrpc":"2.0","id":3,"method":"subscriptions/listen","params":{}}"#
                    .to_string(),
            )
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(transport.in_flight.lock().contains_key("3"));

        assert!(transport.cancel_request(&RequestId::Int(3)));
        cx.run_until_parked();

        assert!(transport.in_flight.lock().is_empty());
        // Nothing was posted for the cancellation.
        assert_eq!(captured.lock().len(), 1);
        assert!(transport.response_rx.is_empty());
    }

    #[gpui::test]
    async fn test_tools_list_without_a_response_is_forgotten(cx: &mut TestAppContext) {
        type ResponseFn = fn() -> anyhow::Result<Response<AsyncBody>>;
        let error_status: ResponseFn = || json_response(500, "upstream unavailable");
        let closed_stream: ResponseFn = || sse_response("");
        for (case, response, cancel) in [
            ("error status", error_status, false),
            ("stream closed before responding", closed_stream, false),
            ("cancelled", endless_sse_response as ResponseFn, true),
        ] {
            let (client, _) = capturing_client(response);
            let transport = new_transport(client, cx);
            transport.set_protocol_version(types::VERSION_2026_07_28);
            transport
                .send(r#"{"jsonrpc":"2.0","id":3,"method":"tools/list","params":{}}"#.to_string())
                .await
                .unwrap();
            cx.run_until_parked();

            if cancel {
                assert!(transport.cancel_request(&RequestId::Int(3)), "{case}");
                cx.run_until_parked();
            } else {
                let response = next_message(&transport).await;
                assert_eq!(response["id"], 3, "{case}");
                assert!(response["error"].is_object(), "{case}");
            }
            assert!(
                transport
                    .tool_param_headers
                    .lock()
                    .pending_listings
                    .is_empty(),
                "{case}"
            );
        }
    }

    #[gpui::test]
    async fn test_legacy_cancellation_is_left_to_the_client(cx: &mut TestAppContext) {
        let (client, _) = capturing_client(endless_sse_response);
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2025_11_25);
        assert!(!transport.cancel_request(&RequestId::Int(3)));
    }

    #[gpui::test]
    async fn test_cancellation_before_response_headers(cx: &mut TestAppContext) {
        let client = make_fake_http_client(|_request| Box::pin(futures::future::pending()));
        let transport = Arc::new(new_transport(client, cx));
        transport.set_protocol_version(types::VERSION_2026_07_28);

        let send = cx.background_executor.spawn({
            let transport = transport.clone();
            async move {
                transport
                    .send(
                        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"t"}}"#
                            .to_string(),
                    )
                    .await
            }
        });
        cx.run_until_parked();
        assert!(transport.in_flight.lock().contains_key("3"));

        assert!(transport.cancel_request(&RequestId::Int(3)));
        send.await
            .expect("an aborted send is not a transport failure");
        assert!(transport.in_flight.lock().is_empty());
    }

    #[gpui::test]
    async fn test_reset_clears_state_of_the_previous_client(cx: &mut TestAppContext) {
        let (client, _) = capturing_client(endless_sse_response);
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2026_07_28);
        transport
            .send(
                r#"{"jsonrpc":"2.0","id":1,"method":"subscriptions/listen","params":{}}"#
                    .to_string(),
            )
            .await
            .unwrap();
        cx.run_until_parked();

        transport.response_tx.try_send("stale".to_string()).unwrap();
        *transport.session_id.lock() = Some("stale-session".to_string());
        *transport.auth_challenge.lock() = Some(WwwAuthenticate {
            resource_metadata: None,
            scope: None,
            error: None,
            error_description: None,
        });
        transport
            .tool_param_headers
            .lock()
            .headers_by_tool
            .insert("stale-tool".to_string(), Vec::new());

        transport.reset();
        cx.run_until_parked();

        assert!(transport.in_flight.lock().is_empty());
        assert!(transport.response_rx.is_empty());
        assert!(transport.session_id.lock().is_none());
        assert!(transport.protocol_version.lock().is_none());
        assert!(
            transport
                .tool_param_headers
                .lock()
                .headers_by_tool
                .is_empty()
        );
        assert!(transport.auth_challenge.lock().is_none());
    }

    #[gpui::test]
    async fn test_tool_param_headers(cx: &mut TestAppContext) {
        let tools_list = r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","tools":[
            {"name":"execute_sql","inputSchema":{"type":"object","properties":{
                "region":{"type":"string","x-mcp-header":"Region"},
                "query":{"type":"string"}}}},
            {"name":"broken","inputSchema":{"type":"object","properties":{
                "amount":{"type":"number","x-mcp-header":"Amount"}}}}
        ]}}"#;
        let (client, captured) = capturing_client(move || json_response(200, tools_list));
        let transport = new_transport(client, cx);
        transport.set_protocol_version(types::VERSION_2026_07_28);

        transport
            .send(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#.to_string())
            .await
            .unwrap();
        let response = next_message(&transport).await;
        let tools = response["result"]["tools"].as_array().unwrap();
        assert_eq!(
            tools.len(),
            1,
            "tools with invalid annotations are excluded"
        );
        assert_eq!(tools[0]["name"], "execute_sql");

        transport
            .send(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute_sql","arguments":{"region":"us-west1","query":"SELECT 1"}}}"#
                    .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(
            header(&captured.lock()[1], "Mcp-Param-Region"),
            Some("us-west1")
        );
    }

    #[test]
    fn test_stale_tools_list_responses_do_not_win() {
        let tool_with_header = |header: &str| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "result": { "tools": [{
                    "name": "tool",
                    "inputSchema": { "type": "object", "properties": {
                        "value": { "type": "string", "x-mcp-header": header }
                    }}
                }]}
            })
        };
        let response = |id: u64, header: &str| {
            let mut response = tool_with_header(header);
            response["id"] = id.into();
            response.to_string()
        };

        let mut headers = ToolParamHeaders::default();
        headers.note_tools_list_request(&Value::from(1));
        headers.note_tools_list_request(&Value::from(2));
        headers.process_response(response(2, "Newer"));
        headers.process_response(response(1, "Older"));

        assert_eq!(headers.headers_by_tool["tool"][0].name, "Newer");
        assert!(headers.pending_listings.is_empty());
    }
}
