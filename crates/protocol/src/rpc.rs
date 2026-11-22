//! The JSON-RPC 2.0 envelope of direct mode, one object per line.
//!
//! MCP mode has its own envelope, which `rmcp` owns. Direct mode carries the same operations
//! as plain methods, plus those the daemon answers itself: [`METHOD_CANCEL`],
//! [`METHOD_DAEMON_STATUS`], [`METHOD_DAEMON_USAGE`], [`METHOD_DAEMON_STOP`],
//! [`METHOD_DAEMON_CONNECTIONS`], [`METHOD_DAEMON_LOG`], [`METHOD_DAEMON_CONFIG`] and
//! [`METHOD_DAEMON_SUBSCRIBE`], whose notifications are [`NOTIFICATION_CHANGED`].

use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::WireError;

pub const JSONRPC: &str = "2.0";

/// Notification `{"id": <request id>}`: cancels that request if it is still running. The
/// request still gets a response, normally the `cancelled` error.
pub const METHOD_CANCEL: &str = "$/cancelRequest";

/// Answers [`crate::DaemonStatus`] without taking a thread, so a client managing the daemon is
/// answered even while every thread of its connection is busy. Only direct mode serves it.
pub const METHOD_DAEMON_STATUS: &str = "daemon.status";

/// Answers [`crate::DaemonUsage`]: what the daemon and every helper process it started use of
/// the machine. The daemon measures on a thread of its own, taking no call thread, none of the
/// connection's places and nothing from the blocking pool, so it too is answered while calls
/// fill them; a connection may have four unanswered, past which it is `busy`. Cancelling it
/// has no effect. Only direct mode serves it.
pub const METHOD_DAEMON_USAGE: &str = "daemon.usage";

/// Ends the daemon after answering. Only direct mode serves it; `crosscut daemon stop` calls it.
pub const METHOD_DAEMON_STOP: &str = "daemon.stop";

/// Answers [`crate::DaemonConnections`]: every open connection with its client's name. Taken
/// on no thread, like `daemon.status`. Only direct mode serves it.
pub const METHOD_DAEMON_CONNECTIONS: &str = "daemon.connections";

/// Answers [`crate::DaemonLog`]: where the daemon's log is and its last lines, at most
/// [`crate::LOG_LINES_LIMIT`], params [`crate::DaemonLogRequest`]. Only direct mode serves it.
pub const METHOD_DAEMON_LOG: &str = "daemon.log";

/// Answers [`crate::DaemonConfig`]: the settings the daemon read from its environment when it
/// started. Only direct mode serves it.
pub const METHOD_DAEMON_CONFIG: &str = "daemon.config";

/// Answers `{}`, after which the connection receives a [`NOTIFICATION_CHANGED`] notification
/// for each change of state ([`crate::WireChange`]), until it closes. Only direct mode serves
/// it; subscribing twice changes nothing.
pub const METHOD_DAEMON_SUBSCRIBE: &str = "daemon.subscribe";

/// The notification a subscribed connection receives, params [`crate::WireChange`].
pub const NOTIFICATION_CHANGED: &str = "crosscut/changed";

/// One parsed line.
#[derive(Clone, Debug, PartialEq)]
pub struct RpcRequest {
    /// `None` for a notification, which gets no response.
    pub id: Option<Value>,
    pub method: String,
    /// `null` when the request has no `params`.
    pub params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

/// Parameters of [`METHOD_CANCEL`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelParams {
    pub id: Value,
}

/// A line that is not a request, with the `id` to answer it with: `null` when none could be read.
#[derive(Debug)]
pub struct Rejected {
    pub id: Value,
    pub error: WireError,
}

fn reject(id: Value, error: WireError) -> Box<Rejected> {
    Box::new(Rejected { id, error })
}

/// Parses one line.
pub fn parse_request(line: &[u8]) -> Result<RpcRequest, Box<Rejected>> {
    let value: Value =
        serde_json::from_slice(line).map_err(|e| reject(Value::Null, WireError::parse_error(e)))?;
    // The id is answered even when the rest of the object is wrong, if it is a valid id.
    let id = value
        .get("id")
        .filter(|id| id.is_string() || id.is_number())
        .cloned()
        .unwrap_or(Value::Null);
    let envelope: Envelope = serde_json::from_value(value)
        .map_err(|e| reject(id.clone(), WireError::invalid_request(e)))?;
    if envelope.jsonrpc != JSONRPC {
        return Err(reject(
            id,
            WireError::invalid_request(format!("jsonrpc must be \"{JSONRPC}\"")),
        ));
    }
    if let Some(id) = &envelope.id
        && !(id.is_string() || id.is_number())
    {
        return Err(reject(
            Value::Null,
            WireError::invalid_request("id must be a string or a number"),
        ));
    }
    if !matches!(
        envelope.params,
        None | Some(Value::Object(_)) | Some(Value::Array(_))
    ) {
        return Err(reject(
            id,
            WireError::invalid_request("params must be an object or an array"),
        ));
    }
    Ok(RpcRequest {
        id: envelope.id,
        method: envelope.method,
        params: envelope.params.unwrap_or(Value::Null),
    })
}

/// The notification object of `method` with `params`.
pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": JSONRPC, "method": method, "params": params})
}

/// The response object for `id`.
pub fn response(id: Value, outcome: Result<Value, WireError>) -> Value {
    match outcome {
        Ok(result) => json!({"jsonrpc": JSONRPC, "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": JSONRPC, "id": id, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorData;

    fn code(line: &str) -> (Value, String) {
        let Rejected { id, error } = *parse_request(line.as_bytes()).unwrap_err();
        let json = serde_json::to_value(&error).unwrap();
        (id, json["data"]["code"].as_str().unwrap().to_owned())
    }

    #[test]
    fn requests_notifications_and_each_malformed_line_parse_as_json_rpc_says() {
        let request =
            parse_request(br#"{"jsonrpc":"2.0","id":7,"method":"workspace.status","params":{}}"#)
                .unwrap();
        assert_eq!(request.id, Some(json!(7)));
        assert_eq!(request.method, "workspace.status");
        let note =
            parse_request(br#"{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":"a"}}"#)
                .unwrap();
        assert_eq!(note.id, None);
        let bare = parse_request(br#"{"jsonrpc":"2.0","id":"x","method":"daemon.stop"}"#).unwrap();
        assert_eq!(bare.params, Value::Null);

        assert_eq!(code("{not json"), (Value::Null, "parse_error".into()));
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":3}"#),
            (json!(3), "invalid_request".into())
        );
        assert_eq!(
            code(r#"{"jsonrpc":"1.0","id":3,"method":"m"}"#),
            (json!(3), "invalid_request".into())
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":{"x":1},"method":"m"}"#),
            (Value::Null, "invalid_request".into())
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":4,"method":"m","params":5}"#),
            (json!(4), "invalid_request".into())
        );
        assert_eq!(
            code(r#"[{"jsonrpc":"2.0","id":4,"method":"m"}]"#),
            (Value::Null, "invalid_request".into())
        );
    }

    #[test]
    fn a_response_carries_its_id_and_either_a_result_or_the_wire_error() {
        let ok = response(json!("a"), Ok(json!({"released": true})));
        assert_eq!(
            ok,
            json!({"jsonrpc":"2.0","id":"a","result":{"released":true}})
        );
        let failed = response(json!(2), Err(WireError::unknown_method("nope")));
        assert_eq!(failed["error"]["code"], json!(-32601));
        assert!(matches!(
            serde_json::from_value::<WireError>(failed["error"].clone())
                .unwrap()
                .data,
            ErrorData::UnknownMethod(_)
        ));
    }
}
