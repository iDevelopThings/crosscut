//! Typed wire errors and the exhaustive mapping from domain errors.
//!
//! A failure is a JSON-RPC 2.0 error object (ADR 0002, section 2):
//!
//! ```json
//! { "code": -32000, "message": "The checkout no longer exists.",
//!   "data": { "code": "workspace_gone", "workspace_id": "ws_…" } }
//! ```
//!
//! The outer `code` is the integer JSON-RPC requires. `data` is an [`ErrorData`]: its `code`
//! string names the failure and that failure's fields sit beside it in the same object. In MCP
//! mode `data` alone is the structured content of an error tool result, so it carries every
//! detail a client needs. Clients branch on `data.code`, never on the message or the integer.
//!
//! The integer is derived from the data by [`ErrorData::rpc_code`] and nowhere else, and
//! deserialization refuses an object whose integer disagrees with its data.

use std::borrow::Cow;
use std::fmt;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::project::ProjectCandidate;
use crosscut_contracts::resource::Interruption;
use crosscut_contracts::store::StoreError;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::id::{EditPlanIdStr, WireWorkspaceRevision, WorkspaceIdStr};
use crate::message::WireOperation;
use crate::structural::WireSymbol;

/// JSON-RPC 2.0: the line is not valid JSON.
pub const RPC_PARSE_ERROR: i32 = -32700;
/// JSON-RPC 2.0: the JSON is not a request object.
pub const RPC_INVALID_REQUEST: i32 = -32600;
/// JSON-RPC 2.0: the method does not exist.
pub const RPC_METHOD_NOT_FOUND: i32 = -32601;
/// JSON-RPC 2.0: the method parameters are malformed or invalid.
pub const RPC_INVALID_PARAMS: i32 = -32602;
/// Server-defined: the operation itself failed. The reason is in `data.code`.
pub const RPC_OPERATION_FAILED: i32 = -32000;

/// The error object of a failed call. Serializes as `{ "code", "message", "data" }`, with the
/// integer `code` derived from `data`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WireError {
    /// A short human sentence. Clients match on `data.code`, never on this.
    pub message: String,
    pub data: ErrorData,
}

/// The typed Crosscut error: a stable snake_case `code` and that failure's fields beside it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ErrorData {
    /// No workspace has this ID.
    UnknownWorkspace(WorkspaceData),
    /// Another checkout now occupies the workspace's path: a different directory, or the same
    /// directory registered under another repository.
    WorkspaceReplaced(ReplacedData),
    /// The checkout no longer exists at its last known path. Opening it where it now is
    /// returns the same workspace ID, unless it has since become part of another repository.
    WorkspaceGone(WorkspaceData),
    /// The revision the call was pinned to, such as by a cursor, is no longer kept. Start the
    /// call again without the cursor.
    RevisionExpired(RevisionExpiredData),
    /// A handle, cursor or plan was presented with a workspace it does not belong to.
    WrongScope(WrongScopeData),
    /// No edit plan has this ID: it was applied, evicted, or prepared before the daemon
    /// restarted. Prepare it again.
    UnknownPlan(PlanData),
    /// The plan no longer matches its workspace; nothing was written. Prepare it again.
    PlanStale(PlanStaleData),
    /// The workspace cannot answer this operation, such as for a language with no rules or
    /// no compiler for it; `reason` says why.
    Unavailable(UnavailableData),
    /// Several project contexts apply to the file and the choice changes the answer.
    Ambiguous(AmbiguousData),
    /// The path given to `workspace.open` is not a usable checkout root; `reason` says why.
    InvalidRoot(InvalidRootData),
    /// The parameters are malformed, or a value in them is out of range.
    InvalidArgument(DetailData),
    /// No definition starts on the line a symbol reference named; `nearest` are the file's
    /// definitions closest to it, to name one of them instead.
    NoSymbolAt(NoSymbolAtData),
    /// The request was stopped before it finished: by the client, or by the daemon, such as
    /// when it shuts down.
    Cancelled,
    /// The request ran out of time before it finished.
    DeadlineExceeded,
    /// A queue is full, or the checkout moved on under the call. Retrying later may
    /// succeed; `detail` says which limit refused it.
    Busy(DetailData),
    /// The work needs more memory than the whole machine-wide budget, so waiting cannot help.
    /// A well-formed request: it travels as an operation failure, never as invalid parameters.
    OverBudget(OverBudgetData),
    /// The daemon's store failed; `kind` says how.
    Store(StoreData),
    /// The filesystem refused a query about a registered checkout, such as access denied.
    Io(DetailData),
    /// A defect in Crosscut. Retrying will not help.
    Internal(DetailData),
    /// The JSON-RPC method is not one Crosscut serves.
    UnknownMethod(UnknownMethodData),
    /// A direct-mode line that is not valid JSON. Its response has a null `id`.
    ParseError(DetailData),
    /// A direct-mode line that is JSON but not a JSON-RPC 2.0 request object.
    InvalidRequest(DetailData),
}

