//! Files no language plugin owns: their symbols and edges are not indexed, so an answer that
//! lists or measures them is partial, not complete.

use std::collections::BTreeMap;
use std::sync::Arc;

use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::graph::UnsupportedFiles;
use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::source::WorkspacePath;

/// How many unsupported files are named one by one; more are summed up per extension.
const NAMED: usize = 3;

/// Whether no plugin recognizes `path`.
pub(crate) fn unowned(plugins: &[Arc<dyn LanguagePlugin>], path: &WorkspacePath) -> bool {
    !plugins.iter().any(|plugin| plugin.recognizes(path))
}

/// The extension of `path`'s file name in lower case, with its dot; empty for none.
fn extension(path: &WorkspacePath) -> String {
    let name = path.as_str().rsplit('/').next().unwrap_or_default();
    match name.rfind('.') {
        Some(at) if at > 0 => name[at..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// Most extensions a coverage report lists.
pub(crate) const LISTED_EXTENSIONS: usize = 20;

/// `paths`, in path order, counted by extension: most files first, then by extension, at most
/// [`LISTED_EXTENSIONS`].
pub(crate) fn summary(paths: &[WorkspacePath]) -> Vec<UnsupportedFiles> {
    let mut by_extension: BTreeMap<String, (u64, &WorkspacePath)> = BTreeMap::new();
    for path in paths {
        by_extension
            .entry(extension(path))
            .and_modify(|(files, _)| *files += 1)
            .or_insert((1, path));
    }
    let mut listed: Vec<UnsupportedFiles> = by_extension
        .into_iter()
        .map(|(extension, (files, example))| UnsupportedFiles {
            extension,
            files,
            example: example.clone(),
        })
        .collect();
    listed.sort_by_key(|entry| std::cmp::Reverse(entry.files));
    listed.truncate(LISTED_EXTENSIONS);
    listed
}

const ADVICE: &str = "its symbols and edges are not indexed; use text search";

/// The gaps for `paths`, none of which a plugin owns: one per file when there are few, else
/// one per extension with a count (a lone file of its extension is named).
pub(crate) fn gaps(paths: &[WorkspacePath]) -> Vec<CoverageGap> {
    let gap = |path: Option<WorkspacePath>, detail: String| CoverageGap {
        reason: GapReason::UnsupportedLanguage,
        path,
        detail,
    };
    if paths.len() <= NAMED {
        return paths
            .iter()
            .map(|path| {
                gap(
                    Some(path.clone()),
                    format!("Crosscut has no language for this file: {ADVICE}"),
                )
            })
            .collect();
    }
    let mut by_extension: BTreeMap<String, Vec<&WorkspacePath>> = BTreeMap::new();
    for path in paths {
        by_extension.entry(extension(path)).or_default().push(path);
    }
    by_extension
        .into_iter()
        .map(|(extension, files)| match files.as_slice() {
            [only] => gap(
                Some((*only).clone()),
                format!("Crosscut has no language for this file: {ADVICE}"),
            ),
            [first, ..] => {
                let kind = if extension.is_empty() {
                    "files with no extension".to_owned()
                } else {
                    format!("`{extension}` files")
                };
                gap(
                    None,
                    format!(
                        "Crosscut has no language for {} {kind} (first: `{}`): {ADVICE}",
                        files.len(),
                        first.as_str()
                    ),
                )
            }
            [] => unreachable!("a group holds a file"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<WorkspacePath> {
        names
            .iter()
            .map(|n| WorkspacePath::new(n).unwrap())
            .collect()
    }

    #[test]
    fn a_few_files_are_named_and_many_are_counted_per_extension() {
        let few = gaps(&paths(&["a/x.ps1", "b.c"]));
        assert_eq!(few.len(), 2);
        assert_eq!(few[0].path, Some(WorkspacePath::new("a/x.ps1").unwrap()));
        let many = gaps(&paths(&["a.ps1", "b.PS1", "c.ps1", "d.c", "Makefile"]));
        assert_eq!(many.len(), 3);
        let ps1 = many.iter().find(|g| g.detail.contains("`.ps1`")).unwrap();
        assert!(ps1.path.is_none() && ps1.detail.contains("3 `.ps1` files"));
        assert!(
            many.iter()
                .any(|g| g.path.as_ref().is_some_and(|p| p.as_str() == "d.c"))
        );
        assert!(
            many.iter()
                .all(|g| g.reason == GapReason::UnsupportedLanguage)
        );
    }
}
