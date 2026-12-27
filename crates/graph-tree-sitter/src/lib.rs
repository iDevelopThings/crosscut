//! Tree-sitter extraction: a file's bytes to [`FileFacts`] under a plugin's rules.
//!
//! Each dialect's grammar and query are compiled once and shared by every extraction.
//! Parsers are pooled. The tree of each extraction is kept in a cache bounded by measured
//! bytes, keyed by content and dialect, so when a path's content changes and the caller names
//! what it held before, the new bytes are parsed incrementally from the old tree, edited by
//! the exact byte differences. The facts are the same either way; only the parse is cheaper.
//! Code with syntax errors is the exception Tree-sitter leaves open: its error recovery can
//! depend on the nodes it reused, so a tree with errors is always parsed afresh. A tree with
//! errors is also parsed again with the broken lines blanked ([`recover`]), so a half-typed
//! declaration does not take the declarations after it.

mod edits;
mod facts;
mod heap;
mod recover;
mod rules;

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crosscut_contracts::graph::{
    ExtractError, ExtractInput, ExtractionProfile, FactExtractor, FileFacts, ProfileChoice,
    StructuralRules,
};
use crosscut_contracts::plugin::{LanguageId, LanguagePlugin};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::source::{ContentId, WorkspacePath};
use tree_sitter::{Language, ParseOptions, ParseState, Parser, Point, Range, Tree};

use crate::rules::Compiled;

/// Version of how this crate interprets a tags query's captures and recovers from errors.
/// Part of every [`ExtractionProfile`], so a change here never serves facts the old
/// interpretation made.
pub const EXTRACTOR_VERSION: u32 = 5;

/// What the extractor has done and holds, for status and tests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ExtractorStats {
    /// Parses with no earlier tree to start from.
    pub fresh_parses: u64,
    /// Parses that started from the tree of the path's previous content.
    pub incremental_parses: u64,
    /// Incremental parses whose tree had errors, so the file was parsed afresh as well.
    pub recovered_parses: u64,
    /// Parses of a broken file with lines blanked, to keep what follows a broken declaration.
    pub recovery_parses: u64,
    /// Time spent parsing, and turning trees into facts, across every extraction.
    pub parse_time: Duration,
    pub query_time: Duration,
    pub cached_trees: usize,
    /// Bytes of source the cached trees were parsed from, kept to diff against.
    pub cached_source_bytes: usize,
    /// What Tree-sitter holds on the heap in this process: every tree, parser and query.
    pub tree_sitter_heap_bytes: usize,
}

struct Dialect {
    profile: ExtractionProfile,
    compiled: Compiled,
}

pub struct TreeSitterExtractor {
    dialects: Vec<Dialect>,
    by_profile: HashMap<ExtractionProfile, usize>,
    /// By plugin and lower-case extension: a dialect, or why its rules cannot be used.
    by_extension: HashMap<(LanguageId, String), Result<usize, String>>,
    parsers: Mutex<Vec<Parser>>,
    cache: Mutex<TreeCache>,
    fresh_parses: AtomicU64,
    incremental_parses: AtomicU64,
    recovered_parses: AtomicU64,
    recovery_parses: AtomicU64,
    parse_nanos: AtomicU64,
    query_nanos: AtomicU64,
}

