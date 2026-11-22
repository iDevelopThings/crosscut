//! Anchors ([`AnchorQueries`]) over the workspace's latest revision.
//!
//! An anchor's text is hashed by [`hash_text`]: BLAKE3 over its bytes with each `\r\n` read
//! as `\n`. A range anchor's text is its bytes, a symbol's its definition's whole body.
//!
//! Making one records the commit `HEAD` names. A range is kept in that commit's version of
//! its file when the diff from the working file maps it there and the text there is the same;
//! otherwise it is uncommitted, kept as the working file had it.
//!
//! Resolving one, at the workspace's revision:
//!
//! - A file anchor is live while its path is in the view. Otherwise it is moved when a file
//!   added since its commit holds at least half of its lines ([`RENAME_SIMILARITY`], as Git's
//!   rename detection defaults to half), ambiguous when several do equally, and gone if none.
//! - A range anchor is read in its file, or the file it was renamed to as above. Its range
//!   is mapped from the commit's version to the working file through the line diff
//!   ([`crate::lines`]): its ends move with the unchanged lines they are on; otherwise each
//!   of its lines goes where it is unchanged or, changed, to the line of its hunk most like it
//!   (at least half its words, and each the other's likeliest), and the range spans where
//!   they went. Its hash at the mapped
//!   range makes it live, or moved when the file was renamed. Otherwise its text is looked
//!   for at the same column of every line of the file: found once it is moved, more often
//!   ambiguous. Not found, it is changed at the mapped range, or gone when none of its lines
//!   went anywhere. An uncommitted range is mapped to itself.
//! - A symbol anchor is found again by name, as a handle is: the definitions of its
//!   qualified name in its language. Of those in its file, the one whose text still hashes
//!   alike is live; else one elsewhere whose text does is moved (several are ambiguous);
//!   else the one in its file at its ordinal (or the only one) is changed; else the only one
//!   elsewhere is changed, several are ambiguous, and none is gone.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::anchor::{
    Anchor, AnchorLocation, AnchorQueries, AnchorRequest, AnchorStatus, AnchorTarget, CommitId,
    CreatedAnchor, MAX_ANCHORS, TextHash,
};
use crosscut_contracts::capability::Operation;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, GapReason, PageRequest, Provenance,
};
use crosscut_contracts::graph::{GraphProvider, GraphResult, Symbol, SymbolQuery};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::source::{ByteRange, LineSpan, WorkspacePath};
use crosscut_contracts::store::{NameMatch, PAGE_LIMIT};
use crosscut_contracts::walk::{ChangesError, CommitFiles};

use crate::changes::ChangedSide;
use crate::indexer::Indexer;
use crate::lines::{Lines, changed_lines};
use crate::registry::{Reach, Registry};
use crate::semantic::snapshot_error;

/// The share of lines a file added since a commit must keep from a missing file to be taken
/// for it renamed.
pub const RENAME_SIMILARITY: f64 = 0.5;

/// Most commits one resolution lists the changes since, to find renamed files.
pub const RENAME_SEARCHES: usize = 8;

/// Most definitions of one name a symbol anchor weighs.
pub const SYMBOL_CANDIDATES: usize = 64;

/// Most places an ambiguous anchor lists.
pub const AMBIGUOUS_PLACES: usize = 8;

/// Most bytes the search for a moved range hashes in one file.
pub const SEARCH_BYTES: usize = 64 << 20;

/// The hash of an anchor's text: BLAKE3 over `bytes` with each `\r\n` read as `\n`.
pub fn hash_text(bytes: &[u8]) -> TextHash {
    let mut hasher = blake3::Hasher::new();
    let mut rest = bytes;
    while let Some(at) = rest.windows(2).position(|pair| pair == b"\r\n") {
        hasher.update(&rest[..at]);
        hasher.update(b"\n");
        rest = &rest[at + 2..];
    }
    hasher.update(rest);
    TextHash(*hasher.finalize().as_bytes())
}

/// A file's bytes with where each of its lines starts. A line is its bytes through its
/// `\n`, as [`crate::lines`] splits them.
struct Text {
    bytes: Arc<[u8]>,
    starts: Vec<u32>,
}

impl Text {
    fn new(bytes: Arc<[u8]>) -> Self {
        let mut starts = vec![0];
        for (at, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' && at + 1 < bytes.len() {
                starts.push(at as u32 + 1);
            }
        }
        Self { bytes, starts }
    }

    fn len(&self) -> u32 {
        self.bytes.len() as u32
    }

    fn line_count(&self) -> u32 {
        if self.bytes.is_empty() {
            0
        } else {
            self.starts.len() as u32
        }
    }

    /// The line and byte column of `offset`; the end of a text ending in `\n` is the start
    /// of the line past its last.
    fn position(&self, offset: u32) -> (u32, u32) {
        if offset >= self.len() {
            let count = self.line_count();
            if count == 0 || self.bytes[self.bytes.len() - 1] == b'\n' {
                return (count, 0);
            }
            let last = count - 1;
            return (last, offset - self.starts[last as usize]);
        }
        let line = self.starts.partition_point(|start| *start <= offset) - 1;
        (line as u32, offset - self.starts[line])
    }

    fn start(&self, line: u32) -> u32 {
        self.starts
            .get(line as usize)
            .copied()
            .filter(|_| line < self.line_count())
            .unwrap_or(self.len())
    }

    fn line_end(&self, line: u32) -> u32 {
        self.start(line + 1)
    }

    fn slice(&self, range: ByteRange) -> &[u8] {
        &self.bytes[range.start as usize..range.end as usize]
    }

    fn lines(&self, range: ByteRange) -> LineSpan {
        let first = self.position(range.start).0;
        let last = self.position(range.end.max(range.start + 1) - 1).0;
        LineSpan {
            first,
            last: last.max(first),
        }
    }

    fn holds(&self, range: ByteRange) -> bool {
        range.start < range.end && range.end <= self.len()
    }
}

