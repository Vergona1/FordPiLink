//! ToolBridge: the rmcp client that connects the model's function calls to the
//! MCP server in the same process.
//!
//! The server ([`crate::tools::McpServer`]) and the client talk over a
//! `tokio::io::duplex` pipe, so there are no sockets and no authentication
//! surface. The bridge converts the advertised MCP tools into OpenAI function
//! tools, and applies the tool policy from `assistant.tools` to every call:
//! disabled tools are never offered or run, each call has its own timeout,
//! and results are truncated to `max_result_bytes` before they reach the model.
//! Every call returns a JSON string, even on failure, because the Responses
//! API requires an answer for every function call.

use std::sync::Arc;
use std::time::Duration;

use carlink_core::config::Config;
use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::service::RunningService;
use serde_json::{Map, Value, json};
use tokio::task::JoinHandle;

use crate::AssistantError;
use crate::tools::{CarTools, serve_in_process};

/// Client side of the in-process MCP connection, with the tool policy applied.
pub struct ToolBridge {
    client: RunningService<RoleClient, ()>,
    tools: Vec<Tool>,
    cfg: Arc<Config>,
    server: JoinHandle<()>,
}

impl std::fmt::Debug for ToolBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolBridge")
            .field("tools", &self.tools.len())
            .finish_non_exhaustive()
    }
}

impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl ToolBridge {
    /// Starts the in-process server for `tools` and connects a client to it.
    pub async fn connect(tools: Arc<CarTools>, cfg: Arc<Config>) -> Result<Self, AssistantError> {
        let (client, server_task) = serve_in_process(tools).await?;
        let listed = client
            .list_all_tools()
            .await
            .map_err(|e| AssistantError::Config(format!("tool list failed: {e}")))?;
        let tools: Vec<Tool> = listed
            .into_iter()
            .filter(|t| cfg.assistant.tools.is_enabled(&t.name))
            .collect();
        tracing::info!(count = tools.len(), "assistant tools ready");
        Ok(Self {
            client,
            tools,
            cfg,
            server: server_task,
        })
    }

    /// Names of the tools the model is offered.
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name.to_string()).collect()
    }

    /// The `tools` array for a Responses request: one function tool per MCP
    /// tool, plus OpenAI's hosted web search when configured.
    pub fn responses_tools(&self, web_search: bool, web_search_type: &str) -> Vec<Value> {
        let mut out: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description.as_deref().unwrap_or_default(),
                    "parameters": Value::Object((*t.input_schema).clone()),
                    "strict": false,
                })
            })
            .collect();
        if web_search {
            out.push(json!({"type": web_search_type}));
        }
        out
    }

    /// Runs one function call. Returns the JSON text to send back as
    /// `function_call_output`; never fails.
    pub async fn call(&self, name: &str, arguments: &str) -> String {
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else {
            return failure("unknown_tool", "that tool is not available").to_string();
        };
        let args: Value = if arguments.trim().is_empty() {
            Value::Object(Map::new())
        } else {
            match serde_json::from_str(arguments) {
                Ok(v) => v,
                Err(_) => {
                    return failure("invalid_argument", "the arguments are not JSON").to_string();
                }
            }
        };
        let Value::Object(map) = args else {
            return failure("invalid_argument", "the arguments must be an object").to_string();
        };
        let timeout = Duration::from_millis(self.cfg.assistant.tools.timeout_ms(&tool.name));
        let params = CallToolRequestParams::new(tool.name.to_string()).with_arguments(map);
        let result = match tokio::time::timeout(timeout, self.client.call_tool(params)).await {
            Err(_) => return failure("timeout", "the tool took too long").to_string(),
            Ok(Err(e)) => {
                tracing::warn!(tool = %tool.name, error = %e, "tool call failed");
                return failure("backend", "the tool failed").to_string();
            }
            Ok(Ok(result)) => result,
        };
        let mut text: String = result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.as_str()))
            .collect::<Vec<_>>()
            .join("");
        if text.is_empty()
            && let Some(structured) = result.structured_content
        {
            text = structured.to_string();
        }
        truncate_result(text, self.cfg.assistant.tools.max_result_bytes)
    }
}

fn failure(kind: &str, message: &str) -> Value {
    json!({"ok": false, "kind": kind, "error": message})
}

/// Keeps a result under `max_bytes`. A longer result is replaced by a valid
/// JSON object with a preview, so the model always gets parseable JSON.
pub fn truncate_result(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    // Keep the original `ok` so a failed result is never shown as a success.
    let ok = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("ok").and_then(Value::as_bool))
        .unwrap_or(false);
    // The preview is JSON-escaped, so it can grow past its raw size: shrink until the whole
    // object fits.
    let mut end = max_bytes.min(text.len());
    loop {
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        let candidate = json!({"ok": ok, "truncated": true, "preview": &text[..end]}).to_string();
        if candidate.len() <= max_bytes {
            return candidate;
        }
        if end == 0 {
            let bare = json!({"ok": ok, "truncated": true}).to_string();
            return if bare.len() <= max_bytes {
                bare
            } else {
                "{}".to_string()
            };
        }
        let over = candidate.len() - max_bytes;
        end = end.saturating_sub(over.max(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_results_pass_through() {
        assert_eq!(
            truncate_result("{\"ok\":true}".into(), 100),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn long_results_become_valid_json() {
        let long = format!("{{\"ok\":true,\"blob\":\"{}\"}}", "é".repeat(5000));
        let out = truncate_result(long, 4000);
        assert!(out.len() <= 4000);
        let v: Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["truncated"], json!(true));
    }

    #[test]
    fn escaped_previews_stay_within_the_limit() {
        let quotes = json!({"ok": true, "blob": "\"".repeat(5000)}).to_string();
        let out = truncate_result(quotes, 4000);
        assert!(out.len() <= 4000, "{}", out.len());
        let v: Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["truncated"], json!(true));
        assert_eq!(v["ok"], json!(true));
    }

    #[test]
    fn truncated_failures_stay_failures() {
        let long = format!("{{\"ok\":false,\"error\":\"{}\"}}", "x".repeat(900));
        let out = truncate_result(long, 300);
        let v: Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(v["ok"], json!(false));
    }

    #[test]
    fn failure_objects_have_ok_false() {
        let f = failure("timeout", "slow");
        assert_eq!(f["ok"], json!(false));
        assert_eq!(f["kind"], json!("timeout"));
    }
}
