//! Graph reads beside the name lookups, for [`StoredGraph`]: a symbol's source, text search
//! over the view's files and ranked symbol search.
//!
//! Text is read through [`Snapshot::read_entry`], so a file whose bytes on disk are no longer
//! the revision's is a `checkout_changed` gap, never an answer from other bytes. A match's
//! symbol is the innermost definition of the file's stored facts whose body holds the match's
//! start.
//!
//! Ranked search scores the view's distinct definition names
//! ([`SymbolIndex::definition_names`]) against the query by [`RankBasis`], then looks each
//! name up exactly, in rank order, until the page is full. A page's cursor holds the last
//! name it read and where its hits continue; the next page ranks again and starts after that
//! name's place, which a name keeps however many others are posted meanwhile.

use std::borrow::Cow;
use std::sync::Arc;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Coverage, CoverageGap, Cursor, GapReason, Page};
use crosscut_contracts::graph::{
    FileFacts, GraphResult, LONG_DEFINITION_LINES, RankBasis, RankQuery, RankedSymbol,
    SIGNATURE_CHARS, SourceMember, Sources, SymbolRef, SymbolSource, TextMatch, TextQuery,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileEntry, Snapshot, SnapshotError};
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{ByteRange, CharPosition, CharSpan, LineIndex, WorkspacePath};
use crosscut_contracts::store::{GapFile, GapKind, HitCursor, NameMatch, PAGE_LIMIT, SymbolIndex};
use nucleo_matcher::pattern::{Atom, AtomKind, CaseMatching, Normalization};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use regex::bytes::{Regex, RegexBuilder};

use crate::graph::{StoredGraph, foreign_cursor, gap_of, symbol_of_fact, token_of};

/// Most files one page of a text search reads. Further files continue on the next page.
pub const TEXT_FILES: usize = 4096;

/// Most bytes one page of a text search reads, counted by the entries' sizes. The file that
/// passes it is read whole.
pub const TEXT_BYTES: u64 = 64 << 20;

/// Most characters of a match's preview.
pub const PREVIEW_CHARS: usize = 240;

/// Characters a preview of a longer line keeps before the match.
const PREVIEW_BEFORE: usize = 80;

/// Most distinct names one ranked search scores. A view with more is ranked over the first
/// this many, in name order, and the answer says so.
pub const RANKED_NAMES: usize = 256 * PAGE_LIMIT as usize;

/// How much one page of a graph read may read. A page that reaches a bound ends early and
/// continues on the next; the defaults are the constants above.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadLimits {
    /// Files one page of a text search reads ([`TEXT_FILES`]).
    pub text_files: usize,
    /// Bytes one page of a text search reads, by the entries' sizes ([`TEXT_BYTES`]).
    pub text_bytes: u64,
    /// Distinct names one ranked search scores ([`RANKED_NAMES`]).
    pub ranked_names: usize,
    /// Names one page of a ranked search looks up ([`PAGE_LIMIT`]).
    pub probes: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            text_files: TEXT_FILES,
            text_bytes: TEXT_BYTES,
            ranked_names: RANKED_NAMES,
            probes: PAGE_LIMIT as usize,
        }
    }
}

/// The first word of a text search's cursor and of a ranked search's.
const TEXT_TOKEN: &str = "text.";
const RANK_TOKEN: &str = "rank.";

fn snapshot_failure(error: SnapshotError) -> DomainError {
    match error {
        SnapshotError::Interrupted(why) => why.into(),
        SnapshotError::Store(error) => error.into(),
        other => DomainError::Internal(format!("{other:?}")),
    }
}