/// Two versions compared by line, each `\r\n` read as `\n`: a checkout that writes CR LF
/// and an editor that writes LF hold the same lines.
fn diff(before: &Text, after: &Text) -> Lines {
    changed_lines(&lf(&before.bytes), &lf(&after.bytes))
}

fn lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
            at += 1;
            continue;
        }
        out.push(bytes[at]);
        at += 1;
    }
    out
}

/// A range by its lines: the column it starts at on its first line, and where it ends on its
/// last, a column or the line's end with its line break, so it can be laid on other lines
/// whatever their line endings.
#[derive(Clone, Copy)]
struct Shape {
    first: u32,
    column: u32,
    last: u32,
    /// `None`: through the line break.
    end: Option<u32>,
}

impl Shape {
    fn of(text: &Text, range: ByteRange) -> Self {
        let (first, column) = text.position(range.start);
        let (line, end) = text.position(range.end);
        // An end at the start of a line is the end of the line before it.
        let (last, end) = if end == 0 && line > 0 {
            (line - 1, None)
        } else {
            (line, Some(end))
        };
        Self {
            first,
            column,
            last,
            end,
        }
    }

    fn end_on(&self, text: &Text, line: u32) -> u32 {
        match self.end {
            None => text.line_end(line),
            Some(column) => (text.start(line) + column).min(text.line_end(line)),
        }
    }

    /// The range of this shape starting on `line` of `text`, if the text has room for it.
    fn on(&self, text: &Text, line: u32) -> Option<ByteRange> {
        let last = line + (self.last - self.first);
        if last >= text.line_count().max(1) {
            return None;
        }
        let start = text.start(line) + self.column;
        if start > text.line_end(line) {
            return None;
        }
        let end = self.end_on(text, last);
        (start < end).then_some(ByteRange { start, end })
    }
}

/// Where a range of one version is in another.
enum Mapped {
    /// Both ends on unchanged lines.
    Exact(ByteRange),
    /// An end on a changed line, moved to the edge of what replaced it.
    Near(ByteRange),
    /// Every line of it was deleted.
    Deleted,
}

/// `range` of `before` in `after`, through `lines`, their diff. Ends on unchanged lines move
/// with them. Otherwise each line of the range goes where it is unchanged, or, on a changed
/// line, to the line of its hunk most like it ([`paired`]); the range then spans the lines
/// they went to, and none is a deletion.
fn map_range(before: &Text, after: &Text, lines: &Lines, range: ByteRange) -> Mapped {
    let shape = Shape::of(before, range);
    let start = lines
        .map(shape.first)
        .map(|to| (after.start(to) + shape.column).min(after.line_end(to)));
    let end = lines.map(shape.last).map(|to| shape.end_on(after, to));
    let last = shape.last;
    if let (Ok(start), Ok(end)) = (&start, &end)
        && start < end
    {
        return Mapped::Exact(ByteRange {
            start: *start,
            end: *end,
        });
    }
    let first = shape.first;
    let went: Vec<u32> = (first..=last)
        .filter_map(|line| match lines.map(line) {
            Ok(to) => Some(to),
            Err(hunk) => paired(before, after, lines, line, hunk),
        })
        .collect();
    let (Some(low), Some(high)) = (went.iter().min(), went.iter().max()) else {
        return Mapped::Deleted;
    };
    let start = start.unwrap_or_else(|_| after.start(*low));
    let end = end.unwrap_or_else(|_| after.line_end(*high));
    if start < end {
        Mapped::Near(ByteRange { start, end })
    } else {
        Mapped::Deleted
    }
}

/// Most line pairs one hunk is compared by.
const PAIRED_LINES: usize = 1 << 16;

/// The line of `after` that changed line `line` of `before` became: of the lines replacing
/// its hunk, the one most like it, when it is also the hunk's line most like that one and at
/// least half alike ([`alike`]). `None` for a line the hunk deleted. A hunk too large to
/// compare keeps every line, at its first replacing line.
fn paired(
    before: &Text,
    after: &Text,
    lines: &Lines,
    line: u32,
    replacing: Range<u32>,
) -> Option<u32> {
    if replacing.is_empty() {
        return None;
    }
    let hunk = lines
        .hunks
        .iter()
        .find(|(old, _)| old.contains(&line))
        .map(|(old, _)| old.clone())?;
    if hunk.len().saturating_mul(replacing.len()) > PAIRED_LINES {
        return Some(replacing.start);
    }
    let text = |text: &Text, at: u32| -> Vec<u8> {
        text.slice(ByteRange {
            start: text.start(at),
            end: text.line_end(at),
        })
        .to_vec()
    };
    let best = |of: &[u8], from: &Text, among: Range<u32>| {
        among
            .map(|at| (alike(of, &text(from, at)), at))
            .max_by(|a, b| a.0.total_cmp(&b.0).then(b.1.cmp(&a.1)))
    };
    let (score, to) = best(&text(before, line), after, replacing)?;
    if score < 0.5 {
        return None;
    }
    let (_, back) = best(&text(after, to), before, hunk)?;
    (back == line).then_some(to)
}

