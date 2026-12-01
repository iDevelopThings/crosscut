//! gopls, described for the shared language-server worker.
//!
//! One Crosscut-started `gopls serve` daemon per machine on a loopback port it reserves, with
//! one session per view. gopls keys its packages by file identity and content and keeps a
//! shared on-disk cache, so sessions on the same base checkout share what their unchanged
//! packages cost. `-remote=auto` is not used: on Windows it takes a fixed port with no
//! ownership check. Gate B in ADR 0003 measures what a session costs.

use std::time::Duration;

use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, ArgPart, ByteOrderMark, DeletedFile, Diagnostics, Extensions, Launch, Listen, LspServer,
    Notification, Program, ReadyWhen, Request, Sessions, ViewContext, file_uri,
};
use serde_json::{Value, json};

pub struct Gopls;

/// Diagnostics only when asked: on a save, which the worker never sends, or by
/// `gopls.diagnose_files`, so edits are not analysed in the background. The initial
/// workspace load still is.
fn settings() -> Value {
    json!({ "diagnosticsTrigger": "Save" })
}

impl LspServer for Gopls {
    fn language(&self) -> LanguageId {
        LanguageId("go".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: Program::OnPath("gopls".into()),
            args: vec![
                Arg::text("serve"),
                Arg(vec![
                    ArgPart::Text("-listen=127.0.0.1:".into()),
                    ArgPart::Port,
                ]),
                // Stay up between sessions; the service decides when the daemon stops.
                Arg::text("-listen.timeout=0"),
            ],
            // Thread caps (`GOMAXPROCS`) and `GOMEMLIMIT` are the project's, set in its
            // `crosscut.toml` server environment (ADR 0004 §2).
            environment: Vec::new(),
            // The daemon alone commits about 300 MiB before any session; a standalone gopls on
            // Tracker commits about 1 GiB once loaded (gate B, ADR 0003 §5). The view claims
            // cover loading.
            expected_bytes: 64 << 20,
            threads: None,
        }
    }

    fn sessions(&self) -> Sessions {
        Sessions::ListeningDaemon(Listen::LoopbackTcp)
    }

    fn policy(&self) -> WorkerPolicy {
        WorkerPolicy {
            max_views: 16,
            max_concurrent_requests: 4,
            idle_stop: Some(Duration::from_secs(15 * 60)),
        }
    }

    fn position_encoding(&self) -> PositionEncoding {
        // gopls negotiates nothing else.
        PositionEncoding::Utf16
    }

    fn byte_order_mark(&self) -> ByteOrderMark {
        // gopls maps positions over a file's bytes as it reads them, mark included.
        ByteOrderMark::Counted
    }

    fn initialization_options(&self, _: &ViewContext<'_>) -> Value {
        // gopls reads its options here before it first asks for its configuration.
        settings()
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    fn configuration(&self, _: &ViewContext<'_>, section: &str) -> Option<Value> {
        (section == "gopls").then(settings)
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::ProgressEnds("Setting up workspace".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        // Pull diagnostics are opt-in and described by gopls as not yet robust.
        // `gopls.diagnose_files` diagnoses the file's snapshot and publishes what changed
        // before it answers (`server/command.go` and `server/diagnostics.go` in v0.24.0), and
        // it sends no save, which would take an overlay away from `go list` (gate B).
        Diagnostics::PublishedBeforeAnswer
    }

    fn diagnostics_requests(&self, view: &ViewContext<'_>, file: &WorkspacePath) -> Vec<Request> {
        vec![Request {
            method: "workspace/executeCommand".into(),
            params: json!({
                "command": "gopls.diagnose_files",
                "arguments": [{ "Files": [file_uri(&view.paths.server_path(file))] }],
            }),
        }]
    }

    fn deleted_file(&self) -> DeletedFile {
        // An empty Go file is a syntax error; the package clause alone contributes nothing.
        DeletedFile::KeepLinesMatching(r"^\s*package\s".into())
    }

    fn accepts_base_checkout(&self) -> bool {
        // gopls adds an opened file absent from disk to its package while no `didSave` names
        // it, and the worker never sends one (gate B, ADR 0003 §2).
        true
    }

    fn extensions(&self) -> Extensions {
        Extensions::default()
    }

    fn language_id(
        &self,
        _: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        // go.mod, go.sum and go.work are semantic inputs, read from disk.
        path.comparison_key().ends_with(".go").then(|| "go".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gopls_description_is_consistent() {
        assert_eq!(crosscut_lsp::validate(&Gopls), Ok(()));
        let id = |p: &str| {
            Gopls.language_id(
                &crosscut_contracts::settings::SettingValue::empty_table(),
                &WorkspacePath::new(p).unwrap(),
            )
        };
        assert_eq!(id("internal/app/batch.go"), Some("go".into()));
        assert_eq!(id("go.mod"), None);
        assert_eq!(id("README.md"), None);
    }
}
