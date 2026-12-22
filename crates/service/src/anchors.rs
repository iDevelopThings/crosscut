//! Anchors ([`AnchorQueries`]) over the workspace's latest revision.
//!
//! An anchor's text is hashed by [`hash_text`]: BLAKE3 over its bytes with each `\r\n` read
//! as `\n`. A range anchor's text is its bytes, a symbol's its definition's whole body.
//!
//! Making one records the repository and the commit `HEAD` names. A range is kept in that
//! commit's version of its file when the diff from the working file maps it there and the
//! text there is the same; otherwise it is uncommitted, kept as the working file had it with
//! the shape it has on its lines ([`RangeShape`]).
//!
//! Resolving one, at the workspace's revision, each status as honest as the evidence: an
//! anchor of another repository, or one that a bound or an unknown commit leaves without a
//! place, is unlocated, with a gap naming it by its place in the request.
//!
//! - A file anchor is live while its path is in the view. Otherwise it is moved when a file
//!   added since its commit holds at least half of its lines ([`RENAME_SIMILARITY`], as Git's
//!   rename detection defaults to half), ambiguous when several do equally, and gone if none.
//!   Only additions are listed, at most [`MAX_CHANGED_FILES`], since at most
//!   [`RENAME_SEARCHES`] commits a call; a missing file none of them explains when the list
//!   was cut, or when its commit is unknown, is unlocated.
//! - A range anchor is read in its file, or the file it was renamed to as above. Its range
//!   is mapped from the commit's version to the working file through the line diff
//!   ([`crate::lines`]): its ends move with the unchanged lines they are on; otherwise each
//!   of its lines goes where it is unchanged or, changed, to the line of its hunk most like it
//!   (at least half its words, split on code boundaries, and each the other's likeliest), or,
//!   when none is, to a line in its place that replaced its hunk and paired with none; and the
//!   range spans where they went. When every line is unchanged or paired, it is there: live
//!   (moved when the file was renamed) if its hash matches, changed if not; its text
//!   elsewhere does not move it. When some of its lines were deleted, or replaced by lines
//!   unlike them, its text is looked for at the same column of every line of the file,
//!   preferring a place inside where the rest went: found once it is moved, more often
//!   ambiguous, not found it is changed where the rest went. When all were deleted with
//!   nothing in their place, the same search finds it moved or ambiguous, or it is gone. The
//!   search hashes at most [`SEARCH_BYTES`] a call.
//! - An uncommitted range is live where it was while its text is there; otherwise its text
//!   is looked for laid out in its shape, moved where found once, and unlocated where not.
//!   A committed range whose commit is unknown here is live where its text still is, and
//!   otherwise unlocated.
//! - A symbol anchor is found again by name, as a handle is: the definitions of its
//!   qualified name in its language. Of those in its file whose text still hashes alike, the
//!   one at its ordinal or the only one is live, and several elsewhere in the file are
//!   ambiguous; else one elsewhere whose text does is moved (several are ambiguous); else the
//!   one in its file at its ordinal (or the only one) is changed; else the only one elsewhere
//!   is changed, several are ambiguous, and none is gone.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use crosscut_contracts::analysis::ChangeBase;
use crosscut_contracts::anchor::{
    Anchor, AnchorLocation, AnchorQueries, AnchorRequest, AnchorStatus, AnchorTarget, CommitId,
    CreatedAnchor, MAX_ANCHORS, RangeShape, TextHash,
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
use crosscut_contracts::scope::{RepositoryId, WorkspaceId};
use crosscut_contracts::source::{ByteRange, LineSpan, WorkspacePath};
use crosscut_contracts::store::{NameMatch, PAGE_LIMIT};
use crosscut_contracts::walk::{ChangesError, CommitFiles, GitChange, GitSide};

use crate::candidates::fold;
use crate::changes::{ChangedSide, MAX_CHANGED_FILES};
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

/// Most bytes one call hashes looking for moved ranges, across all of its anchors.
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
    /// An end on a changed line, moved to the edge of what replaced it. `whole` when every
    /// line of the range is unchanged or paired with a line like it; not when one was deleted
    /// or replaced by lines unlike it.
    Near { at: ByteRange, whole: bool },
    /// Every line of it was deleted with nothing in its place.
    Deleted,
}

