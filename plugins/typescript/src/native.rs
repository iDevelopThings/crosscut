//! `tsc --lsp`, the language server of TypeScript 7's native compiler, described for the
//! shared language-server worker (ADR 0003 §2).
//!
//! One process per view on the view's own checkout, started from the compiler the checkout
//! installs. Against TypeScript 7.0.2 the server negotiates UTF-8 positions, answers
//! `textDocument/diagnostic` for the text it was last sent, watches files only through the
//! client's registrations when the client offers them, and loads a project on the first request
//! that needs it, so it is ready once initialized.

use std::path::PathBuf;
use std::time::Duration;

use crosscut_contracts::evidence::CoverageGap;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, DeletedFile, Diagnostics, Extensions, Launch, LspServer, MovedFile, Notification,
    OpenEvery, Program, ReadyWhen, Sessions, ViewContext,
};
use serde_json::{Value, json};

use crate::server::{
    inferred_files, language_id, missing_packages, new_name_problem, opened_bytes,
};

/// TypeScript 7.0.2 on the coordinator, after answering: 88 MiB of private commit for the
/// fixture's 67 files (the standard library included), 125 MiB for 172 with `@types/node`.
/// The rest is headroom; a real project is unmeasured.
const EXPECTED_BYTES: u64 = 256 << 20;

pub struct NativeTypeScriptServer {
    /// The native compiler, beneath the view's root.
    pub program: PathBuf,
    /// The checkout has no `tsconfig.json` or `jsconfig.json`, so its files are opened
    /// ([`crate::server::INFERRED_FILES`]): how many, as discovery last counted them.
    pub inferred: Option<u64>,
}

impl LspServer for NativeTypeScriptServer {
    fn language(&self) -> LanguageId {
        LanguageId("typescript".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: Program::InServerRoot(self.program.clone()),
            args: vec![Arg::text("--lsp"), Arg::text("--stdio")],
            environment: Vec::new(),
            expected_bytes: EXPECTED_BYTES + opened_bytes(self.inferred),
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
        PositionEncoding::Utf8
    }

    fn initialization_options(&self, _: &ViewContext<'_>) -> Value {
        json!({})
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    /// It asks for `js/ts`, `typescript`, `javascript` and `editor`, and keeps its defaults
    /// for each `null`.
    fn configuration(&self, _: &ViewContext<'_>, _: &str) -> Option<Value> {
        None
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::Initialized
    }

    fn diagnostics(&self) -> Diagnostics {
        Diagnostics::Pull
    }

    fn open_every(&self) -> Option<OpenEvery> {
        self.inferred.map(|_| inferred_files())
    }

    /// The server renames to any text, so this checks it as for typescript-language-server.
    /// At an import path its answer names the module file's move itself.
    fn check_new_name(&self, name: &str, moves: Option<&MovedFile>) -> Result<(), String> {
        new_name_problem(name, moves.is_some()).map_or(Ok(()), Err)
    }

    fn missing_from_checkout(&self, view: &ViewContext<'_>) -> Vec<CoverageGap> {
        missing_packages(view)
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::EmptyDocument
    }

    /// Unmeasured: a base checkout waits for its gate (ADR 0003 §2), so every view reads its
    /// own.
    fn accepts_base_checkout(&self) -> bool {
        false
    }

    fn extensions(&self) -> Extensions {
        Extensions::default()
    }

    fn language_id(
        &self,
        _: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        language_id(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_native_typescript_description_is_consistent() {
        let server = NativeTypeScriptServer {
            program: PathBuf::from("node_modules/@typescript/typescript-win32-x64/lib/tsc.exe"),
            inferred: Some(3),
        };
        assert_eq!(crosscut_lsp::validate(&server), Ok(()));
        assert!(!server.accepts_base_checkout());
        assert_eq!(
            server.check_new_name("not a name", None),
            Err("\"not a name\" is not a JavaScript identifier".into())
        );
        let absolute = NativeTypeScriptServer {
            program: std::env::current_dir().unwrap().join("tsc"),
            inferred: None,
        };
        assert!(crosscut_lsp::validate(&absolute).is_err());
    }
}
