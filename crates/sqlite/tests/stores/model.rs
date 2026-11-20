//! A brute-force model of views and lookups, computed in the test from the same inputs the
//! store gets, and the checks that compare a store's paged answers with it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crosscut_contracts::graph::{FactKey, FileFacts};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{GapFile, GapKind, IndexCounts, SymbolIndex, ViewStore};

use crate::support::cx;

/// The files of one view, by path.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ViewModel(pub BTreeMap<WorkspacePath, FileEntry>);

impl ViewModel {
    pub fn of(files: &[FileEntry]) -> Self {
        Self(files.iter().map(|f| (f.path.clone(), f.clone())).collect())
    }

    pub fn apply(&mut self, changes: &[FileChange]) {
        for change in changes {
            match change {
                FileChange::Upsert(file) => {
                    self.0.insert(file.path.clone(), file.clone());
                }
                FileChange::Remove(path) => {
                    self.0.remove(path);
                }
            }
        }
    }

    pub fn applied(&self, changes: &[FileChange]) -> Self {
        let mut next = self.clone();
        next.apply(changes);
        next
    }

    /// Files beneath `under` after `after`, in path order.
    pub fn entries(
        &self,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
    ) -> Vec<FileEntry> {
        self.0
            .values()
            .filter(|f| under.is_none_or(|d| beneath(&f.path, d)))
            .filter(|f| after.is_none_or(|a| f.path > *a))
            .cloned()
            .collect()
    }

    /// The minimal overlay of this view on `base`, in path order.
    pub fn overlay_on(&self, base: &ViewModel) -> Vec<FileChange> {
        let paths: BTreeSet<&WorkspacePath> = self.0.keys().chain(base.0.keys()).collect();
        paths
            .into_iter()
            .filter_map(|path| match (self.0.get(path), base.0.get(path)) {
                (Some(mine), Some(theirs)) if mine == theirs => None,
                (Some(mine), _) => Some(FileChange::Upsert(mine.clone())),
                (None, Some(_)) => Some(FileChange::Remove(path.clone())),
                (None, None) => None,
            })
            .collect()
    }

    /// Every directory that holds a file, at any depth.
    pub fn directories(&self) -> BTreeSet<WorkspacePath> {
        let mut dirs = BTreeSet::new();
        for path in self.0.keys() {
            let text = path.as_str();
            for (at, _) in text.match_indices('/') {
                dirs.insert(WorkspacePath::new(&text[..at]).unwrap());
            }
        }
        dirs
    }
}

