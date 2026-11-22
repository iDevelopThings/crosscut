//! Placement and the worker (ADR 0003 §2): below TypeScript 7 every view is a
//! `typescript-language-server` process of its own, on its own checkout, reading that
//! checkout's `node_modules`. Gate C found a process rooted at a base checkout answers wrongly
//! for added and deleted files.

use std::path::PathBuf;
use std::sync::Arc;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::resource::{ProcessHost, RequestContext};
use crosscut_contracts::semantic::{
    CheckoutChoice, Placement, SemanticBackend, SemanticWorker, SharingKey, ViewSpec,
};
use crosscut_lsp::{LspWorker, WorkerConfig};

use crate::server::TypeScriptLanguageServer;

const OWN: &str = "own:";

/// 0.53 to 0.64 GiB on the coordinator after answering, the server and one tsserver (gate C).
const VIEW_BYTES: u64 = 640 << 20;

pub(crate) struct Backend {
    logs: PathBuf,
}

impl Backend {
    pub fn new(logs: PathBuf) -> Self {
        Self { logs }
    }
}

impl SemanticBackend for Backend {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "typescript-language-server".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    /// A process per view: the key is the view's own, and processes share nothing.
    fn place(&self, view: &ViewSpec) -> Placement {
        Placement {
            sharing_key: SharingKey(format!("{OWN}{}:{}", view.workspace.0, view.project_id.0)),
            checkout: CheckoutChoice::Own,
            first_view_bytes: VIEW_BYTES,
            later_view_bytes: VIEW_BYTES,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        Box::pin(async move {
            if !key.0.starts_with(OWN) {
                return Err(DomainError::Internal(format!(
                    "the TypeScript backend placed no view under the key {}",
                    key.0
                )));
            }
            Ok(LspWorker::new(
                Arc::new(TypeScriptLanguageServer),
                host,
                WorkerConfig::new(self.logs.clone()),
            ) as Arc<dyn SemanticWorker>)
        })
    }
}
