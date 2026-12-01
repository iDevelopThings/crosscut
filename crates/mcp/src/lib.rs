//! MCP over a byte stream, translated to the protocol's operations.
//!
//! `rmcp` owns the MCP envelope, both handshakes and request concurrency. This crate lists
//! one tool per protocol operation, with the input schema derived from the protocol's request
//! type, and runs each call through the connection's [`Calls`], the same path direct mode
//! takes.
//!
//! Every tool also takes `format`, which this crate removes before dispatch, so the protocol's
//! requests never see it. `compact`, the default, answers with one text block holding the
//! [`compact`] rendering of the response and no structured content, since Claude Code shows
//! its model the text and Codex shows the structured content alone (ADR 0002, section 2).
//! `json` answers with the response as structured content and again as JSON text. A failure
//! is an error tool result either way: in compact its text starts with the typed code and its
//! fields; in json its structured content is the typed `data` object of the wire error, with
//! the human message as the first text block.

pub mod compact;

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
    methods: HashMap<String, (&'static str, &'static compact::Shape)>,
}

impl OperationVisitor for Catalog {
    fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
    where
        Request: schemars::JsonSchema + 'static,
        Response: schemars::JsonSchema + 'static,
    {
        let name = tool_name(method);
        // Every tool's answer is described before it can be listed.
        let shape = compact::shape(method)
            .unwrap_or_else(|| panic!("{method} has no compact shape; add it to compact::SHAPES"));
        // No output schema: a client may hold an error result's structured content to it,
        // and an error's content is the error data, not the response.
        let mut tool = Tool::new(name.clone(), summary, Arc::new(Default::default()))
            .with_input_schema::<Request>();
        let mut schema = (*tool.input_schema).clone();
        if let Some(Value::Object(properties)) = schema.get_mut("properties") {
            properties.insert(FORMAT.to_owned(), format_schema());
        }
        schema.remove("$schema");
        lean_schema(&mut schema);
        tool.input_schema = Arc::new(schema);
        // A read-only tool is one a client may run beside others on this connection.
        if reads_only(method) {
            tool = tool.with_annotations(ToolAnnotations::new().read_only(true));
        }
        if ALWAYS_LOAD.contains(&method) {
            let mut meta = rmcp::model::JsonObject::new();
            meta.insert(ALWAYS_LOAD_KEY.to_owned(), Value::Bool(true));
            tool = tool.with_meta(rmcp::model::MetaObject(meta));
        }
        self.tools.push(tool);
        self.methods.insert(name, (method, shape));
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

/// The `_meta` key with which Claude Code loads a tool's schema into the prompt up front
/// rather than behind its tool search.
const ALWAYS_LOAD_KEY: &str = "anthropic/alwaysLoad";

/// The core tools a model reaches for on most tasks, loaded up front; the rest stay behind
/// tool search, so every prompt does not carry every schema. Chosen by what agents called over
/// a week of Lathe's runs: workspace.open, change_impact, definition and hover were called
/// almost never (an agent's workspace is opened for it), so they wait behind tool search.
const ALWAYS_LOAD: &[&str] = &[
    "graph.search_symbols",
    "graph.search_text",
    "graph.symbol_source",
    "graph.file_outline",
    "graph.neighbors",
    "semantic.references",
    "semantic.diagnostics",
];

/// Drops what a model has no use for from a tool's input schema, every tool's schema sent
/// with every model call: integer `format`s, a `minimum` of 0, and `null` beside an optional
/// field's type, which the request leaves out instead. What the server accepts is unchanged.
pub fn lean_schema(schema: &mut serde_json::Map<String, Value>) {
    if schema
        .get("format")
        .and_then(Value::as_str)
        .is_some_and(|format| format.starts_with("uint") || format.starts_with("int"))
    {
        schema.remove("format");
    }
    if schema.get("minimum").and_then(Value::as_u64) == Some(0) {
        schema.remove("minimum");
    }
    if let Some(Value::Array(types)) = schema.get("type")
        && types.len() == 2
        && types.iter().any(|t| t == "null")
        && let Some(other) = types.iter().find(|t| *t != "null").cloned()
    {
        schema.insert("type".to_owned(), other);
    }
    for value in schema.values_mut() {
        match value {
            Value::Object(inner) => lean_schema(inner),
            Value::Array(items) => {
                for item in items {
                    if let Value::Object(inner) = item {
                        lean_schema(inner);
                    }
                }
            }
            _ => {}
        }
    }
}

/// The parameter every tool takes beside its request's.
const FORMAT: &str = "format";

fn format_schema() -> Value {
    serde_json::json!({
        "description": "`compact`: terse lines, a symbol by its `at` and qualified name (which \
            name it to later calls). `json`: the full structured answer, handles included.",
        "type": "string",
        "enum": ["compact", "json"],
        "default": "compact",
    })
}

/// How a tool result is written.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Format {
    #[default]
    Compact,
    Json,
}

impl Format {
    /// Takes `format` out of a call's arguments.
    fn take(arguments: &mut serde_json::Map<String, Value>) -> Result<Self, WireError> {
        match arguments.remove(FORMAT) {
            None => Ok(Self::Compact),
            Some(Value::String(text)) if text == "compact" => Ok(Self::Compact),
            Some(Value::String(text)) if text == "json" => Ok(Self::Json),
            Some(other) => Err(WireError::invalid_params(format!(
                "`format` is `compact` or `json`, not {other}"
            ))),
        }
    }
}

/// The tool result of an outcome of the operation `shape` describes, written as `format` says.
/// `asked` is the workspace the call named.
pub fn tool_result(
    shape: &compact::Shape,
    outcome: Result<Value, WireError>,
    format: Format,
    asked: Option<&str>,
) -> CallToolResult {
    match (outcome, format) {
        (Ok(value), Format::Json) => CallToolResult::structured(value),
        (Ok(value), Format::Compact) => CallToolResult::success(vec![ContentBlock::text(
            compact::render(shape, &value, asked),
        )]),
        (Err(error), format) => error_result(&error, format),
    }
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

/// The error tool result for a wire error. In json, the typed data as structured content,
/// the message first among the text blocks so a model reads the sentence before the JSON. In
/// compact, one text block with the code and its fields first, and no structured content:
/// Codex would show its model that alone, without the message.
pub fn error_result(error: &WireError, format: Format) -> CallToolResult {
    let data = serde_json::to_value(&error.data).unwrap_or(Value::Null);
    match format {
        Format::Json => {
            let mut result = CallToolResult::structured_error(data);
            result
                .content
                .insert(0, ContentBlock::text(error.message.clone()));
            result
        }
        Format::Compact => CallToolResult::error(vec![ContentBlock::text(compact::render_error(
            &data,
            &error.message,
        ))]),
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info = Implementation::new("crosscut", env!("CARGO_PKG_VERSION"));
        info.instructions = Some(
            "Code intelligence across Git repositories and worktrees. Call workspace_open \
             with the absolute path of the checkout you are working in, then pass its \
             workspace_id to every other tool. graph_* tools answer from a syntax index \
             (Tree-sitter) and match edges by name; semantic_* tools answer from the \
             language's compiler-backed provider. In a table marked `by file`, a path line \
             heads its rows, and a place in that file is written `:place`; with `names \
             nested`, an indented name continues the name above it after a `.`; with `by \
             symbol (…)`, a line of those columns heads the rows inside that symbol. \
             `all: k=v` is a cell every row has, and `×n` after a row is n identical rows. \
             A `revision` is the named workspace's sequence. `format: \"json\"` gives the \
             full answer, with its provenance and symbol handles. To ask about several \
             symbols or files, use one call's list form (`symbols`, `positions`, `paths`) \
             instead of parallel calls of one tool."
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
        let mut arguments = request.arguments.unwrap_or_default();
        let format = match Format::take(&mut arguments) {
            Ok(format) => format,
            Err(error) => return Ok(error_result(&error, Format::Compact).into()),
        };
        let Some((method, shape)) = self.catalog.methods.get(request.name.as_ref()) else {
            return Ok(error_result(&WireError::unknown_method(&request.name), format).into());
        };
        let asked = arguments
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = Value::Object(arguments);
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
        Ok(tool_result(shape, outcome, format, asked.as_deref()).into())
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
