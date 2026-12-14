// SPDX-License-Identifier: AGPL-3.0-or-later
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncWrite, AsyncWriteExt};

fn default_object() -> Value {
    Value::Object(Map::new())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JsonRpcMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jsonrpc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_object")]
    pub inputSchema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolCallParams {
    pub name: String,
    #[serde(default = "default_object")]
    pub arguments: Value,
}

/// A `result` response to `id`.
pub fn rpc_result(id: Option<Value>, result: Value) -> JsonRpcMessage {
    JsonRpcMessage {
        jsonrpc: Some("2.0".to_string()),
        id,
        method: None,
        params: None,
        result: Some(result),
        error: None,
    }
}

/// An `error` response to `id`, or a notification-shaped error when `id` is None.
pub fn rpc_error(id: Option<Value>, code: i64, message: impl Into<String>) -> JsonRpcMessage {
    JsonRpcMessage {
        jsonrpc: Some("2.0".to_string()),
        id,
        method: None,
        params: None,
        result: None,
        error: Some(json!({
            "code": code,
            "message": message.into()
        })),
    }
}

/// The `initialize` result every MCP surface of this crate answers with.
pub fn initialize_result(server_name: &str) -> Value {
    json!({
        "protocolVersion": "2024-11-05",
        "serverInfo": {
            "name": server_name,
            "version": env!("CARGO_PKG_VERSION")
        },
        "capabilities": {
            "tools": { "listChanged": false }
        }
    })
}

/// The answer to a method this surface does not implement: an error when the
/// request has an id, silence when it is a notification.
pub fn method_not_found(request: &JsonRpcMessage) -> Option<JsonRpcMessage> {
    let method = request.method.as_deref().unwrap_or("");
    request.id.as_ref().map(|_| {
        rpc_error(
            request.id.clone(),
            -32601,
            format!("method not found: {method}"),
        )
    })
}

/// Write one message as a JSON line and flush it.
pub async fn write_message<W>(writer: &mut W, message: &JsonRpcMessage) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let encoded = serde_json::to_string(message).context("failed to serialize response")?;
    writer
        .write_all(encoded.as_bytes())
        .await
        .context("failed to write response")?;
    writer
        .write_all(b"\n")
        .await
        .context("failed to write response delimiter")?;
    writer.flush().await.context("failed to flush response")?;
    Ok(())
}
