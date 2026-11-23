//! The MCP server on an in-memory stream, with a scripted [`Calls`] standing in for the
//! daemon. These tests cover the translation only: tool listing, results, errors, both
//! handshakes, concurrency on one connection and cancellation. The daemon's own tests run the
//! same server on the real pipe with the real registry.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crosscut_mcp::serve;
use crosscut_protocol::{Calls, WireError};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::sync::{Notify, oneshot};

/// Answers `workspace.status` by echoing its params, fails `workspace.release` with the
/// invalid-argument error, and holds `workspace.open` until released.
#[derive(Default)]
struct Script {
    held: Mutex<Vec<oneshot::Sender<()>>>,
    started: Notify,
    dropped: AtomicUsize,
}

struct DropCount(Arc<Script>);

impl Drop for DropCount {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

struct ScriptCalls(Arc<Script>);

impl Calls for ScriptCalls {
    fn call(
        &self,
        method: &str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, WireError>> + Send + 'static>> {
        let script = self.0.clone();
        let method = method.to_owned();
        Box::pin(async move {
            let _count = DropCount(script.clone());
            match method.as_str() {
                "workspace.status" => Ok(json!({"echo": params})),
                "workspace.release" => {
                    Err(WireError::invalid_params("missing field `attachment_id`"))
                }
                "workspace.open" => {
                    let (tx, rx) = oneshot::channel();
                    script.held.lock().unwrap().push(tx);
                    script.started.notify_one();
                    let _ = rx.await;
                    Ok(json!({"opened": params["root"]}))
                }
                other => panic!("unexpected method {other}"),
            }
        })
    }
}

struct Client {
    lines: Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
    write: tokio::io::WriteHalf<DuplexStream>,
}

impl Client {
    async fn send(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    async fn next(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("a message within ten seconds")
            .unwrap()
            .expect("the server closed the stream");
        serde_json::from_str(&line).unwrap()
    }

    /// The response to `id`, skipping notifications.
    async fn response(&mut self, id: i64) -> Value {
        loop {
            let message = self.next().await;
            if message["id"] == json!(id) {
                return message;
            }
            assert!(
                message.get("id").is_none(),
                "response to another request: {message}"
            );
        }
    }

    async fn initialize(&mut self) {
        self.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "toy", "version": "1"}}}),
        )
        .await;
        let reply = self.response(0).await;
        assert_eq!(reply["result"]["protocolVersion"], "2025-11-25", "{reply}");
        assert_eq!(reply["result"]["serverInfo"]["name"], "crosscut");
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
    }

    async fn call(&mut self, id: i64, tool: &str, arguments: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}}))
            .await;
    }
}