impl ErrorData {
    /// The JSON-RPC integer for this failure. The only place the two are related.
    pub fn rpc_code(&self) -> i32 {
        match self {
            Self::ParseError(_) => RPC_PARSE_ERROR,
            Self::InvalidRequest(_) => RPC_INVALID_REQUEST,
            Self::UnknownMethod(_) => RPC_METHOD_NOT_FOUND,
            Self::InvalidArgument(_) => RPC_INVALID_PARAMS,
            Self::UnknownWorkspace(_)
            | Self::WorkspaceReplaced(_)
            | Self::WorkspaceGone(_)
            | Self::RevisionExpired(_)
            | Self::WrongScope(_)
            | Self::UnknownPlan(_)
            | Self::PlanStale(_)
            | Self::Unavailable(_)
            | Self::Ambiguous(_)
            | Self::NoSymbolAt(_)
            | Self::InvalidRoot(_)
            | Self::Cancelled
            | Self::DeadlineExceeded
            | Self::Busy(_)
            | Self::OverBudget(_)
            | Self::Store(_)
            | Self::Io(_)
            | Self::Internal(_) => RPC_OPERATION_FAILED,
        }
    }
}

/// The workspace a call named.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceData {
    /// The ID the caller presented.
    pub workspace_id: WorkspaceIdStr,
}

/// The workspace a call named and the one now registered at its path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplacedData {
    /// The ID the caller presented.
    pub workspace_id: WorkspaceIdStr,
    /// The workspace now registered at that path. Absent until the new checkout is opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_workspace_id: Option<WorkspaceIdStr>,
}

/// The revision a call was pinned to and the workspace's latest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevisionExpiredData {
    /// The revision the call was pinned to.
    pub requested: WireWorkspaceRevision,
    /// The workspace's latest revision.
    pub current: WireWorkspaceRevision,
}

/// The workspace a handle belongs to and the one it was presented with.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WrongScopeData {
    /// The workspace the handle, cursor or plan belongs to.
    pub expected: WorkspaceIdStr,
    /// The workspace it was presented with.
    pub actual: WorkspaceIdStr,
}

/// The edit plan a call named.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanData {
    /// The ID the caller presented.
    pub plan_id: EditPlanIdStr,
}

/// What moved since an edit plan was prepared.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PlanStaleData {
    /// Files whose bytes changed since the plan was prepared; empty when something else
    /// moved, such as another file of the workspace or the project's configuration.
    pub paths: Vec<String>,
    /// What keeps the plan from applying, as a human sentence.
    pub detail: String,
}

/// The operation a workspace cannot answer, and why.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnavailableData {
    /// The operation asked for.
    pub operation: WireOperation,
    /// Why it is unavailable, as a human sentence.
    pub reason: String,
}

/// The project contexts the caller can choose between.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AmbiguousData {
    /// Every project context that applies.
    pub alternatives: Vec<WireCandidate>,
}

/// A project context a file can be interpreted in.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WireCandidate {
    /// Opaque: names this context to the caller's next request.
    pub key: String,
    /// Plugin-declared label. Shown to users, never matched on.
    pub kind_label: String,
    /// The context's name, shown to users.
    pub display_name: String,
    /// Forward-slash path of the file that defines the project, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

/// The memory a request needs and the whole budget.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OverBudgetData {
    /// The memory the work needs, in bytes.
    pub requested_bytes: u64,
    /// The whole machine-wide budget, in bytes.
    pub total_bytes: u64,
}

/// Why a path was refused as a checkout root. An interrupted inspection is not a reason; it
/// is reported as `cancelled` or `deadline_exceeded`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case", deny_unknown_fields)]
pub enum InvalidRootData {
    /// The path is not absolute.
    NotAbsolute,
    /// The path does not exist.
    NotFound,
    /// The path is not a directory.
    NotADirectory,
    /// A bare repository. `worktrees` lists the checkouts a client could open instead.
    NoCheckout { worktrees: Vec<String> },
    /// The path could not be read.
    Io { detail: String },
    /// Git could not inspect the path.
    Git { detail: String },
}