/// What a file's bytes could not give, as a gap; any other failure ends the call.
fn unread(path: &WorkspacePath, error: SnapshotError) -> Result<CoverageGap, DomainError> {
    match error {
        SnapshotError::Superseded(_) => Ok(CoverageGap {
            reason: GapReason::CheckoutChanged,
            path: Some(path.clone()),
            detail: "the file changed on disk after the answer's revision was indexed; a retry \
                     reads the new bytes"
                .into(),
        }),
        SnapshotError::Io(detail) => Ok(CoverageGap {
            reason: GapReason::FileUnreadable,
            path: Some(path.clone()),
            detail,
        }),
        other => Err(snapshot_failure(other)),
    }
}

/// A short key of what a cursor's call asked, so a cursor of another query is refused.
fn query_key(parts: &[&[u8]]) -> String {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    hex::encode(&hasher.finalize().as_bytes()[..8])
}

fn with_gaps(mut coverage: Coverage, gaps: Vec<CoverageGap>) -> Coverage {
    if gaps.is_empty() {
        return coverage;
    }
    match &mut coverage {
        Coverage::Complete => Coverage::Partial(gaps),
        Coverage::Partial(found) => {
            found.extend(gaps);
            coverage
        }
    }
}

// ---------------------------------------------------------------------------------------
// A symbol's source
// ---------------------------------------------------------------------------------------

/// The text of each definition `reference` matches. A lookup by name may miss a definition in
/// a file not yet indexed, so its answer carries the view's gaps; a handle or a location names
/// its file, whose own gaps are the answer's.
pub(crate) fn symbol_source(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    reference: &SymbolRef,
    full: bool,
) -> GraphResult<Sources> {
    let revision = snapshot.revision();
    let view = crate::edges::View::new(graph, cx, snapshot);
    let mut found = crate::edges::Gaps::default();
    let resolved = view.resolve(reference, &mut found)?;
    let mut coverage = match reference {
        SymbolRef::Named(_) => graph.coverage_of(cx, snapshot, None)?,
        SymbolRef::Handle(_) | SymbolRef::At { .. } => Coverage::Complete,
    };
    let mut gaps = found.into_gaps();
    let mut answers = Vec::new();
    for at in resolved.located {
        let symbol = at.symbol;
        let path = symbol.handle.path.clone();
        let body = symbol.body;
        if at
            .file
            .facts
            .error_ranges
            .iter()
            .any(|error| error.start < body.end && body.start < error.end)
        {
            gaps.push(CoverageGap {
                reason: GapReason::ParseError,
                path: Some(path.clone()),
                detail: format!(
                    "the parser could not read part of the declaration of `{}`, so its range \
                     may not be all of it",
                    symbol.handle.qualified_name
                ),
            });
        }
        let long = symbol
            .body_lines
            .last
            .saturating_sub(symbol.body_lines.first)
            >= LONG_DEFINITION_LINES;
        let (text, members) = match snapshot.read(cx, &path) {
            Ok(bytes) => {
                // With members, the text ends at the line its first member starts on; a
                // definition whose first member starts on its own first line has no head
                // apart from it, so it answers its whole text.
                let head = (!full && long)
                    .then(|| head_end(&at.file.facts, at.index, &bytes))
                    .flatten()
                    .filter(|end| *end > body.start);
                let members = head
                    .map(|_| members_of(&at.file.facts, at.index, &bytes))
                    .filter(|members| !members.is_empty());
                let end = match &members {
                    Some(_) => head.unwrap_or(body.end),
                    None => body.end,
                };
                let text = bytes.get(body.start as usize..end as usize).map(|text| {
                    let text = String::from_utf8_lossy(text);
                    match &members {
                        Some(_) => text.trim_end().to_owned(),
                        None => text.into_owned(),
                    }
                });
                (text, members)
            }
            Err(error) => {
                let gap = unread(&path, error)?;
                if !gaps.contains(&gap) {
                    gaps.push(gap);
                }
                (None, None)
            }
        };
        answers.push(SymbolSource {
            symbol,
            text,
            members,
        });
    }
    coverage = with_gaps(coverage, gaps);
    let sources = Sources {
        matched: resolved.matched,
        answers,
    };
    Ok(graph.answer(revision, coverage, sources))
}

