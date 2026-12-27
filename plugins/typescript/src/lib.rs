//! TypeScript and TSX extraction rules, project discovery and the language-server backend
//! (ADR 0003 §2).
//!
//! Every view is a process of its own on its own checkout, which uses the checkout's
//! TypeScript, project configuration and `node_modules`. The installed TypeScript chooses the
//! server ([`installed`]): `tsc --lsp` from 7 on ([`native`]), typescript-language-server
//! below ([`server`]).

mod backend;
mod discovery;
mod installed;
pub mod native;
pub mod server;

use std::path::PathBuf;

use crosscut_contracts::analysis::{ArchitectureRules, EntryPointRule};
use crosscut_contracts::capability::{Availability, CapabilitySet, Operation};
use crosscut_contracts::graph::{GrammarEntry, ParameterRules, StructuralRules, SymbolKind};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;

use backend::Backend;
use discovery::Discovery;

/// The grammar crate the rules parse with, and its version as locked: the vendored copy in
/// `third_party/`, upstream's version with `+crosscut.N` for Crosscut's patches.
#[cfg(test)]
const GRAMMAR_CRATE: &str = "tree-sitter-typescript";
const GRAMMAR_VERSION: &str = "0.23.2+crosscut.1";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
const JSX_QUERY: &str = include_str!("../queries/jsx.scm");
/// Bump when either query changes.
const RULES_VERSION: u32 = 2;
const EXTENSIONS: &[&str] = &[".ts", ".tsx", ".mts", ".cts"];
const TREES: &[&str] = &["node_modules", "dist"];

/// What [`TypeScriptPlugin`] answers through either server.
const SEMANTIC_OPERATIONS: [Operation; 7] = [
    Operation::Definition,
    Operation::References,
    Operation::Diagnostics,
    Operation::PrepareRename,
    Operation::Hover,
    Operation::Implementations,
    Operation::CallHierarchy,
];

/// Registered by the daemon.
pub struct TypeScriptPlugin {
    discovery: Discovery,
    backend: Backend,
}

impl TypeScriptPlugin {
    /// Each server process gets a log directory beneath `logs`.
    pub fn new(logs: PathBuf) -> Self {
        Self {
            discovery: Discovery::default(),
            backend: Backend::new(logs),
        }
    }
}

