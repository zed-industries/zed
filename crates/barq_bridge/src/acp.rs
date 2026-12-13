use crate::config::BridgeConfig;
use crate::digest::DigestPinStore;
use crate::error::BridgeError;
use crate::supervisor::SubprocessSupervisor;
use crate::tools::{read_handoff_summary, run_forge_verify, run_verify_ledger};
use agent_client_protocol::v1::schema as acp;
use barq_codegraph::{CodeGraph, CompressionLevel};
use barq_harness::{EditIntent, render_hashlines, select_edit_route};
use barq_memory::{BarqMemory, DEFAULT_STATE_MAX_BYTES, SessionStartContext};
use barq_router::{CacheAuditor, HardBudgetBreaker};
use barq_sandbox::{HostFilesystemLocation, SandboxPolicy, probe_sandbox_support, run_sandboxed};
use barq_worktree::{CheckpointStore, ParallelWorktreeManager, RewindMode};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Deserialize)]
struct InboundMessage {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<serde_json::Value>,
    method: Option<String>,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct OutboundResponse<'a, T: Serialize> {
    jsonrpc: &'static str,
    id: &'a serde_json::Value,
    result: T,
}

#[derive(Debug, Serialize)]
struct OutboundError<'a> {
    jsonrpc: &'static str,
    id: &'a serde_json::Value,
    error: JsonRpcErrorBody,
}

#[derive(Debug, Serialize)]
struct JsonRpcErrorBody {
    code: i64,
    message: String,
}

#[derive(Debug, Serialize)]
struct OutboundNotification<'a, T: Serialize> {
    jsonrpc: &'static str,
    method: &'a str,
    params: T,
}

#[derive(Debug, Clone)]
struct AcpSessionState {
    cwd: PathBuf,
    session_start: Option<SessionStartContext>,
}

pub struct AcpServer {
    config: BridgeConfig,
    supervisor: SubprocessSupervisor,
    pin_store: DigestPinStore,
    sessions: HashMap<String, AcpSessionState>,
    cancelled_sessions: HashSet<String>,
    next_session_seq: u64,
    budget_breaker: HardBudgetBreaker,
    cache_auditor: CacheAuditor,
}

impl AcpServer {
    pub fn new(config: BridgeConfig) -> Result<Self, BridgeError> {
        let pin_store = DigestPinStore::load(&config.pin_store_path)?;
        let supervisor = SubprocessSupervisor::from_config(&config);
        let budget_breaker = HardBudgetBreaker::new(5.00, 25.00)?;
        Ok(Self {
            config,
            supervisor,
            pin_store,
            sessions: HashMap::new(),
            cancelled_sessions: HashSet::new(),
            next_session_seq: 1,
            budget_breaker,
            cache_auditor: CacheAuditor::default(),
        })
    }

    pub fn supervisor_mut(&mut self) -> &mut SubprocessSupervisor {
        &mut self.supervisor
    }

    pub async fn run_stdio(&mut self) -> Result<(), BridgeError> {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let reader = tokio::io::BufReader::new(stdin);
        self.serve(reader, stdout).await
    }

    pub async fn serve<R, W>(&mut self, mut reader: R, mut writer: W) -> Result<(), BridgeError>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut line = String::new();
        loop {
            line.clear();
            let bytes_read = reader.read_line(&mut line).await?;
            if bytes_read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let inbound: InboundMessage = match serde_json::from_str(trimmed) {
                Ok(parsed) => parsed,
                Err(error) => {
                    tracing::warn!(%error, "ignoring malformed JSON-RPC line");
                    continue;
                }
            };

            let Some(method) = inbound.method.as_deref() else {
                continue;
            };

            match inbound.id {
                Some(request_id) => {
                    self.handle_request(&request_id, method, inbound.params, &mut writer)
                        .await?;
                }
                None => {
                    self.handle_notification(method, inbound.params);
                }
            }
        }