/// The definitions directly inside definition `index`, each by the line its name is on.
fn members_of(facts: &FileFacts, index: u32, bytes: &[u8]) -> Vec<SourceMember> {
    facts
        .definitions
        .iter()
        .filter(|d| d.container == Some(index))
        .map(|d| SourceMember {
            name: d.name.clone(),
            kind: d.kind.clone(),
            name_line: d.name_line,
            body_lines: d.body_lines,
            signature: signature(bytes, d.name_range.start as usize),
        })
        .collect()
}

/// Where the head of definition `index` ends: the start of the line its first member starts
/// on.
fn head_end(facts: &FileFacts, index: u32, bytes: &[u8]) -> Option<u32> {
    let first = facts
        .definitions
        .iter()
        .filter(|d| d.container == Some(index))
        .map(|d| d.body_range.start)
        .min()?;
    let before = bytes.get(..first as usize)?;
    Some(
        before
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |n| n as u32 + 1),
    )
}

/// The line holding byte `at`, trimmed and cut at [`SIGNATURE_CHARS`] characters.
fn signature(bytes: &[u8], at: usize) -> String {
    let at = at.min(bytes.len());
    let start = bytes[..at]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |n| n + 1);
    let end = bytes[at..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(bytes.len(), |n| at + n);
    let line = String::from_utf8_lossy(&bytes[start..end]);
    let line = line.trim();
    if line.chars().count() > SIGNATURE_CHARS {
        let mut cut: String = line.chars().take(SIGNATURE_CHARS).collect();
        cut.push('…');
        cut
    } else {
        line.to_owned()
    }
}

// ---------------------------------------------------------------------------------------
// Text search
// ---------------------------------------------------------------------------------------

/// The query's pattern compiled: a regular expression, or the escaped text, with `^` and `$`
/// at every line end. Refused before any work when it is empty or does not compile.
pub(crate) fn text_pattern(query: &TextQuery) -> Result<Regex, DomainError> {
    if query.pattern.is_empty() {
        return Err(DomainError::InvalidArgument(
            "pattern must not be empty".into(),
        ));
    }
    let source = if query.regex {
        Cow::Borrowed(query.pattern.as_str())
    } else {
        Cow::Owned(regex::escape(&query.pattern))
    };
    RegexBuilder::new(&source)
        .case_insensitive(!query.case_sensitive)
        .multi_line(true)
        .crlf(true)
        .build()
        .map_err(|error| {
            DomainError::InvalidArgument(format!(
                "pattern is not a valid regular expression: {error}"
            ))
        })
}

fn text_key(query: &TextQuery) -> String {
    let under = query.under.as_ref().map_or("", |under| under.as_str());
    query_key(&[
        query.pattern.as_bytes(),
        &[u8::from(query.regex), u8::from(query.case_sensitive)],
        under.as_bytes(),
    ])
}

/// Where a text search continues: in a file at a byte offset, or after a file.
enum Resume {
    Inside(WorkspacePath, u32),
    After(WorkspacePath),
}

fn encode_resume(key: &str, resume: &Resume) -> String {
    let (path, offset) = match resume {
        Resume::Inside(path, offset) => (path, offset.to_string()),
        Resume::After(path) => (path, String::new()),
    };
    format!(
        "{TEXT_TOKEN}{key}.{}.{offset}",
        hex::encode(path.as_str().as_bytes())
    )
}

fn decode_resume(key: &str, token: &str) -> Result<Resume, DomainError> {
    let rest = token
        .strip_prefix(TEXT_TOKEN)
        .and_then(|rest| rest.strip_prefix(key))
        .and_then(|rest| rest.strip_prefix('.'))
        .ok_or_else(foreign_cursor)?;
    let (path, offset) = rest.split_once('.').ok_or_else(foreign_cursor)?;
    let path = hex::decode(path)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|path| WorkspacePath::reaching(&path).ok())
        .ok_or_else(foreign_cursor)?;
    if offset.is_empty() {
        return Ok(Resume::After(path));
    }
    let offset = offset.parse().map_err(|_| foreign_cursor())?;
    Ok(Resume::Inside(path, offset))
}

