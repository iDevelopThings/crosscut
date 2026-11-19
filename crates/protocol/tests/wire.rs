//! Fixture and dispatch tests. Set `CROSSCUT_BLESS=1` to rewrite fixtures after an intended change.

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::host::ProbeError;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::project::ProjectCandidate;
use crosscut_contracts::scope::*;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::workspace::*;
use crosscut_protocol::*;
use schemars::schema_for;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(format!("{name}.json"))
}

/// The Rust value must serialize to the fixture, and the fixture must deserialize back to it.
fn check<T: Serialize + DeserializeOwned + PartialEq + Debug>(name: &str, value: &T) {
    let actual = serde_json::to_value(value).unwrap();
    let path = fixture_path(name);
    if std::env::var_os("CROSSCUT_BLESS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = serde_json::to_string_pretty(&actual).unwrap() + "\n";
        std::fs::write(&path, text).unwrap();
    }
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing fixture {}: {e}", path.display()));
    let expected: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        actual, expected,
        "serialized value differs from fixture {name}"
    );
    let back: T = serde_json::from_value(expected).unwrap();
    assert_eq!(
        &back, value,
        "fixture {name} does not deserialize to the value"
    );
}

const REPO: u128 = 0x1111;
const WS: u128 = 0x2222;
const ATT: u128 = 0x3333;

fn description() -> WorkspaceDescription {
    WorkspaceDescription {
        repository: RepositoryId(REPO),
        repository_kind: RepositoryKind::Git,
        workspace: WorkspaceId(WS),
        checkout_kind: CheckoutKind::LinkedWorktree,
        root: PathBuf::from(r"F:\work\toy-feature"),
        nested: vec![NestedCheckout {
            relative_root: WorkspacePath::new("vendor/lib").unwrap(),
            kind: NestedKind::Submodule,
        }],
    }
}

fn opened() -> OpenedWorkspace {
    OpenedWorkspace {
        description: description(),
        attachment: AttachmentId(ATT),
    }
}

fn status() -> WorkspaceStatus {
    let mut caps = CapabilitySet::all_unavailable("toy backend not installed");
    caps.set(Operation::SearchSymbols, Availability::Available);
    caps.set(Operation::FileOutline, Availability::Available);
    WorkspaceStatus {
        description: description(),
        attachments: 2,
        languages: vec![LanguageStatus {
            id: LanguageId("toy".into()),
            display_name: "Toy".into(),
            capabilities: caps,
        }],
    }
}

#[test]
fn preamble_fixture() {
    let preamble = Preamble {
        crosscut: PROTOCOL_VERSION,
        mode: Mode::Mcp,
        client: "toy-client/1.0".into(),
    };
    check("preamble", &preamble);
    let direct = serde_json::to_value(Mode::Direct).unwrap();
    assert_eq!(direct, json!("direct"));
}

#[test]
fn lifecycle_request_fixtures() {
    check(
        "workspace_open.request",
        &OpenRequest {
            root: r"F:\work\toy-feature".into(),
        },
    );
    check(
        "workspace_status.request",
        &StatusRequest {
            workspace_id: WorkspaceId(WS).into(),
        },
    );
    check(
        "workspace_release.request",
        &ReleaseRequest {
            workspace_id: WorkspaceId(WS).into(),
            attachment_id: AttachmentId(ATT).into(),
        },
    );
}

#[test]
fn lifecycle_response_fixtures_map_from_domain_values() {
    check("workspace_open.response", &OpenResponse::from(&opened()));
    check(
        "workspace_status.response",
        &StatusResponse::from(&status()),
    );
    check(
        "workspace_release.response",
        &ReleaseResponse { released: true },
    );
}

#[test]
fn status_lists_every_operation_with_reasons_only_when_unavailable() {
    let response = StatusResponse::from(&status());
    let caps = &response.languages[0].capabilities;
    assert_eq!(caps.len(), Operation::ALL.len());
    for cap in caps {
        assert_eq!(cap.available, cap.reason.is_none());
    }
}