impl LanguagePlugin for TypeScriptPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("typescript".to_owned())
    }

    fn display_name(&self) -> String {
        "TypeScript".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable(
            "the service routes only the language-server answers to \
             typescript-language-server",
        );
        for operation in SEMANTIC_OPERATIONS {
            set.set(operation, Availability::Available);
        }
        set
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        // TSX is TypeScript with JSX, so its query is TypeScript's with the JSX patterns.
        vec![
            StructuralRules {
                dialect: "typescript".to_owned(),
                extensions: vec!["ts".to_owned(), "mts".to_owned(), "cts".to_owned()],
                grammar: GrammarEntry(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into_raw()),
                grammar_version: GRAMMAR_VERSION.to_owned(),
                tags_query: TAGS_QUERY.to_owned(),
                parameters: ParameterRules::default(),
                blanked: Vec::new(),
                holders: Vec::new(),
                external: Vec::new(),
                type_prefixes: Vec::new(),
                rules_version: RULES_VERSION,
                injections: Vec::new(),
                implements_by_method_set: false,
                references_any_language: false,
            },
            StructuralRules {
                dialect: "tsx".to_owned(),
                extensions: vec!["tsx".to_owned()],
                grammar: GrammarEntry(tree_sitter_typescript::LANGUAGE_TSX.into_raw()),
                grammar_version: GRAMMAR_VERSION.to_owned(),
                tags_query: format!(
                    "{TAGS_QUERY}
{JSX_QUERY}"
                ),
                parameters: ParameterRules::default(),
                blanked: Vec::new(),
                holders: Vec::new(),
                external: Vec::new(),
                type_prefixes: Vec::new(),
                rules_version: RULES_VERSION,
                injections: Vec::new(),
                implements_by_method_set: false,
                references_any_language: false,
            },
        ]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        TREES
            .iter()
            .map(|&name| WalkExclusion::Tree(name.to_owned()))
            .collect()
    }

    /// `typescript`, the package that chooses the server (ADR 0003 §2), beside the shared
    /// `server` block (ADR 0004 §2).
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        crosscut_lsp::settings::check_table(table, &[installed::SETTING], &|_, value| {
            installed::check_setting(value)
        })
    }

    fn architecture(&self) -> ArchitectureRules {
        ArchitectureRules {
            package_manifests: vec!["package.json".into()],
            // Modules import one another by directory, so each is a package of its own; a
            // manifest names the package of its own directory.
            package_per_directory: true,
            entry_points: vec![EntryPointRule {
                kind: Some(SymbolKind::Function),
                name: "main".into(),
                file: None,
                nested: false,
                role: "program".into(),
            }],
            // A variable or constant read by its bare name is not captured.
            unseen_kinds: vec![SymbolKind::Variable, SymbolKind::Constant],
        }
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        Some(&self.discovery)
    }

    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        Some(&self.backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The grammar version the rules report is the one Cargo built, so upgrading the grammar
    /// cannot keep serving facts the old one produced.
    #[test]
    fn the_reported_typescript_grammar_version_is_the_locked_one() {
        let lock =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"))
                .expect("the workspace lock file");
        let entry = format!("name = \"{GRAMMAR_CRATE}\"\nversion = \"{GRAMMAR_VERSION}\"");
        assert!(
            lock.replace("\r\n", "\n").contains(&entry),
            "{entry} is not locked"
        );
    }

    /// The vendored grammar's generated sources, hashed when its version was last set:
    /// regenerating or patching it fails here until the `+crosscut.N` suffix is bumped in its
    /// `Cargo.toml` and in [`GRAMMAR_VERSION`] and the hash below is updated, so stored facts
    /// are never served from another grammar under the same version.
    #[test]
    fn the_vendored_typescript_grammar_is_the_one_its_version_names() {
        const HASHED_AT: &str = "0.23.2+crosscut.1";
        const HASH: &str = "c43e46087b7fef0e64a6ee7c38ebe82d606dec4d87c8e3cc4b0790767376879d";
        let root = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/tree-sitter-typescript/"
        );
        let mut hasher = blake3::Hasher::new();
        for file in [
            "typescript/src/parser.c",
            "typescript/src/scanner.c",
            "tsx/src/parser.c",
            "tsx/src/scanner.c",
            "common/scanner.h",
        ] {
            let bytes = std::fs::read(format!("{root}{file}")).expect("a vendored source");
            hasher.update(&bytes);
        }
        let hash = hasher.finalize().to_hex().to_string();
        assert_eq!(
            (GRAMMAR_VERSION, hash.as_str()),
            (HASHED_AT, HASH),
            "bump the grammar's version suffix, then record its hash"
        );
    }

    #[test]
    fn it_recognizes_typescript_files_and_offers_the_language_server_answers() {
        let plugin = TypeScriptPlugin::new(PathBuf::new());
        let own = WorkspacePath::new(&format!("src/File{}", EXTENSIONS[0].to_uppercase())).unwrap();
        assert!(plugin.recognizes(&own));
        assert!(!plugin.recognizes(&WorkspacePath::new("notes.txt").unwrap()));
        assert!(plugin.projects().is_some() && plugin.semantic().is_some());
        for operation in Operation::ALL {
            let availability = plugin.capabilities().get(operation);
            if SEMANTIC_OPERATIONS.contains(&operation) {
                assert_eq!(availability, Availability::Available);
            } else {
                assert!(matches!(
                    availability,
                    Availability::Unavailable { reason } if !reason.is_empty()
                ));
            }
        }
    }
}