/// One page of a text search: what it found and read so far.
struct TextPage<'a> {
    graph: &'a StoredGraph,
    cx: &'a RequestContext,
    snapshot: &'a dyn Snapshot,
    regex: Regex,
    limit: usize,
    matches: Vec<TextMatch>,
    gaps: Vec<CoverageGap>,
    files: usize,
    bytes: u64,
}

/// The facts a file's matches find their symbols in.
struct Facts {
    language: LanguageId,
    facts: Arc<FileFacts>,
    containers: Vec<Vec<String>>,
}

impl TextPage<'_> {
    fn spent(&self) -> bool {
        let limits = &self.graph.limits;
        self.files >= limits.text_files || self.bytes >= limits.text_bytes
    }

    /// Searches `entry` from byte `from`. `Some(offset)` when the page filled up before the
    /// match starting at `offset`.
    fn scan(&mut self, entry: &FileEntry, from: u32) -> Result<Option<u32>, DomainError> {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(entry.size);
        let bytes = match self.snapshot.read_entry(self.cx, entry) {
            Ok(bytes) => bytes,
            Err(error) => {
                self.gaps.push(unread(&entry.path, error)?);
                return Ok(None);
            }
        };
        // A file holding a NUL byte is not text.
        if bytes.contains(&0) {
            return Ok(None);
        }
        let Some(lines) = LineIndex::of_bytes(&bytes) else {
            return Ok(None);
        };
        let mut facts: Option<Option<Facts>> = None;
        let mut at = from as usize;
        while at <= bytes.len() {
            let Some(found) = self.regex.find_at(&bytes, at) else {
                break;
            };
            if found.is_empty() {
                // A match of no characters is not reported.
                at = found.end() + 1;
                continue;
            }
            // Both ends are within a file of at most `u32::MAX` bytes, as `lines` shows.
            let range = ByteRange::new(found.start() as u32, found.end() as u32)
                .expect("a match's start is not past its end");
            if self.matches.len() == self.limit {
                return Ok(Some(range.start));
            }
            let facts = match &facts {
                Some(facts) => facts,
                None => facts.insert(self.facts_of(entry)?),
            };
            self.matches.push(text_match(
                self.snapshot.revision(),
                entry,
                &bytes,
                &lines,
                range,
                facts.as_ref(),
            ));
            at = found.end();
        }
        Ok(None)
    }

    /// The file's facts, when rules index it. A file whose facts are not stored is a gap,
    /// since its matches' symbols are then not known.
    fn facts_of(&mut self, entry: &FileEntry) -> Result<Option<Facts>, DomainError> {
        let Some(profile) = &entry.extraction else {
            return Ok(None);
        };
        let revision = self.snapshot.revision();
        let links = self.snapshot.links();
        let index = crate::links::LinkedIndex::new(&*self.graph.symbols, links);
        match index.file_facts(self.cx, revision, &entry.path)? {
            Some((_, Some(facts))) => Ok(Some(Facts {
                language: profile.language.clone(),
                containers: facts.containers(),
                facts,
            })),
            _ => {
                self.gaps.push(gap_of(GapFile {
                    file: entry.clone(),
                    kind: GapKind::NotIndexed,
                }));
                Ok(None)
            }
        }
    }
}

