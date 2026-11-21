//! typescript-language-server, described for the shared language-server worker.
//!
//! One process per view rooted at the view's own checkout, using the workspace's own TypeScript.
//! Gate C in ADR 0003 found that a process rooted at a base checkout answers wrongly for files a
//! view adds or deletes. Workspaces on TypeScript 7 or later get `tsc --lsp` instead; that server
//! negotiates UTF-8 and is described separately when it lands.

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
            // 0.53 to 0.64 GiB on the coordinator after answering, across the server and one
            // tsserver with these options (gate C); the rest is headroom.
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
        // are only ever "last published". Gate C found that the server's
        // `typescript.tsserverRequest` passthrough to tsserver's synchronous diagnostics
        // commands answers for the revision just sent; using it is a follow-up in plan.md.
        Diagnostics::PushUnversioned {
            settle: Duration::from_secs(2),
        }
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::EmptyDocument
    }

    fn accepts_base_checkout(&self) -> bool {
        // tsserver resolves imports from the disk. In gate C, documents absent from the base
        // stayed in inferred projects when their directory was new or nothing imported them,
        // and a deleted file shown empty gave its importers the wrong errors.
        false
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
        assert!(!TypeScriptLanguageServer.accepts_base_checkout());
        let id = |p: &str| TypeScriptLanguageServer.language_id(&WorkspacePath::new(p).unwrap());
        assert_eq!(id("src/App.TSX"), Some("typescriptreact".into()));
        assert_eq!(id("src/host.ts"), Some("typescript".into()));
        assert_eq!(id("scripts/run.mjs"), Some("javascript".into()));
        assert_eq!(id("tsconfig.json"), None);
        assert_eq!(id("README.md"), None);
        assert_eq!(id("Makefile"), None);
    }
}
