//! C++ and C extraction rules, from the Tree-sitter C++ grammar. Graph only: no project
//! discovery, no build and no language server, so nothing here depends on a compiler or on
//! how a project is built.
//!
//! A function declared in a header or a module interface and defined elsewhere is one symbol
//! ([`Signature::declares`]). A call's candidates are narrowed by what its text says: the
//! arguments given, the scope written before it, and the declared type of the value it is
//! made through. There is no preprocessor, overload resolution by type, or template
//! instantiation behind it.
//!
//! [`Signature::declares`]: crosscut_contracts::graph::Signature::declares

mod cmake;

use crosscut_contracts::analysis::{ArchitectureRules, EntryPointRule};
use crosscut_contracts::capability::CapabilitySet;
use crosscut_contracts::graph::{
    GrammarEntry, ParameterRules, StructuralRules, SymbolKind, TypedParameters,
};
use crosscut_contracts::plugin::{BuildLinks, LanguageId, LanguagePlugin, WalkExclusion};
use crosscut_contracts::project::ProjectDiscovery;
use crosscut_contracts::semantic::SemanticBackend;
use crosscut_contracts::settings::{SettingValue, SettingsProblem};
use crosscut_contracts::source::WorkspacePath;

/// The grammar crate the rules parse with, and its version as locked: the vendored copy in
/// `third_party/`, upstream's version with `+crosscut.N` for Crosscut's patches.
#[cfg(test)]
const GRAMMAR_CRATE: &str = "tree-sitter-cpp";
const GRAMMAR_VERSION: &str = "0.23.4+crosscut.1";
const TAGS_QUERY: &str = include_str!("../queries/tags.scm");
/// Bump when `queries/tags.scm`, [`BLANKED`], [`HOLDERS`] or [`parameters`] changes.
const RULES_VERSION: u32 = 3;
/// Sources, headers (C's too, which the C++ grammar reads) and module units.
const EXTENSIONS: &[&str] = &[
    "cpp", "cc", "cxx", "c++", "c", "h", "hpp", "hh", "hxx", "h++", "inl", "ipp", "tpp", "cppm",
    "ixx", "mpp", "cxxm", "ccm",
];

/// Macros the preprocessor removes that the grammar cannot place, outside directives.
const BLANKED: &[&str] = &[
    // Between `class` and its name: `class WIDGETS_EXPORT Widget {`.
    r"(?m)^[ \t]*(?:[^#\s][^\n]*?[^\w\n])?(?:class|struct|union)[ \t]+([A-Z][A-Z0-9_]{2,}(?:\([^()\n]*\))?)[ \t]+[A-Za-z_]\w*[ \t]*(?:final[ \t]*)?(?:[:{<\r\n]|$)",
    // Both before one declaration, of which the next pattern sees the last.
    r"\b([A-Z][A-Z0-9_]*_API)[ \t]+FORCEINLINE\b",
    r"\b(FORCEINLINE)[ \t]+[A-Z][A-Z0-9_]*_API\b",
    // An export macro or a forced inline before a declaration.
    r"(?m)^[ \t]*(?:[^#\s][^\n]*?[^\w\n])?([A-Z][A-Z0-9_]*_(?:API|EXPORT|ABI)|FORCEINLINE|FORCENOINLINE)\b[ \t]+[A-Za-z_~]",
    // A build macro that takes a declaration's place or adds to one: Unreal's forced inlines,
    // an enumerator's or parameter's metadata, and the body of a function that has none.
    r"\b(FORCEINLINE_DEBUGGABLE)\b",
    r"\b((?:UMETA|UPARAM)\((?:[^()\n]|\((?:[^()\n]|\([^()\n]*\))*\))*\))",
    r"\b(PURE_VIRTUAL\([^\n]*\))[ \t]*;",
    // An include of a file a macro names, which names none here.
    r"(?m)^[ \t]*(#[ \t]*include[ \t]+[A-Z][A-Z0-9_]*\([^\n]*\))",
    // What declares a delegate or an accessor from types, over several lines too.
    r"(?m)^[ \t]*((?:[A-Z][A-Z0-9_]*_API[ \t]+)?DECLARE_[A-Za-z0-9_]*\([^;{}()]*(?:\([^;{}()]*\)[^;{}()]*)*\))",
    // A Slate widget's arguments, whose first macro opens a struct and its constructor.
    r"(?m)^[ \t]*(SLATE_[A-Z_]*BEGIN_ARGS[A-Za-z_]*\([^\n]*\)[^{};]*\{[^{}]*\})",
    r"(?m)^[ \t]*([A-Z_]+_OPTIMIZATION)[ \t]*\r?$",
    // Any other macro call alone on its line with no semicolon, where what follows is neither
    // its body nor more of an expression.
    r"(?m)^[ \t]*([A-Z][A-Z0-9]*_[A-Za-z0-9_]*\((?:[^()\n]|\((?:[^()\n]|\([^()\n]*\))*\))*\))[ \t]*\r?\n\s*(?:[A-Za-z_#~}\[]|//|/\*|\z)",
    r"(?m)^[ \t]*([A-Z][A-Z0-9]*_[A-Za-z0-9_]*\((?:[^()\n]|\((?:[^()\n]|\([^()\n]*\))*\))*\))\s*\z",
    // Reflection and registration macros alone on their line, which take no semicolon.
    r"(?m)^[ \t]*((?:UCLASS|USTRUCT|UENUM|UINTERFACE|UFUNCTION|UPROPERTY|UDELEGATE|GENERATED_BODY|GENERATED_UCLASS_BODY|GENERATED_USTRUCT_BODY|Q_GADGET|Q_ENUM|CATCH_REGISTER_LISTENER|CATCH_REGISTER_REPORTER)\([^\n]*\)|Q_OBJECT)[ \t]*;?[ \t]*\r?$",
];