/// How alike two lines are, from 0 to 1: the share of their whitespace-separated words they
/// hold in common, counted with repeats.
fn alike(a: &[u8], b: &[u8]) -> f64 {
    let words = |text: &[u8]| -> HashMap<Vec<u8>, usize> {
        let mut counts = HashMap::new();
        for word in text
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|word| !word.is_empty())
        {
            *counts.entry(word.to_vec()).or_insert(0) += 1;
        }
        counts
    };
    let (a, b) = (words(a), words(b));
    let total: usize = a.values().sum::<usize>() + b.values().sum::<usize>();
    if total == 0 {
        return 0.0;
    }
    let common: usize = a
        .iter()
        .map(|(word, n)| (*n).min(b.get(word).copied().unwrap_or(0)))
        .sum();
    (2 * common) as f64 / total as f64
}

fn location(path: &WorkspacePath, text: &Text, range: ByteRange) -> AnchorLocation {
    AnchorLocation {
        path: path.clone(),
        range: Some(range),
        lines: Some(text.lines(range)),
        symbol: None,
    }
}

fn file_location(path: &WorkspacePath) -> AnchorLocation {
    AnchorLocation {
        path: path.clone(),
        range: None,
        lines: None,
        symbol: None,
    }
}

fn symbol_location(symbol: &Symbol) -> AnchorLocation {
    AnchorLocation {
        path: symbol.handle.path.clone(),
        range: Some(symbol.body),
        lines: Some(symbol.body_lines),
        symbol: Some(symbol.clone()),
    }
}

/// Files by path, `None` where there is none.
type Files = HashMap<WorkspacePath, Option<Arc<Text>>>;

/// The files added since a commit.
type Added = Vec<(WorkspacePath, Arc<Text>)>;

/// What one call has read: working files, each commit's files, the files added since a
/// commit, the gaps met and the first graph answer's provenance and coverage.
struct Call<'a> {
    cx: &'a RequestContext,
    indexer: &'a Indexer,
    graph: &'a dyn GraphProvider,
    snapshot: Arc<dyn Snapshot>,
    texts: HashMap<WorkspacePath, Option<Arc<Text>>>,
    commits: HashMap<CommitId, Option<Files>>,
    added: HashMap<CommitId, Option<Added>>,
    gaps: Vec<CoverageGap>,
    graph_answer: Option<(Provenance, Coverage)>,
}

impl<'a> Call<'a> {
    fn new(
        cx: &'a RequestContext,
        indexer: &'a Indexer,
        graph: &'a dyn GraphProvider,
        snapshot: Arc<dyn Snapshot>,
    ) -> Self {
        Self {
            cx,
            indexer,
            graph,
            snapshot,
            texts: HashMap::new(),
            commits: HashMap::new(),
            added: HashMap::new(),
            gaps: Vec::new(),
            graph_answer: None,
        }
    }

    fn gap(&mut self, reason: GapReason, path: Option<&WorkspacePath>, detail: String) {
        self.gaps.push(CoverageGap {
            reason,
            path: path.cloned(),
            detail,
        });
    }

    /// The working file at the revision, `None` when the view lacks it or its bytes changed
    /// on disk since, which is then a gap.
    fn text(&mut self, path: &WorkspacePath) -> Result<Option<Arc<Text>>, DomainError> {
        if let Some(text) = self.texts.get(path) {
            return Ok(text.clone());
        }
        let text = match self.snapshot.entry(self.cx, path).map_err(snapshot_error)? {
            None => None,
            Some(_) => match self.snapshot.read(self.cx, path) {
                Ok(bytes) => Some(Arc::new(Text::new(bytes))),
                Err(SnapshotError::Superseded(_)) => {
                    self.gap(
                        GapReason::CheckoutChanged,
                        Some(path),
                        "the file changed on disk after the revision was indexed, so anchors \
                         in it are not compared"
                            .into(),
                    );
                    None
                }
                Err(SnapshotError::NotInRevision(_)) => None,
                Err(error) => return Err(snapshot_error(error)),
            },
        };
        self.texts.insert(path.clone(), text.clone());
        Ok(text)
    }

    /// Whether the view holds `path`.
    fn exists(&self, path: &WorkspacePath) -> Result<bool, DomainError> {
        Ok(self
            .snapshot
            .entry(self.cx, path)
            .map_err(snapshot_error)?
            .is_some())
    }

