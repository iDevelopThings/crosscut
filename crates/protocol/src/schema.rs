//! The whole wire contract as one JSON Schema document, from which other clients generate
//! their types (ADR 0002, section 8: the direct client's types are generated from this schema).
//!
//! Every operation on [`crate::visit_operations`] appears with its method, summary, request
//! and response; so do the preamble, its reply, the JSON-RPC error and its typed data. All of
//! them share one `$defs`, so a type used by several messages is defined once.

use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde_json::{Map, Value, json};

use crate::dispatch::{OperationVisitor, visit_operations};
use crate::error::{
    ErrorData, RPC_INVALID_PARAMS, RPC_INVALID_REQUEST, RPC_METHOD_NOT_FOUND, RPC_OPERATION_FAILED,
    RPC_PARSE_ERROR, WireError,
};
use crate::message::{DaemonStatus, DaemonUsage, Preamble, PreambleReply};
use crate::rpc::{METHOD_CANCEL, METHOD_DAEMON_STATUS, METHOD_DAEMON_STOP, METHOD_DAEMON_USAGE};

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
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    let definitions: Map<String, Value> = generator.take_definitions(true).into_iter().collect();
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "Crosscut wire contract",
        "protocol": crate::PROTOCOL_VERSION,
        "operations": collect.operations,
        "messages": messages,
        // Direct mode's own methods: `$/cancelRequest` is a notification whose params are
        // `{"id": <the request's id>}`; `daemon.status` answers `daemon_status`,
        // `daemon.usage` answers `daemon_usage` and `daemon.stop` answers `{}`, and none
        // takes params.
        "transport_methods": {
            "cancel": METHOD_CANCEL,
            "daemon_status": METHOD_DAEMON_STATUS,
            "daemon_usage": METHOD_DAEMON_USAGE,
            "daemon_stop": METHOD_DAEMON_STOP,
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
