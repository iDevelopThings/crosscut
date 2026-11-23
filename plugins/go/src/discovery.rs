//! Project discovery and semantic inputs (ADR 0003 §2, §4).
//!
//! gopls serves every module of a checkout from one session rooted at the checkout: a
//! `go.work` names its modules, and without one gopls makes a view per module it finds. So a
//! checkout is one project, anchored at the file that shapes it.
//!
//! One pass over a revision's files finds the module files and the files Go reads from disk
//! rather than as documents: the module files themselves, the C and assembly sources of cgo
//! packages, and the files `//go:embed` directives name. The directives are read from each Go
//! file's bytes, kept per content, so a revision costs a read only of the Go files no earlier
//! revision held. A scan is kept per revision.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::project::{ProjectCandidate, ProjectDiscovery, SemanticInputs};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::settings::SettingValue;
use crosscut_contracts::source::{ContentId, WorkspacePath};

/// Files that shape what `go list` loads, by name, in any directory.
const MODULE_FILES: &[&str] = &["go.mod", "go.sum", "go.work", "go.work.sum"];

/// Read from disk as they are: the module files, a vendored module list, and the sources a
/// cgo package compiles beside its Go files, whose declarations its Go code sees.
const DISK_PATTERNS: &[&str] = &[
    "go.mod",
    "go.sum",
    "go.work",
    "go.work.sum",
    "**/vendor/modules.txt",
    "*.c",
    "*.h",
    "*.cc",
    "*.cpp",
    "*.cxx",
    "*.hh",
    "*.hpp",
    "*.hxx",
    "*.m",
    "*.s",
    "*.sx",
    "*.f",
    "*.for",
    "*.f90",
    "*.syso",
    "*.swig",
    "*.swigcxx",
];

/// The key of the one project of a checkout.
const PROJECT_KEY: &str = "go";

/// Revisions whose scan is kept: a few per worktree of the busiest repository.
const KEPT: usize = 32;
const PAGE: u32 = 512;
/// Directives kept per Go file content; past this the cache starts again.
const DIRECTIVES_KEPT: usize = 1 << 16;

/// What one pass over a revision found.
#[derive(Debug, Default)]
struct Scan {
    /// Module and workspace files, in path order.
    modules: Vec<WorkspacePath>,
    /// `//go:embed` targets, as gitignore-syntax patterns.
    embedded: Vec<String>,
    /// Whether the revision holds a Go file: without one there is no project to offer.
    has_sources: bool,
}

#[derive(Default)]
pub(crate) struct Discovery {
    kept: Mutex<VecDeque<(WorkspaceRevision, Arc<Scan>)>>,
    /// The `//go:embed` patterns of each Go file content, relative to its directory.
    directives: Mutex<HashMap<ContentId, Arc<[String]>>>,
}

fn snapshot_error(error: SnapshotError) -> DomainError {
    match error {
        SnapshotError::Interrupted(why) => why.into(),
        SnapshotError::Store(error) => error.into(),
        SnapshotError::NotInRevision(path) => {
            DomainError::Internal(format!("{path} left the revision while it was listed"))
        }
        SnapshotError::Superseded(path) => {
            DomainError::Io(format!("{path} changed on disk while it was read"))
        }
        SnapshotError::Io(detail) => DomainError::Io(detail),
    }
}

fn name(path: &WorkspacePath) -> &str {
    path.as_str().rsplit('/').next().unwrap_or_default()
}

