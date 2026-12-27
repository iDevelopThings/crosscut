//! C# extraction rules, project discovery and the compiler-backed backend (ADR 0005).
//!
//! A view on an unchanged base checkout is served by the C# worker Crosscut ships, one
//! process per base solution ([`worker`]); a view whose semantic inputs changed is served by a
//! dedicated `roslyn-language-server` on its own checkout ([`server`]).

mod backend;
mod discovery;
mod restore;
pub mod server;
mod settings;
pub mod worker;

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
const GRAMMAR_CRATE: &str = "tree-sitter-c-sharp";
const GRAMMAR_VERSION: &str = "0.24.0+crosscut.1";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
/// Bump when `queries/tags.scm` changes.
const RULES_VERSION: u32 = 4;
const EXTENSIONS: &[&str] = &[".cs"];
/// Variables MSBuild would read as global properties, cleared on every process that builds,
/// restores or loads a project. A Visual Studio developer prompt sets `Platform=x64`, which a
/// daemon started from it passes on, and MSBuild then asks a solution of only `Any CPU` for
/// `Debug|x64` and fails (MSB4126). An empty value is unset to MSBuild; the project's
/// `server.environment` still overrides it for the language server.
const CLEARED_BUILD_ENVIRONMENT: &[(&str, &str)] = &[("Platform", "")];
const TREES: &[&str] = &["bin", "obj"];

/// What [`CSharpPlugin`] answers through its worker.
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
pub struct CSharpPlugin {
    discovery: Discovery,
    backend: Backend,
}

impl CSharpPlugin {
    /// Each server process gets a log directory beneath `logs`.
    pub fn new(logs: PathBuf) -> Self {
        Self {
            discovery: Discovery::default(),
            backend: Backend::new(logs),
        }
    }
}

