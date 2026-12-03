//! The plugin's table of `crosscut.toml` (ADR 0004 §2, ADR 0005 §2–4): `solution`, `build`,
//! `restore`, `inputs`, `copy` and `additional_file_extensions`, beside the shared `server`
//! block.

use crosscut_contracts::settings::{SettingValue, SettingsProblem, unusable_pattern};
use crosscut_contracts::source::WorkspacePath;

/// The files `solution` may name: a solution, a solution filter or one project.
pub(crate) const SOLUTION_EXTENSIONS: &[&str] = &[".sln", ".slnx", ".slnf", ".csproj"];

/// The files `build` and `restore` may name: those, or any MSBuild project (`.proj`), since a
/// prepare step only runs `dotnet build` or `dotnet restore` on it and the view never loads it.
const PREPARE_EXTENSIONS: &[&str] = &[".sln", ".slnx", ".slnf", ".csproj", ".proj"];

const KEYS: &[&str] = &[
    "solution",
    "build",
    "restore",
    "inputs",
    "copy",
    "additional_file_extensions",
];

/// A table as the plugin reads it. The table was checked when the file was read, so a value
/// of the wrong kind is skipped here, not reported again.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Table {
    /// What the view loads; it wins over the project discovery would choose.
    pub solution: Option<WorkspacePath>,
    /// Built, in order, before a base checkout loads; each a path or a pattern.
    pub build: Vec<String>,
    /// Restored, in order, after the builds.
    pub restore: Vec<String>,
    /// Further files the repository's MSBuild code or generators read from disk, in
    /// gitignore syntax.
    pub inputs: Vec<String>,
    /// Untracked files copied into a base checkout from the checkout that asks for it,
    /// before the restore and builds: each a path whose segments may hold `*` and `?`.
    pub copy: Vec<String>,
}

/// Whether `key`, a lower-cased path, ends with an extension `additional_file_extensions`
/// names: an `AdditionalFiles` item generators read, whose changes go to the worker as
/// documents (ADR 0005 §6). Reads that key alone, since it runs per changed file.
pub(crate) fn is_additional_file(table: &SettingValue, key: &str) -> bool {
    let Some(SettingValue::Array(items)) = table
        .as_table()
        .and_then(|entries| entries.get("additional_file_extensions"))
    else {
        return false;
    };
    items.iter().filter_map(SettingValue::as_str).any(|ext| {
        key.len() >= ext.len()
            && key.as_bytes()[key.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
    })
}

impl Table {
    pub fn of(table: &SettingValue) -> Self {
        let Some(entries) = table.as_table() else {
            return Self::default();
        };
        let strings = |key: &str| -> Vec<String> {
            match entries.get(key) {
                Some(SettingValue::Array(items)) => items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            }
        };
        Self {
            solution: entries
                .get("solution")
                .and_then(SettingValue::as_str)
                .and_then(|text| WorkspacePath::new(text).ok()),
            build: strings("build"),
            restore: strings("restore"),
            inputs: strings("inputs"),
            copy: strings("copy"),
        }
    }
}

/// Every problem with the table: see [`Table`] for the keys.
pub(crate) fn check(table: &SettingValue) -> Vec<SettingsProblem> {
    let problems = std::cell::RefCell::new(Vec::new());
    let found = crosscut_lsp::settings::check_table(table, KEYS, &|key, value| match key {
        "solution" => {
            let Some(text) = value.as_str() else {
                return Some(format!("is {}, not a string", value.kind()));
            };
            solution_problem(text, SOLUTION_EXTENSIONS)
        }
        _ => {
            let SettingValue::Array(items) = value else {
                return Some(format!("is {}, not an array", value.kind()));
            };
            for (at, item) in items.iter().enumerate() {
                let message = match item.as_str() {
                    None => Some(format!("is {}, not a string", item.kind())),
                    Some(text) if key == "inputs" => unusable_pattern(text).map(str::to_owned),
                    Some(text) if key == "copy" => copy_problem(text),
                    Some(text) if key == "additional_file_extensions" => extension_problem(text),
                    Some(text) => solution_problem(text, PREPARE_EXTENSIONS),
                };
                if let Some(message) = message {
                    problems
                        .borrow_mut()
                        .push(SettingsProblem::new(format!("{key}[{at}]"), message));
                }
            }
            None
        }
    });
    let mut problems = problems.into_inner();
    problems.extend(found);
    problems.sort_by_key(ToString::to_string);
    problems
}

/// Why `text` cannot name a file ending in one of `extensions`, or a pattern of them, inside
/// the workspace.
fn solution_problem(text: &str, extensions: &[&str]) -> Option<String> {
    let Ok(path) = WorkspacePath::new(text) else {
        return Some("is not a relative path inside the workspace".into());
    };
    let key = path.comparison_key();
    (!extensions.iter().any(|ext| key.ends_with(ext))).then(|| {
        format!(
            "names neither a solution nor a project: {}",
            extensions.join(", ")
        )
    })
}

/// Why `text` cannot be a file extension: a dot then at least one character, with no path
/// separator or pattern.
fn extension_problem(text: &str) -> Option<String> {
    let valid =
        text.len() > 1 && text.starts_with('.') && !text.contains(['/', '\\', '*', '?', '[']);
    (!valid).then(|| "is not an extension with its leading dot, such as `.hlsl`".into())
}

/// Why `text` cannot name untracked files to copy into a base: a relative path inside the
/// workspace whose segments may hold `*` and `?`, each within its segment.
fn copy_problem(text: &str) -> Option<String> {
    if WorkspacePath::new(text).is_err() {
        return Some("is not a relative path inside the workspace".into());
    }
    if text.split('/').any(|segment| segment.contains("**")) {
        return Some("holds `**`; name each directory, with `*` for any one".into());
    }
    text.contains('[')
        .then(|| "holds `[`; only `*` and `?` match, each within one segment".into())
}

/// Whether an entry of `build` or `restore` is a pattern rather than one path.
pub(crate) fn is_pattern(entry: &str) -> bool {
    entry.contains(['*', '?', '['])
}
