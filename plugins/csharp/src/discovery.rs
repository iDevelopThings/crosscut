//! Project discovery and semantic inputs (ADR 0005 §2–3).
//!
//! One pass over a revision's files finds the solutions, the projects and the inputs. It is
//! kept per revision and `inputs` patterns, since every semantic call asks for a view's
//! project and inputs, and a revision's files never change.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::project::{ProjectCandidate, ProjectDiscovery, SemanticInputs};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::settings::{SETTINGS_FILE, SettingValue};
use crosscut_contracts::source::WorkspacePath;

use crate::settings::Table;

/// The files that shape a load, in gitignore syntax and matched without regard to case
/// (ADR 0005 §3). Files the loaded solution holds as documents (`*.cs`, `.editorconfig`,
/// `*.globalconfig`) are not among them: a fork carries their changes.
pub(crate) const FIXED_INPUTS: &[&str] = &[
    "*.sln",
    "*.slnx",
    "*.slnf",
    "*.csproj",
    "*.shproj",
    "*.projitems",
    "*.props",
    "*.targets",
    "*.ruleset",
    "*.rsp",
    "global.json",
    "nuget.config",
    "packages.lock.json",
];

/// Solutions discovery offers when the table names none; a solution filter is offered only
/// when named, since it narrows a solution someone chose.
const SOLUTIONS: &[&str] = &[".sln", ".slnx"];
const PROJECTS: &[&str] = &[".csproj"];

/// Revisions whose scan is kept: a few per worktree of the busiest repository.
const KEPT: usize = 32;
const PAGE: u32 = 512;

/// What one pass over a revision found.
#[derive(Debug, Default)]
struct Scan {
    solutions: Vec<WorkspacePath>,
    projects: Vec<WorkspacePath>,
    inputs: Vec<WorkspacePath>,
}

/// A scan is determined by the revision's files and the table's `inputs` patterns.
type ScanKey = (WorkspaceRevision, Vec<String>);

#[derive(Default)]
pub(crate) struct Discovery {
    kept: Mutex<VecDeque<(ScanKey, Arc<Scan>)>>,
}

/// Every pattern a view's inputs are matched with: the fixed kinds and the table's `inputs`.
/// `crosscut.toml` is not one: the table reaches the fingerprint as the view's settings, what
/// acts on the process is in its sharing key and base, and `solution` chooses the anchor, so
/// the rest of the file (the walk, comments) moves no view (ADR 0004 §3).
pub(crate) fn input_patterns(table: &Table) -> Vec<String> {
    FIXED_INPUTS
        .iter()
        .map(|&pattern| pattern.to_owned())
        .chain(table.inputs.iter().cloned())
        .collect()
}

/// Gitignore-syntax patterns compared without regard to case, as the service matches a
/// backend's `read_from_disk` patterns, so the files fingerprinted and the paths that move a
/// view to its own checkout are the same.
pub(crate) struct Patterns(gix_ignore::Search);

impl Patterns {
    pub fn new(patterns: &[String]) -> Self {
        Self(gix_ignore::Search::from_overrides(
            patterns.iter().map(String::as_str),
            gix_ignore::search::Ignore::default(),
        ))
    }

    /// Whether the file, or a directory above it, matches; the nearest match decides.
    pub fn matches(&self, path: &str) -> bool {
        let mut candidate = path;
        let mut is_dir = false;
        loop {
            if let Some(found) = self.0.pattern_matching_relative_path(
                candidate.into(),
                Some(is_dir),
                gix_glob::pattern::Case::Fold,
            ) {
                return !found.pattern.is_negative();
            }
            match candidate.rsplit_once('/') {
                Some((parent, _)) => {
                    candidate = parent;
                    is_dir = true;
                }
                None => return false,
            }
        }
    }
}

fn ends_with_any(path: &WorkspacePath, extensions: &[&str]) -> bool {
    let key = path.comparison_key();
    extensions.iter().any(|ext| key.ends_with(ext))
}