/// `range` of `before` in `after`, through `lines`, their diff. Ends on unchanged lines move
/// with them. Otherwise each line of the range goes where it is unchanged, or, on a changed
/// line, where its hunk took it ([`hunk_lines`]): to the line like it, or, when none is, to a
/// line in its place. The range then spans the lines they went to, and is a deletion only
/// when every line of it was removed with nothing in its place.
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
    let mut whole = true;
    // The range's lines in one hunk are consecutive, so each hunk is worked out once.
    let mut hunk: Option<(Range<u32>, Vec<Option<Went>>)> = None;
    let mut went = Vec::new();
    for line in first..=last {
        let replacing = match lines.map(line) {
            Ok(to) => {
                went.push(to);
                continue;
            }
            Err(replacing) => replacing,
        };
        if hunk.as_ref().is_none_or(|(old, _)| !old.contains(&line)) {
            hunk = lines
                .hunks
                .iter()
                .find(|(old, _)| old.contains(&line))
                .map(|(old, _)| {
                    (
                        old.clone(),
                        hunk_lines(before, after, old.clone(), replacing),
                    )
                });
        }
        match hunk
            .as_ref()
            .and_then(|(old, to)| to[(line - old.start) as usize])
        {
            Some(Went::Paired(to)) => went.push(to),
            Some(Went::InPlace(to)) => {
                whole = false;
                went.push(to);
            }
            None => whole = false,
        }
    }
    let (Some(low), Some(high)) = (went.iter().min(), went.iter().max()) else {
        return Mapped::Deleted;
    };
    let start = start.unwrap_or_else(|_| after.start(*low));
    let end = end.unwrap_or_else(|_| after.line_end(*high));
    if start < end {
        Mapped::Near {
            at: ByteRange { start, end },
            whole,
        }
    } else {
        Mapped::Deleted
    }
}

/// Where a line a hunk replaced went.
#[derive(Clone, Copy)]
enum Went {
    /// To the line like it.
    Paired(u32),
    /// To a line unlike it that took its place.
    InPlace(u32),
}

/// Most line pairs one hunk is compared by.
const PAIRED_LINES: usize = 1 << 16;

/// Where each line of `old`, a hunk of `before`, went among `new`, the lines of `after`
/// replacing it. A line and a replacing line are paired when each is the other's likeliest
/// and they are at least half alike ([`shared`]). The lines paired with none then take, in
/// order, the replacing lines with words that none paired with, the last of them taking any
/// left over: a line its hunk replaced is changed there. `None` for a line with nothing in
/// its place: its hunk added no lines, or each one it added is another line's or blank. A
/// hunk too large to compare keeps every line, paired with its first replacing line.
fn hunk_lines(before: &Text, after: &Text, old: Range<u32>, new: Range<u32>) -> Vec<Option<Went>> {
    if new.is_empty() {
        return vec![None; old.len()];
    }
    if old.len().saturating_mul(new.len()) > PAIRED_LINES {
        return vec![Some(Went::Paired(new.start)); old.len()];
    }
    fn line(text: &Text, at: u32) -> Words<'_> {
        words(text.slice(ByteRange {
            start: text.start(at),
            end: text.line_end(at),
        }))
    }
    // The highest score, the first of equals.
    fn best(scores: impl Iterator<Item = (f64, usize)>) -> Option<(f64, usize)> {
        scores.fold(None, |best, (score, at)| match best {
            Some((top, _)) if top >= score => best,
            _ => Some((score, at)),
        })
    }
    let olds: Vec<Words> = old.clone().map(|at| line(before, at)).collect();
    let news: Vec<Words> = new.clone().map(|at| line(after, at)).collect();
    let column: Vec<Option<usize>> = news
        .iter()
        .map(|b| best(olds.iter().map(|a| shared(a, b)).zip(0..)).map(|(_, i)| i))
        .collect();
    let mut to: Vec<Option<Went>> = vec![None; old.len()];
    let mut taken = vec![false; new.len()];
    for (i, a) in olds.iter().enumerate() {
        if let Some((score, j)) = best(news.iter().map(|b| shared(a, b)).zip(0..))
            && score >= 0.5
            && column[j] == Some(i)
        {
            to[i] = Some(Went::Paired(new.start + j as u32));
            taken[j] = true;
        }
    }
    let free: Vec<u32> = (0..new.len())
        .filter(|j| !taken[*j] && !news[*j].is_empty())
        .map(|j| new.start + j as u32)
        .collect();
    if let Some(last) = free.last() {
        let unpaired = to.iter_mut().filter(|went| went.is_none());
        for (k, went) in unpaired.enumerate() {
            *went = Some(Went::InPlace(free.get(k).copied().unwrap_or(*last)));
        }
    }
    to
}

