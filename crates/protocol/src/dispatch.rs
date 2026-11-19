//! Routes a JSON-RPC method to the workspace lifecycle.

use std::path::Path;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::WireError;
use crate::message::{
    OpenRequest, OpenResponse, ReleaseRequest, ReleaseResponse, StatusRequest, StatusResponse,
};

// The wire methods. `connect`, `disconnect` and `maintain` of the lifecycle are deliberately
// absent: the transport announces and closes connections, and the daemon schedules maintenance,
// so no client can call them.
pub const METHOD_OPEN: &str = "workspace.open";
pub const METHOD_STATUS: &str = "workspace.status";
pub const METHOD_RELEASE: &str = "workspace.release";

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, WireError> {
    serde_json::from_value(params).map_err(WireError::invalid_params)
}

fn encode<T: Serialize>(response: &T) -> Result<Value, WireError> {
    serde_json::to_value(response).map_err(|e| DomainError::Internal(e.to_string()).into())
}

/// Runs one call on behalf of `connection` under the caller's cancellation and deadline.
/// Malformed params and unknown methods are typed wire errors, never panics.
pub fn dispatch(
    lifecycle: &dyn WorkspaceLifecycle,
    cx: &RequestContext,
    connection: ConnectionId,
    method: &str,
    params: Value,
) -> Result<Value, WireError> {
    match method {
        METHOD_OPEN => {
            let request: OpenRequest = parse(params)?;
            let opened = lifecycle.open(cx, connection, Path::new(&request.root))?;
            encode(&OpenResponse::from(&opened))
        }
        METHOD_STATUS => {
            let request: StatusRequest = parse(params)?;
            let status = lifecycle.status(cx, request.workspace_id.0)?;
            encode(&StatusResponse::from(&status))
        }
        METHOD_RELEASE => {
            let request: ReleaseRequest = parse(params)?;
            let released = lifecycle.release(request.workspace_id.0, request.attachment_id.0)?;
            encode(&ReleaseResponse { released })
        }
        other => Err(WireError::unknown_method(other)),
    }
}
