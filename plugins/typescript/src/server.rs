//! typescript-language-server, described for the shared language-server worker.
//!
//! One process per view rooted at the view's own checkout, using the workspace's own TypeScript.
//! Gate C in ADR 0003 found that a process rooted at a base checkout answers wrongly for files a
//! view adds or deletes. Workspaces on TypeScript 7 or later get `tsc --lsp` instead
//! ([`crate::native`]); what both servers share is here.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, DeletedFile, Diagnostics, Extensions, Launch, LspServer, MovedFile, Notification,
    OpenEvery, Program, ReadyWhen, Request, Sessions, ViewContext,
};
use serde_json::{Value, json};

/// typescript-language-server, running the tsserver of the checkout's `node_modules/typescript`
/// as it finds it, or of `tsserver`: a `typescript` package directory beneath the server's
/// root, which the plugin's `typescript` setting names.
#[derive(Default)]
pub struct TypeScriptLanguageServer {
    pub tsserver: Option<PathBuf>,
    /// The checkout has no `tsconfig.json` or `jsconfig.json`, so its files are opened
    /// ([`INFERRED_FILES`]): how many, as discovery last counted them, for the claim.
    pub inferred: Option<u64>,
}

/// The files a checkout no `tsconfig.json` or `jsconfig.json` describes keeps open. Either
/// server then holds each file in an inferred project of the files it imports, and loads only
/// what it is shown, so a search finds nothing in a file no request opened; the view shows it
/// every TypeScript file, up to this many (ADR 0003 §2). typescript-language-server 4.4.0 with
/// TypeScript 5.9.3 took 0.4 s and 186 MiB for one open file, 2 s for 250, 5 s and 518 MiB for
/// 500, 16 s for 1,000 and 60 s for 2,000 (each open file updates the inferred projects), where
/// a `tsconfig.json` loads the same 500 in 0.7 s and 259 MiB. Past 500 a checkout wants a
/// `tsconfig.json`, and its searches say how many files they left out.
pub(crate) const INFERRED_FILES: usize = 500;

/// Each open file of an inferred view: 0.66 MiB measured, as above.
pub(crate) const INFERRED_FILE_BYTES: u64 = 768 << 10;

/// What a view opening `files` claims on top of its server's own.
pub(crate) fn opened_bytes(files: Option<u64>) -> u64 {
    files.map_or(0, |files| {
        files.min(INFERRED_FILES as u64) * INFERRED_FILE_BYTES
    })
}

/// What an inferred view opens, for either server.
pub(crate) fn inferred_files() -> OpenEvery {
    OpenEvery {
        extensions: crate::EXTENSIONS.iter().map(|&e| e.to_owned()).collect(),
        limit: INFERRED_FILES,
        advice: "add a tsconfig.json, which the server loads whole".into(),
    }
}

/// tsserver's synchronous diagnostics commands, each answering for the last change sent.
/// Suggestions (`suggestionDiagnosticsSync`) are left out, as the compiler leaves them out.
const DIAGNOSTICS_COMMANDS: &[&str] = &["syntacticDiagnosticsSync", "semanticDiagnosticsSync"];

/// The dependency lists of a `package.json` an install must satisfy. Optional dependencies
/// may be absent by design.
const DEPENDENCY_LISTS: &[&str] = &["dependencies", "devDependencies", "peerDependencies"];

/// Missing packages named in a gap before the rest are counted.
const NAMED: usize = 8;

/// A tsserver diagnostic as a `textDocument/publishDiagnostics` item: tsserver's lines and
/// offsets count from 1 in UTF-16 code units, the protocol's from 0.
fn protocol_diagnostic(item: &Value) -> Option<Value> {
    let point = |at: &Value| -> Option<Value> {
        Some(json!({
            "line": at.get("line")?.as_u64()?.checked_sub(1)?,
            "character": at.get("offset")?.as_u64()?.checked_sub(1)?,
        }))
    };
    let severity = match item.get("category").and_then(Value::as_str) {
        Some("warning") => 2,
        Some("message") => 3,
        Some("suggestion") => 4,
        _ => 1,
    };
    Some(json!({
        "range": { "start": point(item.get("start")?)?, "end": point(item.get("end")?)? },
        "severity": severity,
        "code": item.get("code").cloned().unwrap_or(Value::Null),
        "source": item.get("source").cloned().unwrap_or_else(|| json!("ts")),
        "message": item.get("text").cloned().unwrap_or_else(|| json!("")),
    }))
}