/// What Unreal puts before a type's name for what it is, and people leave out saying it.
const TYPE_PREFIXES: &[&str] = &["U", "A", "F", "E", "I", "T", "S"];

/// What holds one value and is used as it: `std::unique_ptr<Widget>` is a `Widget`.
const HOLDERS: &[&str] = &[
    "shared_ptr",
    "unique_ptr",
    "weak_ptr",
    "optional",
    "reference_wrapper",
    "TSharedPtr",
    "TSharedRef",
    "TWeakPtr",
    "TUniquePtr",
    "TObjectPtr",
    "TWeakObjectPtr",
    "TSubclassOf",
];

/// What a number is passed as, by the last word of its type.
const NUMBERS: &[&str] = &[
    "int",
    "float",
    "double",
    "char",
    "bool",
    "short",
    "long",
    "unsigned",
    "signed",
    "size_t",
    "ptrdiff_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "int8",
    "int16",
    "int32",
    "int64",
    "uint8",
    "uint16",
    "uint32",
    "uint64",
];

/// Registered by the daemon.
#[derive(Default)]
pub struct CppPlugin;

fn owned(words: &[&str]) -> Vec<String> {
    words.iter().map(|&word| word.to_owned()).collect()
}

fn parameters() -> ParameterRules {
    ParameterRules {
        optional: owned(&["optional_parameter_declaration"]),
        any_number: owned(&[
            "...",
            "variadic_parameter_declaration",
            "parameter_pack_expansion",
        ]),
        object: owned(&["explicit_object_parameter_declaration"]),
        empty: owned(&["(void)"]),
        typed: Some(TypedParameters {
            type_field: "type".to_owned(),
            value_field: "default_value".to_owned(),
            names: owned(&["identifier"]),
            scopes: owned(&["namespace_identifier", "::"]),
            references: owned(&["*", "&", "&&", "["]),
            pointers: owned(&["*", "["]),
            by_value: owned(&["const"]),
            qualifiers: owned(&["type_qualifier", "ref_qualifier"]),
            overriding: owned(&["virtual", "virtual_specifier"]),
        }),
        alike: owned(NUMBERS),
    }
}

impl LanguagePlugin for CppPlugin {
    fn id(&self) -> LanguageId {
        LanguageId("cpp".to_owned())
    }

    fn display_name(&self) -> String {
        "C++".to_owned()
    }

    fn recognizes(&self, path: &WorkspacePath) -> bool {
        let lower = path.comparison_key();
        EXTENSIONS
            .iter()
            .any(|ext| lower.rsplit_once('.').is_some_and(|(_, own)| own == *ext))
    }

    fn capabilities(&self) -> CapabilitySet {
        CapabilitySet::all_unavailable("C++ has no language server here; its graph is the index")
    }

    fn structural_rules(&self) -> Vec<StructuralRules> {
        vec![StructuralRules {
            dialect: "cpp".to_owned(),
            extensions: owned(EXTENSIONS),
            grammar: GrammarEntry(tree_sitter_cpp::LANGUAGE.into_raw()),
            grammar_version: GRAMMAR_VERSION.to_owned(),
            tags_query: TAGS_QUERY.to_owned(),
            parameters: parameters(),
            blanked: owned(BLANKED),
            holders: owned(HOLDERS),
            external: owned(&["std"]),
            type_prefixes: owned(TYPE_PREFIXES),
            injections: Vec::new(),
            rules_version: RULES_VERSION,
            implements_by_method_set: false,
            references_any_language: false,
        }]
    }