    /// `paths` as `spec` has them, read once per commit; `None` when Git names no commit
    /// by it, which is then a gap.
    fn at_commit(&mut self, commit: &CommitId, paths: &[WorkspacePath]) -> Result<(), DomainError> {
        let wanted: Vec<WorkspacePath> = match self.commits.get(commit) {
            Some(None) => return Ok(()),
            Some(Some(known)) => paths
                .iter()
                .filter(|path| !known.contains_key(*path))
                .cloned()
                .collect(),
            None => paths.to_vec(),
        };
        if wanted.is_empty() && self.commits.contains_key(commit) {
            return Ok(());
        }
        let reader = &self.indexer.parts().reader;
        match reader.at_commit(self.cx, self.snapshot.root(), &commit.0, &wanted) {
            Ok(CommitFiles { files, .. }) => {
                let known = self
                    .commits
                    .entry(commit.clone())
                    .or_insert_with(|| Some(HashMap::new()));
                if let Some(known) = known {
                    for (path, bytes) in wanted.into_iter().zip(files) {
                        known.insert(path, bytes.map(|b| Arc::new(Text::new(b.into()))));
                    }
                }
            }
            Err(ChangesError::UnknownBase(why)) => {
                self.gap(
                    GapReason::Other,
                    None,
                    format!(
                        "{why}; anchors made at it are found by their text alone, and renames \
                         since are not followed"
                    ),
                );
                self.commits.insert(commit.clone(), None);
            }
            Err(ChangesError::Probe(error)) => return Err(error.into()),
        }
        Ok(())
    }

    fn committed(&self, commit: &CommitId, path: &WorkspacePath) -> Option<Arc<Text>> {
        self.commits.get(commit)?.as_ref()?.get(path)?.clone()
    }

