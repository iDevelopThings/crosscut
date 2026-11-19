//! Typed wire errors and the exhaustive mapping from domain errors.

use std::fmt;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::project::ProjectCandidate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::id::{WireWorkspaceRevision, WorkspaceIdStr};
use crate::message::WireOperation;

/// Stable machine-readable error code.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnknownWorkspace,
    WorkspaceReplaced,
    WorkspaceGone,
    RevisionExpired,
    WrongScope,
    Unavailable,
    Ambiguous,
    InvalidRoot,
    InvalidArgument,
    Cancelled,
    DeadlineExceeded,
    Busy,
    Store,
    Internal,
    /// Transport-level: the JSON-RPC method is not one Crosscut serves.
    UnknownMethod,
}

/// The error object of a failed call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireError {
    pub code: ErrorCode,
    /// A short human sentence.
    pub message: String,
    /// Code-specific detail. Shapes are documented per code on the data structs in this module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for WireError {}

/// Data of `invalid_root`: why the path was refused.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum InvalidRootData {
    NotAbsolute,
    NotFound,
    NotADirectory,
    /// A bare repository. `worktrees` lists the checkouts a client could open instead.
    NoCheckout {
        worktrees: Vec<String>,
    },
    Io {
        detail: String,
    },
    Git {
        detail: String,
    },
}

/// Data of `ambiguous`: the project contexts the caller can choose between.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireCandidate {
    pub key: String,
    pub kind_label: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

impl From<&ProjectCandidate> for WireCandidate {
    fn from(c: &ProjectCandidate) -> Self {
        Self {
            key: c.key.clone(),
            kind_label: c.kind_label.clone(),
            display_name: c.display_name.clone(),
            anchor: c.anchor.as_ref().map(|a| a.as_str().to_owned()),
        }
    }
}

impl From<&ProbeError> for InvalidRootData {
    fn from(error: &ProbeError) -> Self {
        match error {
            ProbeError::NotAbsolute => Self::NotAbsolute,
            ProbeError::NotFound => Self::NotFound,
            ProbeError::NotADirectory => Self::NotADirectory,
            ProbeError::NoCheckout { worktrees } => Self::NoCheckout {
                worktrees: worktrees
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            },
            ProbeError::Io(detail) => Self::Io {
                detail: detail.clone(),
            },
            ProbeError::Git(detail) => Self::Git {
                detail: detail.clone(),
            },
        }
    }
}

fn error(code: ErrorCode, message: impl Into<String>, data: Option<Value>) -> WireError {
    WireError {
        code,
        message: message.into(),
        data,
    }
}

impl WireError {
    pub fn unknown_method(method: &str) -> Self {
        error(
            ErrorCode::UnknownMethod,
            format!("Unknown method {method}."),
            Some(json!({ "method": method })),
        )
    }

    pub fn invalid_params(detail: impl fmt::Display) -> Self {
        error(
            ErrorCode::InvalidArgument,
            format!("Invalid parameters: {detail}."),
            None,
        )
    }
}

impl From<&DomainError> for WireError {
    // No wildcard arm: a new domain error must be mapped before this compiles.
    fn from(domain: &DomainError) -> Self {
        match domain {
            DomainError::UnknownWorkspace(id) => error(
                ErrorCode::UnknownWorkspace,
                "No workspace has this ID.",
                Some(json!({ "workspace_id": WorkspaceIdStr(*id) })),
            ),
            DomainError::WorkspaceReplaced { requested, current } => error(
                ErrorCode::WorkspaceReplaced,
                "The checkout was replaced by a new one at the same path.",
                Some(match current {
                    Some(current) => json!({
                        "workspace_id": WorkspaceIdStr(*requested),
                        "current_workspace_id": WorkspaceIdStr(*current),
                    }),
                    None => json!({ "workspace_id": WorkspaceIdStr(*requested) }),
                }),
            ),
            DomainError::WorkspaceGone(id) => error(
                ErrorCode::WorkspaceGone,
                "The checkout no longer exists.",
                Some(json!({ "workspace_id": WorkspaceIdStr(*id) })),
            ),
            DomainError::RevisionExpired { requested, current } => error(
                ErrorCode::RevisionExpired,
                "The revision is no longer current.",
                Some(json!({
                    "requested": WireWorkspaceRevision::from(*requested),
                    "current": WireWorkspaceRevision::from(*current),
                })),
            ),
            DomainError::WrongScope { expected, actual } => error(
                ErrorCode::WrongScope,
                "The handle belongs to a different workspace.",
                Some(json!({
                    "expected": WorkspaceIdStr(*expected),
                    "actual": WorkspaceIdStr(*actual),
                })),
            ),
            DomainError::Unavailable { operation, reason } => error(
                ErrorCode::Unavailable,
                format!("The operation is unavailable: {reason}"),
                Some(json!({
                    "operation": WireOperation::from(*operation),
                    "reason": reason,
                })),
            ),
            DomainError::Ambiguous { alternatives } => error(
                ErrorCode::Ambiguous,
                "Several project contexts apply; choose one.",
                Some(json!({
                    "alternatives": alternatives.iter().map(WireCandidate::from).collect::<Vec<_>>(),
                })),
            ),
            DomainError::InvalidRoot(probe) => {
                let message = match probe {
                    ProbeError::NotAbsolute => "The path is not absolute.",
                    ProbeError::NotFound => "The path does not exist.",
                    ProbeError::NotADirectory => "The path is not a directory.",
                    ProbeError::NoCheckout { .. } => {
                        "The path is a bare repository with no checkout."
                    }
                    ProbeError::Io(_) => "The path could not be read.",
                    ProbeError::Git(_) => "Git could not inspect the path.",
                };
                error(
                    ErrorCode::InvalidRoot,
                    message,
                    Some(serde_json::to_value(InvalidRootData::from(probe)).expect("plain data")),
                )
            }
            DomainError::InvalidArgument(detail) => {
                error(ErrorCode::InvalidArgument, detail.clone(), None)
            }
            DomainError::Cancelled => {
                error(ErrorCode::Cancelled, "The request was cancelled.", None)
            }
            DomainError::DeadlineExceeded => error(
                ErrorCode::DeadlineExceeded,
                "The request ran out of time.",
                None,
            ),
            DomainError::Busy => error(ErrorCode::Busy, "The service is busy; retry later.", None),
            DomainError::Store(detail) => error(
                ErrorCode::Store,
                format!("The store failed: {detail}"),
                None,
            ),
            DomainError::Internal(detail) => error(
                ErrorCode::Internal,
                format!("Internal error: {detail}"),
                None,
            ),
        }
    }
}

impl From<DomainError> for WireError {
    fn from(domain: DomainError) -> Self {
        (&domain).into()
    }
}