impl TreeSitterExtractor {
    /// Compiles every plugin's rules. Rules that do not compile are kept as the reason their
    /// files cannot be extracted. Kept trees, with the source they were parsed from, are
    /// evicted least recently used first while Tree-sitter's heap and that source together
    /// exceed `tree_cache_bytes`; zero keeps none, so every parse is fresh.
    pub fn new(plugins: &[Arc<dyn LanguagePlugin>], tree_cache_bytes: usize) -> Self {
        heap::install();
        let mut dialects = Vec::new();
        let mut by_profile = HashMap::new();
        let mut by_extension = HashMap::new();
        // Side by side, since a large grammar's query takes most of a second.
        let all: Vec<(LanguageId, StructuralRules)> = plugins
            .iter()
            .flat_map(|plugin| {
                let rules = plugin.structural_rules().into_iter();
                rules.map(move |rules| (plugin.id(), rules))
            })
            .collect();
        let compiled: Vec<Result<Compiled, String>> = std::thread::scope(|scope| {
            let running: Vec<_> = all
                .iter()
                .map(|(_, rules)| scope.spawn(|| rules::compile(rules)))
                .collect();
            running
                .into_iter()
                .map(|thread| {
                    thread
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        });
        for ((language, rules), compiled) in all.into_iter().zip(compiled) {
            let chosen = compiled.map(|compiled| {
                let profile = ExtractionProfile {
                    language: language.clone(),
                    dialect: rules.dialect.clone(),
                    grammar_version: rules.grammar_version.clone(),
                    rules_version: rules.rules_version,
                    extractor_version: EXTRACTOR_VERSION,
                };
                by_profile.insert(profile.clone(), dialects.len());
                dialects.push(Dialect { profile, compiled });
                dialects.len() - 1
            });
            let chosen = chosen
                .map_err(|reason| format!("the {} rules of {language}: {reason}", rules.dialect));
            for extension in &rules.extensions {
                // The first dialect to claim an extension keeps it.
                by_extension
                    .entry((language.clone(), extension.to_lowercase()))
                    .or_insert_with(|| chosen.clone());
            }
        }
        Self {
            dialects,
            by_profile,
            by_extension,
            parsers: Mutex::new(Vec::new()),
            cache: Mutex::new(TreeCache::new(tree_cache_bytes)),
            fresh_parses: AtomicU64::new(0),
            incremental_parses: AtomicU64::new(0),
            recovered_parses: AtomicU64::new(0),
            recovery_parses: AtomicU64::new(0),
            parse_nanos: AtomicU64::new(0),
            query_nanos: AtomicU64::new(0),
        }
    }

    pub fn stats(&self) -> ExtractorStats {
        let cache = lock(&self.cache);
        ExtractorStats {
            fresh_parses: self.fresh_parses.load(Ordering::Relaxed),
            incremental_parses: self.incremental_parses.load(Ordering::Relaxed),
            recovered_parses: self.recovered_parses.load(Ordering::Relaxed),
            recovery_parses: self.recovery_parses.load(Ordering::Relaxed),
            parse_time: Duration::from_nanos(self.parse_nanos.load(Ordering::Relaxed)),
            query_time: Duration::from_nanos(self.query_nanos.load(Ordering::Relaxed)),
            cached_trees: cache.entries.len(),
            cached_source_bytes: cache.source_bytes,
            tree_sitter_heap_bytes: heap::live_bytes(),
        }
    }

    fn parse(
        &self,
        cx: &RequestContext,
        dialect: &Dialect,
        bytes: &[u8],
        old: Option<&Tree>,
    ) -> Result<Tree, ExtractError> {
        self.parse_ranges(cx, &dialect.compiled.language, bytes, old, &[])
    }

    /// Parses `bytes` with `language`, over `ranges` alone unless empty.
    fn parse_ranges(
        &self,
        cx: &RequestContext,
        language: &Language,
        bytes: &[u8],
        old: Option<&Tree>,
        ranges: &[Range],
    ) -> Result<Tree, ExtractError> {
        let mut parser = lock(&self.parsers).pop().unwrap_or_default();
        // Setting the language also resets the parser, so one a cancelled parse left part-way
        // starts this input from the beginning.
        parser
            .set_language(language)
            .expect("checked when the rules were compiled");
        parser
            .set_included_ranges(ranges)
            .map_err(|_| ExtractError::Incomplete("an injection's ranges overlap".into()))?;
        let mut stop = |_: &ParseState| {
            if cx.interruption().is_some() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let tree = parser.parse_with_options(
            &mut |offset: usize, _: Point| bytes.get(offset..).unwrap_or_default(),
            old,
            Some(ParseOptions::new().progress_callback(&mut stop)),
        );
        // A pooled parser parses the whole input unless told otherwise.
        parser
            .set_included_ranges(&[])
            .expect("the whole input is a valid range");
        lock(&self.parsers).push(parser);
        match tree {
            Some(tree) => Ok(tree),
            None => Err(match cx.interruption() {
                Some(interruption) => ExtractError::Interrupted(interruption),
                None => ExtractError::Incomplete("the parser returned no tree".into()),
            }),
        }
    }

    /// Each node of an injection's kind in `tree`, parsed by the injection's grammar over its
    /// text without its named children's, with the injection's index.
    fn parse_injections(
        &self,
        cx: &RequestContext,
        compiled: &Compiled,
        tree: &Tree,
        bytes: &[u8],
    ) -> Result<Vec<(usize, Tree)>, ExtractError> {
        let mut trees = Vec::new();
        if compiled.injections.is_empty() {
            return Ok(trees);
        }
        let mut cursor = tree.walk();
        loop {
            let node = cursor.node();
            let at = compiled
                .injections
                .iter()
                .position(|(kind, _)| kind == node.kind());
            if let Some(at) = at {
                cx.check().map_err(ExtractError::Interrupted)?;
                let mut ranges = Vec::new();
                let mut range = node.range();
                let mut children = node.walk();
                for child in node.named_children(&mut children) {
                    let child = child.range();
                    if child.start_byte > range.start_byte {
                        ranges.push(Range {
                            end_byte: child.start_byte,
                            end_point: child.start_point,
                            ..range
                        });
                    }
                    range.start_byte = range.start_byte.max(child.end_byte);
                    range.start_point = range.start_point.max(child.end_point);
                }
                if range.end_byte > range.start_byte {
                    ranges.push(range);
                }
                if !ranges.is_empty() {
                    let language = &compiled.injections[at].1.language;
                    trees.push((at, self.parse_ranges(cx, language, bytes, None, &ranges)?));
                }
            }
            // An injected node's children are its own grammar's to read.
            if at.is_none() && cursor.goto_first_child() {
                continue;
            }
            if cursor.goto_next_sibling() {
                continue;
            }
            loop {
                if !cursor.goto_parent() {
                    return Ok(trees);
                }
                if cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }
}

impl FactExtractor for TreeSitterExtractor {
    fn profile(&self, language: &LanguageId, path: &WorkspacePath) -> ProfileChoice {
        let name = path.as_str().rsplit('/').next().unwrap_or_default();
        let Some((_, extension)) = name.rsplit_once('.') else {
            return ProfileChoice::NoRules;
        };
        match self
            .by_extension
            .get(&(language.clone(), extension.to_lowercase()))
        {
            None => ProfileChoice::NoRules,
            Some(Ok(at)) => ProfileChoice::Rules(self.dialects[*at].profile.clone()),
            Some(Err(reason)) => ProfileChoice::Unavailable(reason.clone()),
        }
    }

    fn extract(
        &self,
        cx: &RequestContext,
        profile: &ExtractionProfile,
        input: ExtractInput<'_>,
    ) -> Result<FileFacts, ExtractError> {
        let &at = self
            .by_profile
            .get(profile)
            .ok_or(ExtractError::UnknownProfile)?;
        let dialect = &self.dialects[at];
        if u32::try_from(input.bytes.len()).is_err() {
            return Err(ExtractError::TooLarge);
        }
        cx.check().map_err(ExtractError::Interrupted)?;
        let bytes = blanked(&dialect.compiled.blanked, input.bytes);
        let input = ExtractInput {
            bytes: &bytes,
            ..input
        };

        let old = input
            .previous
            .filter(|previous| *previous != input.content)
            .and_then(|previous| lock(&self.cache).get(previous, at))
            // A tree with errors is not reused: what it gives may differ from a fresh parse,
            // which would then run as well.
            .filter(|(_, tree)| !tree.root_node().has_error())
            .map(|(old_bytes, mut tree)| {
                for edit in edits::edits(&old_bytes, input.bytes) {
                    tree.edit(&edit);
                }
                tree
            });
        let started = Instant::now();
        let mut tree = self.parse(cx, dialect, input.bytes, old.as_ref())?;
        if old.is_some() && tree.root_node().has_error() {
            // Error recovery depends on which old nodes the parser could reuse, so an
            // incremental parse of broken code can recover differently from a fresh one. The
            // facts are cached by content alone, so they must not depend on the path's
            // history: broken code is parsed afresh.
            self.recovered_parses.fetch_add(1, Ordering::Relaxed);
            tree = self.parse(cx, dialect, input.bytes, None)?;
            self.fresh_parses.fetch_add(1, Ordering::Relaxed);
        } else if old.is_some() {
            self.incremental_parses.fetch_add(1, Ordering::Relaxed);
        } else {
            self.fresh_parses.fetch_add(1, Ordering::Relaxed);
        }
        drop(old);
        // Only a broken file is parsed again, and that only after the parse that found it
        // broken, so the facts still depend on the bytes alone.
        let recovered = if tree.root_node().has_error() {
            let recovered = recover::recover(input.bytes, &tree, |text| {
                self.parse(cx, dialect, text, None)
            })?;
            self.recovery_parses
                .fetch_add(recovered.parses, Ordering::Relaxed);
            Some(recovered).filter(|recovered| !recovered.blanked.is_empty())
        } else {
            None
        };
        let injected = self.parse_injections(cx, &dialect.compiled, &tree, input.bytes)?;
        let parsed = Instant::now();
        add_nanos(&self.parse_nanos, parsed - started);

        let facts = match &recovered {
            None => facts::extract(cx, &dialect.compiled, &tree, &injected, input.bytes)?,
            Some(recovered) => facts::extract_recovered(
                cx,
                &dialect.compiled,
                &tree,
                &recovered.tree,
                &recovered.blanked,
                &injected,
                input.bytes,
            )?,
        };
        add_nanos(&self.query_nanos, parsed.elapsed());
        // A tree with errors is never the start of a parse, so it would only take the budget.
        if !tree.root_node().has_error() {
            lock(&self.cache).insert(input.content, at, input.bytes, tree);
        }
        Ok(facts)
    }
}

/// `bytes` with what the first group of each of `patterns` matches read as spaces, every offset
/// and line staying where it was.
fn blanked<'a>(patterns: &[regex::bytes::Regex], bytes: &'a [u8]) -> Cow<'a, [u8]> {
    let mut text = Cow::Borrowed(bytes);
    for pattern in patterns {
        // Each match is looked for from where the last one's group ended, since what a pattern
        // reads past its group to know it by may be the next one's.
        let mut found = Vec::new();
        let mut at = 0;
        while at <= text.len()
            && let Some(groups) = pattern.captures_at(&text, at)
        {
            let whole = groups.get(0).map_or(at, |whole| whole.end());
            let next = match groups.get(1) {
                Some(group) if !group.is_empty() => {
                    found.push(group.range());
                    group.end()
                }
                _ => whole,
            };
            at = next.max(at + 1);
        }
        for range in found {
            for byte in &mut text.to_mut()[range] {
                if *byte != b'\n' && *byte != b'\r' {
                    *byte = b' ';
                }
            }
        }
    }
    text
}

fn add_nanos(counter: &AtomicU64, elapsed: Duration) {
    counter.fetch_add(
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|held| held.into_inner())
}

/// Trees by content and dialect, least recently used first out.
struct TreeCache {
    budget: usize,
    entries: HashMap<(ContentId, usize), Cached>,
    /// Use order: tick to key.
    order: BTreeMap<u64, (ContentId, usize)>,
    tick: u64,
    source_bytes: usize,
}

struct Cached {
    bytes: Arc<[u8]>,
    tree: Tree,
    used: u64,
}

impl TreeCache {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            entries: HashMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            source_bytes: 0,
        }
    }

    fn touch(&mut self, key: (ContentId, usize)) -> u64 {
        self.tick += 1;
        self.order.insert(self.tick, key);
        self.tick
    }

    /// The source and a copy of the tree, which shares the cached tree's nodes until edited.
    fn get(&mut self, content: ContentId, dialect: usize) -> Option<(Arc<[u8]>, Tree)> {
        let key = (content, dialect);
        let used = self.entries.get(&key)?.used;
        self.order.remove(&used);
        let used = self.touch(key);
        let cached = self.entries.get_mut(&key).expect("present");
        cached.used = used;
        Some((cached.bytes.clone(), cached.tree.clone()))
    }

    fn insert(&mut self, content: ContentId, dialect: usize, bytes: &[u8], tree: Tree) {
        if self.budget == 0 {
            return;
        }
        let key = (content, dialect);
        if let Some(previous) = self.entries.remove(&key) {
            self.order.remove(&previous.used);
            self.source_bytes -= previous.bytes.len();
        }
        let used = self.touch(key);
        self.source_bytes += bytes.len();
        self.entries.insert(
            key,
            Cached {
                bytes: bytes.into(),
                tree,
                used,
            },
        );
        while heap::live_bytes() + self.source_bytes > self.budget {
            let Some((_, oldest)) = self.order.pop_first() else {
                break;
            };
            let evicted = self.entries.remove(&oldest).expect("ordered entries exist");
            self.source_bytes -= evicted.bytes.len();
        }
    }
}
