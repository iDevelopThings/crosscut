//! The language plugins this daemon composes. The only file outside `plugins/` that names one.

use std::path::PathBuf;
use std::sync::Arc;

use crosscut_contracts::plugin::LanguagePlugin;

/// Every plugin, its language servers logging beneath `logs`.
pub fn with_logs(logs: PathBuf) -> Vec<Arc<dyn LanguagePlugin>> {
    vec![
        Arc::new(crosscut_lang_csharp::CSharpPlugin::new(logs.clone())),
        Arc::new(crosscut_lang_cpp::CppPlugin),
        Arc::new(crosscut_lang_go::GoPlugin::new(logs.clone())),
        Arc::new(crosscut_lang_markdown::MarkdownPlugin),
        Arc::new(crosscut_lang_typescript::TypeScriptPlugin::new(logs)),
    ]
}

/// The plugins for tests that start no language server.
#[cfg(test)]
pub fn all() -> Vec<Arc<dyn LanguagePlugin>> {
    with_logs(std::env::temp_dir().join("crosscut-test-logs"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use crosscut_contracts::resource::RequestContext;
    use crosscut_contracts::walk::{TreeWalker, WalkEvent};
    use crosscut_host::CheckoutWalker;

    /// The shipped plugins' exclusions, through the real walk: dependency and build-output
    /// trees are skipped for every file, and Go's `vendor` only for Go files.
    #[test]
    fn the_shipped_plugins_skip_dependency_and_build_trees() {
        let root =
            std::env::temp_dir().join(format!("crosscut-plugin-trees-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let files = [
            "node_modules/pkg/index.js",
            "node_modules/pkg/index.ts",
            "dist/app.js",
            "App/bin/Debug/App.dll",
            "App/obj/project.assets.json",
            "App/obj/Generated.cs",
            "vendor/example.com/mod/mod.go",
            "vendor/modules.txt",
            "App/Program.cs",
            "web/main.ts",
        ];
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "x\n").unwrap();
        }
        let mut listed = BTreeSet::new();
        CheckoutWalker::new()
            .walk(
                &RequestContext::interactive(),
                &root,
                crosscut_contracts::walk::Selection {
                    plugins: &super::all(),
                    settings: &Default::default(),
                },
                &mut |event| {
                    if let WalkEvent::File(file) = event {
                        listed.insert(file.path.as_str().to_owned());
                    }
                },
            )
            .unwrap();
        let _ = fs::remove_dir_all(&root);
        let expected: BTreeSet<String> = ["vendor/modules.txt", "App/Program.cs", "web/main.ts"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(listed, expected);
    }
}