/// One match, with its preview and the innermost definition it starts in.
fn text_match(
    revision: WorkspaceRevision,
    entry: &FileEntry,
    bytes: &[u8],
    lines: &LineIndex,
    range: ByteRange,
    facts: Option<&Facts>,
) -> TextMatch {
    let line = lines.line(range.start);
    let span = lines.char_span(bytes, range).unwrap_or(CharSpan {
        start: CharPosition { line, column: 0 },
        end: CharPosition {
            line: lines.line(range.end),
            column: 0,
        },
    });
    let (start, end) = lines
        .line_bounds(line, bytes.len() as u32)
        .unwrap_or((range.start, range.end));
    let mut text = &bytes[start as usize..end as usize];
    if start == 0 && text.starts_with("\u{feff}".as_bytes()) {
        text = &text[3..];
    }
    let text = String::from_utf8_lossy(text);
    let text = text.trim_end_matches(['\r', '\n']);
    // The preview starts at the line's code, not its indentation, unless the match is in it.
    let indent = text
        .chars()
        .take_while(|c| c.is_whitespace())
        .count()
        .min(span.start.column as usize);
    let (preview, preview_column) = if text.chars().count() - indent <= PREVIEW_CHARS {
        (text.chars().skip(indent).collect(), indent as u32)
    } else {
        let first = (span.start.column as usize)
            .saturating_sub(PREVIEW_BEFORE)
            .max(indent);
        (
            text.chars().skip(first).take(PREVIEW_CHARS).collect(),
            first as u32,
        )
    };
    let symbol = facts.and_then(|facts| {
        facts
            .facts
            .definitions
            .iter()
            .enumerate()
            .filter(|(_, d)| d.body_range.start <= range.start && range.start < d.body_range.end)
            .min_by_key(|(_, d)| d.body_range.len())
            .map(|(index, definition)| {
                symbol_of_fact(
                    revision,
                    entry.path.clone(),
                    facts.language.clone(),
                    definition,
                    facts.containers[index].clone(),
                )
            })
    });
    TextMatch {
        path: entry.path.clone(),
        range,
        span,
        preview,
        preview_column,
        symbol,
    }
}

pub(crate) fn search_text(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &TextQuery,
) -> GraphResult<Page<TextMatch>> {
    let revision = snapshot.revision();
    let key = text_key(query);
    let resume = token_of(&query.page, revision)?
        .map(|token| decode_resume(&key, token))
        .transpose()?;
    let mut page = TextPage {
        graph,
        cx,
        snapshot,
        regex: text_pattern(query)?,
        limit: query.page.limit.clamp(1, PAGE_LIMIT) as usize,
        matches: Vec::new(),
        gaps: Vec::new(),
        files: 0,
        bytes: 0,
    };
    let under = query.under.as_ref();
    let mut after = match resume {
        None => None,
        Some(Resume::After(path)) => Some(path),
        Some(Resume::Inside(path, offset)) => {
            let entry = snapshot
                .entry(cx, &path)
                .map_err(snapshot_failure)?
                .ok_or_else(foreign_cursor)?;
            if let Some(stop) = page.scan(&entry, offset)? {
                return finish(
                    graph,
                    snapshot,
                    page,
                    Some(Resume::Inside(path, stop)),
                    &key,
                );
            }
            Some(path)
        }
    };
    loop {
        let entries = snapshot
            .entries(cx, under, after.as_ref(), PAGE_LIMIT)
            .map_err(snapshot_failure)?;
        let complete = entries.len() < PAGE_LIMIT as usize;
        for entry in entries {
            if page.spent() {
                let next = after.map(Resume::After);
                return finish(graph, snapshot, page, next, &key);
            }
            if let Some(stop) = page.scan(&entry, 0)? {
                let next = Some(Resume::Inside(entry.path, stop));
                return finish(graph, snapshot, page, next, &key);
            }
            after = Some(entry.path);
        }
        if complete {
            return finish(graph, snapshot, page, None, &key);
        }
    }
}

