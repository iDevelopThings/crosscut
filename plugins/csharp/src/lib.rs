//! C# extraction rules, solution discovery and Roslyn support.
//!
//! Use the selected checkout and solution when configuring the semantic backend.

pub mod server;

use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::{GrammarEntry, StructuralRules};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;

/// The grammar crate the rules parse with, and its version as locked.
#[cfg(test)]
const GRAMMAR_CRATE: &str = "tree-sitter-c-sharp";
const GRAMMAR_VERSION: &str = "0.24.0";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
/// Bump when `queries/tags.scm` changes.
const RULES_VERSION: u32 = 2;
const EXTENSIONS: &[&str] = &[".cs"];
const TREES: &[&str] = &["bin", "obj"];
/// The files `solution` may name: a solution, a solution filter or one project.
const SOLUTION_EXTENSIONS: &[&str] = &[".sln", ".slnx", ".slnf", ".csproj"];

/// Registered by the daemon. Every operation is unavailable until its backend lands.
pub struct CSharpPlugin;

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

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("the C# backend is not implemented yet")
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        vec![StructuralRules {
            dialect: "csharp".to_owned(),
            extensions: vec!["cs".to_owned()],
            grammar: GrammarEntry(tree_sitter_c_sharp::LANGUAGE.into_raw()),
            grammar_version: GRAMMAR_VERSION.to_owned(),
            tags_query: TAGS_QUERY.to_owned(),
            rules_version: RULES_VERSION,
        }]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        TREES
            .iter()
            .map(|&name| WalkExclusion::Tree(name.to_owned()))
            .collect()
    }

    /// `solution`: the solution, solution filter or project file the view loads, relative to
    /// the workspace root. Also the shared `server` block.
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        crosscut_lsp::settings::check_table(table, &["solution"], &|_, value| {
            let Some(text) = value.as_str() else {
                return Some(format!("is {}, not a string", value.kind()));
            };
            let Ok(path) = WorkspacePath::new(text) else {
                return Some("is not a relative path inside the workspace".into());
            };
            let key = path.comparison_key();
            (!SOLUTION_EXTENSIONS.iter().any(|ext| key.ends_with(ext))).then(|| {
                format!(
                    "names neither a solution nor a project: {}",
                    SOLUTION_EXTENSIONS.join(", ")
                )
            })
        })
    }

    fn projects(&self) -> Option<&dyn ProjectDiscovery> {
        None
    }

    fn semantic(&self) -> Option<&dyn SemanticBackend> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::capability::{Availability, Operation};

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

    #[test]
    fn the_settings_table_takes_a_solution_or_project_file_and_the_server_block() {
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
            assert_eq!(CSharpPlugin.check_settings(&solution(valid)), [], "{valid}");
        }
        let problems = |value: &SettingValue| -> Vec<String> {
            CSharpPlugin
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
    }

    #[test]
    fn stub_recognizes_its_files_and_reports_every_operation_unavailable_with_a_reason() {
        let plugin = CSharpPlugin;
        let own = WorkspacePath::new(&format!("src/File{}", EXTENSIONS[0].to_uppercase())).unwrap();
        assert!(plugin.recognizes(&own));
        assert!(!plugin.recognizes(&WorkspacePath::new("notes.txt").unwrap()));
        for operation in Operation::ALL {
            assert!(matches!(
                plugin.capabilities().get(operation),
                Availability::Unavailable { reason } if !reason.is_empty()
            ));
        }
    }
}
