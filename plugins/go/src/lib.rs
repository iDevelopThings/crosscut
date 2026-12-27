//! Go extraction rules, project discovery and the gopls backend (ADR 0003 §2).
//!
//! Every view is a session of one `gopls serve` daemon ([`server`]): rooted at the shared
//! base checkout when its semantic inputs are unchanged, else at its own checkout. Build
//! flags reach gopls through the project's `server` environment (`GOFLAGS`).

mod backend;
mod discovery;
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
const GRAMMAR_CRATE: &str = "tree-sitter-go";
const GRAMMAR_VERSION: &str = "0.25.0+crosscut.1";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
/// Bump when `queries/tags.scm` changes.
const RULES_VERSION: u32 = 3;
const EXTENSIONS: &[&str] = &[".go"];
/// Vendored modules: Go source, but not this module's, and other tools may read it.
const OWN_FILES: &[&str] = &["vendor"];

/// What [`GoPlugin`] answers through gopls.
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
pub struct GoPlugin {
    discovery: Discovery,
    backend: Backend,
}

impl GoPlugin {
    /// Each gopls daemon gets a log directory beneath `logs`.
    pub fn new(logs: PathBuf) -> Self {
        Self {
            discovery: Discovery::default(),
            backend: Backend::new(logs),
        }
    }
}

impl LanguagePlugin for GoPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("go".to_owned())
    }

    fn display_name(&self) -> String {
        "Go".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable(
            "the service routes only the language-server answers to gopls",
        );
        for operation in SEMANTIC_OPERATIONS {
            set.set(operation, Availability::Available);
        }
        set
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        vec![StructuralRules {
            dialect: "go".to_owned(),
            extensions: vec!["go".to_owned()],
            grammar: GrammarEntry(tree_sitter_go::LANGUAGE.into_raw()),
            grammar_version: GRAMMAR_VERSION.to_owned(),
            tags_query: TAGS_QUERY.to_owned(),
            parameters: ParameterRules::default(),
            blanked: Vec::new(),
            holders: Vec::new(),
            external: Vec::new(),
            type_prefixes: Vec::new(),
            rules_version: RULES_VERSION,
            injections: Vec::new(),
            implements_by_method_set: true,
            references_any_language: false,
        }]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        OWN_FILES
            .iter()
            .map(|&name| WalkExclusion::OwnFiles(name.to_owned()))
            .collect()
    }

    /// Only the shared `server` block (ADR 0004 §2).
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        crosscut_lsp::settings::check_table(table, &[], &|_, _| None)
    }

    fn architecture(&self) -> ArchitectureRules {
        ArchitectureRules {
            package_manifests: vec!["go.mod".into()],
            // A Go package is its directory.
            package_per_directory: true,
            entry_points: [
                ("main", None, "program"),
                ("init", None, "program"),
                ("Test*", Some("*_test.go"), "test"),
                ("Benchmark*", Some("*_test.go"), "test"),
                ("Fuzz*", Some("*_test.go"), "test"),
                ("Example*", Some("*_test.go"), "test"),
            ]
            .into_iter()
            .map(|(name, file, role)| EntryPointRule {
                kind: Some(SymbolKind::Function),
                name: name.into(),
                file: file.map(str::to_owned),
                nested: false,
                role: role.into(),
            })
            .collect(),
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
    fn the_reported_go_grammar_version_is_the_locked_one() {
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
    fn the_vendored_go_grammar_is_the_one_its_version_names() {
        const HASHED_AT: &str = "0.25.0+crosscut.1";
        const HASH: &str = "82d3a7aff0c5ec3a5859a6544a35e3cbd3c415e8ff83d7bfb74452cc9750d03c";
        let tables = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/tree-sitter-go/src/parser.c"
        );
        let bytes = std::fs::read(tables).expect("the vendored parser");
        let hash = blake3::hash(&bytes).to_hex().to_string();
        assert_eq!(
            (GRAMMAR_VERSION, hash.as_str()),
            (HASHED_AT, HASH),
            "bump the grammar's version suffix, then record its hash"
        );
    }

    #[test]
    fn it_recognizes_go_files_and_offers_the_language_server_answers() {
        let plugin = GoPlugin::new(PathBuf::new());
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
