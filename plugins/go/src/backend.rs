//! Placement and the worker (ADR 0003 §2): every Go view is a session of one `gopls serve`
//! daemon per process configuration. A view whose semantic inputs equal its base's is rooted
//! at the shared base checkout with its overlay as documents; any other is rooted at its own
//! checkout, in the same daemon, which gate B measured at about the same cost.

use std::path::PathBuf;
use std::sync::Arc;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::ProviderInfo;
use crosscut_contracts::resource::{ProcessHost, RequestContext};
use crosscut_contracts::semantic::{
    BaseCheckoutSpec, CheckoutChoice, Placement, SemanticBackend, SemanticWorker, SharingKey,
    ViewSpec,
};
use crosscut_lsp::{LspWorker, WorkerConfig};

use crate::server::Gopls;

const DAEMON: &str = "gopls:";

/// A standalone gopls held 1.0 to 1.1 GiB loaded on Tracker; the daemon and its first session
/// held 1,081 MiB (gate B).
const FIRST_VIEW_BYTES: u64 = 1100 << 20;
/// A later session added 54 MiB of commit and 80 MiB of job peak on average at eight, but the
/// second alone 301 MiB (gate B); the claim covers the average with room, not that step.
const LATER_VIEW_BYTES: u64 = 160 << 20;

pub(crate) struct Backend {
    logs: PathBuf,
}

impl Backend {
    pub fn new(logs: PathBuf) -> Self {
        Self { logs }
    }
}

/// The daemon a view's session joins: one per process configuration, the view's table
/// without what a session answers ([`crosscut_lsp::settings::process_table`]). Repositories
/// and worktrees share it, since gopls shares its caches across sessions on any root.
pub(crate) fn daemon_key(view: &ViewSpec) -> SharingKey {
    let mut hasher = blake3::Hasher::new();
    let mut put = |bytes: &[u8]| {
        hasher.update(&(bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    crosscut_lsp::settings::process_table(&view.settings).hash_into(&mut put);
    SharingKey(format!("{DAEMON}{}", hasher.finalize().to_hex()))
}

impl SemanticBackend for Backend {
    fn provider(&self) -> ProviderInfo {
        ProviderInfo {
            name: "gopls".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    fn place(&self, view: &ViewSpec) -> Placement {
        let shares_base = view.base.as_ref().is_some_and(|base| !base.inputs_changed);
        Placement {
            sharing_key: daemon_key(view),
            checkout: if shares_base {
                // The whole tree, as gate B's base: a package may embed any file, so no fixed
                // pattern names what gopls reads. Nothing is prepared; modules come from the
                // user's module cache, as in the worktree.
                CheckoutChoice::SharedBase(BaseCheckoutSpec {
                    copy: Vec::new(),
                    copied: Vec::new(),
                    include: vec!["/*".into()],
                    prepare: Vec::new(),
                })
            } else {
                CheckoutChoice::Own
            },
            first_view_bytes: FIRST_VIEW_BYTES,
            later_view_bytes: LATER_VIEW_BYTES,
        }
    }

    fn start_worker<'a>(
        &'a self,
        _: &'a RequestContext,
        key: SharingKey,
        host: Arc<dyn ProcessHost>,
    ) -> BoxFuture<'a, Result<Arc<dyn SemanticWorker>, DomainError>> {
        Box::pin(async move {
            if !key.0.starts_with(DAEMON) {
                return Err(DomainError::Internal(format!(
                    "the Go backend placed no view under the key {}",
                    key.0
                )));
            }
            Ok(
                LspWorker::new(Arc::new(Gopls), host, WorkerConfig::new(self.logs.clone()))
                    as Arc<dyn SemanticWorker>,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::project::{InputFingerprint, ProjectCandidate};
    use crosscut_contracts::revision::TreeId;
    use crosscut_contracts::scope::{ProjectContextId, RepositoryId, WorkspaceId};
    use crosscut_contracts::semantic::ViewBase;
    use crosscut_contracts::settings::SettingValue;

    fn table(entries: Vec<(&str, SettingValue)>) -> SettingValue {
        SettingValue::Table(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        )
    }

    fn view(repository: u64, settings: SettingValue, base: Option<bool>) -> ViewSpec {
        ViewSpec {
            repository: RepositoryId(u128::from(repository)),
            workspace: WorkspaceId(u128::from(repository)),
            root: PathBuf::from(format!(r"F:\worktrees\{repository}")),
            project_id: ProjectContextId(u128::from(repository) + 100),
            project: ProjectCandidate {
                source_files: None,
                key: "go".into(),
                kind_label: "module".into(),
                display_name: "go.mod".into(),
                anchor: None,
            },
            inputs: InputFingerprint([0; 32]),
            settings,
            base: base.map(|inputs_changed| ViewBase {
                tree: TreeId(format!("tree{repository}")),
                conversion: [7; 32],
                inputs_changed,
            }),
        }
    }

    /// ADR 0003 §2: one daemon serves every view whose process configuration agrees, across
    /// repositories, on a base or on its own checkout; per-session settings do not part them,
    /// an environment does. A view on an unchanged base reads the base; one whose inputs
    /// changed, or that has no base, reads its own checkout.
    #[test]
    fn every_view_joins_the_daemon_of_its_process_configuration_on_the_checkout_its_inputs_allow() {
        let backend = Backend::new(PathBuf::new());
        let session = table(vec![(
            "server",
            table(vec![(
                "settings",
                table(vec![("gopls|staticcheck", SettingValue::Boolean(true))]),
            )]),
        )]);
        let environment = table(vec![(
            "server",
            table(vec![(
                "environment",
                table(vec![("GOFLAGS", SettingValue::String("-tags=e2e".into()))]),
            )]),
        )]);
        let base = backend.place(&view(1, SettingValue::empty_table(), Some(false)));
        let changed = backend.place(&view(2, SettingValue::empty_table(), Some(true)));
        let unbased = backend.place(&view(3, session, None));
        let other = backend.place(&view(4, environment, Some(false)));
        assert!(matches!(base.checkout, CheckoutChoice::SharedBase(_)));
        assert_eq!(changed.checkout, CheckoutChoice::Own);
        assert_eq!(unbased.checkout, CheckoutChoice::Own);
        assert_eq!(base.sharing_key, changed.sharing_key);
        assert_eq!(base.sharing_key, unbased.sharing_key);
        assert_ne!(base.sharing_key, other.sharing_key);
        assert!(other.sharing_key.0.starts_with(DAEMON));
    }
}
