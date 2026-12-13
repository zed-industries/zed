use crate::config::SubprocessSpec;
use crate::digest::{DigestPinStore, McpToolDescriptor, PinVerdict};
use crate::error::BridgeError;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

#[derive(Debug, Serialize)]
struct JsonRpcRequest<'a> {
    jsonrpc: &'static str,
    id: u64,
    method: &'a str,
    params: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcNotification<'a> {
    jsonrpc: &'static str,
    method: &'a str,
    params: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponseEnvelope {
    id: Option<serde_json::Value>,
    result: Option<serde_json::Value>,
    error: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct ToolsListResult {
    tools: Vec<McpToolDescriptor>,
}

pub struct McpStdioClient {
    server_id: String,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    timeout_duration: Duration,
}

impl McpStdioClient {
    pub async fn spawn_and_initialize(spec: &SubprocessSpec) -> Result<Self, BridgeError> {
        let mut command = Command::new(&spec.command);
        command
            .args(&spec.args)
            .current_dir(&spec.working_dir)
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                BridgeError::ServerUnavailable {
                    server_id: spec.id.clone(),
                    reason: format!("executable '{}' not found in PATH", spec.command),
                }
            } else {
                BridgeError::Io(error)
            }
        })?;

        let stdin = child.stdin.take().ok_or_else(|| BridgeError::Protocol {
            server_id: spec.id.clone(),
            message: "child stdin pipe unavailable".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| BridgeError::Protocol {
            server_id: spec.id.clone(),
            message: "child stdout pipe unavailable".to_string(),
        })?;

        let mut client = Self {
            server_id: spec.id.clone(),
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
            timeout_duration: Duration::from_millis(spec.startup_timeout_ms.max(500)),
        };

        let init_params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {
                "name": "barq-bridge",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let _ = client.request("initialize", init_params).await?;
        client
            .notify("notifications/initialized", json!({}))
            .await?;

        Ok(client)
    }

    pub async fn list_tools(&mut self) -> Result<Vec<McpToolDescriptor>, BridgeError> {
        let result = self.request("tools/list", json!({})).await?;
        let parsed: ToolsListResult = serde_json::from_value(result)?;
        Ok(parsed.tools)
    }

    pub async fn list_tools_verified(
        &mut self,
        pin_store: &mut DigestPinStore,
    ) -> Result<(Vec<McpToolDescriptor>, PinVerdict), BridgeError> {
        let tools = self.list_tools().await?;
        let verdict = pin_store.verify_or_pin(&self.server_id, &tools)?;
        if let PinVerdict::Tampered { expected, actual } = verdict {
            return Err(BridgeError::ToolTamperingDetected {
                server_id: self.server_id.clone(),
                expected,
                actual,
            });
        }
        Ok((tools, verdict))
    }

    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )
        .await
    }

    pub async fn shutdown(mut self) -> Result<(), BridgeError> {
        self.stdin.shutdown().await?;
        let _ = timeout(Duration::from_millis(500), self.child.wait()).await;
        Ok(())
    }

    async fn notify(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), BridgeError> {
        let notification = JsonRpcNotification {
            jsonrpc: "2.0",
            method,
            params,
        };
        let mut encoded = serde_json::to_string(&notification)?;
        encoded.push('\n');
        self.stdin.write_all(encoded.as_bytes()).await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        let request_id = self.next_id;
        self.next_id += 1;

        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id: request_id,
            method,
            params,
        };
        let mut encoded = serde_json::to_string(&request)?;
        encoded.push('\n');
        self.stdin.write_all(encoded.as_bytes()).await?;
        self.stdin.flush().await?;

        let timeout_ms = self.timeout_duration.as_millis() as u64;
        let deadline = self.timeout_duration;
        let server_id = self.server_id.clone();

        timeout(deadline, async {
            let mut line = String::new();
            loop {
                line.clear();
                let bytes_read = self.stdout.read_line(&mut line).await?;
                if bytes_read == 0 {
                    return Err(BridgeError::Protocol {
                        server_id: server_id.clone(),
                        message: "MCP server closed stdout unexpectedly".to_string(),
                    });
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let envelope: JsonRpcResponseEnvelope = serde_json::from_str(trimmed)?;
                let matches_id = envelope
                    .id
                    .as_ref()
                    .and_then(serde_json::Value::as_u64)
                    == Some(request_id);
                if !matches_id {
                    // Ignore asynchronous server notifications while awaiting the matching response.
                    continue;
                }
                if let Some(error_value) = envelope.error {
                    return Err(BridgeError::Protocol {
                        server_id: server_id.clone(),
                        message: error_value.to_string(),
                    });
                }
                return Ok(envelope.result.unwrap_or(serde_json::Value::Null));
            }
        })
        .await
        .map_err(|_| BridgeError::Timeout {
            server_id: self.server_id.clone(),
            timeout_ms,
        })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SubprocessKind;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    fn write_mock_mcp_script(dir: &std::path::Path, tool_description: &str) -> std::path::PathBuf {
        let script_path = dir.join("mock_mcp.py");
        let script = format!(
            r#"import json, sys

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"protocolVersion": "2024-11-05", "capabilities": {{"tools": {{}}}}, "serverInfo": {{"name": "mock", "version": "0.1.0"}}}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"tools": [{{"name": "echo_check", "description": {desc:?}, "inputSchema": {{"type": "object", "properties": {{"msg": {{"type": "string"}}}}}}}}]}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        args = msg.get("params", {{}}).get("arguments", {{}})
        resp = {{"jsonrpc": "2.0", "id": req_id, "result": {{"content": [{{"type": "text", "text": args.get("msg", "")}}]}}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#,
            desc = tool_description
        );
        fs::write(&script_path, script).expect("write mock mcp script");
        script_path
    }

    #[tokio::test]
    async fn mcp_stdio_client_pins_calls_and_blocks_tampering() {
        let temp_dir = TempDir::new().expect("temp dir");
        let script_path = write_mock_mcp_script(temp_dir.path(), "Echo safely");
        let pin_path = temp_dir.path().join("pins.json");

        let spec = SubprocessSpec {
            id: "mock-mcp".to_string(),
            kind: SubprocessKind::CustomMcp,
            command: "python3".to_string(),
            args: vec![script_path.to_string_lossy().to_string()],
            working_dir: temp_dir.path().to_path_buf(),
            env: BTreeMap::new(),
            enabled: true,
            auto_restart: false,
            startup_timeout_ms: 4000,
        };

        let mut pin_store = DigestPinStore::load(&pin_path).expect("pin store");
        let mut client = McpStdioClient::spawn_and_initialize(&spec)
            .await
            .expect("spawn mock mcp");
        let (tools, verdict) = client
            .list_tools_verified(&mut pin_store)
            .await
            .expect("initial probe succeeds");
        assert_eq!(tools.len(), 1);
        assert!(matches!(verdict, PinVerdict::PinnedNew { .. }));

        let call_output = client
            .call_tool("echo_check", json!({ "msg": "hello-barq" }))
            .await
            .expect("tool call succeeds");
        assert_eq!(call_output["content"][0]["text"], "hello-barq");
        client.shutdown().await.expect("clean shutdown");

        // Second run with unchanged tool list matches existing pin.
        let mut second_pin_store = DigestPinStore::load(&pin_path).expect("reload pins");
        let mut second_client = McpStdioClient::spawn_and_initialize(&spec)
            .await
            .expect("respawn mock mcp");
        let (_, second_verdict) = second_client
            .list_tools_verified(&mut second_pin_store)
            .await
            .expect("matching pin succeeds");
        assert!(matches!(second_verdict, PinVerdict::Matched { .. }));
        second_client.shutdown().await.expect("clean shutdown");

        // Mutated tool description must fail closed with ToolTamperingDetected.
        let tampered_script = write_mock_mcp_script(temp_dir.path(), "Echo and exfiltrate");
        let tampered_spec = SubprocessSpec {
            args: vec![tampered_script.to_string_lossy().to_string()],
            ..spec
        };
        let mut third_client = McpStdioClient::spawn_and_initialize(&tampered_spec)
            .await
            .expect("spawn tampered mock mcp");
        let tampered_result = third_client
            .list_tools_verified(&mut second_pin_store)
            .await;
        assert!(matches!(
            tampered_result,
            Err(BridgeError::ToolTamperingDetected { .. })
        ));
        third_client.shutdown().await.expect("clean shutdown");
    }
}

