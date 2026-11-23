//! Placement and the worker (ADR 0003 §2). Every view is a process of its own, on its own
//! checkout, reading that checkout's `node_modules`. The TypeScript installed there chooses the
//! server: 7 or later its native compiler's `tsc --lsp`, below 7 (or none)
//! `typescript-language-server` with the checkout's tsserver. Gate C found a
//! typescript-language-server process rooted at a base checkout answers wrongly for added and
//! deleted files; `tsc --lsp` on a base is unmeasured.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::Operation;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::resource::{ProcessHost, RequestContext};
use crosscut_contracts::semantic::{
    CheckoutChoice, Placement, SemanticBackend, SemanticWorker, SharingKey, ViewSpec,
};
use crosscut_lsp::{LspServer, LspWorker, WorkerConfig};

use crate::installed::{Installed, SETTING, installed, program_path, setting};
use crate::native::NativeTypeScriptServer;
use crate::server::{INFERRED_FILES, TypeScriptLanguageServer, opened_bytes};

/// A view served by typescript-language-server:
/// `own:<workspace>:<project>:<projects>:<tsserver>`, the tsserver the package the
/// `typescript` setting names, empty when the setting names none.
const OWN: &str = "own:";
/// A view served by `tsc --lsp`:
/// `native:<workspace>:<project>:<projects>:<version>:<program>`, the program empty when the
/// install lacks it. The version and program are part of the key, so an install that changes
/// them starts a new process.
const NATIVE: &str = "native:";
/// `<projects>` of a checkout with a `tsconfig.json` or `jsconfig.json`, which the server
/// loads itself.
const CONFIGURED: &str = "configured";
/// `<projects>` of a checkout with neither, whose files are each opened
/// ([`crate::server::INFERRED_FILES`]).
const INFERRED: &str = "inferred";
/// A view whose `typescript` setting names no TypeScript package:
/// `unusable:<workspace>:<project>:<projects>:<why>`. No process starts.
const UNUSABLE: &str = "unusable:";

/// 0.53 to 0.64 GiB on the coordinator after answering, the server and one tsserver (gate C).
const VIEW_BYTES: u64 = 640 << 20;
/// 88 to 125 MiB on the coordinator after answering on small projects; a real project is
/// unmeasured, so this keeps headroom.
const NATIVE_VIEW_BYTES: u64 = 384 << 20;

pub(crate) struct Backend {
    logs: PathBuf,
    /// The files each inferred view's key opens, as its last placement counted them. A
    /// process claims its memory when it starts, so it claims what the revision it starts on
    /// holds; the count is not in the key, so a file added or removed starts no new process.
    opened: Mutex<HashMap<String, u64>>,
}

impl Backend {
    pub fn new(logs: PathBuf) -> Self {
        Self {
            logs,
            opened: Mutex::default(),
        }
    }
}

/// The server a sharing key names. `opened` is how many files an inferred view opens, as last
/// counted; a view never counted claims the limit.
fn server_of(key: &SharingKey, opened: Option<u64>) -> Result<Arc<dyn LspServer>, DomainError> {
    let inferred =
        |projects: &str| (projects == INFERRED).then(|| opened.unwrap_or(INFERRED_FILES as u64));
    if let Some(rest) = key.0.strip_prefix(OWN)
        && let [_, _, projects, tsserver] = rest.splitn(4, ':').collect::<Vec<_>>()[..]
    {
        return Ok(Arc::new(TypeScriptLanguageServer {
            tsserver: (!tsserver.is_empty()).then(|| program_path(tsserver)),
            inferred: inferred(projects),
        }));
    }
    if let Some(rest) = key.0.strip_prefix(UNUSABLE)
        && let [_, _, _, why] = rest.splitn(4, ':').collect::<Vec<_>>()[..]
    {
        return Err(DomainError::Unavailable {
            operation: Operation::Definition,
            reason: format!(
                "the [languages.typescript] {SETTING} setting {why}; name the directory of a typescript package, relative to the checkout's root"
            ),
        });
    }
    if let Some(rest) = key.0.strip_prefix(NATIVE)
        && let [_, _, projects, version, program] = rest.splitn(5, ':').collect::<Vec<_>>()[..]
    {
        if program.is_empty() {
            return Err(DomainError::Unavailable {
                operation: Operation::Definition,
                reason: format!(
                    "the checkout installs TypeScript {version} without its native compiler for this platform; install the checkout's packages again"
                ),
            });
        }
        return Ok(Arc::new(NativeTypeScriptServer {
            program: program_path(program),
            inferred: inferred(projects),
        }));
    }
    Err(DomainError::Internal(format!(
        "the TypeScript backend placed no view under the key {}",
        key.0
    )))
}

