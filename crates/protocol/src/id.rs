//! String codec for identifiers and revision sequences.

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use crosscut_contracts::edit::EditPlanId;
use crosscut_contracts::scope::{
    AttachmentId, ProjectContextId, RepositoryId, WorkspaceId, WorkspaceRevision,
};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Which kind of identifier a string was expected to be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdKind {
    Repository,
    Workspace,
    Attachment,
    Context,
    Plan,
}

impl IdKind {
    pub fn prefix(self) -> &'static str {
        match self {
            IdKind::Repository => "repo_",
            IdKind::Workspace => "ws_",
            IdKind::Attachment => "att_",
            IdKind::Context => "ctx_",
            IdKind::Plan => "plan_",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            IdKind::Repository => "repository",
            IdKind::Workspace => "workspace",
            IdKind::Attachment => "attachment",
            IdKind::Context => "context",
            IdKind::Plan => "edit plan",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdProblem {
    WrongPrefix,
    WrongLength,
    NotHex,
}

/// A string that is not a valid identifier of the expected kind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdParseError {
    pub expected: IdKind,
    pub problem: IdProblem,
    pub input: String,
}

impl fmt::Display for IdParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.problem {
            IdProblem::WrongPrefix => "wrong prefix",
            IdProblem::WrongLength => "needs 32 hex digits after the prefix",
            IdProblem::NotHex => "digits must be lowercase hex",
        };
        write!(
            f,
            "expected a {} ID ({}<32 hex digits>): {what}",
            self.expected.noun(),
            self.expected.prefix()
        )
    }
}

impl std::error::Error for IdParseError {}

fn encode_id(kind: IdKind, value: u128) -> String {
    format!("{}{value:032x}", kind.prefix())
}

fn parse_id(kind: IdKind, text: &str) -> Result<u128, IdParseError> {
    let fail = |problem| IdParseError {
        expected: kind,
        problem,
        input: text.to_owned(),
    };
    let digits = text
        .strip_prefix(kind.prefix())
        .ok_or_else(|| fail(IdProblem::WrongPrefix))?;
    if digits.len() != 32 {
        return Err(fail(IdProblem::WrongLength));
    }
    if !digits
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(fail(IdProblem::NotHex));
    }
    u128::from_str_radix(digits, 16).map_err(|_| fail(IdProblem::NotHex))
}

macro_rules! wire_id {
    ($name:ident, $domain:ident, $kind:expr, $pattern:literal, $description:literal) => {
        /// Wire form of the domain ID: a prefix and 32 lowercase hex digits.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub struct $name(pub $domain);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&encode_id($kind, (self.0).0))
            }
        }

        impl FromStr for $name {
            type Err = IdParseError;
            fn from_str(text: &str) -> Result<Self, IdParseError> {
                parse_id($kind, text).map(|v| Self($domain(v)))
            }
        }

        impl From<$domain> for $name {
            fn from(id: $domain) -> Self {
                Self(id)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = <Cow<'de, str>>::deserialize(deserializer)?;
                text.parse().map_err(de::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                Cow::Borrowed(stringify!($name))
            }
            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({ "type": "string", "pattern": $pattern, "description": $description })
            }
        }
    };
}

wire_id!(
    RepositoryIdStr,
    RepositoryId,
    IdKind::Repository,
    "^repo_[0-9a-f]{32}$",
    "A repository's ID, from workspace.open."
);
wire_id!(
    WorkspaceIdStr,
    WorkspaceId,
    IdKind::Workspace,
    "^ws_[0-9a-f]{32}$",
    "A workspace's ID, from workspace.open."
);
wire_id!(
    AttachmentIdStr,
    AttachmentId,
    IdKind::Attachment,
    "^att_[0-9a-f]{32}$",
    "An attachment's ID, from workspace.open; workspace.release ends it."
);
// `semantic.definition` names the project its answer was interpreted in.
wire_id!(
    ContextIdStr,
    ProjectContextId,
    IdKind::Context,
    "^ctx_[0-9a-f]{32}$",
    "A project context's ID: the project an answer was interpreted in."
);

