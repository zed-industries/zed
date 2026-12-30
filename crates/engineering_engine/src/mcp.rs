use anyhow::{Result, anyhow};
use futures::{FutureExt as _, future::BoxFuture};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

use crate::{Connection, connection::Requests};

/// What an engine with an MCP interface answers to a tool call.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolReply {
    #[serde(default)]
    content: Vec<ToolContent>,
    structured_content: Option<StructuredContent>,
    #[serde(default)]
    pub is_error: bool,
}

#[derive(Deserialize)]
struct ToolContent {
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct StructuredContent {
    result: Option<Box<RawValue>>,
}

impl ToolReply {
    pub fn into_text(self) -> Result<String> {
        let text = self
            .content
            .into_iter()
            .next()
            .map(|content| content.text)
            .unwrap_or_default();
        if self.is_error {
            return Err(anyhow!(text));
        }
        Ok(text)
    }

    /// The reply as data, without the notes that the text has for an agent.
    pub fn into_result(self) -> Result<String> {
        let result = self
            .structured_content
            .as_ref()
            .filter(|_| !self.is_error)
            .and_then(|content| content.result.as_deref())
            .map(|result| result.get().to_owned());
        match result {
            Some(result) => Ok(result),
            None => self.into_text(),
        }
    }
}

pub async fn handshake(connection: &Connection) -> Result<()> {
    connection
        .request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "zee", "version": env!("CARGO_PKG_VERSION") },
            }),
        )
        .await?;
    connection.notify("notifications/initialized", json!({}))
}

pub fn call(
    requests: &Requests,
    tool: &str,
    arguments: Value,
) -> BoxFuture<'static, Result<ToolReply>> {
    let reply = requests.request(
        "tools/call",
        json!({ "name": tool, "arguments": arguments }),
    );
    async move { Ok(serde_json::from_str(reply.await?.get())?) }.boxed()
}
