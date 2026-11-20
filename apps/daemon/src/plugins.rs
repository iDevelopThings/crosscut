//! The language plugins this daemon composes. The only file outside `plugins/` that names one.

use std::sync::Arc;

use crosscut_contracts::plugin::LanguagePlugin;

pub fn all() -> Vec<Arc<dyn LanguagePlugin>> {
    vec![
        Arc::new(crosscut_lang_csharp::CSharpPlugin),
        Arc::new(crosscut_lang_go::GoPlugin),
        Arc::new(crosscut_lang_typescript::TypeScriptPlugin),
    ]
}