impl LanguagePlugin for CSharpPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("csharp".to_owned())
    }

    fn display_name(&self) -> String {
        "C#".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
    }

    /// The operations the service routes to the C# worker; generated text is read through
    /// a location one of them returned.
    fn capabilities(&self) -> CapabilitySet {
        let mut set = CapabilitySet::all_unavailable(
            "the service routes only the language-server answers to the C# backend",
        );
        for operation in SEMANTIC_OPERATIONS {
            set.set(operation, Availability::Available);
        }
        set
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        vec![StructuralRules {
            dialect: "csharp".to_owned(),
            extensions: vec!["cs".to_owned()],
            grammar: GrammarEntry(tree_sitter_c_sharp::LANGUAGE.into_raw()),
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
        }]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        TREES
            .iter()
            .map(|&name| WalkExclusion::Tree(name.to_owned()))
            .collect()
    }

    /// `solution`, `build`, `restore`, `inputs` and the shared `server` block (ADR 0004 §2,
    /// ADR 0005 §2–4).
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        settings::check(table)
    }

    fn architecture(&self) -> ArchitectureRules {
        ArchitectureRules {
            // A project is the directory of its project file.
            package_manifests: vec!["*.csproj".into()],
            package_per_directory: false,
            entry_points: vec![EntryPointRule {
                kind: Some(SymbolKind::Method),
                name: "Main".into(),
                file: None,
                nested: true,
                role: "program".into(),
            }],
            // A field or variable read by a bare name not in PascalCase is not captured.
            unseen_kinds: vec![SymbolKind::Field, SymbolKind::Variable],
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

    fn plugin() -> CSharpPlugin {
        CSharpPlugin::new(PathBuf::new())
    }

    /// The grammar version the rules report is the one Cargo built, so upgrading the grammar
    /// cannot keep serving facts the old one produced.
    #[test]
    fn the_reported_csharp_grammar_version_is_the_locked_one() {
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
    fn the_vendored_csharp_grammar_is_the_one_its_version_names() {
        const HASHED_AT: &str = "0.24.0+crosscut.1";
        const HASH: &str = "1926fde88e388d37aa73f9c2e9d5738f2b41be49743644c8c31ba2418b50eb22";
        let root = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/tree-sitter-c-sharp/"
        );
        let mut hasher = blake3::Hasher::new();
        for file in ["src/parser.c", "src/scanner.c"] {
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
    fn the_settings_table_takes_a_solution_builds_restores_inputs_and_the_server_block() {
        let table = |entries: &[(&str, SettingValue)]| {
            SettingValue::Table(
                entries
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
            )
        };
        let solution = |text: &str| table(&[("solution", SettingValue::String(text.into()))]);
        for valid in [
            ".lsp/Kiln.All.slnx",
            "App.SLN",
            "src/App/App.csproj",
            "All.slnf",
        ] {
            assert_eq!(plugin().check_settings(&solution(valid)), [], "{valid}");
        }
        let problems = |value: &SettingValue| -> Vec<String> {
            plugin()
                .check_settings(value)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        for outside in ["../App.sln", "C:/App.sln", ""] {
            assert_eq!(
                problems(&solution(outside)),
                ["solution: is not a relative path inside the workspace"],
                "{outside}"
            );
        }
        assert_eq!(
            problems(&solution("README.md")),
            ["solution: names neither a solution nor a project: .sln, .slnx, .slnf, .csproj"]
        );
        assert_eq!(
            problems(&table(&[
                ("solution", SettingValue::Integer(1)),
                ("solutions", SettingValue::Boolean(true)),
                ("server", SettingValue::String("x".into())),
            ])),
            [
                "server: is a string, not a table",
                "solution: is an integer, not a string",
                "solutions: is not a known key",
            ]
        );
        let strings = |items: &[&str]| {
            SettingValue::Array(
                items
                    .iter()
                    .map(|s| SettingValue::String((*s).into()))
                    .collect(),
            )
        };
        let valid = table(&[
            (
                "build",
                strings(&["GameEngine.slnx", "tools/Tool.csproj", ".lsp/Layout.proj"]),
            ),
            (
                "restore",
                strings(&["samples/*/*.slnx", "samples/**/*.SLN"]),
            ),
            (
                "inputs",
                strings(&["**/project.kiln.json", "!skip.json", r"\#hash"]),
            ),
            (
                "copy",
                strings(&["samples/*/.kiln/Kiln.Plugins.targets", "gen/?.props"]),
            ),
            ("additional_file_extensions", strings(&[".hlsl", ".hlsli"])),
        ]);
        assert_eq!(problems(&valid), Vec::<String>::new());
        assert_eq!(
            problems(&table(&[
                ("build", strings(&["../Up.slnx", "README.md"])),
                ("solution", SettingValue::String(".lsp/Layout.proj".into())),
                (
                    "restore",
                    SettingValue::Array(vec![SettingValue::Integer(2)])
                ),
                ("inputs", strings(&["# comment", "trailing ", ""])),
                (
                    "copy",
                    strings(&["../up.targets", "**/x.targets", "gen/[ab].props"])
                ),
                (
                    "additional_file_extensions",
                    strings(&["hlsl", ".", "*.hlsl"])
                ),
            ])),
            [
                "additional_file_extensions[0]: is not an extension with its leading dot, such as `.hlsl`",
                "additional_file_extensions[1]: is not an extension with its leading dot, such as `.hlsl`",
                "additional_file_extensions[2]: is not an extension with its leading dot, such as `.hlsl`",
                "build[0]: is not a relative path inside the workspace",
                "build[1]: names neither a solution nor a project: .sln, .slnx, .slnf, .csproj, .proj",
                "copy[0]: is not a relative path inside the workspace",
                "copy[1]: holds `**`; name each directory, with `*` for any one",
                "copy[2]: holds `[`; only `*` and `?` match, each within one segment",
                r"inputs[0]: is a comment in gitignore syntax; write \# for a leading #",
                "inputs[1]: ends with white space, which gitignore syntax drops",
                "inputs[2]: is an empty pattern",
                "restore[0]: is an integer, not a string",
                "solution: names neither a solution nor a project: .sln, .slnx, .slnf, .csproj",
            ]
        );
        assert_eq!(
            problems(&table(&[("inputs", SettingValue::String("*.json".into()))])),
            ["inputs: is a string, not an array"]
        );
    }

    #[test]
    fn it_recognizes_its_files_and_offers_the_language_server_answers() {
        let plugin = plugin();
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
