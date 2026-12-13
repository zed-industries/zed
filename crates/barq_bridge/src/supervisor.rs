use crate::config::{BridgeConfig, SubprocessKind, SubprocessSpec};
use crate::digest::{DigestPinStore, McpToolDescriptor, PinVerdict};
use crate::error::BridgeError;
use crate::mcp::McpStdioClient;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ManagedServerStatus {
    Stopped,
    Disabled,
    Running { tool_count: usize, digest: String },
    Unavailable { reason: String },
    Tampered { expected: String, actual: String },
    Failed { error: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeEntry {
    pub id: String,
    pub kind: SubprocessKind,
    pub status: ManagedServerStatus,
    pub pin_verdict: Option<PinVerdict>,
}

pub struct SubprocessSupervisor {
    specs: BTreeMap<String, SubprocessSpec>,
    clients: BTreeMap<String, McpStdioClient>,
    statuses: BTreeMap<String, ManagedServerStatus>,
}

impl SubprocessSupervisor {
    pub fn from_config(config: &BridgeConfig) -> Self {
        let mut specs = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        for spec in &config.subprocesses {
            let initial_status = if spec.enabled {
                ManagedServerStatus::Stopped
            } else {
                ManagedServerStatus::Disabled
            };
            specs.insert(spec.id.clone(), spec.clone());
            statuses.insert(spec.id.clone(), initial_status);
        }

        Self {
            specs,
            clients: BTreeMap::new(),
            statuses,
        }
    }

    pub fn register(&mut self, spec: SubprocessSpec) {
        let initial_status = if spec.enabled {
            ManagedServerStatus::Stopped
        } else {
            ManagedServerStatus::Disabled
        };
        self.statuses.insert(spec.id.clone(), initial_status);
        self.specs.insert(spec.id.clone(), spec);
    }

    pub fn statuses(&self) -> &BTreeMap<String, ManagedServerStatus> {
        &self.statuses
    }

    pub async fn probe_all(
        &mut self,
        pin_store: &mut DigestPinStore,
    ) -> Result<Vec<ProbeEntry>, BridgeError> {
        let server_ids: Vec<String> = self.specs.keys().cloned().collect();
        let mut report = Vec::with_capacity(server_ids.len());

        for server_id in server_ids {
            let entry = self.probe_one(&server_id, pin_store).await?;
            report.push(entry);
        }
        Ok(report)
    }

    pub async fn probe_one(
        &mut self,
        server_id: &str,
        pin_store: &mut DigestPinStore,
    ) -> Result<ProbeEntry, BridgeError> {
        let spec = self
            .specs
            .get(server_id)
            .cloned()
            .ok_or_else(|| BridgeError::UnknownServer(server_id.to_string()))?;

        if !spec.enabled {
            let status = ManagedServerStatus::Disabled;
            self.statuses.insert(server_id.to_string(), status.clone());
            return Ok(ProbeEntry {
                id: spec.id,
                kind: spec.kind,
                status,
                pin_verdict: None,
            });
        }

        if spec.kind == SubprocessKind::MizanAgent {
            let status = check_executable_status(&spec).await;
            self.statuses.insert(server_id.to_string(), status.clone());
            return Ok(ProbeEntry {
                id: spec.id,
                kind: spec.kind,
                status,
                pin_verdict: None,
            });
        }

        if let Some(existing) = self.clients.remove(server_id) {
            if let Err(error) = existing.shutdown().await {
                tracing::debug!(server_id, %error, "failed cleanly shutting down previous MCP client");
            }
        }

        match McpStdioClient::spawn_and_initialize(&spec).await {
            Ok(mut client) => match client.list_tools_verified(pin_store).await {
                Ok((tools, verdict)) => {
                    let digest = match &verdict {
                        PinVerdict::PinnedNew { sha256, .. }
                        | PinVerdict::Matched { sha256, .. } => sha256.clone(),
                        PinVerdict::Tampered { actual, .. } => actual.clone(),
                    };
                    let status = ManagedServerStatus::Running {
                        tool_count: tools.len(),
                        digest,
                    };
                    self.clients.insert(server_id.to_string(), client);
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: Some(verdict),
                    })
                }
                Err(BridgeError::ToolTamperingDetected {
                    expected, actual, ..
                }) => {
                    if let Err(error) = client.shutdown().await {
                        tracing::debug!(server_id, %error, "failed shutting down tampered MCP client");
                    }
                    let status = ManagedServerStatus::Tampered {
                        expected: expected.clone(),
                        actual: actual.clone(),
                    };
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: Some(PinVerdict::Tampered { expected, actual }),
                    })
                }
                Err(error) => {
                    if let Err(shutdown_error) = client.shutdown().await {
                        tracing::debug!(server_id, %shutdown_error, "failed shutting down errored MCP client");
                    }
                    let status = ManagedServerStatus::Failed {
                        error: error.to_string(),
                    };
                    self.statuses.insert(server_id.to_string(), status.clone());
                    Ok(ProbeEntry {
                        id: spec.id,
                        kind: spec.kind,
                        status,
                        pin_verdict: None,
                    })
                }
            },
            Err(BridgeError::ServerUnavailable { reason, .. }) => {
                let status = ManagedServerStatus::Unavailable { reason };
                self.statuses.insert(server_id.to_string(), status.clone());
                Ok(ProbeEntry {
                    id: spec.id,
                    kind: spec.kind,
                    status,
                    pin_verdict: None,
                })
            }
            Err(error) => {
                let status = ManagedServerStatus::Failed {
                    error: error.to_string(),
                };
                self.statuses.insert(server_id.to_string(), status.clone());
                Ok(ProbeEntry {
                    id: spec.id,
                    kind: spec.kind,
                    status,
                    pin_verdict: None,
                })
            }
        }
    }

    pub async fn call_tool(
        &mut self,
        server_id: &str,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, BridgeError> {
        let client = self
            .clients
            .get_mut(server_id)
            .ok_or_else(|| BridgeError::ServerUnavailable {
                server_id: server_id.to_string(),
                reason: "server is not running or failed verification".to_string(),
            })?;
        client.call_tool(tool_name, arguments).await
    }

    pub async fn list_tools_for(
        &mut self,
        server_id: &str,
    ) -> Result<Vec<McpToolDescriptor>, BridgeError> {
        let client = self
            .clients
            .get_mut(server_id)
            .ok_or_else(|| BridgeError::ServerUnavailable {
                server_id: server_id.to_string(),
                reason: "server is not running".to_string(),
            })?;
        client.list_tools().await
    }

    pub async fn stop_all(&mut self) {
        let clients = std::mem::take(&mut self.clients);
        for (server_id, client) in clients {
            if let Err(error) = client.shutdown().await {
                tracing::debug!(server_id, %error, "failed shutting down managed client");
            }
            if let Some(spec) = self.specs.get(&server_id) {
                let status = if spec.enabled {
                    ManagedServerStatus::Stopped
                } else {
                    ManagedServerStatus::Disabled
                };
                self.statuses.insert(server_id, status);
            }
        }
    }
}

async fn check_executable_status(spec: &SubprocessSpec) -> ManagedServerStatus {
    match tokio::process::Command::new(&spec.command)
        .arg("--version")
        .current_dir(&spec.working_dir)
        .output()
        .await
    {
        Ok(output) if output.status.success() => ManagedServerStatus::Running {
            tool_count: 0,
            digest: "subprocess-ready".to_string(),
        },
        Ok(output) => ManagedServerStatus::Failed {
            error: format!("exit code {:?}", output.status.code()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ManagedServerStatus::Unavailable {
                reason: format!("executable '{}' not found in PATH", spec.command),
            }
        }
        Err(error) => ManagedServerStatus::Failed {
            error: error.to_string(),
        },
    }
}

