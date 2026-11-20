//! The extractor the daemon's indexer uses, compiled off the start-up path.

use std::sync::{Arc, OnceLock};

use crosscut_contracts::graph::{
    ExtractError, ExtractInput, ExtractionProfile, FactExtractor, FileFacts, ProfileChoice,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::source::WorkspacePath;
use crosscut_graph_tree_sitter::TreeSitterExtractor;

/// The Tree-sitter extractor, compiled on a thread of its own from daemon start, so
/// compiling every plugin's queries does not delay serving. The first call waits for it.
pub struct Deferred {
    built: Arc<OnceLock<TreeSitterExtractor>>,
    plugins: Vec<Arc<dyn LanguagePlugin>>,
    cache_bytes: usize,
}

impl Deferred {
    pub fn start(plugins: Vec<Arc<dyn LanguagePlugin>>, cache_bytes: usize) -> Self {
        let built = Arc::new(OnceLock::new());
        let building = built.clone();
        let for_thread = plugins.clone();
        // A failure to start the thread leaves the first call to build it.
        let _ = std::thread::Builder::new()
            .name("crosscut-extractor".into())
            .spawn(move || {
                building.get_or_init(|| TreeSitterExtractor::new(&for_thread, cache_bytes));
            });
        Self {
            built,
            plugins,
            cache_bytes,
        }
    }

    fn get(&self) -> &TreeSitterExtractor {
        self.built
            .get_or_init(|| TreeSitterExtractor::new(&self.plugins, self.cache_bytes))
    }
}

impl FactExtractor for Deferred {
    fn profile(&self, language: &LanguageId, path: &WorkspacePath) -> ProfileChoice {
        self.get().profile(language, path)
    }

    fn extract(
        &self,
        cx: &RequestContext,
        profile: &ExtractionProfile,
        input: ExtractInput<'_>,
    ) -> Result<FileFacts, ExtractError> {
        self.get().extract(cx, profile, input)
    }
}