fn directory(path: &WorkspacePath) -> &str {
    path.as_str().rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Discovery lists entries and never reads bytes, so a superseded file cannot arise.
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

impl Discovery {
    fn scan(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        table: &Table,
    ) -> Result<Arc<Scan>, DomainError> {
        let key = (snapshot.revision(), table.inputs.clone());
        if let Some((_, scan)) = self.kept.lock().unwrap().iter().find(|(k, _)| *k == key) {
            return Ok(scan.clone());
        }
        let patterns = Patterns::new(&input_patterns(table));
        let mut scan = Scan::default();
        let mut after: Option<WorkspacePath> = None;
        loop {
            let page = snapshot
                .entries(cx, None, after.as_ref(), PAGE)
                .map_err(snapshot_error)?;
            for entry in &page {
                let path = &entry.path;
                if ends_with_any(path, SOLUTIONS) {
                    scan.solutions.push(path.clone());
                } else if ends_with_any(path, PROJECTS) {
                    scan.projects.push(path.clone());
                }
                if patterns.matches(path.as_str()) {
                    scan.inputs.push(path.clone());
                }
            }
            match page.last() {
                Some(last) if page.len() as u32 == PAGE => after = Some(last.path.clone()),
                _ => break,
            }
        }
        let scan = Arc::new(scan);
        let mut kept = self.kept.lock().unwrap();
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back((key, scan.clone()));
        Ok(scan)
    }

    /// Every project context of the workspace: the named solution alone, or else each
    /// solution, or else each project file.
    fn candidates(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        let table = Table::of(settings);
        if let Some(solution) = &table.solution {
            if snapshot
                .entry(cx, solution)
                .map_err(snapshot_error)?
                .is_none()
            {
                return Err(DomainError::InvalidArgument(format!(
                    "{SETTINGS_FILE}: languages.csharp.solution names {solution}, which the \
                     workspace does not hold"
                )));
            }
            return Ok(vec![candidate(solution)]);
        }
        let scan = self.scan(cx, snapshot, &table)?;
        let anchors = if scan.solutions.is_empty() {
            &scan.projects
        } else {
            &scan.solutions
        };
        Ok(anchors.iter().map(candidate).collect())
    }
}

fn candidate(anchor: &WorkspacePath) -> ProjectCandidate {
    let name = anchor.as_str().rsplit('/').next().unwrap_or_default();
    let (stem, kind) = match name.rsplit_once('.') {
        Some((stem, ext)) => (
            stem,
            match ext.to_ascii_lowercase().as_str() {
                "csproj" => "project",
                "slnf" => "solution filter",
                _ => "solution",
            },
        ),
        None => (name, "project"),
    };
    ProjectCandidate {
        source_files: None,
        key: anchor.as_str().to_owned(),
        kind_label: kind.to_owned(),
        display_name: stem.to_owned(),
        anchor: Some(anchor.clone()),
    }
}

impl ProjectDiscovery for Discovery {
    fn discover(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        Ok(self
            .candidates(cx, snapshot, settings)?
            .into_iter()
            .filter(|c| after.is_none_or(|after| c.key.as_str() > after))
            .take(limit as usize)
            .collect())
    }

    /// The named solution; or else the solutions, or project files, whose directory holds the
    /// file, nearest first. A file beneath none of them gets every one.
    fn contexts_for(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        file: &WorkspacePath,
    ) -> Result<Vec<ProjectCandidate>, DomainError> {
        let all = self.candidates(cx, snapshot, settings)?;
        let key = file.comparison_key();
        let mut holding: Vec<ProjectCandidate> = all
            .iter()
            .filter(|c| {
                let anchor = c.anchor.as_ref().expect("every candidate has an anchor");
                let dir = directory(anchor).to_lowercase();
                dir.is_empty() || key.starts_with(&format!("{dir}/"))
            })
            .cloned()
            .collect();
        if holding.is_empty() {
            return Ok(all);
        }
        holding.sort_by_key(|c| std::cmp::Reverse(directory(c.anchor.as_ref().unwrap()).len()));
        Ok(holding)
    }

    /// The files of the revision that shape the load, and the same patterns for the paths a
    /// view may differ in, so that deleting one also moves the view to its own checkout.
    fn inputs(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        settings: &SettingValue,
        _: &ProjectCandidate,
    ) -> Result<SemanticInputs, DomainError> {
        let table = Table::of(settings);
        let scan = self.scan(cx, snapshot, &table)?;
        Ok(SemanticInputs {
            files: scan.inputs.clone(),
            read_from_disk: input_patterns(&table),
            ..SemanticInputs::default()
        })
    }
}