/// Why `name` cannot be a new name: an identifier's, or a module file's when `module`.
pub(crate) fn new_name_problem(name: &str, module: bool) -> Option<String> {
    if module {
        return if name.is_empty() || name.contains(['/', '\\']) {
            Some(format!("{name:?} is not a file name for the module"))
        } else {
            None
        };
    }
    let mut chars = name.chars();
    let start = chars
        .next()
        .is_some_and(|c| c == '$' || c == '_' || unicode_ident::is_xid_start(c));
    if start && chars.all(|c| c == '$' || unicode_ident::is_xid_continue(c)) {
        None
    } else {
        Some(format!("{name:?} is not a JavaScript identifier"))
    }
}

/// The file a tsserver `rename` response, or its body, says the rename moves.
fn moved_file(answer: &Value, new_name: &str) -> Option<MovedFile> {
    let info = answer.get("body").unwrap_or(answer).get("info")?;
    if info.get("canRename").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let from = PathBuf::from(info.get("fileToRename")?.as_str()?);
    let mut name = new_name.to_owned();
    if Path::new(new_name).extension().is_none()
        && let Some(extension) = from.extension()
    {
        name = format!("{name}.{}", extension.to_string_lossy());
    }
    let to = from.parent()?.join(name);
    Some(MovedFile { from, to })
}

/// Packages the checkout's `package.json` declares that its `node_modules` lacks: each
/// view reads its own checkout's, and the compiler reports a missing one only as an error in
/// the files that import it.
pub(crate) fn missing_packages(view: &ViewContext<'_>) -> Vec<CoverageGap> {
    let root = view.paths.server_root();
    let Some(manifest) = std::fs::read(root.join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return Vec::new();
    };
    let mut missing: Vec<&str> = DEPENDENCY_LISTS
        .iter()
        .filter_map(|&list| manifest.get(list)?.as_object())
        .flat_map(|list| list.keys())
        .map(String::as_str)
        .filter(|name| !root.join("node_modules").join(name).is_dir())
        .collect();
    missing.sort_unstable();
    missing.dedup();
    if missing.is_empty() {
        return Vec::new();
    }
    let mut named = missing[..missing.len().min(NAMED)].join(", ");
    if missing.len() > NAMED {
        named.push_str(&format!(" and {} more", missing.len() - NAMED));
    }
    vec![CoverageGap {
        reason: GapReason::Other,
        path: WorkspacePath::new("package.json").ok(),
        detail: format!(
            "the checkout's node_modules lacks {named}, so their types resolve nowhere; install the packages in this checkout"
        ),
    }]
}

