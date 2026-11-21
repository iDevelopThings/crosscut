//! typescript-language-server, described for the shared language-server worker.
//!
//! One process per view, using the workspace's own TypeScript. Workspaces on TypeScript 7 or
//! later get `tsc --lsp` instead once gate C in ADR 0003 has run; that server negotiates UTF-8
//! and is described separately when it lands.

use std::time::Duration;

use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, DeletedFile, Diagnostics, Extensions, Launch, LspServer, Notification, Program, ReadyWhen,
    Sessions, ViewContext,
};
use serde_json::{Value, json};

pub struct TypeScriptLanguageServer;

impl LspServer for TypeScriptLanguageServer {
    fn language(&self) -> LanguageId {
        LanguageId("typescript".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: Program::OnPath("typescript-language-server".into()),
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

    fn configuration(&self, _: &ViewContext<'_>, _: &str) -> Option<Value> {
        None
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::ProgressEnds("Initializing JS/TS language features".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        // typescript-language-server 4.4.0 publishes without a version, only when a file's
        // diagnostics change, and answers no pull request. Each publication merges per-kind
        // lists (syntactic, semantic, suggestion) that a change does not clear, so results
        // are only ever "last published". Gate C decides whether its tsserver passthrough
        // command gives exact results instead.
        Diagnostics::PushUnversioned {
            settle: Duration::from_secs(2),
        }
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::EmptyDocument
    }

    fn accepts_base_checkout(&self) -> bool {
        true
    }

    fn extensions(&self) -> Extensions {
        Extensions::default()
    }

    fn language_id(&self, path: &WorkspacePath) -> Option<String> {
        let key = path.comparison_key();
        let extension = key.rsplit_once('.').map(|(_, e)| e)?;
        let id = match extension {
            "ts" | "mts" | "cts" => "typescript",
            "tsx" => "typescriptreact",
            "js" | "mjs" | "cjs" => "javascript",
            "jsx" => "javascriptreact",
            // tsconfig, package.json and JSON modules are semantic inputs, read from disk.
            _ => return None,
        };
        Some(id.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typescript_language_server_description_is_consistent() {
        assert_eq!(crosscut_lsp::validate(&TypeScriptLanguageServer), Ok(()));
        let id = |p: &str| TypeScriptLanguageServer.language_id(&WorkspacePath::new(p).unwrap());
        assert_eq!(id("src/App.TSX"), Some("typescriptreact".into()));
        assert_eq!(id("src/host.ts"), Some("typescript".into()));
        assert_eq!(id("scripts/run.mjs"), Some("javascript".into()));
        assert_eq!(id("tsconfig.json"), None);
        assert_eq!(id("README.md"), None);
        assert_eq!(id("Makefile"), None);
    }
}
