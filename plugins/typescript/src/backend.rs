//! Placement and the worker (ADR 0003 §2). Every view is a process of its own, on its own
//! checkout, reading that checkout's `node_modules`. The TypeScript installed there chooses the
//! server: 7 or later its native compiler's `tsc --lsp`, below 7 (or none)
//! `typescript-language-server` with the checkout's tsserver. Gate C found a
//! typescript-language-server process rooted at a base checkout answers wrongly for added and
//! deleted files; `tsc --lsp` on a base is unmeasured.

use std::path::PathBuf;
use std::sync::Arc;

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
use crate::server::TypeScriptLanguageServer;

/// A view served by typescript-language-server: `own:<workspace>:<project>:<tsserver>`, the
/// tsserver the package the `typescript` setting names, empty when the setting names none.
const OWN: &str = "own:";
/// A view served by `tsc --lsp`: `native:<workspace>:<project>:<version>:<program>`, the
/// program empty when the install lacks it. The version and program are part of the key, so
/// an install that changes them starts a new process.
const NATIVE: &str = "native:";
/// A view whose `typescript` setting names no TypeScript package:
/// `unusable:<workspace>:<project>:<why>`. No process starts.
const UNUSABLE: &str = "unusable:";

/// 0.53 to 0.64 GiB on the coordinator after answering, the server and one tsserver (gate C).
const VIEW_BYTES: u64 = 640 << 20;
/// 88 to 125 MiB on the coordinator after answering on small projects; a real project is
/// unmeasured, so this keeps headroom.
const NATIVE_VIEW_BYTES: u64 = 384 << 20;

pub(crate) struct Backend {
    logs: PathBuf,
}

impl Backend {
    pub fn new(logs: PathBuf) -> Self {
        Self { logs }
    }
}

/// The server a sharing key names.
fn server_of(key: &SharingKey) -> Result<Arc<dyn LspServer>, DomainError> {
    if let Some(rest) = key.0.strip_prefix(OWN)
        && let [_, _, tsserver] = rest.splitn(3, ':').collect::<Vec<_>>()[..]
    {
        return Ok(Arc::new(TypeScriptLanguageServer {
            tsserver: (!tsserver.is_empty()).then(|| program_path(tsserver)),
        }));
    }
    if let Some(rest) = key.0.strip_prefix(UNUSABLE)
        && let [_, _, why] = rest.splitn(3, ':').collect::<Vec<_>>()[..]
    {
        return Err(DomainError::Unavailable {
            operation: Operation::Definition,
            reason: format!(
                "the [languages.typescript] {SETTING} setting {why}; name the directory of a typescript package, relative to the checkout's root"
            ),
        });
    }
    if let Some(rest) = key.0.strip_prefix(NATIVE)
        && let [_, _, version, program] = rest.splitn(4, ':').collect::<Vec<_>>()[..]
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
        let own = format!("{}:{}", view.workspace.0, view.project_id.0);
        let anchor = view.project.anchor.as_ref().map(|path| path.as_str());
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
                (format!("{OWN}{own}:{tsserver}"), VIEW_BYTES)
            }
            Installed::Native { version, program } => (
                format!("{NATIVE}{own}:{version}:{}", program.unwrap_or_default()),
                NATIVE_VIEW_BYTES,
            ),
            Installed::Unusable(why) => (format!("{UNUSABLE}{own}:{why}"), 0),
        };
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
            let server = server_of(&key)?;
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

    #[test]
    fn each_key_names_its_server_and_a_missing_compiler_is_unavailable() {
        let tsls = server_of(&SharingKey(format!("{OWN}1:2:"))).unwrap();
        assert_eq!(tsls.launch(), TypeScriptLanguageServer::default().launch());
        assert!(
            server_of(&SharingKey(format!(
                "{OWN}1:2:vendor/ts5/node_modules/typescript"
            )))
            .is_ok()
        );
        let native = server_of(&SharingKey(format!(
            "{NATIVE}1:2:7.0.2:node_modules/@typescript/x/lib/tsc"
        )))
        .unwrap();
        assert_eq!(
            native.launch().program,
            crosscut_lsp::Program::InServerRoot(program_path("node_modules/@typescript/x/lib/tsc"))
        );
        match server_of(&SharingKey(format!("{NATIVE}1:2:7.0.2:"))) {
            Err(DomainError::Unavailable { reason, .. }) => {
                assert!(reason.contains("TypeScript 7.0.2"), "{reason}")
            }
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
        match server_of(&SharingKey(format!(
            "{UNUSABLE}1:2:names node_modules/nothing, which holds no package.json"
        ))) {
            Err(DomainError::Unavailable { reason, .. }) => assert!(
                reason.starts_with(
                    "the [languages.typescript] typescript setting names node_modules/nothing, which holds no package.json;"
                ),
                "{reason}"
            ),
            other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
        }
        assert!(matches!(
            server_of(&SharingKey("base:1".into())),
            Err(DomainError::Internal(_))
        ));
    }
}
