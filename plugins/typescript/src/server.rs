//! typescript-language-server, described for the shared language-server worker.
//!
//! One process per view, using the workspace's own TypeScript. Workspaces on TypeScript 7 or
//! later get `tsc --lsp` instead once gate C in ADR 0003 has run; that server negotiates UTF-8
//! and is described separately when it lands.

use std::path::PathBuf;
use std::time::Duration;

use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, DeletedFile, Diagnostics, Launch, LspServer, Notification, ReadyWhen, Sessions,
    ViewContext,
};
use serde_json::{Value, json};

pub struct TypeScriptLanguageServer;

impl LspServer for TypeScriptLanguageServer {
    fn language(&self) -> LanguageId {
        LanguageId("typescript".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: PathBuf::from("typescript-language-server"),
            args: vec![Arg::text("--stdio")],
            environment: Vec::new(),
            // About 0.7 GiB on the coordinator, flat with use, across five processes.
            expected_bytes: 768 << 20,
            threads: None,
        }
    }

    fn sessions(&self) -> Sessions {
        Sessions::ProcessPerView
    }

    fn policy(&self) -> WorkerPolicy {
        WorkerPolicy {
            max_views: 1,
            max_concurrent_requests: 2,
            idle_stop: Some(Duration::from_secs(10 * 60)),
        }
    }

    fn position_encoding(&self) -> PositionEncoding {
        PositionEncoding::Utf16
    }

    fn initialization_options(&self, _: &ViewContext<'_>) -> Value {
        json!({
            // No type acquisition from the network, and no second syntax-only process.
            "disableAutomaticTypingAcquisition": true,
            "tsserver": { "useSyntaxServer": "never" }
        })
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    fn configuration(&self, _: &str) -> Option<Value> {
        None
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::ProgressEnds("Initializing JS/TS language features".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        Diagnostics::Push
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::EmptyDocument
    }

    fn language_id(&self, path: &WorkspacePath) -> String {
        let key = path.comparison_key();
        let id = if key.ends_with(".tsx") {
            "typescriptreact"
        } else if key.ends_with(".jsx") {
            "javascriptreact"
        } else if key.ends_with(".js") || key.ends_with(".mjs") || key.ends_with(".cjs") {
            "javascript"
        } else {
            "typescript"
        };
        id.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typescript_language_server_description_is_consistent() {
        assert_eq!(crosscut_lsp::validate(&TypeScriptLanguageServer), Ok(()));
        let id = |p: &str| TypeScriptLanguageServer.language_id(&WorkspacePath::new(p).unwrap());
        assert_eq!(id("src/App.TSX"), "typescriptreact");
        assert_eq!(id("src/host.ts"), "typescript");
        assert_eq!(id("scripts/run.mjs"), "javascript");
    }
}
