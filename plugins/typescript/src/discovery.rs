//! Project discovery and semantic inputs (ADR 0003 §2, §4).
//!
//! Either server (typescript-language-server or `tsc --lsp`) serves a whole checkout from one
//! process rooted at it, finding the `tsconfig.json` of each file it opens. So a checkout is
//! one project, anchored at its outermost `tsconfig.json`, else `jsconfig.json`, else
//! `package.json`.
//!
//! The inputs are the files that shape what tsserver loads or a package install puts in
//! `node_modules`: project files, package manifests and lockfiles. They and every JSON file
//! are read from disk rather than as documents, since a module may import JSON
//! (`resolveJsonModule`). A scan is kept per revision.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::project::{ProjectCandidate, ProjectDiscovery, SemanticInputs};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::WorkspacePath;

/// Lockfiles, by name, in any directory.
const LOCKFILES: &[&str] = &[
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];

/// Read from disk as they are: the inputs, and JSON a module imports. Matched without regard
/// to case.
const DISK_PATTERNS: &[&str] = &[
    "*.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
];

/// The key of the one project of a checkout.
const PROJECT_KEY: &str = "typescript";

/// Revisions whose scan is kept: a few per worktree of the busiest repository.
const KEPT: usize = 32;
const PAGE: u32 = 512;

/// Whether a file shapes the load: a `tsconfig*.json` or `jsconfig*.json` (an `extends` may
/// name any of them), a `package.json`, or a lockfile.
pub(crate) fn is_input(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let config = |stem: &str| name.starts_with(stem) && name.ends_with(".json");
    config("tsconfig")
        || config("jsconfig")
        || name == "package.json"
        || LOCKFILES.contains(&name.as_str())
}

/// Whether the plugin claims the file as TypeScript.
fn is_source(path: &WorkspacePath) -> bool {
    let key = path.comparison_key();
    crate::EXTENSIONS
        .iter()
        .any(|extension| key.ends_with(extension))
}

fn name(path: &WorkspacePath) -> &str {
    path.as_str().rsplit('/').next().unwrap_or_default()
}

fn snapshot_error(error: SnapshotError) -> DomainError {
    match error {
        SnapshotError::Interrupted(why) => why.into(),
        SnapshotError::Store(error) => error.into(),
        SnapshotError::NotInRevision(path) | SnapshotError::Superseded(path) => {
            DomainError::Internal(format!("{path} changed while the revision was listed"))
        }
        SnapshotError::Io(detail) => DomainError::Io(detail),
    }
}

/// What one listing of a revision found.
pub(crate) struct Scan {
    /// The input files, in path order.
    inputs: Vec<WorkspacePath>,
    /// How many TypeScript files the revision holds, which an inferred view opens.
    sources: u64,
}

#[derive(Default)]
pub(crate) struct Discovery {
    kept: Mutex<VecDeque<(WorkspaceRevision, Arc<Scan>)>>,
}

impl Discovery {
    /// The revision's input files and its count of sources. Discovery lists entries and reads
    /// no bytes.
    fn scan(&self, cx: &RequestContext, snapshot: &dyn Snapshot) -> Result<Arc<Scan>, DomainError> {
        let revision = snapshot.revision();
        if let Some((_, scan)) = self
            .kept
            .lock()
            .unwrap()
            .iter()
            .find(|(r, _)| *r == revision)
        {
            return Ok(scan.clone());
        }
        let mut inputs = Vec::new();
        let mut sources = 0;
        let mut after: Option<WorkspacePath> = None;
        loop {
            let page = snapshot
                .entries(cx, None, after.as_ref(), PAGE)
                .map_err(snapshot_error)?;
            inputs.extend(
                page.iter()
                    .filter(|entry| is_input(name(&entry.path)))
                    .map(|entry| entry.path.clone()),
            );
            sources += page.iter().filter(|entry| is_source(&entry.path)).count() as u64;
            match page.last() {
                Some(last) if page.len() as u32 == PAGE => after = Some(last.path.clone()),
                _ => break,
            }
        }
        let scan = Arc::new(Scan { inputs, sources });
        let mut kept = self.kept.lock().unwrap();
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back((revision, scan.clone()));
        Ok(scan)
    }

    fn candidate(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<ProjectCandidate, DomainError> {
        let scan = self.scan(cx, snapshot)?;
        let outermost = |file: &str| {
            scan.inputs
                .iter()
                .filter(|path| name(path).eq_ignore_ascii_case(file))
                .min_by_key(|path| (path.as_str().matches('/').count(), path.as_str().to_owned()))
                .cloned()
        };
        let anchor = outermost("tsconfig.json")
            .or_else(|| outermost("jsconfig.json"))
            .or_else(|| outermost("package.json"));
        Ok(ProjectCandidate {
            key: PROJECT_KEY.to_owned(),
            kind_label: "checkout".to_owned(),
            display_name: anchor
                .as_ref()
                .map_or_else(|| "TypeScript".to_owned(), |path| path.as_str().to_owned()),
            anchor,
            source_files: Some(scan.sources),
        })
    }
}

impl ProjectDiscovery for Discovery {
    fn discover(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        // A checkout with no TypeScript file has nothing for a server to answer, whatever
        // package.json or tsconfig.json it holds, so no project: warming it starts no
        // server. A file asked about directly still finds one (`contexts_for`).
        if limit == 0
            || after.is_some_and(|after| after >= PROJECT_KEY)
            || self.scan(cx, snapshot)?.sources == 0
        {
            return Ok(Vec::new());
        }
        Ok(vec![self.candidate(cx, snapshot)?])
    }

    fn contexts_for(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        _: &WorkspacePath,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        Ok(vec![self.candidate(cx, snapshot)?])
    }

    fn inputs(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        _: &ProjectCandidate,
    ) -> Result<SemanticInputs, DomainError> {
        Ok(SemanticInputs {
            files: self.scan(cx, snapshot)?.inputs.clone(),
            read_from_disk: DISK_PATTERNS.iter().map(|&p| p.to_owned()).collect(),
            ..SemanticInputs::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_files_manifests_and_lockfiles_are_inputs_and_sources_are_not() {
        for input in [
            "tsconfig.json",
            "tsconfig.build.json",
            "TSConfig.Base.json",
            "jsconfig.json",
            "package.json",
            "pnpm-lock.yaml",
            "bun.lockb",
            "yarn.lock",
        ] {
            assert!(is_input(input), "{input}");
        }
        for other in ["main.ts", "data.json", "tsconfig.ts", "README.md"] {
            assert!(!is_input(other), "{other}");
        }
    }
}
