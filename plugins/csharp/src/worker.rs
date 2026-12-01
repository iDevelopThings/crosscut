//! The C# worker Crosscut ships (`plugins/csharp/worker`), described for the shared
//! language-server worker: one process per base solution, one session per view, each a fork
//! of the base (ADR 0005 §1, §5, §8–10). Its wire contract is in the worker's README.

use std::path::PathBuf;
use std::time::Duration;

use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::WorkerPolicy;
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use crosscut_lsp::{
    Arg, ArgPart, DeletedFile, Diagnostics, Extensions, Launch, Listen, LspServer, Notification,
    Program, ReadyWhen, Sessions, ViewContext,
};
use serde_json::{Value, json};

/// Where the Crosscut build publishes the worker, beneath the daemon's directory.
pub const BUNDLED: &str = "csharp-worker/crosscut-csharp-worker.exe";

pub struct CSharpWorker;

impl LspServer for CSharpWorker {
    fn language(&self) -> LanguageId {
        LanguageId("csharp".into())
    }

    fn launch(&self) -> Launch {
        Launch {
            program: Program::Bundled(PathBuf::from(BUNDLED)),
            args: vec![
                Arg::text("--port"),
                Arg(vec![ArgPart::Port]),
                Arg::text("--log-directory"),
                Arg(vec![ArgPart::LogDirectory]),
            ],
            // Its own runtime configuration sets workstation non-concurrent GC; how much of
            // the machine it uses is the project's `server` environment (ADR 0005 §9).
            environment: crate::CLEARED_BUILD_ENVIRONMENT
                .iter()
                .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
            // The process and its BuildHost before loading (ADR 0005 §10).
            expected_bytes: 256 << 20,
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
        PositionEncoding::Utf16
    }

    /// The solution the process loads, beneath the base checkout. Every session of a process
    /// names the same one, since the sharing key covers the anchor.
    fn initialization_options(&self, view: &ViewContext<'_>) -> Value {
        match &view.spec.project.anchor {
            Some(anchor) => json!({ "solution": view.paths.server_path(anchor) }),
            None => json!({}),
        }
    }

    fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
        Vec::new()
    }

    fn configuration(&self, _: &ViewContext<'_>, _: &str) -> Option<Value> {
        None
    }

    fn ready_when(&self) -> ReadyWhen {
        ReadyWhen::Notification("crosscut/ready".into())
    }

    fn diagnostics(&self) -> Diagnostics {
        Diagnostics::Pull
    }

    fn deleted_file(&self) -> DeletedFile {
        DeletedFile::WatchedFileDeleted
    }

    /// The documents a fork carries (ADR 0005 §3, §6): source, analyzer configuration, and
    /// the additional files of the extensions `additional_file_extensions` names, which
    /// generators read. Every other file a load reads is a semantic input.
    fn language_id(
        &self,
        settings: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String> {
        let key = path.comparison_key();
        let name = key.rsplit('/').next().unwrap_or_default();
        if key.ends_with(".cs") {
            Some("csharp".into())
        } else if name == ".editorconfig" || key.ends_with(".globalconfig") {
            Some("editorconfig".into())
        } else if crate::settings::Table::of(settings)
            .additional_file_extensions
            .iter()
            .any(|ext| key.ends_with(&ext.to_lowercase()))
        {
            Some("plaintext".into())
        } else {
            None
        }
    }

    fn accepts_base_checkout(&self) -> bool {
        true
    }

    fn extensions(&self) -> Extensions {
        Extensions {
            coverage: true,
            generated_documents: true,
            failure: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::{PathMap, ViewSpec};
    use crosscut_contracts::settings::SettingValue;

    #[test]
    fn the_worker_description_is_consistent_and_names_the_views_solution_beneath_the_base() {
        assert_eq!(crosscut_lsp::validate(&CSharpWorker), Ok(()));
        assert!(CSharpWorker.accepts_base_checkout());
        assert_eq!(
            CSharpWorker.extensions(),
            Extensions {
                coverage: true,
                generated_documents: true,
                failure: true
            }
        );
        let spec = ViewSpec {
            repository: RepositoryId(1),
            workspace: WorkspaceId(1),
            root: PathBuf::from(r"F:\checkouts\a"),
            project_id: ProjectContextId(1),
            project: ProjectCandidate {
                source_files: None,
                key: ".lsp/Kiln.All.slnx".into(),
                kind_label: "solution".into(),
                display_name: "Kiln.All".into(),
                anchor: Some(WorkspacePath::new(".lsp/Kiln.All.slnx").unwrap()),
            },
            inputs: InputFingerprint([0; 32]),
            settings: SettingValue::empty_table(),
            base: None,
        };
        let paths = PathMap::new(PathBuf::from(r"F:\bases\b1"));
        assert_eq!(
            CSharpWorker.initialization_options(&ViewContext {
                spec: &spec,
                paths: &paths
            }),
            json!({ "solution": r"F:\bases\b1\.lsp\Kiln.All.slnx" })
        );
        let id = |p: &str| {
            CSharpWorker.language_id(
                &crosscut_contracts::settings::SettingValue::empty_table(),
                &WorkspacePath::new(p).unwrap(),
            )
        };
        assert_eq!(id("src/A.CS"), Some("csharp".into()));
        assert_eq!(id("src/.editorconfig"), Some("editorconfig".into()));
        assert_eq!(id("build/All.globalconfig"), Some("editorconfig".into()));
        assert_eq!(id("src/App.csproj"), None);
        assert_eq!(id("Directory.Build.props"), None);
        assert_eq!(id("src/Shaders/a.hlsl"), None);
        let shaders = SettingValue::Table(
            [(
                "additional_file_extensions".to_owned(),
                SettingValue::Array(vec![SettingValue::String(".HLSL".into())]),
            )]
            .into(),
        );
        let configured =
            |p: &str| CSharpWorker.language_id(&shaders, &WorkspacePath::new(p).unwrap());
        assert_eq!(configured("src/Shaders/a.hlsl"), Some("plaintext".into()));
        assert_eq!(configured("src/A.cs"), Some("csharp".into()));
        assert_eq!(configured("src/Shaders/a.hlsli"), None);
    }
}