/// The document kind of a file both servers take as one.
pub(crate) fn language_id(path: &WorkspacePath) -> Option<String> {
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
            expected_bytes: (768 << 20) + opened_bytes(self.inferred),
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

    fn initialization_options(&self, view: &ViewContext<'_>) -> Value {
        // No type acquisition from the network, and no second syntax-only process.
        let mut tsserver = json!({ "useSyntaxServer": "never" });
        if let Some(package) = &self.tsserver {
            let script = view
                .paths
                .server_root()
                .join(package)
                .join("lib")
                .join("tsserver.js");
            tsserver["path"] = Value::String(script.to_string_lossy().into_owned());
        }
        json!({
            "disableAutomaticTypingAcquisition": true,
            "tsserver": tsserver
        })
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    fn configuration(&self, _: &ViewContext<'_>, _: &str) -> Option<Value> {
        None
    }

    /// tsserver reports loading only for a configured project. A checkout with none is
    /// served from inferred projects, which tsserver builds as each document opens, before it
    /// answers the next request.
    fn ready_when(&self) -> ReadyWhen {
        if self.inferred.is_some() {
            ReadyWhen::Initialized
        } else {
            ReadyWhen::ProgressEnds("Initializing JS/TS language features".into())
        }
    }

    fn open_every(&self) -> Option<OpenEvery> {
        self.inferred.map(|_| inferred_files())
    }

    fn diagnostics(&self) -> Diagnostics {
        // typescript-language-server 4.4.0 publishes without a version, only when a file's
        // diagnostics change, and answers no pull request. Its `typescript.tsserverRequest`
        // passthrough to tsserver's synchronous commands answers for the change just sent,
        // for an opened file and one no request opened (gate C).
        Diagnostics::InAnswer
    }

    fn diagnostics_requests(&self, view: &ViewContext<'_>, file: &WorkspacePath) -> Vec<Request> {
        let path = view
            .paths
            .server_path(file)
            .to_string_lossy()
            .replace('\\', "/");
        DIAGNOSTICS_COMMANDS
            .iter()
            .map(|&command| Request {
                method: "workspace/executeCommand".into(),
                params: json!({
                    "command": "typescript.tsserverRequest",
                    "arguments": [command, { "file": path }],
                }),
            })
            .collect()
    }

    /// The passthrough answers with tsserver's response body, or with the whole response.
    fn diagnostics_in_answer(&self, answer: &Value) -> Vec<Value> {
        let items = answer.get("body").unwrap_or(answer);
        items
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(protocol_diagnostic)
            .collect()
    }

    /// tsserver renames a module at its import path by moving the file (`fileToRename`), which
    /// typescript-language-server's answer leaves out: it answers only the import paths'
    /// text. tsserver's own `rename` names it.
    fn file_moved_by_rename_request(
        &self,
        view: &ViewContext<'_>,
        file: &WorkspacePath,
        position: &Value,
    ) -> Option<Request> {
        let path = view
            .paths
            .server_path(file)
            .to_string_lossy()
            .replace('\\', "/");
        // tsserver counts lines and offsets from 1, the protocol from 0.
        let line = position.get("line")?.as_u64()? + 1;
        let offset = position.get("character")?.as_u64()? + 1;
        Some(Request {
            method: "workspace/executeCommand".into(),
            params: json!({
                "command": "typescript.tsserverRequest",
                "arguments": ["rename", { "file": path, "line": line, "offset": offset }],
            }),
        })
    }

    /// typescript-language-server renames to any name, so this checks it: an identifier
    /// (Unicode `XID_Start` or `$` or `_`, then `XID_Continue` or `$`), or, for a rename that
    /// moves a module's file, a file name. Reserved words are left to the compiler.
    fn check_new_name(&self, name: &str, moves: Option<&MovedFile>) -> Result<(), String> {
        new_name_problem(name, moves.is_some()).map_or(Ok(()), Err)
    }

    /// The moved file keeps its extension unless the new name gives one, as editors do.
    fn file_moved_by_rename(&self, answer: &Value, new_name: &str) -> Option<MovedFile> {
        moved_file(answer, new_name)
    }

    fn missing_from_checkout(&self, view: &ViewContext<'_>) -> Vec<CoverageGap> {
        missing_packages(view)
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
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::{PathMap, ViewSpec};
    use crosscut_contracts::settings::SettingValue;

    /// The named package is the tsserver the server runs; without one the server finds the
    /// checkout's own.
    #[test]
    fn the_named_package_is_the_tsserver_the_server_runs() {
        let root = PathBuf::from(r"F:\checkouts\a");
        let spec = ViewSpec {
            repository: RepositoryId(1),
            workspace: WorkspaceId(1),
            root: root.clone(),
            project_id: ProjectContextId(1),
            project: ProjectCandidate {
                source_files: None,
                key: "typescript".into(),
                kind_label: "checkout".into(),
                display_name: "tsconfig.json".into(),
                anchor: Some(WorkspacePath::new("tsconfig.json").unwrap()),
            },
            inputs: InputFingerprint([0; 32]),
            settings: SettingValue::empty_table(),
            base: None,
        };
        let paths = PathMap::new(root.clone());
        let options = |server: TypeScriptLanguageServer| {
            server.initialization_options(&ViewContext {
                spec: &spec,
                paths: &paths,
            })
        };
        assert_eq!(
            options(TypeScriptLanguageServer::default())["tsserver"],
            json!({ "useSyntaxServer": "never" })
        );
        let package = Path::new("vendor")
            .join("ts5")
            .join("node_modules")
            .join("typescript");
        let expected = root.join(&package).join("lib").join("tsserver.js");
        assert_eq!(
            options(TypeScriptLanguageServer {
                tsserver: Some(package),
                inferred: None,
            })["tsserver"]["path"],
            json!(expected.to_string_lossy())
        );
    }

    #[test]
    fn a_new_name_is_an_identifier_or_for_a_moved_module_a_file_name() {
        for name in ["sum", "_x", "$el", "été", "名前", "a1$_", "x\u{200c}y"] {
            assert_eq!(new_name_problem(name, false), None, "{name}");
        }
        for name in ["", "not a name", "1st", "a-b", "a.b", "\u{200c}y"] {
            assert!(new_name_problem(name, false).is_some(), "{name:?}");
        }
        for name in ["calc", "calc.mts", "my-module"] {
            assert_eq!(new_name_problem(name, true), None, "{name}");
        }
        for name in ["", "../calc", "lib/calc", "lib\\calc"] {
            assert!(new_name_problem(name, true).is_some(), "{name:?}");
        }
    }

    #[test]
    fn a_tsserver_rename_of_a_module_moves_its_file_keeping_the_extension() {
        let module = json!({"body": {"info": {
            "canRename": true,
            "fileToRename": "C:/repo/src/math.ts",
            "triggerSpan": {"start": 1, "length": 4},
        }, "locs": []}});
        let moved = |answer: &Value, name: &str| moved_file(answer, name).map(|m| (m.from, m.to));
        assert_eq!(
            moved(&module, "calc"),
            Some((
                PathBuf::from("C:/repo/src/math.ts"),
                PathBuf::from("C:/repo/src/calc.ts")
            ))
        );
        assert_eq!(
            moved(&module, "calc.mts").map(|(_, to)| to),
            Some(PathBuf::from("C:/repo/src/calc.mts"))
        );
        // A symbol's rename moves nothing, and a refused one is not a move.
        let symbol = json!({"info": {"canRename": true, "kind": "function"}});
        assert_eq!(moved(&symbol, "sum"), None);
        let refused = json!({"info": {"canRename": false, "fileToRename": "C:/repo/a.ts"}});
        assert_eq!(moved(&refused, "b"), None);
    }

    #[test]
    fn the_typescript_language_server_description_is_consistent() {
        assert_eq!(
            crosscut_lsp::validate(&TypeScriptLanguageServer::default()),
            Ok(())
        );
        assert!(!TypeScriptLanguageServer::default().accepts_base_checkout());
        let id = |p: &str| {
            TypeScriptLanguageServer::default().language_id(
                &crosscut_contracts::settings::SettingValue::empty_table(),
                &WorkspacePath::new(p).unwrap(),
            )
        };
        assert_eq!(id("src/App.TSX"), Some("typescriptreact".into()));
        assert_eq!(id("src/host.ts"), Some("typescript".into()));
        assert_eq!(id("scripts/run.mjs"), Some("javascript".into()));
        assert_eq!(id("tsconfig.json"), None);
        assert_eq!(id("README.md"), None);
        assert_eq!(id("Makefile"), None);
    }

    /// tsserver counts lines and offsets from 1; the protocol from 0. An answer may be the
    /// body or the whole response.
    #[test]
    fn tsserver_diagnostics_become_protocol_items_counted_from_zero() {
        let body = json!([{
            "start": {"line": 5, "offset": 34}, "end": {"line": 5, "offset": 44},
            "text": "Argument of type 'string' is not assignable", "code": 2345,
            "category": "error"
        }, {
            "start": {"line": 1, "offset": 1}, "end": {"line": 1, "offset": 2},
            "text": "unused", "code": 6133, "category": "suggestion"
        }]);
        let decoded =
            TypeScriptLanguageServer::default().diagnostics_in_answer(&json!({"body": body}));
        assert_eq!(
            decoded,
            [
                json!({"range": {"start": {"line": 4, "character": 33}, "end": {"line": 4, "character": 43}},
                    "severity": 1, "code": 2345, "source": "ts",
                    "message": "Argument of type 'string' is not assignable"}),
                json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "severity": 4, "code": 6133, "source": "ts", "message": "unused"}),
            ]
        );
        assert_eq!(
            TypeScriptLanguageServer::default().diagnostics_in_answer(&body),
            decoded
        );
        assert!(
            TypeScriptLanguageServer::default()
                .diagnostics_in_answer(&Value::Null)
                .is_empty()
        );
    }
}