    /// The files added since `commit` the view holds, listed once per commit, at most
    /// [`RENAME_SEARCHES`] commits a call; `None` past that, which is then a gap.
    fn added_since(&mut self, commit: &CommitId) -> Result<Option<Added>, DomainError> {
        if let Some(added) = self.added.get(commit) {
            return Ok(added.clone());
        }
        if self.added.len() >= RENAME_SEARCHES || matches!(self.commits.get(commit), Some(None)) {
            if self.added.len() >= RENAME_SEARCHES {
                self.gap(
                    GapReason::LimitReached,
                    None,
                    format!(
                        "renames are followed since at most {RENAME_SEARCHES} commits a call; \
                         a moved file of an anchor made at {} is gone",
                        commit.0
                    ),
                );
            }
            return Ok(None);
        }
        let base = ChangeBase::Commit(commit.0.clone());
        let changed =
            match self
                .indexer
                .changed_bytes(self.cx, &*self.snapshot, &base, &mut self.gaps)
            {
                Ok(changed) => changed,
                Err(DomainError::InvalidArgument(why)) => {
                    self.gap(GapReason::Other, None, why);
                    self.added.insert(commit.clone(), None);
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
        let added: Vec<(WorkspacePath, Arc<Text>)> = changed
            .into_iter()
            .filter(|change| change.before.is_none())
            .filter_map(|change| match change.after {
                ChangedSide::Worktree(_, bytes) => Some((change.path, Arc::new(Text::new(bytes)))),
                _ => None,
            })
            .collect();
        for (path, text) in &added {
            self.texts.insert(path.clone(), Some(text.clone()));
        }
        self.added.insert(commit.clone(), Some(added.clone()));
        Ok(Some(added))
    }

    /// Where `path` of `commit` is now, when the view lacks it: the files added since that
    /// keep most of its lines, at least [`RENAME_SIMILARITY`] of them, the best first.
    fn renamed(
        &mut self,
        commit: &CommitId,
        path: &WorkspacePath,
    ) -> Result<Vec<(WorkspacePath, Arc<Text>)>, DomainError> {
        let Some(before) = self.committed(commit, path) else {
            return Ok(Vec::new());
        };
        let Some(added) = self.added_since(commit)? else {
            return Ok(Vec::new());
        };
        let mut best: Vec<(WorkspacePath, Arc<Text>)> = Vec::new();
        let mut score = RENAME_SIMILARITY;
        for (candidate, text) in added {
            self.cx.check()?;
            let similarity = diff(&before, &text).similarity();
            if similarity > score {
                score = similarity;
                best = vec![(candidate, text)];
            } else if similarity == score && (score > RENAME_SIMILARITY || best.is_empty()) {
                best.push((candidate, text));
            }
        }
        Ok(best)
    }

    /// The definitions of `qualified_name` in `language` at the revision, by path and then
    /// place, at most [`SYMBOL_CANDIDATES`].
    fn definitions(
        &mut self,
        name: &str,
        qualified_name: &str,
        language: &LanguageId,
    ) -> Result<Vec<Symbol>, DomainError> {
        let mut found = Vec::new();
        let mut page = PageRequest {
            limit: PAGE_LIMIT,
            after: None,
        };
        loop {
            self.cx.check()?;
            let query = SymbolQuery {
                name: NameMatch::Exact(name.to_owned()),
                kinds: Vec::new(),
                under: None,
                page: page.clone(),
            };
            let answer = futures_executor::block_on(self.graph.search_symbols(
                self.cx,
                self.snapshot.clone(),
                query,
            ))?;
            if self.graph_answer.is_none() {
                self.graph_answer = Some((answer.provenance.clone(), answer.coverage.clone()));
            }
            found.extend(answer.value.items.into_iter().filter(|symbol| {
                symbol.handle.qualified_name == qualified_name && &symbol.language == language
            }));
            match answer.value.next {
                Some(next) if found.len() <= SYMBOL_CANDIDATES => page.after = Some(next),
                _ => break,
            }
        }
        if found.len() > SYMBOL_CANDIDATES {
            found.truncate(SYMBOL_CANDIDATES);
            self.gap(
                GapReason::LimitReached,
                None,
                format!(
                    "`{qualified_name}` has more than {SYMBOL_CANDIDATES} definitions; the \
                     first {SYMBOL_CANDIDATES} are weighed"
                ),
            );
        }
        found.sort_by(|a, b| {
            (a.handle.path.as_str(), a.body.start).cmp(&(b.handle.path.as_str(), b.body.start))
        });
        Ok(found)
    }

    /// The hash of a definition's text, `None` when its file cannot be read.
    fn symbol_hash(&mut self, symbol: &Symbol) -> Result<Option<TextHash>, DomainError> {
        let Some(text) = self.text(&symbol.handle.path)? else {
            return Ok(None);
        };
        if symbol.body.end > text.len() {
            return Ok(None);
        }
        Ok(Some(hash_text(text.slice(symbol.body))))
    }

    /// The commit `HEAD` names.
    fn head(&mut self, paths: &[WorkspacePath]) -> Result<CommitFiles, DomainError> {
        let reader = &self.indexer.parts().reader;
        match reader.at_commit(self.cx, self.snapshot.root(), "HEAD", paths) {
            Ok(files) => Ok(files),
            Err(ChangesError::UnknownBase(_)) => Err(DomainError::InvalidArgument(
                "the checkout has no commit yet, and an anchor is made at one".into(),
            )),
            Err(ChangesError::Probe(error)) => Err(error.into()),
        }
    }

    /// The answer at the revision, with the first graph answer's provenance and coverage,
    /// or the graph's empty coverage report's when no symbol was looked up.
    fn answer<T>(mut self, value: T) -> GraphResult<T> {
        let (provenance, mut coverage) = match self.graph_answer.take() {
            Some(found) => found,
            None => {
                let report = futures_executor::block_on(self.graph.coverage(
                    self.cx,
                    self.snapshot.clone(),
                    None,
                    PageRequest {
                        limit: 1,
                        after: None,
                    },
                ))?;
                (report.provenance, Coverage::Complete)
            }
        };
        if !self.gaps.is_empty() {
            match &mut coverage {
                Coverage::Complete => coverage = Coverage::Partial(self.gaps),
                Coverage::Partial(found) => found.extend(self.gaps),
            }
        }
        Ok(Answer {
            revision: self.snapshot.revision(),
            provenance,
            coverage,
            value,
        })
    }

    fn create(&mut self, request: AnchorRequest) -> Result<CreatedAnchor, DomainError> {
        match request {
            AnchorRequest::File { path } => {
                if !self.exists(&path)? {
                    return Err(not_in_view(&path));
                }
                let head = self.head(&[])?;
                Ok(CreatedAnchor {
                    anchor: Anchor {
                        commit: CommitId(head.commit),
                        path: path.clone(),
                        target: AnchorTarget::File,
                    },
                    location: file_location(&path),
                    shared_by: 0,
                })
            }
            AnchorRequest::Range { path, range } => self.create_range(path, range),
            AnchorRequest::Symbol {
                qualified_name,
                language,
                path,
                ordinal,
            } => self.create_symbol(qualified_name, language, path, ordinal),
        }
    }

    fn create_range(
        &mut self,
        path: WorkspacePath,
        range: ByteRange,
    ) -> Result<CreatedAnchor, DomainError> {
        let text = self.text(&path)?.ok_or_else(|| not_in_view(&path))?;
        if !text.holds(range) {
            return Err(DomainError::InvalidArgument(format!(
                "the range {}..{} is empty or past the end of `{path}`, which has {} bytes",
                range.start,
                range.end,
                text.len()
            )));
        }
        let hash = hash_text(text.slice(range));
        let head = self.head(std::slice::from_ref(&path))?;
        // The commit's range: the working file's mapped back through the diff, when the
        // text there is the same.
        let committed = head.files.into_iter().next().flatten().and_then(|before| {
            let before = Text::new(before.into());
            if before.bytes == text.bytes {
                return Some(range);
            }
            let back = diff(&text, &before);
            match map_range(&text, &before, &back, range) {
                Mapped::Exact(at) if hash_text(before.slice(at)) == hash => Some(at),
                _ => None,
            }
        });
        Ok(CreatedAnchor {
            anchor: Anchor {
                commit: CommitId(head.commit),
                path: path.clone(),
                target: AnchorTarget::Range {
                    range: committed.unwrap_or(range),
                    uncommitted: committed.is_none(),
                    hash,
                },
            },
            location: location(&path, &text, range),
            shared_by: 0,
        })
    }

    fn create_symbol(
        &mut self,
        qualified_name: String,
        language: LanguageId,
        path: Option<WorkspacePath>,
        ordinal: Option<u32>,
    ) -> Result<CreatedAnchor, DomainError> {
        // Its own name is the qualified name's last part, or more of it when the own name
        // holds a `.`: whichever finds definitions of the whole qualified name.
        let mut found = Vec::new();
        for (at, _) in qualified_name
            .match_indices('.')
            .rev()
            .chain(std::iter::once((usize::MAX, "")))
        {
            let name = if at == usize::MAX {
                qualified_name.as_str()
            } else {
                &qualified_name[at + 1..]
            };
            if name.is_empty() {
                continue;
            }
            found = self.definitions(name, &qualified_name, &language)?;
            if !found.is_empty() {
                break;
            }
        }
        if found.is_empty() {
            return Err(DomainError::InvalidArgument(format!(
                "`{qualified_name}` names no {language} definition at revision {}",
                self.snapshot.revision().sequence
            )));
        }
        let shared_by = found.len() as u32;
        let in_file: Vec<&Symbol> = match &path {
            Some(path) => found.iter().filter(|s| &s.handle.path == path).collect(),
            None => found.iter().collect(),
        };
        let chosen = match (ordinal, &path) {
            (Some(_), None) => {
                return Err(DomainError::InvalidArgument(
                    "an ordinal counts the definitions of one file; name its path".into(),
                ));
            }
            (Some(ordinal), Some(_)) => in_file.get(ordinal as usize).copied(),
            (None, _) if in_file.len() == 1 => Some(in_file[0]),
            (None, _) => None,
        };
        let Some(symbol) = chosen.cloned() else {
            let places: Vec<String> = found
                .iter()
                .take(AMBIGUOUS_PLACES)
                .map(|s| {
                    let ordinal = ordinal_in(&found, s);
                    format!(
                        "{} line {} (ordinal {ordinal})",
                        s.handle.path,
                        s.name_line + 1
                    )
                })
                .collect();
            return Err(DomainError::InvalidArgument(format!(
                "`{qualified_name}` names {} {language} definitions{}: {}; name one by path \
                 and ordinal",
                in_file.len(),
                path.as_ref()
                    .map_or(String::new(), |p| format!(" in `{p}`")),
                places.join(", ")
            )));
        };
        let hash = self.symbol_hash(&symbol)?.ok_or_else(|| {
            DomainError::InvalidArgument(format!(
                "`{}` changed on disk since the revision; anchor it again",
                symbol.handle.path
            ))
        })?;
        let head = self.head(&[])?;
        Ok(CreatedAnchor {
            anchor: Anchor {
                commit: CommitId(head.commit),
                path: symbol.handle.path.clone(),
                target: AnchorTarget::Symbol {
                    name: symbol.name.clone(),
                    qualified_name,
                    language,
                    ordinal: ordinal_in(&found, &symbol),
                    hash,
                },
            },
            location: symbol_location(&symbol),
            shared_by,
        })
    }

    fn resolve(&mut self, anchors: &[Anchor]) -> Result<Vec<AnchorStatus>, DomainError> {
        // Each commit's files once, before any anchor is weighed.
        let mut by_commit: HashMap<&CommitId, Vec<WorkspacePath>> = HashMap::new();
        for anchor in anchors {
            if !matches!(anchor.target, AnchorTarget::Symbol { .. }) {
                by_commit
                    .entry(&anchor.commit)
                    .or_default()
                    .push(anchor.path.clone());
            }
        }
        for (commit, mut paths) in by_commit {
            paths.sort_by(|a, b| a.as_str().cmp(b.as_str()));
            paths.dedup();
            self.at_commit(commit, &paths)?;
        }
        let mut statuses = Vec::with_capacity(anchors.len());
        for anchor in anchors {
            self.cx.check()?;
            statuses.push(match &anchor.target {
                AnchorTarget::File => self.resolve_file(anchor)?,
                AnchorTarget::Range {
                    range,
                    uncommitted,
                    hash,
                } => self.resolve_range(anchor, *range, *uncommitted, *hash)?,
                AnchorTarget::Symbol {
                    name,
                    qualified_name,
                    language,
                    ordinal,
                    hash,
                } => {
                    self.resolve_symbol(anchor, name, qualified_name, language, *ordinal, *hash)?
                }
            });
        }
        Ok(statuses)
    }

    fn resolve_file(&mut self, anchor: &Anchor) -> Result<AnchorStatus, DomainError> {
        if self.exists(&anchor.path)? {
            return Ok(AnchorStatus::Live(file_location(&anchor.path)));
        }
        let renamed = self.renamed(&anchor.commit, &anchor.path)?;
        Ok(match renamed.as_slice() {
            [] => AnchorStatus::Gone,
            [(path, _)] => AnchorStatus::Moved(file_location(path)),
            several => AnchorStatus::Ambiguous(
                several
                    .iter()
                    .take(AMBIGUOUS_PLACES)
                    .map(|(path, _)| file_location(path))
                    .collect(),
            ),
        })
    }

    fn resolve_range(
        &mut self,
        anchor: &Anchor,
        range: ByteRange,
        uncommitted: bool,
        hash: TextHash,
    ) -> Result<AnchorStatus, DomainError> {
        let before = if uncommitted {
            None
        } else {
            self.committed(&anchor.commit, &anchor.path)
        };
        // The file now: its own path, or the one it was renamed to.
        let (path, now, renamed) = match self.text(&anchor.path)? {
            Some(now) => (anchor.path.clone(), now, false),
            None if self.exists(&anchor.path)? => {
                // Its bytes changed on disk since the revision, which the gap says.
                return Ok(AnchorStatus::Changed(file_location(&anchor.path)));
            }
            None => {
                let renamed = self.renamed(&anchor.commit, &anchor.path)?;
                match renamed.into_iter().next() {
                    Some((path, now)) => (path, now, true),
                    None => return Ok(AnchorStatus::Gone),
                }
            }
        };
        let mapped = match &before {
            Some(before) if before.bytes == now.bytes => Mapped::Exact(range),
            Some(before) => {
                let lines = diff(before, &now);
                map_range(before, &now, &lines, range)
            }
            None if range.end <= now.len() => Mapped::Exact(range),
            None => Mapped::Near(ByteRange {
                start: range.start.min(now.len()),
                end: now.len(),
            }),
        };
        if let Mapped::Exact(at) = mapped
            && hash_text(now.slice(at)) == hash
        {
            let place = location(&path, &now, at);
            return Ok(if renamed {
                AnchorStatus::Moved(place)
            } else {
                AnchorStatus::Live(place)
            });
        }
        // Its text elsewhere in the file: laid at the column it started at on each line.
        let shape = match &before {
            Some(before) => Shape::of(before, range),
            None => Shape::of(&now, clamp(range, now.len())),
        };
        let found = self.find(&path, &now, shape, range.end - range.start, hash);
        Ok(match (found.as_slice(), mapped) {
            ([one], _) => AnchorStatus::Moved(location(&path, &now, *one)),
            ([], Mapped::Exact(at) | Mapped::Near(at)) => {
                AnchorStatus::Changed(location(&path, &now, at))
            }
            ([], Mapped::Deleted) => AnchorStatus::Gone,
            (several, _) => AnchorStatus::Ambiguous(
                several
                    .iter()
                    .map(|at| location(&path, &now, *at))
                    .collect(),
            ),
        })
    }

    /// The ranges of `shape` on the lines of `text` whose text hashes to `hash`, at most
    /// [`AMBIGUOUS_PLACES`]. A file whose search would hash more than [`SEARCH_BYTES`] (about
    /// `width` bytes on each line) is a gap.
    fn find(
        &mut self,
        path: &WorkspacePath,
        text: &Text,
        shape: Shape,
        width: u32,
        hash: TextHash,
    ) -> Vec<ByteRange> {
        if (width as usize).saturating_mul(text.starts.len()) > SEARCH_BYTES {
            self.gap(
                GapReason::LimitReached,
                Some(path),
                format!(
                    "the anchored text is not looked for elsewhere in a file this large: more \
                     than {SEARCH_BYTES} bytes to hash"
                ),
            );
            return Vec::new();
        }
        let mut found = Vec::new();
        for line in 0..text.line_count() {
            let Some(at) = shape.on(text, line) else {
                continue;
            };
            if hash_text(text.slice(at)) == hash {
                found.push(at);
                if found.len() == AMBIGUOUS_PLACES {
                    break;
                }
            }
        }
        found
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_symbol(
        &mut self,
        anchor: &Anchor,
        name: &str,
        qualified_name: &str,
        language: &LanguageId,
        ordinal: u32,
        hash: TextHash,
    ) -> Result<AnchorStatus, DomainError> {
        let found = self.definitions(name, qualified_name, language)?;
        let mut alike = Vec::new();
        for symbol in &found {
            alike.push(self.symbol_hash(symbol)? == Some(hash));
        }
        let in_file: Vec<usize> = (0..found.len())
            .filter(|at| found[*at].handle.path == anchor.path)
            .collect();
        let same: Vec<usize> = in_file.iter().copied().filter(|at| alike[*at]).collect();
        if let Some(at) = same
            .iter()
            .copied()
            .find(|at| ordinal_in(&found, &found[*at]) == ordinal)
            .or(same.first().copied())
        {
            return Ok(AnchorStatus::Live(symbol_location(&found[at])));
        }
        let elsewhere: Vec<usize> = (0..found.len())
            .filter(|at| found[*at].handle.path != anchor.path && alike[*at])
            .collect();
        let many = |ats: &[usize]| {
            AnchorStatus::Ambiguous(
                ats.iter()
                    .take(AMBIGUOUS_PLACES)
                    .map(|at| symbol_location(&found[*at]))
                    .collect(),
            )
        };
        match elsewhere.as_slice() {
            [one] => return Ok(AnchorStatus::Moved(symbol_location(&found[*one]))),
            [] => {}
            several => return Ok(many(several)),
        }
        let at_ordinal = in_file.get(ordinal as usize).or(if in_file.len() == 1 {
            in_file.first()
        } else {
            None
        });
        if let Some(at) = at_ordinal {
            return Ok(AnchorStatus::Changed(symbol_location(&found[*at])));
        }
        if !in_file.is_empty() {
            return Ok(many(&in_file));
        }
        Ok(match found.len() {
            0 => AnchorStatus::Gone,
            1 => AnchorStatus::Changed(symbol_location(&found[0])),
            _ => many(&(0..found.len()).collect::<Vec<_>>()),
        })
    }
}

/// A definition's place among those of `found` in its file, which are in file order.
fn ordinal_in(found: &[Symbol], symbol: &Symbol) -> u32 {
    found
        .iter()
        .filter(|s| s.handle.path == symbol.handle.path)
        .position(|s| s.handle.name_range == symbol.handle.name_range)
        .unwrap_or(0) as u32
}

/// `range` within a text of `len` bytes, not empty unless the text is.
fn clamp(range: ByteRange, len: u32) -> ByteRange {
    let end = range.end.min(len);
    ByteRange {
        start: range.start.min(end.saturating_sub(1)),
        end,
    }
}

fn not_in_view(path: &WorkspacePath) -> DomainError {
    DomainError::InvalidArgument(format!(
        "`{path}` is not a file of the workspace's latest revision"
    ))
}

/// A first page: anchors answer in one.
const FIRST: PageRequest = PageRequest {
    limit: 1,
    after: None,
};

impl Registry {
    fn anchor_call<T>(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        check: impl FnOnce() -> Result<(), DomainError>,
        run: impl FnOnce(&mut Call<'_>) -> Result<T, DomainError>,
    ) -> GraphResult<T> {
        // Anchors read text as symbol source does, and need the index as it does.
        self.structural(
            cx,
            workspace,
            Operation::SymbolSource,
            &FIRST,
            Reach::Own,
            check,
            |cx, graph, snapshot| {
                let Some((indexer, _)) = self.structure() else {
                    return Err(DomainError::Internal("no indexer".into()));
                };
                let mut call = Call::new(cx, indexer, graph, snapshot);
                let value = run(&mut call)?;
                call.answer(value)
            },
            |_| None,
        )
    }
}

impl AnchorQueries for Registry {
    fn create_anchor(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        request: AnchorRequest,
    ) -> GraphResult<CreatedAnchor> {
        self.anchor_call(cx, workspace, || Ok(()), |call| call.create(request))
    }

    fn resolve_anchors(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        anchors: Vec<Anchor>,
    ) -> GraphResult<Vec<AnchorStatus>> {
        let count = anchors.len();
        let check = move || {
            if count > MAX_ANCHORS {
                return Err(DomainError::InvalidArgument(format!(
                    "{count} anchors; a call resolves at most {MAX_ANCHORS}"
                )));
            }
            Ok(())
        };
        self.anchor_call(cx, workspace, check, |call| call.resolve(&anchors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Text {
        Text::new(Arc::from(s.as_bytes()))
    }

    fn range(start: u32, end: u32) -> ByteRange {
        ByteRange { start, end }
    }

    #[test]
    fn line_endings_do_not_change_the_hash_and_other_bytes_do() {
        assert_eq!(hash_text(b"a\r\nb\r\n"), hash_text(b"a\nb\n"));
        assert_ne!(hash_text(b"a\nb\n"), hash_text(b"a\nb"));
        assert_ne!(hash_text(b"a\rb"), hash_text(b"a\nb"));
    }

    fn mapped(before: &str, after: &str, at: Range<u32>) -> Option<(bool, Range<u32>)> {
        let (b, a) = (text(before), text(after));
        let lines = diff(&b, &a);
        match map_range(&b, &a, &lines, range(at.start, at.end)) {
            Mapped::Exact(r) => Some((true, r.start..r.end)),
            Mapped::Near(r) => Some((false, r.start..r.end)),
            Mapped::Deleted => None,
        }
    }

    #[test]
    fn a_range_moves_with_its_unchanged_lines_and_widens_over_changed_ones() {
        // Lines above inserted: the same text, two lines down.
        assert_eq!(
            mapped("a\nbb\nc\n", "x\ny\na\nbb\nc\n", 2..5),
            Some((true, 6..9))
        );
        // A whole-line range whose next line changed keeps its own end.
        assert_eq!(mapped("a\nbb\nc\n", "a\nbb\nz\n", 2..5), Some((true, 2..5)));
        // Its own line edited: near, over what replaced it; rewritten whole, deleted.
        assert_eq!(
            mapped("a\nbb x\nc\n", "a\nbb y\nc\n", 2..7),
            Some((false, 2..7))
        );
        assert_eq!(mapped("a\nbb\nc\n", "a\nqq\nc\n", 2..5), None);
        // Deleted beside a line that changed, in one hunk: the changed line is the other's.
        assert_eq!(
            mapped("a\nx = 1\ny = f(2)\nc\n", "a\ny = f(3)\nc\n", 2..8),
            None
        );
        assert_eq!(
            mapped("a\nx = 1\ny = f(2)\nc\n", "a\ny = f(3)\nc\n", 8..17),
            Some((false, 2..11))
        );
        // Its lines deleted.
        assert_eq!(mapped("a\nbb\nc\n", "a\nc\n", 2..5), None);
        // A commit checked out with CR LF, a working file written with LF: the same lines.
        assert_eq!(
            mapped("a\r\nbb\r\nc\r\n", "x\na\nbb\nc\n", 3..7),
            Some((true, 4..7))
        );
        assert_eq!(hash_text(b"bb\r\n"), hash_text(b"bb\n"));
        // A range ending at the end of a file without a final newline.
        assert_eq!(mapped("a\nbb", "z\na\nbb", 2..4), Some((true, 4..6)));
    }
}