fn finish(
    graph: &StoredGraph,
    snapshot: &dyn Snapshot,
    page: TextPage<'_>,
    next: Option<Resume>,
    key: &str,
) -> GraphResult<Page<TextMatch>> {
    let revision = snapshot.revision();
    let next = next.map(|resume| Cursor {
        revision,
        token: encode_resume(key, &resume),
    });
    let coverage = with_gaps(Coverage::Complete, page.gaps);
    Ok(graph.answer(
        revision,
        coverage,
        Page {
            items: page.matches,
            next,
        },
    ))
}

// ---------------------------------------------------------------------------------------
// Ranked symbol search
// ---------------------------------------------------------------------------------------

/// Where a name ranks: its basis's order, two numbers ordering names of one basis, and the
/// name. Smaller ranks first.
type RankKey = (u8, u32, u32, String);

/// Scores names against one query.
struct Ranker {
    query: String,
    fold: String,
    length: usize,
    atom: Atom,
    matcher: Matcher,
    buffer: Vec<char>,
    max_edits: usize,
}

impl Ranker {
    fn new(query: &str) -> Self {
        let fold = fold(query);
        let length = fold.chars().count();
        Self {
            atom: Atom::new(
                query,
                CaseMatching::Ignore,
                Normalization::Smart,
                AtomKind::Fuzzy,
                false,
            ),
            matcher: Matcher::new(Config::DEFAULT),
            buffer: Vec::new(),
            // A misspelling of one or two characters is no evidence of anything.
            max_edits: match length {
                0..=2 => 0,
                3..=5 => 1,
                _ => (1 + length / 5).min(3),
            },
            query: query.to_owned(),
            fold,
            length,
        }
    }

    fn rank(&mut self, name: &str) -> Option<(RankKey, RankBasis)> {
        let folded = fold(name);
        let length = folded.chars().count() as u32;
        let key = |order: u8, a: u32, b: u32| (order, a, b, name.to_owned());
        if folded == self.fold {
            let case = u32::from(name != self.query);
            return Some((key(0, case, 0), RankBasis::Exact));
        }
        if folded.starts_with(&self.fold) {
            return Some((key(1, length, 0), RankBasis::Prefix));
        }
        if let Some(at) = folded.find(&self.fold) {
            let at = folded[..at].chars().count() as u32;
            return Some((key(2, at, length), RankBasis::Substring));
        }
        if let Some(score) = self
            .atom
            .score(Utf32Str::new(name, &mut self.buffer), &mut self.matcher)
        {
            // The highest score first.
            let score = u32::from(u16::MAX - score);
            return Some((key(3, score, length), RankBasis::Subsequence));
        }
        if self.max_edits > 0 && (length as usize).abs_diff(self.length) <= self.max_edits {
            let edits = strsim::osa_distance(&folded, &self.fold);
            if edits <= self.max_edits {
                let edits = edits as u32;
                return Some((
                    key(4, edits, length.abs_diff(self.length as u32)),
                    RankBasis::Misspelling { edits },
                ));
            }
        }
        None
    }
}