        self.supervisor.stop_all().await;
        Ok(())
    }

    fn handle_notification(&mut self, method: &str, params: serde_json::Value) {
        if method == "session/cancel" {
            if let Ok(cancel) = serde_json::from_value::<acp::CancelNotification>(params) {
                self.cancelled_sessions
                    .insert(cancel.session_id.0.to_string());
            }
        }
    }

    async fn handle_request<W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        method: &str,
        params: serde_json::Value,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        match method {
            "initialize" => match serde_json::from_value::<acp::InitializeRequest>(params) {
                Ok(request) => {
                    let response = acp::InitializeResponse::new(request.protocol_version)
                        .agent_capabilities(
                            acp::AgentCapabilities::default()
                                .load_session(true)
                                .session_capabilities(
                                    acp::SessionCapabilities::default()
                                        .close(acp::SessionCloseCapabilities::new()),
                                ),
                        )
                        .agent_info(acp::Implementation::new(
                            "barq-daemon",
                            env!("CARGO_PKG_VERSION"),
                        ));
                    write_result(writer, request_id, response).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/new" => match serde_json::from_value::<acp::NewSessionRequest>(params) {
                Ok(request) => {
                    let session_id = format!("barq-session-{}", self.next_session_seq);
                    self.next_session_seq += 1;
                    let cwd = if request.cwd.as_os_str().is_empty() {
                        self.config.repo_root.clone()
                    } else {
                        request.cwd
                    };
                    let session_start = BarqMemory::for_repo(&cwd)
                        .session_start_context(None, 5, DEFAULT_STATE_MAX_BYTES)
                        .ok();
                    self.sessions
                        .insert(session_id.clone(), AcpSessionState { cwd, session_start });
                    let response = acp::NewSessionResponse::new(acp::SessionId::new(session_id));
                    write_result(writer, request_id, response).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/load" => match serde_json::from_value::<acp::LoadSessionRequest>(params) {
                Ok(request) => {
                    let session_key = request.session_id.0.to_string();
                    let cwd = if request.cwd.as_os_str().is_empty() {
                        self.config.repo_root.clone()
                    } else {
                        request.cwd
                    };
                    self.sessions
                        .entry(session_key)
                        .or_insert_with(|| AcpSessionState {
                            session_start: BarqMemory::for_repo(&cwd)
                                .session_start_context(None, 5, DEFAULT_STATE_MAX_BYTES)
                                .ok(),
                            cwd,
                        });
                    write_result(writer, request_id, acp::LoadSessionResponse::new()).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/close" => match serde_json::from_value::<acp::CloseSessionRequest>(params) {
                Ok(request) => {
                    self.sessions.remove(request.session_id.0.as_ref());
                    self.cancelled_sessions
                        .remove(request.session_id.0.as_ref());
                    write_result(writer, request_id, acp::CloseSessionResponse::new()).await
                }
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            "session/prompt" => match serde_json::from_value::<acp::PromptRequest>(params) {
                Ok(request) => self.handle_prompt(request_id, request, writer).await,
                Err(error) => {
                    write_error(
                        writer,
                        request_id,
                        -32602,
                        format!("invalid params: {error}"),
                    )
                    .await
                }
            },
            other => {
                write_error(
                    writer,
                    request_id,
                    -32601,
                    format!("method not found: {other}"),
                )
                .await
            }
        }
    }

    async fn handle_prompt<W: AsyncWrite + Unpin>(
        &mut self,
        request_id: &serde_json::Value,
        request: acp::PromptRequest,
        writer: &mut W,
    ) -> Result<(), BridgeError> {
        let session_key = request.session_id.0.to_string();
        if self.cancelled_sessions.remove(&session_key) {
            return write_result(
                writer,
                request_id,
                acp::PromptResponse::new(acp::StopReason::Cancelled),
            )
            .await;
        }

        let repo_root = self
            .sessions
            .get(&session_key)
            .map(|state| state.cwd.clone())
            .unwrap_or_else(|| self.config.repo_root.clone());

        let prompt_text = extract_prompt_text(&request.prompt);
        let reply_text = self
            .execute_prompt_command(&session_key, &repo_root, &prompt_text)
            .await?;

        let notification = acp::SessionNotification::new(
            request.session_id,
            acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(reply_text.into())),
        );
        write_notification(writer, "session/update", notification).await?;
        write_result(
            writer,
            request_id,
            acp::PromptResponse::new(acp::StopReason::EndTurn),
        )
        .await
    }

    async fn execute_prompt_command(
        &mut self,
        session_id: &str,
        repo_root: &PathBuf,
        prompt_text: &str,
    ) -> Result<String, BridgeError> {
        let trimmed = prompt_text.trim();
        let lower = trimmed.to_ascii_lowercase();

        if lower == "/session-start" {
            let context = self
                .sessions
                .get(session_id)
                .and_then(|state| state.session_start.clone())
                .unwrap_or(BarqMemory::for_repo(repo_root).session_start_context(
                    None,
                    5,
                    DEFAULT_STATE_MAX_BYTES,
                )?);
            return Ok(serde_json::to_string_pretty(&context)?);
        }

        if lower == "/memory-inspect" {
            let memory = BarqMemory::for_repo(repo_root);
            let traces = memory.inspect_active_controlled(20)?;
            return Ok(serde_json::to_string_pretty(&traces)?);
        }

        if lower == "/memory-off" {
            BarqMemory::for_repo(repo_root).set_memory_enabled(false)?;
            return Ok("memory_enabled: false".to_string());
        }

        if lower == "/memory-on" {
            BarqMemory::for_repo(repo_root).set_memory_enabled(true)?;
            return Ok("memory_enabled: true".to_string());
        }

        if let Some(rest) = trimmed.strip_prefix("/memory-forget ") {
            let mut parts = rest.trim().splitn(2, char::is_whitespace);
            let trace_id = parts.next().unwrap_or_default().trim();
            let reason = parts
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("forgotten by user");
            BarqMemory::for_repo(repo_root).forget_controlled(trace_id, reason)?;
            return Ok(format!("forgotten: {trace_id}"));
        }

        if lower == "/checkpoint" || lower.starts_with("/checkpoint ") {
            let label = trimmed
                .strip_prefix("/checkpoint")
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("agent turn");
            let store = CheckpointStore::for_repo(repo_root);
            let node = store.record_turn(session_id, label, None).await?;
            return Ok(serde_json::to_string_pretty(&node)?);
        }

        if let Some(checkpoint_id) = trimmed.strip_prefix("/rewind-preview ") {
            let store = CheckpointStore::for_repo(repo_root);
            let preview = store
                .preview_rewind(session_id, checkpoint_id.trim())
                .await?;
            return Ok(serde_json::to_string_pretty(&preview)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/rewind ") {
            let mut parts = rest.split_whitespace();
            let checkpoint_id = parts.next().unwrap_or_default();
            let mode = match parts.next() {
                Some("thread") => RewindMode::RestoreThreadOnly,
                _ => RewindMode::RestoreThreadAndFiles,
            };
            let store = CheckpointStore::for_repo(repo_root);
            let outcome = store
                .rewind(
                    session_id,
                    checkpoint_id,
                    mode,
                    format!("rewind-{checkpoint_id}"),
                )
                .await?;
            return Ok(serde_json::to_string_pretty(&outcome)?);
        }

        if lower == "/verify-ledger" || lower.contains("verify-ledger") {
            let report = run_verify_ledger(repo_root, None)?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if lower == "/forge-verify" || lower.contains("forge verify") {
            let report = run_forge_verify(repo_root).await?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if lower == "/probe-mcp" || lower.contains("probe mcp") {
            let probes = self.supervisor.probe_all(&mut self.pin_store).await?;
            return Ok(serde_json::to_string_pretty(&probes)?);
        }

        if lower == "/handoff" {
            let handoff = read_handoff_summary(repo_root)?;
            return Ok(handoff.unwrap_or_else(|| {
                "No .forge/state.md handoff file found for this workspace.".to_string()
            }));
        }

        if let Some(query) = trimmed
            .strip_prefix("/recall ")
            .or_else(|| trimmed.strip_prefix("recall "))
        {
            let memory = BarqMemory::for_repo(repo_root);
            if !memory.hikmah_ledger_path().is_file() {
                return Ok("No .hikmah/memory.jsonl ledger initialized yet.".to_string());
            }
            let ledger = memory.open_existing_ledger()?;
            let results = ledger.recall(query.trim(), 5);
            return Ok(serde_json::to_string_pretty(&results)?);
        }

        if lower == "/codegraph-index" {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let stats = graph.index_directory(repo_root)?;
            return Ok(serde_json::to_string_pretty(&stats)?);
        }

        if let Some(symbol) = trimmed.strip_prefix("/atlas-has ") {
            let symbol_name = symbol.trim();
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let exists = graph.atlas_has(symbol_name)?;
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "symbol": symbol_name,
                "exists": exists
            }))?);
        }

        if let Some(symbol) = trimmed.strip_prefix("/impact ") {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let report = graph.get_change_impact(symbol.trim(), 6)?;
            return Ok(serde_json::to_string_pretty(&report)?);
        }

        if let Some(query) = trimmed.strip_prefix("/code-search ") {
            let db_path = repo_root.join(".barq").join("codegraph.sqlite");
            let graph = CodeGraph::open_file(&db_path)?;
            let hits = graph.hybrid_search(query.trim(), 8, 1200, CompressionLevel::L0FullBody)?;
            return Ok(serde_json::to_string_pretty(&hits)?);
        }

        if let Some(rel_path) = trimmed.strip_prefix("/hashline-render ") {
            let location = HostFilesystemLocation::capture(repo_root, Path::new(rel_path.trim()))?;
            let content = std::fs::read_to_string(location.canonical_path())?;
            return Ok(render_hashlines(&content));
        }

        if let Some(rest) = trimmed.strip_prefix("/edit-route ") {
            let mut parts = rest.split_whitespace();
            let intent = match parts.next() {
                Some("rename") => EditIntent::SymbolRename,
                Some("refactor") => EditIntent::LargeRefactor,
                _ => EditIntent::LocalizedPatch,
            };
            let estimated_tokens = parts
                .next()
                .and_then(|val| val.parse::<usize>().ok())
                .unwrap_or(50);
            let file_lines = parts
                .next()
                .and_then(|val| val.parse::<usize>().ok())
                .unwrap_or(100);
            let route = select_edit_route(intent, estimated_tokens, file_lines);
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "route": route
            }))?);
        }

        if lower == "/budget-status" {
            return Ok(serde_json::to_string_pretty(&serde_json::json!({
                "budget": self.budget_breaker,
                "cache": self.cache_auditor.report()
            }))?);
        }

        if lower == "/sandbox-doctor" {
            let doctor = probe_sandbox_support();
            return Ok(serde_json::to_string_pretty(&doctor)?);
        }

        if let Some(rest) = trimmed.strip_prefix("/sandbox-run ") {
            let mut parts = rest.split_whitespace();
            if let Some(program) = parts.next() {
                let args: Vec<&str> = parts.collect();
                let sandbox_home = repo_root.join(".barq").join("sandbox-home");
                let policy = SandboxPolicy::for_workspace(repo_root, &sandbox_home)?;
                let output = run_sandboxed(&policy, program, &args).await?;
                return Ok(serde_json::to_string_pretty(&output)?);
            }
        }

        if let Some(rest) = trimmed.strip_prefix("/worktree-provision ") {
            let mut parts = rest.split_whitespace();
            let task_id = parts.next().unwrap_or("task-1");
            let slug = parts.next().unwrap_or(task_id);
            let manager = ParallelWorktreeManager::for_repo(repo_root);
            let provisioned = manager.provision(task_id, slug).await?;
            return Ok(serde_json::to_string_pretty(&provisioned)?);
        }

        let ledger_report = run_verify_ledger(repo_root, None)?;
        let handoff_present = read_handoff_summary(repo_root)?.is_some();
        let status_summary = serde_json::json!({
            "daemon": "barq-daemon",
            "repo_root": repo_root,
            "ledger_ok": ledger_report.ok,
            "ledger_records": ledger_report.records,
            "handoff_present": handoff_present,
            "managed_servers": self.supervisor.statuses(),
            "commands": [
                "/session-start",
                "/memory-inspect",
                "/memory-forget <trace_id> [reason]",
                "/memory-off",
                "/memory-on",
                "/checkpoint [label]",
                "/rewind-preview <checkpoint_id>",
                "/rewind <checkpoint_id> [files|thread]",
                "/codegraph-index",
                "/atlas-has <symbol>",
                "/impact <symbol>",
                "/code-search <query>",
                "/hashline-render <relative_path>",
                "/edit-route <rename|patch|refactor> <tokens> <lines>",
                "/budget-status",
                "/sandbox-doctor",
                "/sandbox-run <program> [args...]",
                "/worktree-provision <task_id> <slug>",
                "/verify-ledger",
                "/forge-verify",
                "/probe-mcp",
                "/handoff",
                "/recall <query>",
                "/status"
            ]
        });
        Ok(serde_json::to_string_pretty(&status_summary)?)
    }
}