/// A line's words, counted with repeats.
type Words<'a> = HashMap<&'a [u8], usize>;

/// A line's words: each run of identifier bytes (ASCII letters, digits, `_` and every
/// non-ASCII byte) and each other byte that is not whitespace, so punctuation never glues to
/// a name: `f(a: T) {` is `f ( a : T ) {`.
fn words(text: &[u8]) -> Words<'_> {
    let ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii();
    let mut counts = HashMap::new();
    let mut at = 0;
    while at < text.len() {
        if text[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        if ident(text[start]) {
            while at < text.len() && ident(text[at]) {
                at += 1;
            }
        }
        *counts.entry(&text[start..at]).or_insert(0) += 1;
    }
    counts
}

/// [`shared`] over two lines.
#[cfg(test)]
fn alike(a: &[u8], b: &[u8]) -> f64 {
    shared(&words(a), &words(b))
}

/// How alike two lines are, from 0 to 1: the share of their [`words`] they hold in common,
/// counted with repeats.
fn shared(a: &Words, b: &Words) -> f64 {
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

/// What is left of a call's search for moved text, in bytes to hash ([`SEARCH_BYTES`] at
/// first), shared by every anchor of the call.
struct Budget(usize);

impl Budget {
    /// Spends `cost` when that much is left.
    fn take(&mut self, cost: usize) -> bool {
        if cost > self.0 {
            return false;
        }
        self.0 -= cost;
        true
    }
}

/// Files by path, `None` where there is none.
type Files = HashMap<WorkspacePath, Option<Arc<Text>>>;

/// The files added since a commit, and whether more were added than were listed.
struct Added {
    files: Vec<(WorkspacePath, Arc<Text>)>,
    cut: bool,
}

/// Where a file missing from the view went.
#[derive(Clone)]
enum Renamed {
    /// The files added since its commit that keep most of its lines, the best first; none
    /// when it was deleted.
    Found(Vec<(WorkspacePath, Arc<Text>)>),
    /// Nothing can tell, for this reason.
    Unknown(String),
}

/// What one call has read and worked out, each once: working files, each commit's files,
/// the files added since a commit, each anchored file's diff from its commit and where a
/// missing one went. With them, the gaps met, the first graph answer's provenance and
/// coverage, and what is left of the search budget.
struct Call<'a> {
    cx: &'a RequestContext,
    indexer: &'a Indexer,
    graph: &'a dyn GraphProvider,
    snapshot: Arc<dyn Snapshot>,
    texts: HashMap<WorkspacePath, Option<Arc<Text>>>,
    commits: HashMap<CommitId, Option<Files>>,
    added: HashMap<CommitId, Result<Arc<Added>, String>>,
    diffs: HashMap<(CommitId, WorkspacePath), Arc<Lines>>,
    renames: HashMap<(CommitId, WorkspacePath), Renamed>,
    budget: Budget,
    /// The place in the request of the anchor being resolved, by which gaps name it.
    current: usize,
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
            diffs: HashMap::new(),
            renames: HashMap::new(),
            budget: Budget(SEARCH_BYTES),
            current: 0,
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

    /// An anchor that could not be placed, with a gap naming it by its place in the request.
    fn unlocated(&mut self, anchor: &Anchor, reason: GapReason, why: &str) -> AnchorStatus {
        let detail = format!("anchor {} (`{}`): {why}", self.current, anchor.path);
        self.gap(reason, Some(&anchor.path), detail);
        AnchorStatus::Unlocated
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
                        "{why}; anchors made at it are placed only where their text still is, \
                         and renames since are not followed"
                    ),
                );
                self.commits.insert(commit.clone(), None);
            }
            Err(ChangesError::Probe(error)) => return Err(error.into()),
        }
        Ok(())
    }

    /// The diff from `before`, `path` at `commit`, to `now`, worked out once a call.
    fn line_diff(
        &mut self,
        commit: &CommitId,
        path: &WorkspacePath,
        before: &Text,
        now: &Text,
    ) -> Arc<Lines> {
        self.diffs
            .entry((commit.clone(), path.clone()))
            .or_insert_with(|| Arc::new(diff(before, now)))
            .clone()
    }

    /// The files added since `commit` the view holds, at most [`MAX_CHANGED_FILES`], listed
    /// once per commit and for at most [`RENAME_SEARCHES`] commits a call. Past that, or for
    /// a commit Git does not know, why nothing is listed.
    fn added_since(
        &mut self,
        commit: &CommitId,
    ) -> Result<Result<Arc<Added>, String>, DomainError> {
        if let Some(added) = self.added.get(commit) {
            return Ok(added.clone());
        }
        if self.added.len() >= RENAME_SEARCHES {
            return Ok(Err(format!(
                "renames are followed since at most {RENAME_SEARCHES} commits a call, and this \
                 call met more, so where its file went is not looked for"
            )));
        }
        let base = ChangeBase::Commit(commit.0.clone());
        let mut gaps = Vec::new();
        // Only additions can be where a missing file went; other changes are not listed, so
        // they cannot crowd one out.
        let added = |change: &GitChange| {
            change.before.is_none() && !matches!(change.after, GitSide::Removed)
        };
        let listed = self
            .indexer
            .changed_bytes(self.cx, &*self.snapshot, &base, &mut gaps, &added);
        let added = match listed {
            Ok((changed, cut)) => {
                // The cut is said per anchor it leaves unplaced.
                self.gaps.extend(
                    gaps.into_iter()
                        .filter(|gap| !matches!(gap.reason, GapReason::LimitReached)),
                );
                let files: Vec<(WorkspacePath, Arc<Text>)> = changed
                    .into_iter()
                    .filter_map(|change| match change.after {
                        ChangedSide::Worktree(_, bytes) => {
                            Some((change.path, Arc::new(Text::new(bytes))))
                        }
                        _ => None,
                    })
                    .collect();
                for (path, text) in &files {
                    self.texts.insert(path.clone(), Some(text.clone()));
                }
                Ok(Arc::new(Added { files, cut }))
            }
            Err(DomainError::InvalidArgument(why)) => Err(why),
            Err(error) => return Err(error),
        };
        self.added.insert(commit.clone(), added.clone());
        Ok(added)
    }

    /// Where `path` of `commit` is now, when the view lacks it, worked out once a call: the
    /// files added since that keep most of its lines, at least [`RENAME_SIMILARITY`] of them.
    fn renamed(&mut self, commit: &CommitId, path: &WorkspacePath) -> Result<Renamed, DomainError> {
        let key = (commit.clone(), path.clone());
        if let Some(known) = self.renames.get(&key) {
            return Ok(known.clone());
        }
        let found = self.find_renamed(commit, path)?;
        self.renames.insert(key, found.clone());
        Ok(found)
    }

    fn find_renamed(
        &mut self,
        commit: &CommitId,
        path: &WorkspacePath,
    ) -> Result<Renamed, DomainError> {
        let before = match self.commits.get(commit) {
            Some(Some(files)) => files.get(path).cloned().flatten(),
            _ => {
                return Ok(Renamed::Unknown(
                    "its file is not in the view and its commit is unknown here, so where the \
                     file went cannot be told"
                        .into(),
                ));
            }
        };
        // A file its commit lacked was never committed: nothing says where it went.
        let Some(before) = before else {
            return Ok(Renamed::Found(Vec::new()));
        };
        let added = match self.added_since(commit)? {
            Ok(added) => added,
            Err(why) => return Ok(Renamed::Unknown(why)),
        };
        let mut best: Vec<(WorkspacePath, Arc<Text>)> = Vec::new();
        let mut score = RENAME_SIMILARITY;
        for (candidate, text) in &added.files {
            self.cx.check()?;
            let similarity = diff(&before, text).similarity();
            if similarity > score {
                score = similarity;
                best = vec![(candidate.clone(), text.clone())];
            } else if similarity == score && (score > RENAME_SIMILARITY || best.is_empty()) {
                best.push((candidate.clone(), text.clone()));
            }
        }
        if best.is_empty() && added.cut {
            return Ok(Renamed::Unknown(format!(
                "its file is not in the view, more than {MAX_CHANGED_FILES} files were added \
                 since its commit, and none of the first {MAX_CHANGED_FILES} in path order is \
                 it renamed"
            )));
        }
        Ok(Renamed::Found(best))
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

    /// The repository of the workspace, which every anchor made here names.
    fn repository(&self) -> Result<RepositoryId, DomainError> {
        self.cx
            .origin
            .ok_or_else(|| DomainError::Internal("an anchor call names no repository".into()))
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
                        repository: self.repository()?,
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
        // Text the commit lacks is looked for again by how it lies on its lines.
        let shape = Shape::of(&text, range);
        let uncommitted = committed.is_none().then_some(RangeShape {
            column: shape.column,
            lines: shape.last - shape.first,
            end_column: shape.end,
        });
        Ok(CreatedAnchor {
            anchor: Anchor {
                repository: self.repository()?,
                commit: CommitId(head.commit),
                path: path.clone(),
                target: AnchorTarget::Range {
                    range: committed.unwrap_or(range),
                    uncommitted,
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
            // What only declares a definition here names no other symbol.
            None => {
                let symbols = fold(found.clone());
                let is = |s: &&Symbol| symbols.iter().any(|f| f.symbol.handle == s.handle);
                found.iter().filter(is).collect()
            }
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
                repository: self.repository()?,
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
        let repository = self.repository()?;
        // Each commit's files once, before any anchor is weighed.
        let mut by_commit: HashMap<&CommitId, Vec<WorkspacePath>> = HashMap::new();
        for anchor in anchors {
            if anchor.repository == repository
                && !matches!(anchor.target, AnchorTarget::Symbol { .. })
            {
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
        for (at, anchor) in anchors.iter().enumerate() {
            self.cx.check()?;
            self.current = at;
            if anchor.repository != repository {
                statuses.push(self.unlocated(
                    anchor,
                    GapReason::Other,
                    "it was made in another repository than this workspace's",
                ));
                continue;
            }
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
        Ok(match self.renamed(&anchor.commit, &anchor.path)? {
            Renamed::Unknown(why) => self.unlocated(anchor, GapReason::LimitReached, &why),
            Renamed::Found(found) => match found.as_slice() {
                [] => AnchorStatus::Gone,
                [(path, _)] => AnchorStatus::Moved(file_location(path)),
                several => AnchorStatus::Ambiguous(
                    several
                        .iter()
                        .take(AMBIGUOUS_PLACES)
                        .map(|(path, _)| file_location(path))
                        .collect(),
                ),
            },
        })
    }

    fn resolve_range(
        &mut self,
        anchor: &Anchor,
        range: ByteRange,
        uncommitted: Option<RangeShape>,
        hash: TextHash,
    ) -> Result<AnchorStatus, DomainError> {
        // The file now: its own path, or the one it was renamed to.
        let (path, now, renamed) = match self.text(&anchor.path)? {
            Some(now) => (anchor.path.clone(), now, false),
            None if self.exists(&anchor.path)? => {
                return Ok(self.unlocated(
                    anchor,
                    GapReason::CheckoutChanged,
                    "its file changed on disk after the revision was indexed",
                ));
            }
            None => match self.renamed(&anchor.commit, &anchor.path)? {
                Renamed::Unknown(why) => {
                    return Ok(self.unlocated(anchor, GapReason::LimitReached, &why));
                }
                Renamed::Found(found) => match found.into_iter().next() {
                    Some((path, now)) => (path, now, true),
                    None => return Ok(AnchorStatus::Gone),
                },
            },
        };
        let place = |at: ByteRange| location(&path, &now, at);
        let kept = |at: ByteRange| {
            if renamed {
                AnchorStatus::Moved(place(at))
            } else {
                AnchorStatus::Live(place(at))
            }
        };
        let holds_text = |at: ByteRange| now.holds(at) && hash_text(now.slice(at)) == hash;
        let many = |found: &[ByteRange]| {
            AnchorStatus::Ambiguous(found.iter().map(|at| place(*at)).collect())
        };
        let width = range.end - range.start;

        // Never committed: nothing maps it, so it is where its text is, laid out as it was.
        if let Some(shape) = uncommitted {
            if !renamed && holds_text(range) {
                return Ok(AnchorStatus::Live(place(range)));
            }
            let shape = Shape {
                first: 0,
                column: shape.column,
                last: shape.lines,
                end: shape.end_column,
            };
            return Ok(match self.find(&now, shape, width, hash) {
                None => self.unlocated(anchor, GapReason::LimitReached, SPENT),
                Some(found) => match found.as_slice() {
                    [] => self.unlocated(
                        anchor,
                        GapReason::Other,
                        "its text was never committed and is nowhere in its file now, so \
                         nothing says where it went",
                    ),
                    [one] => AnchorStatus::Moved(place(*one)),
                    several => many(several),
                },
            });
        }

        // The commit's version of the file, which the diff maps from.
        let before = match self.commits.get(&anchor.commit) {
            Some(Some(files)) => files.get(&anchor.path).cloned().flatten(),
            _ => None,
        };
        let Some(before) = before else {
            if !renamed && holds_text(range) {
                return Ok(AnchorStatus::Live(place(range)));
            }
            return Ok(self.unlocated(
                anchor,
                GapReason::Other,
                "its commit's version of the file is unknown here and its text is not at its \
                 range, so nothing maps it",
            ));
        };
        let mapped = if before.bytes == now.bytes {
            Mapped::Exact(range)
        } else {
            let lines = self.line_diff(&anchor.commit, &anchor.path, &before, &now);
            map_range(&before, &now, &lines, range)
        };
        let shape = Shape::of(&before, range);
        Ok(match mapped {
            // The diff puts it here: it is here, changed or not.
            Mapped::Exact(at) | Mapped::Near { at, whole: true } => {
                if holds_text(at) {
                    kept(at)
                } else {
                    AnchorStatus::Changed(place(at))
                }
            }
            // Some of its lines were deleted or rewritten unlike themselves: its text may be
            // whole elsewhere, and is taken where the diff puts what is left of it first.
            Mapped::Near { at, whole: false } => {
                if holds_text(at) {
                    kept(at)
                } else {
                    match self.find(&now, shape, width, hash) {
                        None => {
                            let detail = format!(
                                "anchor {} (`{}`): {SPENT}; it is changed where its lines went",
                                self.current, anchor.path
                            );
                            self.gap(GapReason::LimitReached, Some(&anchor.path), detail);
                            AnchorStatus::Changed(place(at))
                        }
                        Some(found) => {
                            match found
                                .iter()
                                .find(|hit| hit.start >= at.start && hit.end <= at.end)
                            {
                                Some(inside) => kept(*inside),
                                None => match found.as_slice() {
                                    [] => AnchorStatus::Changed(place(at)),
                                    [one] => AnchorStatus::Moved(place(*one)),
                                    several => many(several),
                                },
                            }
                        }
                    }
                }
            }
            // Every line of it was deleted with nothing in its place: its text whole elsewhere
            // is where it went.
            Mapped::Deleted => match self.find(&now, shape, width, hash) {
                None => self.unlocated(anchor, GapReason::LimitReached, SPENT),
                Some(found) => match found.as_slice() {
                    [] => AnchorStatus::Gone,
                    [one] => AnchorStatus::Moved(place(*one)),
                    several => many(several),
                },
            },
        })
    }

    /// The ranges of `shape` on the lines of `text` whose text hashes to `hash`, at most
    /// [`AMBIGUOUS_PLACES`]; `None` when the call's [`Budget`] has not the bytes left (about
    /// `width` on each line).
    fn find(
        &mut self,
        text: &Text,
        shape: Shape,
        width: u32,
        hash: TextHash,
    ) -> Option<Vec<ByteRange>> {
        if !self
            .budget
            .take((width as usize).saturating_mul(text.starts.len()))
        {
            return None;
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
        Some(found)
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
        let many = |ats: &[usize]| {
            AnchorStatus::Ambiguous(
                ats.iter()
                    .take(AMBIGUOUS_PLACES)
                    .map(|at| symbol_location(&found[*at]))
                    .collect(),
            )
        };
        let in_file: Vec<usize> = (0..found.len())
            .filter(|at| found[*at].handle.path == anchor.path)
            .collect();
        // In its file with its text: the one at its ordinal, the only one, or, of several
        // and none at its ordinal, nothing tells which.
        let same: Vec<usize> = in_file.iter().copied().filter(|at| alike[*at]).collect();
        if let Some(at) = same
            .iter()
            .copied()
            .find(|at| ordinal_in(&found, &found[*at]) == ordinal)
        {
            return Ok(AnchorStatus::Live(symbol_location(&found[at])));
        }
        match same.as_slice() {
            [] => {}
            [one] => return Ok(AnchorStatus::Live(symbol_location(&found[*one]))),
            several => return Ok(many(several)),
        }
        let elsewhere: Vec<usize> = (0..found.len())
            .filter(|at| found[*at].handle.path != anchor.path && alike[*at])
            .collect();
        match elsewhere.as_slice() {
            [one] => return Ok(AnchorStatus::Moved(symbol_location(&found[*one]))),
            [] => {}
            several => return Ok(many(several)),
        }
        // Its text is nowhere now. What only declares a definition here is no place it may be.
        let symbols = fold(found.clone());
        let stands = |at: &usize| symbols.iter().any(|f| f.symbol.handle == found[*at].handle);
        let places: Vec<usize> = (0..found.len()).filter(stands).collect();
        let at_ordinal = in_file.get(ordinal as usize).copied().filter(stands);
        let in_file: Vec<usize> = in_file.into_iter().filter(stands).collect();
        match (at_ordinal, in_file.as_slice()) {
            (Some(at), _) => return Ok(AnchorStatus::Changed(symbol_location(&found[at]))),
            (None, [one]) => return Ok(AnchorStatus::Changed(symbol_location(&found[*one]))),
            (None, []) => {}
            (None, several) => return Ok(many(several)),
        }
        Ok(match places.as_slice() {
            [] => AnchorStatus::Gone,
            [one] => AnchorStatus::Changed(symbol_location(&found[*one])),
            several => many(several),
        })
    }
}

/// Why a range was not looked for elsewhere.
const SPENT: &str = "the call's search for moved text is spent, so its text is not looked for \
                     elsewhere in its file";

/// A definition's place among those of `found` in its file, which are in file order.
fn ordinal_in(found: &[Symbol], symbol: &Symbol) -> u32 {
    found
        .iter()
        .filter(|s| s.handle.path == symbol.handle.path)
        .position(|s| s.handle.name_range == symbol.handle.name_range)
        .unwrap_or(0) as u32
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
    fn the_search_budget_is_shared_by_every_anchor_of_a_call() {
        let mut budget = Budget(SEARCH_BYTES);
        assert!(budget.take(SEARCH_BYTES / 2));
        assert!(budget.take(SEARCH_BYTES / 2));
        assert!(!budget.take(1));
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
            Mapped::Near { at: r, .. } => Some((false, r.start..r.end)),
            Mapped::Deleted => None,
        }
    }

    fn whole(before: &str, after: &str, at: Range<u32>) -> Option<bool> {
        let (b, a) = (text(before), text(after));
        match map_range(&b, &a, &diff(&b, &a), range(at.start, at.end)) {
            Mapped::Near { whole, .. } => Some(whole),
            _ => None,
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
        // Its own line edited: near, over what replaced it; rewritten whole, still near, on
        // the line that replaced it.
        assert_eq!(
            mapped("a\nbb x\nc\n", "a\nbb y\nc\n", 2..7),
            Some((false, 2..7))
        );
        assert_eq!(
            mapped("a\nbb\nc\n", "a\nqq\nc\n", 2..5),
            Some((false, 2..5))
        );
        // A one-line signature that gained a parameter and a result.
        assert_eq!(
            mapped(
                "a\nfunc B() error {\nc\n",
                "a\nfunc B(n int) (int, error) {\nc\n",
                2..18
            ),
            Some((false, 2..31))
        );
        // Deleted beside a line that changed, in one hunk: the replacing line is the other's,
        // so nothing is in its place.
        assert_eq!(
            mapped("a\nx = 1\ny = f(2)\nc\n", "a\ny = f(3)\nc\n", 2..8),
            None
        );
        assert_eq!(
            mapped("a\nx = 1\ny = f(2)\nc\n", "a\ny = f(3)\nc\n", 8..17),
            Some((false, 2..11))
        );
        // Its lines deleted with nothing in their place, or only blank lines.
        assert_eq!(mapped("a\nbb\nc\n", "a\nc\n", 2..5), None);
        assert_eq!(mapped("a\nbb\nc\n", "a\n\n\nc\n", 2..5), None);
        // Lines unlike any they replaced take those lines in order, the last any left over.
        assert_eq!(
            mapped("a\np\nq\nr\nc\n", "a\nzz\nc\n", 6..8),
            Some((false, 2..5))
        );
        assert_eq!(
            mapped("a\np\nq\nc\n", "a\nyy\nzz\nc\n", 4..6),
            Some((false, 5..8))
        );
        // A commit checked out with CR LF, a working file written with LF: the same lines.
        assert_eq!(
            mapped("a\r\nbb\r\nc\r\n", "x\na\nbb\nc\n", 3..7),
            Some((true, 4..7))
        );
        assert_eq!(hash_text(b"bb\r\n"), hash_text(b"bb\n"));
        // A range ending at the end of a file without a final newline.
        assert_eq!(mapped("a\nbb", "z\na\nbb", 2..4), Some((true, 4..6)));
        // Every line edited in place paired; a line rewritten whole did not, nor, of two
        // lines, one replaced beside one edited.
        assert_eq!(whole("a\nbb x\nc\n", "a\nbb y\nc\n", 2..7), Some(true));
        assert_eq!(whole("a\nbb\nc\n", "a\nqq\nc\n", 2..5), Some(false));
        assert_eq!(
            whole("a\nx = 1\ny = f(2)\nc\n", "a\ny = f(3)\nc\n", 2..17),
            Some(false)
        );
    }

    #[test]
    fn words_split_on_code_boundaries() {
        // `render(a:` and `string)` no longer hide the shared `render`, `(`, `a` and `:`.
        assert_eq!(
            alike(
                b"function render(a: string) {",
                b"function render(a: string, b: number) {"
            ),
            0.8
        );
        assert_eq!(
            alike(b"func B() error {", b"func B(n int) (int, error) {"),
            2.0 / 3.0
        );
        // Names stay whole, non-ASCII ones included; whitespace is never a word.
        assert_eq!(alike("café_x".as_bytes(), "café _x".as_bytes()), 0.0);
        assert_eq!(alike(b"  ", b"\t"), 0.0);
    }
}