impl SemanticBackend for Backend {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "typescript-language-server or tsc --lsp".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    /// A process per view: the key is the view's own, and processes share nothing.
    fn place(&self, view: &ViewSpec) -> Placement {
        let anchor = view.project.anchor.as_ref().map(|path| path.as_str());
        // Discovery anchors a checkout at a project file before a package.json.
        let inferred = !anchor.is_some_and(|anchor| {
            let name = anchor.rsplit('/').next().unwrap_or(anchor);
            ["tsconfig.json", "jsconfig.json"]
                .iter()
                .any(|file| name.eq_ignore_ascii_case(file))
        });
        let projects = if inferred { INFERRED } else { CONFIGURED };
        let own = format!("{}:{}:{projects}", view.workspace.0, view.project_id.0);
        // An inferred view's open files, counted in its claim: those discovery counted, up
        // to the limit.
        let files = inferred.then(|| {
            view.project
                .source_files
                .unwrap_or(INFERRED_FILES as u64)
                .min(INFERRED_FILES as u64)
        });
        let opened = opened_bytes(files);
        let named = setting(&view.settings);
        let chosen = match &named {
            Some(Err(problem)) => Installed::Unusable(problem.clone()),
            Some(Ok(named)) => installed(&view.root, anchor, Some(named)),
            None => installed(&view.root, anchor, None),
        };
        let (sharing_key, bytes) = match chosen {
            // The named package's tsserver is part of the key, so naming another starts a new
            // process: the server reads it only when it initializes.
            Installed::BelowNative => {
                let tsserver = match &named {
                    Some(Ok(named)) => named.as_str(),
                    _ => "",
                };
                (format!("{OWN}{own}:{tsserver}"), VIEW_BYTES + opened)
            }
            Installed::Native { version, program } => (
                format!("{NATIVE}{own}:{version}:{}", program.unwrap_or_default()),
                NATIVE_VIEW_BYTES + opened,
            ),
            Installed::Unusable(why) => (format!("{UNUSABLE}{own}:{why}"), 0),
        };
        if let Some(files) = files {
            self.opened
                .lock()
                .unwrap()
                .insert(sharing_key.clone(), files);
        }
        Placement {
            sharing_key: SharingKey(sharing_key),
            checkout: CheckoutChoice::Own,
            first_view_bytes: bytes,
            later_view_bytes: bytes,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        Box::pin(async move {
            let opened = self.opened.lock().unwrap().get(&key.0).copied();
            let server = server_of(&key, opened)?;
            Ok(
                LspWorker::new(server, host, WorkerConfig::new(self.logs.clone()))
                    as Arc<dyn SemanticWorker>,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::INFERRED_FILE_BYTES;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::settings::SettingValue;
    use crosscut_contracts::source::WorkspacePath;

    #[test]
    fn each_key_names_its_server_and_a_missing_compiler_is_unavailable() {
        let tsls = server_of(&SharingKey(format!("{OWN}1:2:{CONFIGURED}:")), None).unwrap();
        assert_eq!(tsls.launch(), TypeScriptLanguageServer::default().launch());
        assert_eq!(tsls.open_every(), None);
        assert!(
            server_of(
                &SharingKey(format!(
                    "{OWN}1:2:{CONFIGURED}:vendor/ts5/node_modules/typescript"
                )),
                None
            )
            .is_ok()
        );
        // A checkout with no project file opens its files, and is ready once initialized.
        let inferred = server_of(&SharingKey(format!("{OWN}1:2:{INFERRED}:")), None).unwrap();
        assert_eq!(inferred.ready_when(), crosscut_lsp::ReadyWhen::Initialized);
        assert_eq!(
            inferred.open_every().map(|every| every.limit),
            Some(INFERRED_FILES)
        );
        let native = server_of(
            &SharingKey(format!(
                "{NATIVE}1:2:{CONFIGURED}:7.0.2:node_modules/@typescript/x/lib/tsc"
            )),
            None,
        )
        .unwrap();
        assert_eq!(
            native.launch().program,
            crosscut_lsp::Program::InServerRoot(program_path("node_modules/@typescript/x/lib/tsc"))
        );
        assert_eq!(native.open_every(), None);
        let native = server_of(
            &SharingKey(format!(
                "{NATIVE}1:2:{INFERRED}:7.0.2:node_modules/@typescript/x/lib/tsc"
            )),
            None,
        )
        .unwrap();
        assert!(native.open_every().is_some());
        match server_of(
            &SharingKey(format!("{NATIVE}1:2:{CONFIGURED}:7.0.2:")),
            None,
        ) {
            Err(DomainError::Unavailable { reason, .. }) => {
                assert!(reason.contains("TypeScript 7.0.2"), "{reason}")
            }
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
        match server_of(&SharingKey(format!(
            "{UNUSABLE}1:2:{CONFIGURED}:names node_modules/nothing, which holds no package.json"
        )), None) {
            Err(DomainError::Unavailable { reason, .. }) => assert!(
                reason.starts_with(
                    "the [languages.typescript] typescript setting names node_modules/nothing, which holds no package.json;"
                ),
                "{reason}"
            ),
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
        assert!(matches!(
            server_of(&SharingKey("base:1".into()), None),
            Err(DomainError::Internal(_))
        ));
    }

    fn spec(anchor: Option<&str>, source_files: u64) -> ViewSpec {
        ViewSpec {
            repository: RepositoryId(1),
            workspace: WorkspaceId(1),
            root: PathBuf::from("no-such-checkout"),
            project_id: ProjectContextId(1),
            project: ProjectCandidate {
                key: "typescript".into(),
                kind_label: "checkout".into(),
                display_name: "TypeScript".into(),
                anchor: anchor.map(|path| WorkspacePath::new(path).unwrap()),
                source_files: Some(source_files),
            },
            inputs: InputFingerprint([0; 32]),
            settings: SettingValue::empty_table(),
            base: None,
        }
    }

    /// An inferred view claims the files it opens: a few for a small checkout, the limit's
    /// for a large one, none with a project file. The count is not in the key.
    #[test]
    fn an_inferred_view_claims_the_files_it_opens() {
        let backend = Backend::new(PathBuf::new());
        let small = backend.place(&spec(None, 3));
        let large = backend.place(&spec(None, 2_000));
        let configured = backend.place(&spec(Some("tsconfig.json"), 2_000));
        assert_eq!(small.sharing_key, large.sharing_key);
        assert_eq!(
            large.first_view_bytes - configured.first_view_bytes,
            INFERRED_FILES as u64 * INFERRED_FILE_BYTES
        );
        assert_eq!(
            small.first_view_bytes - configured.first_view_bytes,
            3 * INFERRED_FILE_BYTES
        );
        // The process claims what the last placement counted.
        let claim = |key: &SharingKey| {
            let opened = backend.opened.lock().unwrap().get(&key.0).copied();
            server_of(key, opened).unwrap().launch().expected_bytes
        };
        backend.place(&spec(None, 3));
        let three = claim(&small.sharing_key);
        backend.place(&spec(None, 2_000));
        let limit = claim(&small.sharing_key);
        assert_eq!(
            limit - three,
            (INFERRED_FILES as u64 - 3) * INFERRED_FILE_BYTES
        );
        assert_eq!(
            claim(&configured.sharing_key),
            TypeScriptLanguageServer::default().launch().expected_bytes
        );
    }
}