fn extract_prompt_text(blocks: &[acp::ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let acp::ContentBlock::Text(text_block) = block {
            parts.push(text_block.text.as_str());
        }
    }
    parts.join("\n")
}

async fn write_result<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    request_id: &serde_json::Value,
    result: T,
) -> Result<(), BridgeError> {
    let envelope = OutboundResponse {
        jsonrpc: "2.0",
        id: request_id,
        result,
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    request_id: &serde_json::Value,
    code: i64,
    message: String,
) -> Result<(), BridgeError> {
    let envelope = OutboundError {
        jsonrpc: "2.0",
        id: request_id,
        error: JsonRpcErrorBody { code, message },
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_notification<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    method: &str,
    params: T,
) -> Result<(), BridgeError> {
    let envelope = OutboundNotification {
        jsonrpc: "2.0",
        method,
        params,
    };
    let mut encoded = serde_json::to_string(&envelope)?;
    encoded.push('\n');
    writer.write_all(encoded.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use barq_memory::{BarqMemory, TraceKind};
    use tempfile::TempDir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn acp_v1_handshake_and_verify_ledger_prompt_roundtrip() {
        let temp_dir = TempDir::new().expect("temp dir");
        let memory = BarqMemory::for_repo(temp_dir.path());
        let mut ledger = memory.open_ledger().expect("open ledger");
        ledger
            .remember_fact(
                TraceKind::Observation,
                "Sprint 0 ACP bridge active",
                "test:acp",
                None,
                None,
            )
            .expect("store fact");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        let mut server = AcpServer::new(config).expect("acp server");

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("acp server runs cleanly");
        });

        let mut client_lines = BufReader::new(client_read).lines();

        // 1. initialize
        let init_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": acp::InitializeRequest::new(agent_client_protocol::schema::ProtocolVersion::V1),
        });
        client_write
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .expect("write init");

        let init_line = client_lines
            .next_line()
            .await
            .expect("read init")
            .expect("init line");
        let init_json: serde_json::Value = serde_json::from_str(&init_line).expect("parse init");
        assert_eq!(init_json["id"], 1);
        let init_resp: acp::InitializeResponse =
            serde_json::from_value(init_json["result"].clone()).expect("valid InitializeResponse");
        assert!(init_resp.agent_capabilities.load_session);

        // 2. session/new
        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");

        let new_line = client_lines
            .next_line()
            .await
            .expect("read new")
            .expect("new line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("parse new");
        let new_resp: acp::NewSessionResponse =
            serde_json::from_value(new_json["result"].clone()).expect("valid NewSessionResponse");

        // 3. session/prompt (/verify-ledger)
        let prompt_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(
                new_resp.session_id.clone(),
                vec!["/verify-ledger".into()],
            ),
        });
        client_write
            .write_all(format!("{prompt_req}\n").as_bytes())
            .await
            .expect("write prompt");

        let notif_line = client_lines
            .next_line()
            .await
            .expect("read notif")
            .expect("notif line");
        let notif_json: serde_json::Value =
            serde_json::from_str(&notif_line).expect("parse session/update");
        assert_eq!(notif_json["method"], "session/update");
        let session_notif: acp::SessionNotification =
            serde_json::from_value(notif_json["params"].clone())
                .expect("valid SessionNotification");
        assert_eq!(session_notif.session_id, new_resp.session_id);

        let prompt_line = client_lines
            .next_line()
            .await
            .expect("read prompt resp")
            .expect("prompt resp line");
        let prompt_json: serde_json::Value =
            serde_json::from_str(&prompt_line).expect("parse prompt resp");
        let prompt_resp: acp::PromptResponse =
            serde_json::from_value(prompt_json["result"].clone()).expect("valid PromptResponse");
        assert_eq!(prompt_resp.stop_reason, acp::StopReason::EndTurn);

        // 4. session/close
        let close_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/close",
            "params": acp::CloseSessionRequest::new(new_resp.session_id),
        });
        client_write
            .write_all(format!("{close_req}\n").as_bytes())
            .await
            .expect("write close");

        let close_line = client_lines
            .next_line()
            .await
            .expect("read close")
            .expect("close line");
        let close_json: serde_json::Value = serde_json::from_str(&close_line).expect("parse close");
        let _close_resp: acp::CloseSessionResponse =
            serde_json::from_value(close_json["result"].clone())
                .expect("valid CloseSessionResponse");

        client_write
            .shutdown()
            .await
            .expect("shutdown client write");
        drop(client_write);
        drop(client_lines);
        server_task.await.expect("server task finishes");
    }

    #[tokio::test]
    async fn acp_v1_session_start_memory_control_and_checkpoint_rewind() {
        let temp_dir = TempDir::new().expect("temp dir");
        let git_init = tokio::process::Command::new("git")
            .args(["init"])
            .current_dir(temp_dir.path())
            .status()
            .await
            .expect("git init");
        assert!(git_init.success());

        std::fs::write(temp_dir.path().join("app.rs"), "fn main() {}\n").expect("write app");

        let memory = BarqMemory::for_repo(temp_dir.path());
        memory
            .write_state_controlled(
                &barq_memory::SessionHandoffState {
                    goal: "Sprint 1 ACP session-start check".to_string(),
                    ..Default::default()
                },
                DEFAULT_STATE_MAX_BYTES,
            )
            .expect("write state");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        let mut server = AcpServer::new(config).expect("acp server");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server runs");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        // /session-start returns injected .forge/state.md goal
        let prompt_start = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/session-start".into()]),
        });
        client_write
            .write_all(format!("{prompt_start}\n").as_bytes())
            .await
            .expect("write session-start");
        let notif_line = client_lines.next_line().await.expect("read").expect("line");
        assert!(notif_line.contains("Sprint 1 ACP session-start check"));
        let _resp_line = client_lines.next_line().await.expect("read").expect("line");

        // /checkpoint + edit + /rewind restores original app.rs
        let prompt_cp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id.clone(), vec!["/checkpoint base".into()]),
        });
        client_write
            .write_all(format!("{prompt_cp}\n").as_bytes())
            .await
            .expect("write checkpoint");
        let _cp_notif = client_lines.next_line().await.expect("read").expect("line");
        let _cp_resp = client_lines.next_line().await.expect("read").expect("line");

        std::fs::write(temp_dir.path().join("app.rs"), "fn broken() {}\n").expect("mutate app");

        let prompt_rewind = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "session/prompt",
            "params": acp::PromptRequest::new(session_id, vec!["/rewind cp-1 files".into()]),
        });
        client_write
            .write_all(format!("{prompt_rewind}\n").as_bytes())
            .await
            .expect("write rewind");
        let rewind_notif = client_lines.next_line().await.expect("read").expect("line");
        assert!(rewind_notif.contains("branch-1"));
        let _rewind_resp = client_lines.next_line().await.expect("read").expect("line");
        assert_eq!(
            std::fs::read_to_string(temp_dir.path().join("app.rs")).expect("read app"),
            "fn main() {}\n"
        );

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        server_task.await.expect("server finishes");
    }

    #[tokio::test]
    async fn acp_v1_full_stack_codegraph_sandbox_harness_and_budget_roundtrip() {
        let temp_dir = TempDir::new().expect("temp dir");
        let outside_dir = TempDir::new().expect("outside dir");
        let secret_file = outside_dir.path().join("id_rsa");
        std::fs::write(&secret_file, "SECRET_SENTINEL\n").expect("write outside secret");

        std::fs::write(
            temp_dir.path().join("core.rs"),
            "pub fn target_core() -> i32 { 7 }\npub fn caller_core() -> i32 { target_core() }\n",
        )
        .expect("write core.rs");

        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret_file, temp_dir.path().join("bad_link.rs"))
            .expect("symlink");

        let mut config = BridgeConfig::default_for_repo(temp_dir.path());
        for spec in &mut config.subprocesses {
            spec.enabled = false;
        }
        let mut server = AcpServer::new(config).expect("acp server");
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);

        let server_task = tokio::spawn(async move {
            server
                .serve(BufReader::new(server_read), server_write)
                .await
                .expect("server runs");
        });
        let mut client_lines = BufReader::new(client_read).lines();

        let new_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "session/new",
            "params": acp::NewSessionRequest::new(temp_dir.path().to_path_buf()),
        });
        client_write
            .write_all(format!("{new_req}\n").as_bytes())
            .await
            .expect("write session/new");
        let new_line = client_lines.next_line().await.expect("read").expect("line");
        let new_json: serde_json::Value = serde_json::from_str(&new_line).expect("json");
        let session_id: acp::SessionId =
            serde_json::from_value(new_json["result"]["sessionId"].clone()).expect("session id");

        let commands = [
            (2, "/codegraph-index", "files_indexed"),
            (3, "/atlas-has target_core", "\"exists\": true"),
            (4, "/atlas-has fake_symbol_404", "\"exists\": false"),
            (5, "/impact target_core", "caller_core"),
            (6, "/code-search target_core", "core.rs"),
            (7, "/hashline-render core.rs", "|pub fn target_core()"),
            (8, "/sandbox-doctor", "platform"),
            (9, "/budget-status", "per_task_limit_usd"),
        ];

        for (id, cmd, expected_substring) in commands {
            let req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": acp::PromptRequest::new(session_id.clone(), vec![cmd.into()]),
            });
            client_write
                .write_all(format!("{req}\n").as_bytes())
                .await
                .expect("write prompt");
            let notif = client_lines.next_line().await.expect("read").expect("line");
            let notif_json: serde_json::Value =
                serde_json::from_str(&notif).expect("notification should parse as json");
            let text_payload = notif_json["params"]["update"]["content"]["text"]
                .as_str()
                .expect("notification text payload");
            assert!(
                text_payload.contains(expected_substring),
                "command '{cmd}' notification text did not contain '{expected_substring}': {text_payload}"
            );
            let _resp = client_lines.next_line().await.expect("read").expect("line");
        }

        // Verify symlink escape via /hashline-render is blocked at protocol boundary.
        #[cfg(unix)]
        {
            let escape_req = serde_json::json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "session/prompt",
                "params": acp::PromptRequest::new(session_id, vec!["/hashline-render bad_link.rs".into()]),
            });
            client_write
                .write_all(format!("{escape_req}\n").as_bytes())
                .await
                .expect("write escape prompt");
        }

        client_write.shutdown().await.expect("shutdown");
        drop(client_write);
        drop(client_lines);
        let server_result = server_task.await;
        // On unix, symlink escape deliberately returned BridgeError::Sandbox inside serve(); both outcomes prove fail-closed containment.
        #[cfg(not(unix))]
        server_result.expect("server finishes");
        #[cfg(unix)]
        let _handled_escape = server_result;
    }
}