fn error_cases() -> Vec<(&'static str, DomainError)> {
    let ws = |n| WorkspaceId(n);
    vec![
        ("unknown_workspace", DomainError::UnknownWorkspace(ws(WS))),
        (
            "workspace_replaced",
            DomainError::WorkspaceReplaced {
                requested: ws(WS),
                current: Some(ws(0x4444)),
            },
        ),
        ("workspace_gone", DomainError::WorkspaceGone(ws(WS))),
        (
            "revision_expired",
            DomainError::RevisionExpired {
                requested: WorkspaceRevision {
                    workspace_id: ws(WS),
                    sequence: 7,
                },
                current: WorkspaceRevision {
                    workspace_id: ws(WS),
                    sequence: u64::MAX,
                },
            },
        ),
        (
            "wrong_scope",
            DomainError::WrongScope {
                expected: ws(WS),
                actual: ws(0x4444),
            },
        ),
        (
            "unavailable",
            DomainError::Unavailable {
                operation: Operation::References,
                reason: "toy backend not installed".into(),
            },
        ),
        (
            "ambiguous",
            DomainError::Ambiguous {
                alternatives: vec![
                    ProjectCandidate {
                        key: "app".into(),
                        kind_label: "toy project".into(),
                        display_name: "App".into(),
                        anchor: Some(WorkspacePath::new("app/toy.proj").unwrap()),
                    },
                    ProjectCandidate {
                        key: "lib".into(),
                        kind_label: "toy project".into(),
                        display_name: "Lib".into(),
                        anchor: None,
                    },
                ],
            },
        ),
        (
            "invalid_root",
            DomainError::InvalidRoot(ProbeError::NoCheckout {
                worktrees: vec![PathBuf::from(r"F:\work\toy-main")],
            }),
        ),
        (
            "invalid_argument",
            DomainError::InvalidArgument("limit must be positive".into()),
        ),
        ("cancelled", DomainError::Cancelled),
        ("deadline_exceeded", DomainError::DeadlineExceeded),
        ("busy", DomainError::Busy),
        ("store", DomainError::Store("database is locked".into())),
        (
            "internal",
            DomainError::Internal("invariant violated".into()),
        ),
    ]
}

#[test]
fn every_error_code_has_a_fixture() {
    for (name, domain) in &error_cases() {
        let wire = WireError::from(domain);
        assert_eq!(
            serde_json::to_value(wire.code).unwrap(),
            json!(name),
            "code string for {name}"
        );
        check(&format!("error_{name}"), &wire);
    }
    check(
        "error_unknown_method",
        &WireError::unknown_method("workspace.nope"),
    );
}

#[test]
fn invalid_root_carries_each_sub_reason() {
    let reasons = [
        (ProbeError::NotAbsolute, "not_absolute"),
        (ProbeError::NotFound, "not_found"),
        (ProbeError::NotADirectory, "not_a_directory"),
        (ProbeError::NoCheckout { worktrees: vec![] }, "no_checkout"),
        (ProbeError::Io("denied".into()), "io"),
        (ProbeError::Git("bad".into()), "git"),
    ];
    for (probe, reason) in reasons {
        let wire = WireError::from(DomainError::InvalidRoot(probe));
        assert_eq!(wire.code, ErrorCode::InvalidRoot);
        assert_eq!(wire.data.unwrap()["reason"], json!(reason));
    }
}

#[test]
fn replaced_without_a_current_workspace_omits_it() {
    let wire = WireError::from(DomainError::WorkspaceReplaced {
        requested: WorkspaceId(WS),
        current: None,
    });
    assert!(wire.data.unwrap().get("current_workspace_id").is_none());
}

#[test]
fn schemas_generate_for_every_wire_type() {
    let schemas = [
        serde_json::to_value(schema_for!(Preamble)).unwrap(),
        serde_json::to_value(schema_for!(OpenRequest)).unwrap(),
        serde_json::to_value(schema_for!(OpenResponse)).unwrap(),
        serde_json::to_value(schema_for!(StatusRequest)).unwrap(),
        serde_json::to_value(schema_for!(StatusResponse)).unwrap(),
        serde_json::to_value(schema_for!(ReleaseRequest)).unwrap(),
        serde_json::to_value(schema_for!(ReleaseResponse)).unwrap(),
        serde_json::to_value(schema_for!(WireError)).unwrap(),
    ];
    let open = &schemas[2];
    let text = open.to_string();
    assert!(
        text.contains("^ws_[0-9a-f]{32}$"),
        "id pattern missing: {text}"
    );
    assert!(text.contains("attachment_id"));
}

// --- dispatch against a fake lifecycle ---

struct Fake {
    calls: Mutex<Vec<(ConnectionId, String)>>,
}