fn start() -> (
    Client,
    Arc<Script>,
    tokio::task::JoinHandle<Result<(), String>>,
) {
    let script = Arc::new(Script::default());
    let (client, server) = tokio::io::duplex(1 << 16);
    let (read, write) = tokio::io::split(server);
    let calls: Arc<dyn Calls> = Arc::new(ScriptCalls(script.clone()));
    let task = tokio::spawn(serve(calls, read, write));
    let (read, write) = tokio::io::split(client);
    (
        Client {
            lines: BufReader::new(read).lines(),
            write,
        },
        script,
        task,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_are_the_protocol_operations_with_their_request_schemas() {
    let (mut client, _, _) = start();
    client.initialize().await;
    client
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    let reply = client.response(1).await;
    let tools = reply["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "workspace_open",
            "workspace_status",
            "workspace_release",
            "workspace_index",
            "graph_search_symbols",
            "graph_file_outline",
            "graph_index_coverage",
            "graph_neighbors",
            "graph_trace_paths",
            "graph_change_impact",
            "graph_architecture",
            "graph_fan",
            "graph_unreferenced",
            "graph_symbol_source",
            "graph_search_text",
            "graph_rank_symbols",
            "semantic_definition",
            "semantic_references",
            "semantic_diagnostics",
            "semantic_generated_text",
            "semantic_hover",
            "semantic_implementations",
            "semantic_call_hierarchy",
            "semantic_prepare_rename",
            "edit_apply",
            "anchor_create",
            "anchor_resolve"
        ]
    );
    // The management methods are the direct client's alone, never a model's tools.
    struct Managed(Vec<String>);
    impl crosscut_protocol::OperationVisitor for Managed {
        fn operation<Request, Response>(&mut self, method: &'static str, _: &'static str)
        where
            Request: schemars::JsonSchema + 'static,
            Response: schemars::JsonSchema + 'static,
        {
            self.0.push(method.replace('.', "_"));
        }
    }
    let mut managed = Managed(Vec::new());
    crosscut_protocol::visit_management(&mut managed);
    assert_eq!(managed.0.len(), 6);
    assert!(
        managed.0.iter().all(|m| !names.contains(&m.as_str())),
        "{names:?}"
    );
    let open = &tools[0];
    assert_eq!(open["inputSchema"]["type"], "object");
    assert_eq!(open["inputSchema"]["required"], json!(["root"]));
    assert!(
        open["description"]
            .as_str()
            .unwrap()
            .contains("workspace ID")
    );
    assert!(open.get("outputSchema").is_none(), "{open}");
    // Reads are marked read-only, so a client may run them side by side on this connection;
    // a call that registers, attaches, releases, indexes or applies an edit is not. Preparing
    // a rename and creating an anchor write nothing, so they are reads.
    let read_only: Vec<&str> = tools
        .iter()
        .filter(|t| t["annotations"]["readOnlyHint"] == json!(true))
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        read_only,
        [
            "workspace_status",
            "graph_search_symbols",
            "graph_file_outline",
            "graph_index_coverage",
            "graph_neighbors",
            "graph_trace_paths",
            "graph_change_impact",
            "graph_architecture",
            "graph_fan",
            "graph_unreferenced",
            "graph_symbol_source",
            "graph_search_text",
            "graph_rank_symbols",
            "semantic_definition",
            "semantic_references",
            "semantic_diagnostics",
            "semantic_generated_text",
            "semantic_hover",
            "semantic_implementations",
            "semantic_call_hierarchy",
            "semantic_prepare_rename",
            "anchor_create",
            "anchor_resolve"
        ]
    );
    assert!(open.get("annotations").is_none(), "{open}");
    // The core tools are marked for Claude Code to load up front; the rest stay behind its
    // tool search.
    let up_front: Vec<&str> = tools
        .iter()
        .filter(|t| t["_meta"]["anthropic/alwaysLoad"] == json!(true))
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        up_front,
        [
            "workspace_open",
            "graph_search_symbols",
            "graph_file_outline",
            "graph_neighbors",
            "graph_change_impact",
            "graph_symbol_source",
            "graph_search_text",
            "semantic_definition",
            "semantic_references",
            "semantic_diagnostics",
            "semantic_hover"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_tool_takes_a_format_that_defaults_to_compact() {
    let (mut client, _, _) = start();
    client.initialize().await;
    client
        .send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await;
    let reply = client.response(1).await;
    for tool in reply["result"]["tools"].as_array().unwrap() {
        let format = &tool["inputSchema"]["properties"]["format"];
        assert_eq!(format["enum"], json!(["compact", "json"]), "{tool}");
        assert_eq!(format["default"], "compact", "{tool}");
        let description = format["description"].as_str().unwrap();
        assert!(!description.contains("  "), "{description:?}");
        let required = tool["inputSchema"]["required"].as_array();
        assert!(
            required.is_none_or(|r| !r.contains(&json!("format"))),
            "{tool}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_is_compact_text_by_default_and_structured_content_in_json() {
    let (mut client, _, _) = start();
    client.initialize().await;
    // Compact: the rendering alone, as the one text block, with no structured content for a
    // client to show instead. `format` never reaches the operation.
    client
        .call(1, "workspace_status", json!({"workspace_id": "x"}))
        .await;
    let ok = client.response(1).await;
    assert_eq!(ok["result"]["isError"], false, "{ok}");
    assert!(ok["result"].get("structuredContent").is_none(), "{ok}");
    assert_eq!(
        ok["result"]["content"],
        json!([{"type": "text", "text": "echo: workspace_id=x\n"}])
    );
    client
        .call(
            2,
            "workspace_status",
            json!({"workspace_id": "x", "format": "compact"}),
        )
        .await;
    assert_eq!(client.response(2).await["result"], ok["result"]);

    // Json: the response as structured content, and again as its text.
    client
        .call(
            3,
            "workspace_status",
            json!({"workspace_id": "x", "format": "json"}),
        )
        .await;
    let full = client.response(3).await;
    assert_eq!(full["result"]["isError"], false, "{full}");
    let echo = json!({"echo": {"workspace_id": "x"}});
    assert_eq!(full["result"]["structuredContent"], echo);
    assert_eq!(full["result"]["content"][0]["text"], echo.to_string());

    // Neither is a value of `format`, and the call is refused before it runs.
    client
        .call(
            4,
            "workspace_status",
            json!({"workspace_id": "x", "format": "yaml"}),
        )
        .await;
    let refused = client.response(4).await;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    assert!(
        refused["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("error: invalid_argument detail="),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failure_is_an_error_result_with_its_typed_code_in_either_format() {
    let (mut client, _, _) = start();
    client.initialize().await;
    // Compact: the code and its fields on the first line, the message on the next, and no
    // structured content, which Codex would show instead of the message.
    client.call(1, "workspace_release", json!({})).await;
    let failed = client.response(1).await;
    let result = &failed["result"];
    assert!(failed.get("error").is_none(), "{failed}");
    assert_eq!(result["isError"], true);
    assert!(result.get("structuredContent").is_none(), "{failed}");
    assert_eq!(
        result["content"],
        json!([{"type": "text", "text": "error: invalid_argument detail=\"missing field `attachment_id`\"\n\
            Invalid parameters: missing field `attachment_id`.\n"}])
    );

    // Json: the typed data as structured content, the message first among the text blocks.
    client
        .call(2, "workspace_release", json!({"format": "json"}))
        .await;
    let failed = client.response(2).await;
    let result = &failed["result"];
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["structuredContent"],
        json!({"code": "invalid_argument", "detail": "missing field `attachment_id`"})
    );
    assert_eq!(
        result["content"][0]["text"],
        "Invalid parameters: missing field `attachment_id`."
    );

    client
        .call(3, "workspace_delete", json!({"format": "json"}))
        .await;
    let unknown = client.response(3).await;
    assert_eq!(unknown["result"]["isError"], true);
    assert_eq!(
        unknown["result"]["structuredContent"],
        json!({"code": "unknown_method", "method": "workspace_delete"})
    );
    client.call(4, "workspace_delete", json!({})).await;
    let unknown = client.response(4).await;
    assert_eq!(
        unknown["result"]["content"][0]["text"],
        "error: unknown_method method=workspace_delete\nUnknown method workspace_delete.\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stateless_request_is_served_without_initialize() {
    let (mut client, _, _) = start();
    client
        .send(
            json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "workspace_status", "arguments": {"workspace_id": "y", "format": "json"},
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": {"name": "toy", "version": "1"}}}}),
        )
        .await;
    let reply = client.response(5).await;
    assert_eq!(
        reply["result"]["structuredContent"],
        json!({"echo": {"workspace_id": "y"}}),
        "{reply}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_on_one_connection_run_concurrently_and_a_cancelled_one_is_dropped() {
    let (mut client, script, _) = start();
    client.initialize().await;
    client
        .call(
            1,
            "workspace_open",
            json!({"root": "C:/a", "format": "json"}),
        )
        .await;
    script.started.notified().await;
    // The held call does not hold up the next one.
    client
        .call(2, "workspace_status", json!({"workspace_id": "z"}))
        .await;
    let second = client.response(2).await;
    assert_eq!(second["result"]["isError"], false);
    let before = script.dropped.load(Ordering::SeqCst);
    script.held.lock().unwrap().remove(0).send(()).unwrap();
    let first = client.response(1).await;
    assert_eq!(
        first["result"]["structuredContent"],
        json!({"opened": "C:/a"})
    );
    assert_eq!(script.dropped.load(Ordering::SeqCst), before + 1);

    // Cancelling a held call drops it without releasing it.
    client
        .call(3, "workspace_open", json!({"root": "C:/b"}))
        .await;
    script.started.notified().await;
    let before = script.dropped.load(Ordering::SeqCst);
    client
        .send(
            json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": {"requestId": 3}}),
        )
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while script.dropped.load(Ordering::SeqCst) == before {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the cancelled call is still running"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_ends_when_the_client_closes_the_stream() {
    let (mut client, _, task) = start();
    client.initialize().await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("serve returns after end of file")
        .unwrap()
        .unwrap();
}