fn directory(path: &WorkspacePath) -> &str {
    path.as_str().rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The patterns of every `//go:embed` line in a Go file, as written, without an `all:`
/// prefix. A line that is not a directive Go would accept still counts: a pattern too many
/// only sends a view to its own checkout.
pub(crate) fn embed_patterns(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    for line in source.lines() {
        let Some(rest) = line.trim_start().strip_prefix("//go:embed") else {
            continue;
        };
        if !rest.starts_with([' ', '\t']) {
            continue;
        }
        let mut rest = rest.trim_start();
        while !rest.is_empty() {
            let (pattern, after) = match rest.chars().next() {
                Some(quote @ ('"' | '`')) => {
                    let body = &rest[1..];
                    match body.find(quote) {
                        Some(end) => (unquote(&body[..end], quote), &body[end + 1..]),
                        None => (body.to_owned(), ""),
                    }
                }
                _ => {
                    let end = rest.find([' ', '\t']).unwrap_or(rest.len());
                    (rest[..end].to_owned(), &rest[end..])
                }
            };
            let pattern = pattern.strip_prefix("all:").unwrap_or(&pattern).to_owned();
            if !pattern.is_empty() {
                found.push(pattern);
            }
            rest = after.trim_start();
        }
    }
    found
}

/// A quoted pattern's text: a raw string as it is, an interpreted one with its simple escapes.
fn unquote(body: &str, quote: char) -> String {
    if quote == '`' {
        return body.to_owned();
    }
    let mut out = String::new();
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// An embed pattern of a file in `dir` as a gitignore pattern anchored at the checkout root.
/// Go's patterns use `path.Match` syntax, whose `*`, `?` and `[...]` gitignore shares; a
/// directory pattern embeds the tree beneath it, which a gitignore directory match covers.
pub(crate) fn anchored(dir: &str, pattern: &str) -> String {
    let mut out = String::from("/");
    for c in dir.chars() {
        if matches!(c, '*' | '?' | '[' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    if !dir.is_empty() {
        out.push('/');
    }
    out.push_str(pattern.trim_end());
    out
}

impl Discovery {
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
        let mut scan = Scan::default();
        let mut after: Option<WorkspacePath> = None;
        loop {
            let page = snapshot
                .entries(cx, None, after.as_ref(), PAGE)
                .map_err(snapshot_error)?;
            for entry in &page {
                let path = &entry.path;
                if MODULE_FILES.contains(&name(path)) {
                    scan.modules.push(path.clone());
                } else if path.as_str().ends_with(".go") {
                    scan.has_sources = true;
                    for pattern in self
                        .directives_of(cx, snapshot, path, entry.content)?
                        .iter()
                    {
                        scan.embedded.push(anchored(directory(path), pattern));
                    }
                }
            }
            match page.last() {
                Some(last) if page.len() as u32 == PAGE => after = Some(last.path.clone()),
                _ => break,
            }
        }
        scan.embedded.sort();
        scan.embedded.dedup();
        let scan = Arc::new(scan);
        let mut kept = self.kept.lock().unwrap();
        if kept.len() == KEPT {
            kept.pop_front();
        }
        kept.push_back((revision, scan.clone()));
        Ok(scan)
    }

    fn directives_of(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        path: &WorkspacePath,
        content: ContentId,
    ) -> Result<Arc<[String]>, DomainError> {
        if let Some(found) = self.directives.lock().unwrap().get(&content) {
            return Ok(found.clone());
        }
        let bytes = snapshot.read(cx, path).map_err(snapshot_error)?;
        let found: Arc<[String]> = embed_patterns(&String::from_utf8_lossy(&bytes)).into();
        let mut directives = self.directives.lock().unwrap();
        if directives.len() >= DIRECTIVES_KEPT {
            directives.clear();
        }
        directives.insert(content, found.clone());
        Ok(found)
    }

    /// The checkout's one project, anchored at its outermost `go.work`, else its outermost
    /// `go.mod`, else at nothing.
    fn candidate(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<ProjectCandidate, DomainError> {
        let scan = self.scan(cx, snapshot)?;
        let outermost = |file: &str| {
            scan.modules
                .iter()
                .filter(|path| name(path) == file)
                .min_by_key(|path| (path.as_str().matches('/').count(), path.as_str().to_owned()))
                .cloned()
        };
        let anchor = outermost("go.work").or_else(|| outermost("go.mod"));
        let (kind, display) = match &anchor {
            Some(path) if name(path) == "go.work" => ("workspace", path.as_str().to_owned()),
            Some(path) => ("module", path.as_str().to_owned()),
            None => ("packages", "Go packages".to_owned()),
        };
        Ok(ProjectCandidate {
            source_files: None,
            key: PROJECT_KEY.to_owned(),
            kind_label: kind.to_owned(),
            display_name: display,
            anchor,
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
        // A checkout with no Go file has nothing for gopls to answer, so no project: warming
        // it starts no server. A file asked about directly still finds one (`contexts_for`).
        if limit == 0
            || after.is_some_and(|after| after >= PROJECT_KEY)
            || !self.scan(cx, snapshot)?.has_sources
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

    /// The module files, fingerprinted; and as disk-read patterns those files, cgo sources
    /// and every embedded file, so an edit to any sends a view to its own checkout, since a
    /// base would show gopls the old bytes.
    fn inputs(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        _: &SettingValue,
        _: &ProjectCandidate,
    ) -> Result<SemanticInputs, DomainError> {
        let scan = self.scan(cx, snapshot)?;
        Ok(SemanticInputs {
            files: scan.modules.clone(),
            read_from_disk: DISK_PATTERNS
                .iter()
                .map(|&pattern| pattern.to_owned())
                .chain(scan.embedded.iter().cloned())
                .collect(),
            ..SemanticInputs::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embed_directives_give_each_pattern_quoted_or_not_without_its_all_prefix() {
        let source = "package app\n\nimport _ \"embed\"\n\n//go:embed greeting.txt static/*.html\nvar a string\n\n\t//go:embed \"with space.txt\" `raw\\name` all:templates\nvar b embed.FS\n\n//go:embedded nope\n// go:embed nope\n";
        assert_eq!(
            embed_patterns(source),
            [
                "greeting.txt",
                "static/*.html",
                "with space.txt",
                r"raw\name",
                "templates"
            ]
        );
    }

    #[test]
    fn an_embed_pattern_is_anchored_at_its_files_directory() {
        assert_eq!(anchored("app", "greeting.txt"), "/app/greeting.txt");
        assert_eq!(anchored("", "static/*.html"), "/static/*.html");
        assert_eq!(anchored("a[1]/#b", "x"), r"/a\[1]/\#b/x");
    }
}