// `semantic.prepare_rename` returns the plan `edit.apply` takes.
wire_id!(
    EditPlanIdStr,
    EditPlanId,
    IdKind::Plan,
    "^plan_[0-9a-f]{32}$",
    "An edit plan's ID, from semantic.prepare_rename; edit.apply takes it."
);

/// A 64-bit revision sequence, a decimal string on the wire so no client loses precision.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct WireRevision(pub u64);

impl Serialize for WireRevision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for WireRevision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = <Cow<'de, str>>::deserialize(deserializer)?;
        // `u64::from_str` accepts a leading plus sign; the wire form is digits only.
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(de::Error::custom("revision must be a decimal string"));
        }
        text.parse()
            .map(WireRevision)
            .map_err(|_| de::Error::custom("revision does not fit in 64 bits"))
    }
}

impl JsonSchema for WireRevision {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("WireRevision")
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9]{1,20}$",
            "description": "A revision's sequence number, as a decimal string; a later revision of a workspace has a greater one."
        })
    }
}

/// One published revision of a workspace's index.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WireWorkspaceRevision {
    /// The workspace the revision belongs to.
    pub workspace_id: WorkspaceIdStr,
    /// Its sequence number; a later revision has a greater one.
    pub sequence: WireRevision,
}

impl From<WorkspaceRevision> for WireWorkspaceRevision {
    fn from(r: WorkspaceRevision) -> Self {
        Self {
            workspace_id: r.workspace_id.into(),
            sequence: WireRevision(r.sequence),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_round_trips_through_its_string_form() {
        let id = WorkspaceIdStr(WorkspaceId(0xabcdef));
        let text = id.to_string();
        assert_eq!(text, "ws_00000000000000000000000000abcdef");
        assert_eq!(text.parse::<WorkspaceIdStr>().unwrap(), id);
        let max = RepositoryIdStr(RepositoryId(u128::MAX));
        assert_eq!(max.to_string(), format!("repo_{}", "f".repeat(32)));
        assert_eq!(max.to_string().parse::<RepositoryIdStr>().unwrap(), max);
    }

    #[test]
    fn parsing_names_the_expected_kind_and_problem() {
        let err = "att_00000000000000000000000000000001"
            .parse::<WorkspaceIdStr>()
            .unwrap_err();
        assert_eq!(err.expected, IdKind::Workspace);
        assert_eq!(err.problem, IdProblem::WrongPrefix);
        assert!(err.to_string().contains("workspace"));

        let short = "ctx_abc".parse::<ContextIdStr>().unwrap_err();
        assert_eq!(
            (short.expected, short.problem),
            (IdKind::Context, IdProblem::WrongLength)
        );

        let upper = format!("att_{}", "A".repeat(32))
            .parse::<AttachmentIdStr>()
            .unwrap_err();
        assert_eq!(upper.problem, IdProblem::NotHex);
        let non_hex = format!("repo_{}", "g".repeat(32))
            .parse::<RepositoryIdStr>()
            .unwrap_err();
        assert_eq!(non_hex.problem, IdProblem::NotHex);
        // A sign character must not slip through radix parsing.
        let signed = format!("ws_+{}", "1".repeat(31))
            .parse::<WorkspaceIdStr>()
            .unwrap_err();
        assert_eq!(signed.problem, IdProblem::NotHex);
    }

    #[test]
    fn revision_sequence_round_trips_u64_max_as_a_string() {
        let json = serde_json::to_value(WireRevision(u64::MAX)).unwrap();
        assert_eq!(json, serde_json::json!("18446744073709551615"));
        let back: WireRevision = serde_json::from_value(json).unwrap();
        assert_eq!(back.0, u64::MAX);
        assert!(serde_json::from_value::<WireRevision>(serde_json::json!(5)).is_err());
        assert!(serde_json::from_value::<WireRevision>(serde_json::json!("+5")).is_err());
        assert!(
            serde_json::from_value::<WireRevision>(serde_json::json!("18446744073709551616"))
                .is_err()
        );
    }
}