pub fn beneath(path: &WorkspacePath, dir: &WorkspacePath) -> bool {
    path.as_str()
        .strip_prefix(dir.as_str())
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Reads all of a revision's files beneath `under` in pages of `limit`, checking that every
/// page but the last is full and the pages continue each other.
pub fn page_all(
    views: &dyn ViewStore,
    revision: WorkspaceRevision,
    under: Option<&WorkspacePath>,
    limit: u32,
) -> Vec<FileEntry> {
    let mut all: Vec<FileEntry> = Vec::new();
    loop {
        let after = all.last().map(|f| f.path.clone());
        let page = views
            .entries(&cx(), revision, under, after.as_ref(), limit)
            .unwrap();
        assert!(page.len() <= limit as usize);
        let done = page.len() < limit as usize;
        all.extend(page);
        if done {
            return all;
        }
    }
}

/// Checks every read of the view store for `revision` against `model`, whose base is
/// `base`: `entry` for each path of either and one of neither, `entries` paged with small
/// limits with and without `under`, from a cursor between and beyond paths, `overlay`
/// paged, and the file total.
pub fn assert_view(
    views: &dyn ViewStore,
    index: &dyn SymbolIndex,
    revision: WorkspaceRevision,
    model: &ViewModel,
    base: &ViewModel,
) {
    let at = format!("revision {}", revision.sequence);
    for path in model.0.keys().chain(base.0.keys()) {
        let got = views.entry(&cx(), revision, path).unwrap();
        assert_eq!(got.as_ref(), model.0.get(path), "{at}: entry {path}");
    }
    let absent = WorkspacePath::new("zz/never/here").unwrap();
    assert_eq!(views.entry(&cx(), revision, &absent).unwrap(), None);
    for limit in [1, 2, 3, 1024] {
        assert_eq!(
            page_all(views, revision, None, limit),
            model.entries(None, None),
            "{at}: entries in pages of {limit}"
        );
    }
    for dir in model.directories() {
        for limit in [1, 2, 1024] {
            assert_eq!(
                page_all(views, revision, Some(&dir), limit),
                model.entries(Some(&dir), None),
                "{at}: entries under {dir} in pages of {limit}"
            );
        }
    }
    // A cursor between paths, one on a path, and one beyond every path.
    for after in ["", "a", "m", "zzzz"]
        .into_iter()
        .filter_map(|t| WorkspacePath::new(t).ok())
        .chain(model.0.keys().cloned())
    {
        let got = views
            .entries(&cx(), revision, None, Some(&after), 1024)
            .unwrap();
        assert_eq!(
            got,
            model.entries(None, Some(&after)),
            "{at}: after {after}"
        );
    }
    let expected = model.overlay_on(base);
    for limit in [1, 2, 1024] {
        let mut got: Vec<FileChange> = Vec::new();
        loop {
            let after = got.last().map(|c| match c {
                FileChange::Upsert(f) => f.path.clone(),
                FileChange::Remove(p) => p.clone(),
            });
            let page = views
                .overlay(&cx(), revision, after.as_ref(), limit)
                .unwrap();
            let done = page.len() < limit as usize;
            got.extend(page);
            if done {
                break;
            }
        }
        assert_eq!(got, expected, "{at}: overlay in pages of {limit}");
    }
    assert_eq!(
        index.counts(&cx(), revision).unwrap().files,
        model.0.len() as u64,
        "{at}: files"
    );
}

/// What the store knows of facts, for the model: the stored records by key.
#[derive(Default)]
pub struct FactsModel(pub HashMap<FactKey, FileFacts>);

impl FactsModel {
    pub fn of(&self, file: &FileEntry) -> Option<&FileFacts> {
        file.fact_key().and_then(|key| self.0.get(&key))
    }

    /// Totals for a view all of whose stored facts are posted.
    pub fn counts(&self, view: &ViewModel) -> IndexCounts {
        let mut counts = IndexCounts {
            files: view.0.len() as u64,
            ..IndexCounts::default()
        };
        for file in view.0.values() {
            if let Some(facts) = self.of(file) {
                counts.indexed += 1;
                if !facts.error_ranges.is_empty() {
                    counts.with_parse_errors += 1;
                }
            }
        }
        counts
    }

    /// Gaps of a view all of whose stored facts are posted, in path order: files with a
    /// profile whose facts are missing or record unreadable ranges.
    pub fn gaps(&self, view: &ViewModel, under: Option<&WorkspacePath>) -> Vec<GapFile> {
        view.entries(under, None)
            .into_iter()
            .filter(|file| file.extraction.is_some())
            .filter_map(|file| {
                let kind = match self.of(&file) {
                    None => GapKind::NotIndexed,
                    Some(facts) if !facts.error_ranges.is_empty() => GapKind::ParseErrors,
                    Some(_) => return None,
                };
                Some(GapFile { file, kind })
            })
            .collect()
    }

    /// `(path, index)` of every definition in the view that `keep` accepts, sorted.
    pub fn definitions(
        &self,
        view: &ViewModel,
        keep: impl Fn(&crosscut_contracts::graph::DefinitionFact) -> bool,
    ) -> Vec<(String, u32)> {
        let mut found = Vec::new();
        for file in view.0.values() {
            if let Some(facts) = self.of(file) {
                for (i, d) in (0..).zip(&facts.definitions) {
                    if keep(d) {
                        found.push((file.path.to_string(), i));
                    }
                }
            }
        }
        found.sort();
        found
    }

    /// `(path, index)` of every reference in the view that `keep` accepts, sorted.
    pub fn references(
        &self,
        view: &ViewModel,
        keep: impl Fn(&crosscut_contracts::graph::ReferenceFact) -> bool,
    ) -> Vec<(String, u32)> {
        let mut found = Vec::new();
        for file in view.0.values() {
            if let Some(facts) = self.of(file) {
                for (i, r) in (0..).zip(&facts.references) {
                    if keep(r) {
                        found.push((file.path.to_string(), i));
                    }
                }
            }
        }
        found.sort();
        found
    }
}