impl WorkspaceLifecycle for Fake {
    fn open(&self, connection: ConnectionId, path: &Path) -> Result<OpenedWorkspace, DomainError> {
        self.calls
            .lock()
            .unwrap()
            .push((connection, path.to_string_lossy().into_owned()));
        if !path.is_absolute() {
            return Err(DomainError::InvalidRoot(ProbeError::NotAbsolute));
        }
        Ok(opened())
    }

    fn status(&self, workspace: WorkspaceId) -> Result<WorkspaceStatus, DomainError> {
        if workspace == WorkspaceId(WS) {
            Ok(status())
        } else {
            Err(DomainError::UnknownWorkspace(workspace))
        }
    }

    fn release(
        &self,
        workspace: WorkspaceId,
        attachment: AttachmentId,
    ) -> Result<bool, DomainError> {
        self.status(workspace)?;
        Ok(attachment == AttachmentId(ATT))
    }

    fn disconnect(&self, _: ConnectionId) -> u32 {
        0
    }

    fn resolve(&self, workspace: WorkspaceId) -> Result<WorkspaceDescription, DomainError> {
        self.status(workspace).map(|s| s.description)
    }
}

fn fake() -> Fake {
    Fake {
        calls: Mutex::new(Vec::new()),
    }
}

#[cfg(windows)]
const ABSOLUTE: &str = r"F:\work\toy-feature";
#[cfg(not(windows))]
const ABSOLUTE: &str = "/work/toy-feature";

#[test]
fn dispatch_runs_open_status_release_end_to_end() {
    let lifecycle = fake();
    let conn = ConnectionId(9);

    let opened_json = dispatch(&lifecycle, conn, METHOD_OPEN, json!({ "root": ABSOLUTE })).unwrap();
    let opened: OpenResponse = serde_json::from_value(opened_json).unwrap();
    assert_eq!(opened.description.workspace_id, WorkspaceId(WS).into());
    assert_eq!(
        lifecycle.calls.lock().unwrap()[0],
        (conn, ABSOLUTE.to_owned())
    );

    let status_json = dispatch(
        &lifecycle,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": opened.description.workspace_id }),
    )
    .unwrap();
    let status: StatusResponse = serde_json::from_value(status_json).unwrap();
    assert_eq!(status.attachments, 2);
    assert_eq!(status.languages[0].id, "toy");

    let release = |attachment: &AttachmentIdStr| {
        dispatch(
            &lifecycle,
            conn,
            METHOD_RELEASE,
            json!({ "workspace_id": opened.description.workspace_id, "attachment_id": attachment }),
        )
        .unwrap()
    };
    assert_eq!(release(&opened.attachment_id), json!({ "released": true }));
    assert_eq!(
        release(&AttachmentId(0x9999).into()),
        json!({ "released": false })
    );
}

#[test]
fn dispatch_maps_domain_failures_to_wire_errors() {
    let lifecycle = fake();
    let conn = ConnectionId(1);

    let unknown = dispatch(
        &lifecycle,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": WorkspaceIdStr(WorkspaceId(0xdead)) }),
    )
    .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::UnknownWorkspace);

    let relative =
        dispatch(&lifecycle, conn, METHOD_OPEN, json!({ "root": "rel/path" })).unwrap_err();
    assert_eq!(relative.code, ErrorCode::InvalidRoot);
    assert_eq!(relative.data.unwrap()["reason"], json!("not_absolute"));
}

#[test]
fn dispatch_rejects_unknown_methods_and_malformed_params() {
    let lifecycle = fake();
    let conn = ConnectionId(1);

    let unknown = dispatch(&lifecycle, conn, "workspace.nope", Value::Null).unwrap_err();
    assert_eq!(unknown.code, ErrorCode::UnknownMethod);

    let wrong_kind = dispatch(
        &lifecycle,
        conn,
        METHOD_STATUS,
        json!({ "workspace_id": AttachmentIdStr(AttachmentId(WS)) }),
    )
    .unwrap_err();
    assert_eq!(wrong_kind.code, ErrorCode::InvalidArgument);
    assert!(
        wrong_kind.message.contains("workspace ID"),
        "{}",
        wrong_kind.message
    );

    let missing = dispatch(&lifecycle, conn, METHOD_OPEN, json!({})).unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidArgument);
    let null = dispatch(&lifecycle, conn, METHOD_RELEASE, Value::Null).unwrap_err();
    assert_eq!(null.code, ErrorCode::InvalidArgument);
    assert!(lifecycle.calls.lock().unwrap().is_empty());
}
