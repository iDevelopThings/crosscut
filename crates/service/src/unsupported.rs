//! Files no language plugin owns: their symbols and edges are not indexed. They are reported
//! as information beside an answer, by extension, and do not make its coverage partial.

use std::collections::BTreeMap;
use std::sync::Arc;

use crosscut_contracts::graph::UnsupportedFiles;
use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::source::WorkspacePath;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_counted_per_extension_most_first() {
        let paths: Vec<WorkspacePath> = ["a.ps1", "b.PS1", "c.ps1", "d.c", "Makefile"]
            .iter()
            .map(|n| WorkspacePath::new(n).unwrap())
            .collect();
        let listed = summary(&paths);
        assert_eq!(listed.len(), 3);
        assert_eq!((listed[0].extension.as_str(), listed[0].files), (".ps1", 3));
        assert_eq!(listed[0].example.as_str(), "a.ps1");
    }
}
