//! Routes a JSON-RPC method to the workspace lifecycle.

use std::path::Path;

use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::error::WireError;
use crate::message::{
    OpenRequest, OpenResponse, ReleaseRequest, ReleaseResponse, StatusRequest, StatusResponse,
};

pub const METHOD_OPEN: &str = "workspace.open";
pub const METHOD_STATUS: &str = "workspace.status";
pub const METHOD_RELEASE: &str = "workspace.release";

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, WireError> {
    serde_json::from_value(params).map_err(WireError::invalid_params)
}

fn encode<T: Serialize>(response: &T) -> Result<Value, WireError> {
    serde_json::to_value(response).map_err(|e| {
        WireError::from(crosscut_contracts::error::DomainError::Internal(
            e.to_string(),
        ))
    })
}

/// Runs one call on behalf of `connection`. Malformed params and unknown methods are typed
/// wire errors, never panics.
pub fn dispatch(
    lifecycle: &dyn WorkspaceLifecycle,
    connection: ConnectionId,
    method: &str,
    params: Value,
) -> Result<Value, WireError> {
    match method {
        METHOD_OPEN => {
            let request: OpenRequest = parse(params)?;
            let opened = lifecycle.open(connection, Path::new(&request.root))?;
            encode(&OpenResponse::from(&opened))
        }
        METHOD_STATUS => {
            let request: StatusRequest = parse(params)?;
            let status = lifecycle.status(request.workspace_id.into())?;
            encode(&StatusResponse::from(&status))
        }
        METHOD_RELEASE => {
            let request: ReleaseRequest = parse(params)?;
            let released =
                lifecycle.release(request.workspace_id.into(), request.attachment_id.into())?;
            encode(&ReleaseResponse { released })
        }
        other => Err(WireError::unknown_method(other)),
    }
}
