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
    Arg, ArgPart, DeletedFile, Diagnostics, Extensions, Launch, Listen, LspServer, Notification,
    Program, ReadyWhen, Sessions, ViewContext,
};
use serde_json::{Value, json};

pub struct Gopls;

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

    fn initialization_options(&self, _: &ViewContext<'_>) -> Value {
        json!({})
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    fn configuration(&self, _: &ViewContext<'_>, section: &str) -> Option<Value> {
        // Diagnostics follow a save, which the worker sends only when they are asked for, so
        // edits are not analysed in the background. The initial workspace load still is.
        (section == "gopls").then(|| json!({ "diagnosticsTrigger": "Save" }))
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::ProgressEnds("Setting up workspace".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        // Pull diagnostics are opt-in and described by gopls as not yet robust.
        Diagnostics::PushAfterSave
    }

    fn deleted_file(&self) -> DeletedFile {
        // An empty Go file is a syntax error; the package clause alone contributes nothing.
        DeletedFile::KeepLinesMatching(r"^\s*package\s".into())
    }

    fn accepts_base_checkout(&self) -> bool {
        // gopls adds an opened file absent from disk to its package, but only while no
        // `didSave` names it: a save tells gopls the text is on disk, and the file then leaves
        // every package (gate B, ADR 0003 §2). `Diagnostics::PushAfterSave` below sends that
        // save, so a base-checkout view is correct only until diagnostics are asked for.
        true
    }

    fn extensions(&self) -> Extensions {
        Extensions::default()
    }

    fn language_id(&self, path: &WorkspacePath) -> Option<String> {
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
        let id = |p: &str| Gopls.language_id(&WorkspacePath::new(p).unwrap());
        assert_eq!(id("internal/app/batch.go"), Some("go".into()));
        assert_eq!(id("go.mod"), None);
        assert_eq!(id("README.md"), None);
    }
}
