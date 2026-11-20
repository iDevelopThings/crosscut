//! Routes a JSON-RPC method to the workspace lifecycle.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::ConnectionId;
use crosscut_contracts::workspace::WorkspaceLifecycle;
use schemars::JsonSchema;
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

/// Receives each public operation with its request and response types, so every transport
/// derives its tools, methods and schemas from this one list.
pub trait OperationVisitor {
    fn operation<Request, Response>(&mut self, method: &'static str, summary: &'static str)
    where
        Request: JsonSchema + 'static,
        Response: JsonSchema + 'static;
}

/// Visits every operation [`dispatch`] serves, in a stable order. This list is authoritative:
/// `dispatch` refuses a method that is not on it, so no transport serves a method another
/// does not list.
pub fn visit_operations(visitor: &mut impl OperationVisitor) {
    visitor.operation::<OpenRequest, OpenResponse>(
        METHOD_OPEN,
        "Register the Git checkout containing an absolute path and attach to it. Returns the \
         workspace ID that every other call names, its repository and canonical root, and an \
         attachment that lasts until workspace.release or until this connection closes.",
    );
    visitor.operation::<StatusRequest, StatusResponse>(
        METHOD_STATUS,
        "Describe a registered workspace: its checkout, live attachments and which \
         operations each language supports, with the reason when one is unavailable.",
    );
    visitor.operation::<ReleaseRequest, ReleaseResponse>(
        METHOD_RELEASE,
        "Release an attachment acquired by workspace.open. Releasing twice is not an error.",
    );
}

/// The calls of one connection, as a transport runs them. Dropping the returned future
/// cancels the call; the transport's other calls carry on.
pub trait Calls: Send + Sync {
    fn call(
        &self,
        method: &str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, WireError>> + Send + 'static>>;
}

/// Whether `method` is on the operation list.
fn listed(method: &str) -> bool {
    struct Find<'a>(&'a str, bool);
    impl OperationVisitor for Find<'_> {
        fn operation<Request, Response>(&mut self, method: &'static str, _summary: &'static str)
        where
            Request: JsonSchema + 'static,
            Response: JsonSchema + 'static,
        {
            self.1 |= method == self.0;
        }
    }
    let mut find = Find(method, false);
    visit_operations(&mut find);
    find.1
}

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
    if !listed(method) {
        return Err(WireError::unknown_method(method));
    }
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
