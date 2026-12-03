//! A dedicated `roslyn-language-server`, described for the shared language-server worker.
//!
//! One process per view, on the view's own checkout only: an added file opened as a document
//! would land in Roslyn's miscellaneous files rather than its project. This is what gate A in
//! ADR 0003 compares the Crosscut Roslyn worker against, and how a view whose project inputs
//! differ from every base is served. The command line, environment and settings follow the GameEngine
//! `cclsp.json` the baseline measured. One dedicated server cannot keep two checkouts apart:
//! opening a second solution adds to the first.

use std::time::Duration;

use crosscut_contracts::evidence::CoverageGap;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, ArgPart, DeletedFile, Diagnostics, Extensions, Launch, LspServer, Notification, Program,
    ReadyWhen, Sessions, ViewContext, file_uri,
};
use serde_json::{Value, json};

pub struct RoslynLanguageServer;

impl LspServer for RoslynLanguageServer {
    fn language(&self) -> LanguageId {
        LanguageId("csharp".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: Program::OnPath("roslyn-language-server".into()),
            args: vec![
                Arg::text("--stdio"),
                Arg::text("--logLevel"),
                Arg::text("Warning"),
                Arg::text("--telemetryLevel"),
                Arg::text("off"),
                Arg::text("--extensionLogDirectory"),
                Arg(vec![ArgPart::LogDirectory]),
            ],
            // Workstation GC only: server GC's heap per core would break the memory claim
            // below. Thread caps and build-process settings are the project's, set in its
            // `crosscut.toml` server environment (ADR 0004 §2).
            environment: [("DOTNET_gcServer", "0")]
                .iter()
                .chain(crate::CLEARED_BUILD_ENVIRONMENT)
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            // The runtime and build host before any project loads.
            expected_bytes: 256 << 20,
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
        json!({})
    }

    /// Opens the project file the view was discovered from: a solution loads every project
    /// it lists, a project file loads that project.
    fn after_initialized(&self, view: &ViewContext<'_>) -> Vec<Notification> {
        let Some(anchor) = &view.spec.project.anchor else {
            return Vec::new();
        };
        let uri = file_uri(&view.paths.server_path(anchor));
        let key = anchor.comparison_key();
        if key.ends_with(".sln") || key.ends_with(".slnx") || key.ends_with(".slnf") {
            vec![Notification {
                method: "solution/open".into(),
                params: json!({ "solution": uri }),
            }]
        } else {
            vec![Notification {
                method: "project/open".into(),
                params: json!({ "projects": [uri] }),
            }]
        }
    }

    fn configuration(&self, _: &ViewContext<'_>, section: &str) -> Option<Value> {
        match section {
            // Analysis runs only for documents a request opened.
            "csharp|background_analysis.dotnet_analyzer_diagnostics_scope"
            | "csharp|background_analysis.dotnet_compiler_diagnostics_scope" => {
                Some(json!("openFiles"))
            }
            _ => None,
        }
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::Notification("workspace/projectInitializationComplete".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        Diagnostics::Pull
    }

    /// A checkout nobody restored loads with its packages missing and answers errors in the
    /// files that use them (ADR 0005 §2).
    fn missing_from_checkout(&self, view: &ViewContext<'_>) -> Vec<CoverageGap> {
        crate::restore::unrestored(view)
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::EmptyDocument
    }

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
        // Project and solution files are semantic inputs, read from disk.
        path.comparison_key()
            .ends_with(".cs")
            .then(|| "csharp".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::{PathMap, ViewSpec};
    use crosscut_contracts::settings::SettingValue;
    use std::path::PathBuf;

    fn view(anchor: &str) -> ViewSpec {
        ViewSpec {
            repository: RepositoryId(1),
            workspace: WorkspaceId(1),
            root: PathBuf::from(r"F:\checkouts\a"),
            project_id: ProjectContextId(1),
            project: ProjectCandidate {
                source_files: None,
                key: anchor.into(),
                kind_label: "solution".into(),
                display_name: "All".into(),
                anchor: Some(WorkspacePath::new(anchor).unwrap()),
            },
            inputs: InputFingerprint([0; 32]),
            settings: SettingValue::empty_table(),
            base: None,
        }
    }

    #[test]
    fn the_roslyn_description_is_consistent_and_opens_the_views_anchor_under_the_server_root() {
        assert_eq!(crosscut_lsp::validate(&RoslynLanguageServer), Ok(()));
        assert!(!RoslynLanguageServer.accepts_base_checkout());
        let spec = view(".lsp/Kiln.All.slnx");
        let paths = PathMap::new(PathBuf::from(r"F:\checkouts\a"));
        let sent = RoslynLanguageServer.after_initialized(&ViewContext {
            spec: &spec,
            paths: &paths,
        });
        assert_eq!(
            sent,
            vec![Notification {
                method: "solution/open".into(),
                params: json!({ "solution": "file:///F:/checkouts/a/.lsp/Kiln.All.slnx" }),
            }]
        );
        let project = view("src/App/App.csproj");
        let sent = RoslynLanguageServer.after_initialized(&ViewContext {
            spec: &project,
            paths: &paths,
        });
        assert_eq!(sent[0].method, "project/open");
        let id = |p: &str| {
            RoslynLanguageServer.language_id(
                &crosscut_contracts::settings::SettingValue::empty_table(),
                &WorkspacePath::new(p).unwrap(),
            )
        };
        assert_eq!(id("src/Kiln.Foundation/StableId.cs"), Some("csharp".into()));
        assert_eq!(id("src/App/App.csproj"), None);
        assert_eq!(id("README.md"), None);
    }
}
