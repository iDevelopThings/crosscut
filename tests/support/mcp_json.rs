//! The `tools/call` a test sends when it reads a result's structured content: the json form,
//! since a tool answers in compact text by default.
//!
//! Shared by the daemon's unit tests and its integration tests through
//! `#[path = "<relative path to this file>"] mod mcp_json;`.

use serde_json::{Value, json};

/// The params of a `tools/call` of `tool` with `arguments`, asking for `format: "json"`.
pub fn json_call(tool: &str, mut arguments: Value) -> Value {
    arguments["format"] = json!("json");
    json!({"name": tool, "arguments": arguments})
}