/// Which kind of storage failure occurred. A full store queue is `busy` and an interrupted
/// store call is `cancelled` or `deadline_exceeded`, never a kind here.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StoreData {
    /// A write broke a schema rule, such as a reference to a missing record.
    Constraint { detail: String },
    /// A stored value cannot be decoded, or the file is damaged.
    Corrupt { detail: String },
    /// The database was written by a newer schema. Upgrade Crosscut.
    Incompatible { found: u32, supported: u32 },
    /// A value cannot be stored faithfully, such as a path that is not valid Unicode.
    Unrepresentable { detail: String },
    /// A write carried more items than one batch may. A defect in Crosscut.
    BatchTooLarge { items: usize },
    /// The database could not be read or written.
    Io { detail: String },
    /// A defect in the store itself, not damage to the database. Retrying will not help.
    Internal { detail: String },
}

/// What went wrong, as a human sentence.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DetailData {
    /// What went wrong, as a human sentence.
    pub detail: String,
}

/// The line a symbol reference named, and the definitions nearest it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoSymbolAtData {
    /// Forward-slash path relative to the workspace root.
    pub path: String,
    /// The line asked for, numbered from 1.
    pub line: u32,
    /// The name asked for, when one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The file's definitions closest to `line`, nearest first, at most 5.
    pub nearest: Vec<WireSymbol>,
}

/// The method or tool a call named.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnknownMethodData {
    /// The name the caller presented.
    pub method: String,
}

impl WireError {
    fn new(message: impl Into<String>, data: ErrorData) -> Self {
        Self {
            message: message.into(),
            data,
        }
    }

    /// The JSON-RPC integer, derived from [`Self::data`].
    pub fn code(&self) -> i32 {
        self.data.rpc_code()
    }

    /// The stable snake_case name of the failure: `data.code`.
    pub fn reason(&self) -> String {
        match serde_json::to_value(&self.data) {
            Ok(serde_json::Value::Object(mut fields)) => match fields.remove("code") {
                Some(serde_json::Value::String(code)) => code,
                _ => "internal".to_owned(),
            },
            _ => "internal".to_owned(),
        }
    }

    /// Whether the whole call is stopped, not just the batch item that met it.
    pub fn stops_the_call(&self) -> bool {
        matches!(
            self.data,
            ErrorData::Cancelled | ErrorData::DeadlineExceeded
        )
    }

    pub fn unknown_method(method: &str) -> Self {
        Self::new(
            format!("Unknown method {method}."),
            ErrorData::UnknownMethod(UnknownMethodData {
                method: method.to_owned(),
            }),
        )
    }

    pub fn parse_error(detail: impl fmt::Display) -> Self {
        let detail = detail.to_string();
        Self::new(
            format!("The line is not JSON: {detail}."),
            ErrorData::ParseError(DetailData { detail }),
        )
    }

    pub fn invalid_request(detail: impl fmt::Display) -> Self {
        let detail = detail.to_string();
        Self::new(
            format!("Not a JSON-RPC 2.0 request: {detail}."),
            ErrorData::InvalidRequest(DetailData { detail }),
        )
    }

    pub fn invalid_params(detail: impl fmt::Display) -> Self {
        let detail = detail.to_string();
        Self::new(
            format!("Invalid parameters: {detail}."),
            ErrorData::InvalidArgument(DetailData { detail }),
        )
    }
}

/// The JSON-RPC error object as it appears on the wire.
#[derive(Serialize)]
struct WireRef<'a> {
    code: i32,
    message: &'a str,
    data: &'a ErrorData,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireOwned {
    code: i32,
    message: String,
    data: ErrorData,
}

impl Serialize for WireError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        WireRef {
            code: self.code(),
            message: &self.message,
            data: &self.data,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WireError {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let WireOwned {
            code,
            message,
            data,
        } = WireOwned::deserialize(deserializer)?;
        let expected = data.rpc_code();
        if code != expected {
            return Err(de::Error::custom(format!(
                "error code {code} does not match its data, which requires {expected}"
            )));
        }
        Ok(Self { message, data })
    }
}

