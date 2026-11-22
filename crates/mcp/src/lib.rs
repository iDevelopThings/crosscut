//! MCP over a byte stream, translated to the protocol's operations.
//!
//! `rmcp` owns the MCP envelope, both handshakes and request concurrency. This crate lists
//! one tool per protocol operation, with the input schema derived from the protocol's request
//! type, and runs each call through the connection's [`Calls`], the same path direct mode
//! takes. A successful call's response is the structured content of the tool result. A
//! failure is an error tool result whose structured content is the typed `data` object of
//! the wire error (ADR 0002, section 2), with the human message as the first text block.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crosscut_protocol::{Calls, OperationVisitor, WireError, reads_only, visit_operations};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};

/// The MCP tool name of a protocol method: `workspace.open` is `workspace_open`, since tool
/// names allow neither dots nor slashes in every client.
pub fn tool_name(method: &str) -> String {
    method.replace('.', "_")
}

struct Catalog {
    tools: Vec<Tool>,
    methods: HashMap<String, &'static str>,
}

impl OperationVisitor for Catalog {
    fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
    where
        Request: schemars::JsonSchema + 'static,
        Response: schemars::JsonSchema + 'static,
    {
        let name = tool_name(method);
        // No output schema: a client may hold an error result's structured content to it,
        // and an error's content is the error data, not the response.
        let mut tool = Tool::new(name.clone(), summary, Arc::new(Default::default()))
            .with_input_schema::<Request>();
        // A read-only tool is one a client may run beside others on this connection.
        if reads_only(method) {
            tool = tool.with_annotations(ToolAnnotations::new().read_only(true));
        }
        self.tools.push(tool);
        self.methods.insert(name, method);
    }
}

fn catalog() -> Arc<Catalog> {
    let mut catalog = Catalog {
        tools: Vec::new(),
        methods: HashMap::new(),
    };
    visit_operations(&mut catalog);
    Arc::new(catalog)
}

/// The MCP server of one connection.
#[derive(Clone)]
pub struct McpServer {
    calls: Arc<dyn Calls>,
    catalog: Arc<Catalog>,
}

impl McpServer {
    pub fn new(calls: Arc<dyn Calls>) -> Self {
        Self {
            calls,
            catalog: catalog(),
        }
    }

    /// The tools this server lists, for tests and diagnostics.
    pub fn tools(&self) -> &[Tool] {
        &self.catalog.tools
    }
}

/// The error tool result for a wire error: the typed data as structured content, the
/// message first among the text blocks so a model reads the sentence before the JSON.
pub fn error_result(error: &WireError) -> CallToolResult {
    let data = serde_json::to_value(&error.data).unwrap_or(Value::Null);
    let mut result = CallToolResult::structured_error(data);
    result
        .content
        .insert(0, ContentBlock::text(error.message.clone()));
    result
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("crosscut", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(
            "Code intelligence across Git repositories and worktrees. Call workspace_open \
             with the absolute path of the checkout you are working in, then pass its \
             workspace_id to every other tool."
                .into(),
        );
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.catalog.tools.clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.catalog
            .tools
            .iter()
            .find(|tool| tool.name == name)
            .cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let Some(method) = self.catalog.methods.get(request.name.as_ref()) else {
            return Ok(error_result(&WireError::unknown_method(&request.name)).into());
        };
        let params = Value::Object(request.arguments.unwrap_or_default());
        // Dropping the call cancels it.
        let outcome = tokio::select! {
            outcome = self.calls.call(method, params) => outcome,
            () = context.ct.cancelled() => {
                return Err(McpError::new(
                    rmcp::model::ErrorCode::INTERNAL_ERROR,
                    Cow::Borrowed("the request was cancelled"),
                    None,
                ));
            }
        };
        Ok(match outcome {
            Ok(value) => CallToolResult::structured(value),
            Err(error) => error_result(&error),
        }
        .into())
    }
}

/// Serves MCP on one stream until the client closes it or the stream fails.
pub async fn serve<R, W>(calls: Arc<dyn Calls>, read: R, write: W) -> Result<(), String>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let running = McpServer::new(calls)
        .serve((read, write))
        .await
        .map_err(|e| e.to_string())?;
    running.waiting().await.map_err(|e| e.to_string())?;
    Ok(())
}