    fn walk_exclusions(&self) -> Vec<WalkExclusion> {
        Vec::new()
    }

    /// C++ has no settings of its own.
    fn check_settings(&self, table: &SettingValue) -> Vec<SettingsProblem> {
        match table {
            SettingValue::Table(entries) => entries
                .keys()
                .map(|key| SettingsProblem::new(key.clone(), "C++ takes no settings"))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn architecture(&self) -> ArchitectureRules {
        let entry = |kind: SymbolKind, name: &str, role: &str| EntryPointRule {
            kind: Some(kind),
            name: name.to_owned(),
            file: None,
            nested: true,
            role: role.to_owned(),
        };
        let other = |word: &str| SymbolKind::Other(word.to_owned());
        ArchitectureRules {
            package_manifests: owned(&["CMakeLists.txt", "*.Build.cs", "*.vcxproj", "meson.build"]),
            package_per_directory: false,
            entry_points: ["main", "wmain", "WinMain", "wWinMain", "DllMain"]
                .into_iter()
                .map(|name| entry(SymbolKind::Function, name, "program"))
                .chain([entry(other("test"), "*", "test")])
                .collect(),
            // A variable, enumerator or macro read by its bare name is not captured.
            unseen_kinds: vec![SymbolKind::Variable, SymbolKind::Constant, other("macro")],
        }
    }

    fn links(&self, root: &std::path::Path, known: Option<&BuildLinks>) -> BuildLinks {
        cmake::links(root, known)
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

    /// The grammar version the rules report is the one Cargo built, so upgrading the grammar
    /// cannot keep serving facts the old one produced.
    #[test]
    fn the_reported_cpp_grammar_version_is_the_locked_one() {
        let lock =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock"))
                .expect("the workspace lock file");
        let entry = format!("name = \"{GRAMMAR_CRATE}\"\nversion = \"{GRAMMAR_VERSION}\"");
        assert!(
            lock.replace("\r\n", "\n").contains(&entry),
            "{entry} is not locked"
        );
    }

    /// A regenerated grammar must take a new version, which keys the facts it gives.
    #[test]
    fn the_vendored_cpp_grammar_is_the_one_its_version_names() {
        const HASHED_AT: &str = "0.23.4+crosscut.1";
        const HASH: &str = "e1d2d06f95b93697fdd541fe18fd6a578a88b0e719b031e11dc525073700ae48";
        let tables = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/tree-sitter-cpp/src/parser.c"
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
    fn it_recognizes_sources_headers_and_module_units_and_has_no_backend() {
        let plugin = CppPlugin;
        for own in [
            "src/a.cpp",
            "include/a.H",
            "Core/Public/Core.cppm",
            "x.ixx",
            "c/z.c",
        ] {
            assert!(
                plugin.recognizes(&WorkspacePath::new(own).unwrap()),
                "{own}"
            );
        }
        for other in ["notes.txt", "cpp", "a.cs", "a.hlsl"] {
            assert!(
                !plugin.recognizes(&WorkspacePath::new(other).unwrap()),
                "{other}"
            );
        }
        assert!(plugin.projects().is_none() && plugin.semantic().is_none());
    }

    /// What each pattern of [`BLANKED`] takes out of a line, and lines it must leave whole.
    #[test]
    fn only_macros_the_grammar_cannot_place_are_blanked() {
        let taken = |line: &str| -> Vec<String> {
            BLANKED
                .iter()
                .flat_map(|pattern| {
                    regex::Regex::new(pattern)
                        .unwrap()
                        .captures_iter(line)
                        .map(|groups| groups[1].to_owned())
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        for (line, macro_text) in [
            ("class ENGINE_API AActor : public UObject", "ENGINE_API"),
            ("struct LLVM_NODISCARD Value {", "LLVM_NODISCARD"),
            ("ENGINE_API void Tick();", "ENGINE_API"),
            ("    static ENGINE_API int Count();", "ENGINE_API"),
            ("FORCEINLINE float Dot();", "FORCEINLINE"),
            ("    GENERATED_BODY()", "GENERATED_BODY()"),
            (
                "    UPROPERTY(EditAnywhere, meta = (Min = 0))",
                "UPROPERTY(EditAnywhere, meta = (Min = 0))",
            ),
        ] {
            assert!(
                taken(line).iter().any(|t| t == macro_text),
                "{line}: {:?}",
                taken(line)
            );
        }
        for line in [
            "#define ENGINE_API __declspec(dllexport)",
            "    FLAG_READ",
            "class RGB {",
            "struct AABB Box;",
            "    MAX(a, b)",
            "int USER_API = 3;",
        ] {
            assert_eq!(taken(line), Vec::<String>::new(), "{line}");
        }
    }
}