impl JsonSchema for WireError {
    fn schema_name() -> Cow<'static, str> {
        "WireError".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let data = generator.subschema_for::<ErrorData>();
        json_schema!({
            "description": "A JSON-RPC 2.0 error object. `code` is determined by `data.code`: -32700 for parse_error, -32600 for invalid_request, -32601 for unknown_method, -32602 for invalid_argument, -32000 for every other failure.",
            "type": "object",
            "properties": {
                "code": {
                    "type": "integer",
                    "enum": [RPC_PARSE_ERROR, RPC_INVALID_REQUEST, RPC_METHOD_NOT_FOUND, RPC_INVALID_PARAMS, RPC_OPERATION_FAILED]
                },
                "message": {
                    "description": "A short human sentence. Clients match on `data.code`, never on this.",
                    "type": "string"
                },
                "data": data
            },
            "required": ["code", "message", "data"],
            "additionalProperties": false
        })
    }
}

pub(crate) fn candidate(c: &ProjectCandidate) -> WireCandidate {
    WireCandidate {
        key: c.key.clone(),
        kind_label: c.kind_label.clone(),
        display_name: c.display_name.clone(),
        anchor: c.anchor.as_ref().map(|a| a.as_str().to_owned()),
    }
}

fn detail(detail: &str) -> DetailData {
    DetailData {
        detail: detail.to_owned(),
    }
}

// No wildcard arms below: a new domain variant must be mapped before this crate compiles.

/// The one wire form of an interruption, wherever it was observed.
fn interrupted(why: Interruption) -> WireError {
    match why {
        Interruption::Cancelled => {
            WireError::new("The request was cancelled.", ErrorData::Cancelled)
        }
        Interruption::DeadlineExceeded => {
            WireError::new("The request ran out of time.", ErrorData::DeadlineExceeded)
        }
    }
}

fn busy(reason: &str) -> WireError {
    WireError::new(
        format!("The service is busy: {reason}; retry later."),
        ErrorData::Busy(DetailData {
            detail: reason.to_owned(),
        }),
    )
}

fn invalid_root(probe: &ProbeError) -> WireError {
    let (message, data) = match probe {
        ProbeError::NotAbsolute => ("The path is not absolute.", InvalidRootData::NotAbsolute),
        ProbeError::NotFound => ("The path does not exist.", InvalidRootData::NotFound),
        ProbeError::NotADirectory => (
            "The path is not a directory.",
            InvalidRootData::NotADirectory,
        ),
        ProbeError::NoCheckout { worktrees } => (
            "The path is a bare repository with no checkout.",
            InvalidRootData::NoCheckout {
                worktrees: worktrees
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            },
        ),
        ProbeError::Io(text) => (
            "The path could not be read.",
            InvalidRootData::Io {
                detail: text.clone(),
            },
        ),
        ProbeError::Git(text) => (
            "Git could not inspect the path.",
            InvalidRootData::Git {
                detail: text.clone(),
            },
        ),
        ProbeError::Interrupted(why) => return interrupted(*why),
    };
    WireError::new(message, ErrorData::InvalidRoot(data))
}

fn store(error: &StoreError) -> WireError {
    let (message, data) = match error {
        StoreError::Busy => return busy(crosscut_contracts::error::STORE_BUSY),
        StoreError::Interrupted(why) => return interrupted(*why),
        StoreError::Constraint(text) => (
            "The store refused a write.",
            StoreData::Constraint {
                detail: text.clone(),
            },
        ),
        StoreError::Corrupt(text) => (
            "The store holds a damaged or undecodable value.",
            StoreData::Corrupt {
                detail: text.clone(),
            },
        ),
        StoreError::Incompatible { found, supported } => (
            "The store was written by a newer version of Crosscut.",
            StoreData::Incompatible {
                found: *found,
                supported: *supported,
            },
        ),
        StoreError::Unrepresentable(text) => (
            "A value cannot be stored faithfully.",
            StoreData::Unrepresentable {
                detail: text.clone(),
            },
        ),
        StoreError::BatchTooLarge { items } => (
            "A store write was larger than one batch may be.",
            StoreData::BatchTooLarge { items: *items },
        ),
        // `From<StoreError>` makes it an invalid argument; a value built by hand is one too.
        StoreError::ForeignCursor(text) => return WireError::invalid_params(text),
        StoreError::Io(text) => (
            "The store could not be read or written.",
            StoreData::Io {
                detail: text.clone(),
            },
        ),
        StoreError::Internal(text) => (
            "The store failed because of a defect in Crosscut.",
            StoreData::Internal {
                detail: text.clone(),
            },
        ),
    };
    WireError::new(message, ErrorData::Store(data))
}