/// The lower-case fold the store orders names by.
fn fold(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

fn rank_key(query: &RankQuery) -> String {
    let kinds: Vec<&str> = query.kinds.iter().map(|kind| kind.word()).collect();
    let under = query.under.as_ref().map_or("", |under| under.as_str());
    query_key(&[
        query.name.as_bytes(),
        kinds.join(",").as_bytes(),
        under.as_bytes(),
    ])
}

/// The name a ranked page stopped at, and where its hits continue: `None` after all of them.
fn decode_rank(key: &str, token: &str) -> Result<(String, Option<HitCursor>), DomainError> {
    let rest = token
        .strip_prefix(RANK_TOKEN)
        .and_then(|rest| rest.strip_prefix(key))
        .and_then(|rest| rest.strip_prefix('.'))
        .ok_or_else(foreign_cursor)?;
    let (name, within) = rest.split_once('.').ok_or_else(foreign_cursor)?;
    let name = hex::decode(name)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(foreign_cursor)?;
    let within = match within {
        "" => None,
        within => Some(HitCursor(
            hex::decode(within).map_err(|_| foreign_cursor())?,
        )),
    };
    Ok((name, within))
}

fn encode_rank(key: &str, name: &str, within: Option<&HitCursor>) -> String {
    format!(
        "{RANK_TOKEN}{key}.{}.{}",
        hex::encode(name.as_bytes()),
        within.map(|at| hex::encode(&at.0)).unwrap_or_default()
    )
}

pub(crate) fn rank_symbols(
    graph: &StoredGraph,
    cx: &RequestContext,
    snapshot: &dyn Snapshot,
    query: &RankQuery,
) -> GraphResult<Page<RankedSymbol>> {
    let revision = snapshot.revision();
    if query.name.is_empty() {
        return Err(DomainError::InvalidArgument(
            "name must not be empty".into(),
        ));
    }
    let index = crate::links::LinkedIndex::new(&*graph.symbols, snapshot.links());
    let key = rank_key(query);
    let resume = token_of(&query.page, revision)?
        .map(|token| decode_rank(&key, token))
        .transpose()?;
    let mut ranker = Ranker::new(&query.name);
    let mut ranked: Vec<(RankKey, RankBasis)> = Vec::new();
    let mut gaps = Vec::new();
    let mut after: Option<String> = None;
    let cap = graph.limits.ranked_names;
    let mut read = 0usize;
    loop {
        // One name past the cap shows whether there are more.
        let ask = (cap + 1 - read).min(PAGE_LIMIT as usize);
        let mut names = index.definition_names(cx, revision, after.as_deref(), ask as u32)?;
        let complete = names.len() < ask;
        let over = read + names.len() > cap;
        names.truncate(cap - read);
        read += names.len();
        ranked.extend(names.iter().filter_map(|name| ranker.rank(name)));
        after = names.into_iter().last();
        if over {
            gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail: format!(
                    "the workspace defines more than {cap} distinct names; only the first \
                     {cap} in name order were ranked"
                ),
            });
            break;
        }
        if complete {
            break;
        }
    }
    ranked.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let (start, mut within) = match resume {
        None => (0, None),
        Some((name, within)) => {
            let Some((last, _)) = ranker.rank(&name) else {
                return Err(foreign_cursor());
            };
            let start = if within.is_some() {
                ranked.partition_point(|(key, _)| *key < last)
            } else {
                ranked.partition_point(|(key, _)| *key <= last)
            };
            (start, within)
        }
    };
    let limit = query.page.limit.clamp(1, PAGE_LIMIT) as usize;
    let mut items: Vec<RankedSymbol> = Vec::new();
    let mut next: Option<(String, Option<HitCursor>)> = None;
    for (probed, (rank, basis)) in ranked[start.min(ranked.len())..].iter().enumerate() {
        let name = &rank.3;
        if items.len() == limit || probed == graph.limits.probes {
            // Continue after the name before this one, which the page read whole.
            next = Some((ranked[start + probed - 1].0.3.clone(), None));
            break;
        }
        let hits = index.definitions(
            cx,
            revision,
            &NameMatch::Exact(name.clone()),
            &query.kinds,
            query.under.as_ref(),
            within.take().as_ref(),
            (limit - items.len()) as u32,
        )?;
        items.extend(hits.hits.into_iter().map(|hit| RankedSymbol {
            symbol: crate::graph::symbol_of_hit(revision, hit),
            basis: *basis,
        }));
        if let Some(more) = hits.next {
            next = Some((name.clone(), Some(more)));
            break;
        }
    }
    let next = next.map(|(name, within)| Cursor {
        revision,
        token: encode_rank(&key, &name, within.as_ref()),
    });
    let coverage = with_gaps(graph.coverage_of(cx, snapshot, query.under.as_ref())?, gaps);
    Ok(graph.answer(revision, coverage, Page { items, next }))
}
