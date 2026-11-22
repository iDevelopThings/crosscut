//! The whole wire contract as one JSON Schema document, from which other clients generate
//! their types (ADR 0002, section 8: the direct client's types are generated from this schema).
//!
//! Every operation on [`crate::visit_operations`] appears with its method, summary, request
//! and response; so do the preamble, its reply, the JSON-RPC error and its typed data. All of
//! them share one `$defs`, so a type used by several messages is defined once.

use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Map, Value, json};

use crate::dispatch::{OperationVisitor, visit_management, visit_operations};
use crate::error::{
    ErrorData, RPC_INVALID_PARAMS, RPC_INVALID_REQUEST, RPC_METHOD_NOT_FOUND, RPC_OPERATION_FAILED,
    RPC_PARSE_ERROR, WireError,
};
use crate::message::{
    DaemonConfig, DaemonConnections, DaemonLog, DaemonLogRequest, DaemonStatus, DaemonUsage,
    Preamble, PreambleReply, WireChange,
};
use crate::rpc::{
    METHOD_CANCEL, METHOD_DAEMON_CONFIG, METHOD_DAEMON_CONNECTIONS, METHOD_DAEMON_LOG,
    METHOD_DAEMON_STATUS, METHOD_DAEMON_STOP, METHOD_DAEMON_SUBSCRIBE, METHOD_DAEMON_USAGE,
    NOTIFICATION_CHANGED,
};

/// The wire contract of [`crate::PROTOCOL_VERSION`].
pub fn wire_schema() -> Value {
    struct Collect {
        generator: SchemaGenerator,
        operations: Vec<Value>,
    }
    impl OperationVisitor for Collect {
        fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
        where
            Request: JsonSchema + 'static,
            Response: JsonSchema + 'static,
        {
            let request = self.generator.subschema_for::<Request>();
            let response = self.generator.subschema_for::<Response>();
            self.operations.push(json!({
                "method": method,
                "summary": summary,
                "request": request,
                "response": response,
            }));
        }
    }

    let mut collect = Collect {
        generator: SchemaSettings::draft2020_12().into_generator(),
        operations: Vec::new(),
    };
    visit_operations(&mut collect);
    let operations = std::mem::take(&mut collect.operations);
    visit_management(&mut collect);
    let management = std::mem::take(&mut collect.operations);
    let generator = &mut collect.generator;
    let messages: Map<String, Value> = [
        ("preamble", schema(generator.subschema_for::<Preamble>())),
        (
            "preamble_reply",
            schema(generator.subschema_for::<PreambleReply>()),
        ),
        ("error", schema(generator.subschema_for::<WireError>())),
        ("error_data", schema(generator.subschema_for::<ErrorData>())),
        (
            "daemon_status",
            schema(generator.subschema_for::<DaemonStatus>()),
        ),
        (
            "daemon_usage",
            schema(generator.subschema_for::<DaemonUsage>()),
        ),
        (
            "daemon_connections",
            schema(generator.subschema_for::<DaemonConnections>()),
        ),
        (
            "daemon_log_request",
            schema(generator.subschema_for::<DaemonLogRequest>()),
        ),
        ("daemon_log", schema(generator.subschema_for::<DaemonLog>())),
        (
            "daemon_config",
            schema(generator.subschema_for::<DaemonConfig>()),
        ),
        ("change", schema(generator.subschema_for::<WireChange>())),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    let definitions: Map<String, Value> = generator.take_definitions(true).into_iter().collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Crosscut wire contract",
        "protocol": crate::PROTOCOL_VERSION,
        "operations": operations,
        // The direct client's management methods, served by dispatch like the operations
        // but never MCP tools.
        "management": management,
        "messages": messages,
        // Direct mode's own methods: `$/cancelRequest` is a notification whose params are
        // `{"id": <the request's id>}`; `daemon.status` answers `daemon_status`,
        // `daemon.usage` answers `daemon_usage`, `daemon.connections` answers
        // `daemon_connections`, `daemon.config` answers `daemon_config`, `daemon.stop` and
        // `daemon.subscribe` answer `{}`, and none of these takes params; `daemon.log` takes
        // `daemon_log_request` and answers `daemon_log`. A subscribed connection receives
        // `crosscut/changed` notifications whose params are a `change`.
        "transport_methods": {
            "cancel": METHOD_CANCEL,
            "daemon_status": METHOD_DAEMON_STATUS,
            "daemon_usage": METHOD_DAEMON_USAGE,
            "daemon_stop": METHOD_DAEMON_STOP,
            "daemon_connections": METHOD_DAEMON_CONNECTIONS,
            "daemon_log": METHOD_DAEMON_LOG,
            "daemon_config": METHOD_DAEMON_CONFIG,
            "daemon_subscribe": METHOD_DAEMON_SUBSCRIBE,
            "changed": NOTIFICATION_CHANGED,
        },
        "rpc_codes": {
            "parse_error": RPC_PARSE_ERROR,
            "invalid_request": RPC_INVALID_REQUEST,
            "method_not_found": RPC_METHOD_NOT_FOUND,
            "invalid_params": RPC_INVALID_PARAMS,
            "operation_failed": RPC_OPERATION_FAILED,
        },
        "$defs": definitions,
    })
}

fn schema(schema: Schema) -> Value {
    schema.to_value()
}