impl From<&DomainError> for WireError {
    fn from(domain: &DomainError) -> Self {
        match domain {
            DomainError::UnknownWorkspace(id) => Self::new(
                "No workspace has this ID.",
                ErrorData::UnknownWorkspace(WorkspaceData {
                    workspace_id: (*id).into(),
                }),
            ),
            DomainError::WorkspaceReplaced { requested, current } => Self::new(
                "The checkout was replaced by a new one at the same path.",
                ErrorData::WorkspaceReplaced(ReplacedData {
                    workspace_id: (*requested).into(),
                    current_workspace_id: current.map(WorkspaceIdStr),
                }),
            ),
            DomainError::WorkspaceGone(id) => Self::new(
                "The checkout no longer exists.",
                ErrorData::WorkspaceGone(WorkspaceData {
                    workspace_id: (*id).into(),
                }),
            ),
            DomainError::RevisionExpired { requested, current } => Self::new(
                "The revision is no longer current.",
                ErrorData::RevisionExpired(RevisionExpiredData {
                    requested: (*requested).into(),
                    current: (*current).into(),
                }),
            ),
            DomainError::WrongScope { expected, actual } => Self::new(
                "The handle belongs to a different workspace.",
                ErrorData::WrongScope(WrongScopeData {
                    expected: (*expected).into(),
                    actual: (*actual).into(),
                }),
            ),
            DomainError::UnknownPlan(plan) => Self::new(
                "No edit plan has this ID; prepare it again.",
                ErrorData::UnknownPlan(PlanData {
                    plan_id: EditPlanIdStr(*plan),
                }),
            ),
            DomainError::PlanStale { paths, detail } => Self::new(
                format!("The edit plan is stale and nothing was written: {detail}"),
                ErrorData::PlanStale(PlanStaleData {
                    paths: paths.iter().map(|path| path.as_str().to_owned()).collect(),
                    detail: detail.clone(),
                }),
            ),
            DomainError::Unavailable { operation, reason } => Self::new(
                format!("The operation is unavailable: {reason}"),
                ErrorData::Unavailable(UnavailableData {
                    operation: (*operation).into(),
                    reason: reason.clone(),
                }),
            ),
            DomainError::Ambiguous { alternatives } => Self::new(
                "Several project contexts apply; choose one.",
                ErrorData::Ambiguous(AmbiguousData {
                    alternatives: alternatives.iter().map(candidate).collect(),
                }),
            ),
            DomainError::InvalidRoot(probe) => invalid_root(probe),
            DomainError::InvalidArgument(text) => Self::new(
                format!("Invalid argument: {text}"),
                ErrorData::InvalidArgument(detail(text)),
            ),
            DomainError::NoSymbolAt {
                path,
                line,
                name,
                nearest,
            } => Self::new(
                format!(
                    "No definition{} starts on line {} of {}; the nearest are listed.",
                    name.as_ref()
                        .map(|name| format!(" named `{name}`"))
                        .unwrap_or_default(),
                    line.saturating_add(1),
                    path.as_str()
                ),
                ErrorData::NoSymbolAt(NoSymbolAtData {
                    path: path.as_str().to_owned(),
                    line: line.saturating_add(1),
                    name: name.clone(),
                    nearest: nearest.iter().map(WireSymbol::from).collect(),
                }),
            ),
            DomainError::Cancelled => interrupted(Interruption::Cancelled),
            DomainError::DeadlineExceeded => interrupted(Interruption::DeadlineExceeded),
            DomainError::Busy(reason) => busy(reason),
            DomainError::Superseded(path) => busy(&crosscut_contracts::error::superseded(path)),
            DomainError::OverBudget {
                requested_bytes,
                total_bytes,
            } => Self::new(
                "The work needs more memory than the whole budget allows.",
                ErrorData::OverBudget(OverBudgetData {
                    requested_bytes: *requested_bytes,
                    total_bytes: *total_bytes,
                }),
            ),
            DomainError::Store(error) => store(error),
            DomainError::Io(text) => Self::new(
                "The filesystem refused a query about the checkout.",
                ErrorData::Io(detail(text)),
            ),
            DomainError::Internal(text) => Self::new(
                format!("Internal error: {text}"),
                ErrorData::Internal(detail(text)),
            ),
        }
    }
}

impl From<DomainError> for WireError {
    fn from(domain: DomainError) -> Self {
        (&domain).into()
    }
}
