//! The definitions a [`SymbolRef`] names, for neighbors, traces and a symbol's source: one
//! resolver, so the three operations match a location or a name alike.
//!
//! A handle names one definition ([`View::locate`]). A location names the definitions whose
//! names start on its line, else those whose bodies do, as a listing's `at` shows them. A
//! name is never refused for being ambiguous: every match is counted and the first
//! [`MATCHES_ANSWERED`] answered, by qualified name, then path and line, and a coverage gap
//! names the rest. Names are looked up through [`SymbolIndex::definitions`], the index symbol
//! search reads, by each part from a `.` to the end (a definition's own name may hold a `.`),
//! and the hits filtered by qualified name: exactly, else ending with it after a `.`.
//!
//! [`SymbolIndex::definitions`]: crosscut_contracts::store::SymbolIndex::definitions

use std::rc::Rc;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::GapReason;
use crosscut_contracts::graph::{
    MATCHES_ANSWERED, Matched, Symbol, SymbolHandle, SymbolKind, SymbolRef,
};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{HitCursor, NameMatch, PAGE_LIMIT, SymbolIndex};

use crate::candidates::fold;
use crate::edges::{Gaps, Located, View};
use crate::graph::symbol_of_hit;
use crate::links::LinkedIndex;

/// Most definitions of one name a lookup by name examines. A name with more is counted only
/// that far, and the answer says so.
pub const NAME_SCAN: usize = 4 * PAGE_LIMIT as usize;

/// Most definitions a [`DomainError::NoSymbolAt`] names as the nearest.
pub const NEAREST: usize = 5;

/// Most unanswered matches a gap names; the rest are counted.
const LISTED_REST: usize = 16;

/// What a reference matched: how many, and the definitions answered for, in order.
pub(crate) struct Resolved {
    pub(crate) matched: Matched,
    pub(crate) located: Vec<Located>,
}

/// How a definition is cited in a gap: its qualified name, kind and line.
pub(crate) fn cite(symbol: &Symbol) -> String {
    format!(
        "{} ({}, {}:{})",
        symbol.handle.qualified_name,
        symbol.kind.word(),
        symbol.handle.path.as_str(),
        symbol.name_line.saturating_add(1)
    )
}

impl View<'_> {
    /// The definitions `reference` names at this revision, at most [`MATCHES_ANSWERED`] of
    /// them, with a gap in `gaps` for those left out. One that only declares stands for what
    /// defines it ([`View::defining`]), so either names the one symbol.
    pub(crate) fn resolve(
        &self,
        reference: &SymbolRef,
        gaps: &mut Gaps,
    ) -> Result<Resolved, DomainError> {
        let mut resolved = self.matches(reference, gaps)?;
        if !resolved
            .located
            .iter()
            .any(|at| at.symbol.signature.declares)
        {
            return Ok(resolved);
        }
        let mut located: Vec<Located> = Vec::new();
        let matched = resolved.located.len() as u32;
        for at in resolved.located {
            for at in self.defining(at)? {
                if !located.iter().any(|l| l.symbol.handle == at.symbol.handle) {
                    located.push(at);
                }
            }
        }
        let unanswered = resolved.matched.total - matched;
        resolved.matched.total = unanswered + located.len() as u32;
        located.truncate(MATCHES_ANSWERED as usize);
        resolved.matched.answered = located.len() as u32;
        resolved.located = located;
        Ok(resolved)
    }

    fn matches(&self, reference: &SymbolRef, gaps: &mut Gaps) -> Result<Resolved, DomainError> {
        match reference {
            SymbolRef::Handle(handle) => Ok(Resolved {
                matched: Matched::ONE,
                located: vec![self.locate(handle)?],
            }),
            SymbolRef::At { path, line, name } => self.at_line(path, *line, name.as_deref()),
            SymbolRef::Named(name) => self.named(name, gaps),
        }
    }

    fn at_line(
        &self,
        path: &WorkspacePath,
        line: u32,
        name: Option<&str>,
    ) -> Result<Resolved, DomainError> {
        let Some(file) = self.file(path)? else {
            return Err(DomainError::InvalidArgument(format!(
                "`{}` is not a file of the workspace's revision {} with indexed definitions",
                path.as_str(),
                self.revision.sequence
            )));
        };
        let definitions = &file.facts.definitions;
        let named = |index: usize| {
            name.is_none_or(|name| {
                definitions[index].name == name
                    || SymbolHandle::qualify(&file.containers[index], &definitions[index].name)
                        == name
            })
        };
        let on = |starts: &dyn Fn(usize) -> bool| -> Vec<usize> {
            (0..definitions.len())
                .filter(|&index| starts(index) && named(index))
                .collect()
        };
        let mut found = on(&|index| definitions[index].name_line == line);
        if found.is_empty() {
            found = on(&|index| definitions[index].body_lines.first == line);
        }
        if found.is_empty() {
            let mut nearest: Vec<usize> = (0..definitions.len()).collect();
            nearest.sort_by_key(|&index| {
                let at = definitions[index].name_line;
                (at.abs_diff(line), at)
            });
            nearest.truncate(NEAREST);
            return Err(DomainError::NoSymbolAt {
                path: path.clone(),
                line,
                name: name.map(str::to_owned),
                nearest: nearest
                    .into_iter()
                    .map(|index| self.symbol(path, &file, index as u32))
                    .collect(),
            });
        }
        let total = found.len() as u32;
        let located: Vec<Located> = found
            .into_iter()
            .take(MATCHES_ANSWERED as usize)
            .map(|index| Located {
                file: file.clone(),
                index: index as u32,
                symbol: self.symbol(path, &file, index as u32),
            })
            .collect();
        Ok(Resolved {
            matched: Matched {
                total,
                total_exact: true,
                answered: located.len() as u32,
            },
            located,
        })
    }

    fn named(&self, name: &str, gaps: &mut Gaps) -> Result<Resolved, DomainError> {
        let near = self.symbols.near();
        let mut found = self.named_within(&near, name, NAME_SCAN, gaps)?;
        if found.matched.total == 0 && self.symbols.has_packages() {
            found = self.named_within(&self.symbols, name, NAME_SCAN, gaps)?;
        }
        if found.matched.total > 0 {
            return Ok(found);
        }
        // Types, or what is in one, under the name each one's convention gives it.
        for (language, prefix) in self.type_prefixes {
            let given = format!("{prefix}{name}");
            let mut own = self.named_within(&near, &given, NAME_SCAN, gaps)?;
            let of = |at: &Located| {
                at.symbol.language == *language
                    && (name.contains('.')
                        || matches!(at.symbol.kind, SymbolKind::Type | SymbolKind::Interface))
            };
            let all = own.located.len();
            own.located.retain(of);
            // What was not located is of the name that was.
            if own.located.is_empty() {
                continue;
            }
            found.matched.total += own.matched.total - (all - own.located.len()) as u32;
            found.matched.total_exact &= own.matched.total_exact;
            found.located.extend(own.located);
        }
        if found.located.len() > MATCHES_ANSWERED as usize {
            let rest = found.located.split_off(MATCHES_ANSWERED as usize);
            let listed: Vec<String> = rest.iter().map(|at| cite(&at.symbol)).collect();
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "`{name}` matched more types by a prefix than are answered; not answered: \
                     {}. Name one as it is written",
                    listed.join(", ")
                ),
            );
        }
        found.matched.answered = found.located.len() as u32;
        Ok(found)
    }

    /// [`View::named`], examining at most `scan` definitions.
    pub(crate) fn named_within(
        &self,
        index: &LinkedIndex<'_>,
        name: &str,
        scan: usize,
        gaps: &mut Gaps,
    ) -> Result<Resolved, DomainError> {
        if name.is_empty() {
            return Err(DomainError::InvalidArgument(
                "a symbol's name must not be empty".into(),
            ));
        }
        // A definition's own name may hold a `.` (a heading `3.2 Install`), so where the
        // qualified name splits into containers and name is not known: each part from a `.`
        // to the end is looked up as a name, the whole first.
        let names = std::iter::once(name)
            .chain(name.match_indices('.').map(|(at, _)| &name[at + 1..]))
            .filter(|part| !part.is_empty());
        let suffix = format!(".{name}");
        let (mut exact, mut ending) = (Vec::new(), Vec::new());
        let mut examined = 0usize;
        let mut scanned_all = true;
        'names: for part in names {
            let lookup = NameMatch::Exact(part.to_owned());
            let mut after: Option<HitCursor> = None;
            loop {
                self.cx.check()?;
                if examined >= scan {
                    scanned_all = false;
                    break 'names;
                }
                let limit = (scan - examined).min(PAGE_LIMIT as usize) as u32;
                let page = index.definitions(
                    self.cx,
                    self.revision,
                    &lookup,
                    &[],
                    None,
                    after.as_ref(),
                    limit,
                )?;
                examined += page.hits.len();
                for hit in page.hits {
                    let symbol = symbol_of_hit(self.revision, hit);
                    if symbol.handle.qualified_name == name {
                        exact.push(symbol);
                    } else if symbol.handle.qualified_name.ends_with(&suffix) {
                        ending.push(symbol);
                    }
                }
                match page.next {
                    None => break,
                    Some(next) => after = Some(next),
                }
            }
        }
        let matches = if exact.is_empty() { ending } else { exact };
        let mut matches: Vec<Symbol> = fold(matches)
            .into_iter()
            .map(|f| Rc::unwrap_or_clone(f.symbol))
            .collect();
        matches.sort_by(|a, b| {
            (&a.handle.qualified_name, &a.handle.path, a.name_line).cmp(&(
                &b.handle.qualified_name,
                &b.handle.path,
                b.name_line,
            ))
        });
        if !scanned_all {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "only the first {scan} definitions named by a part of `{name}` were \
                     examined, so matches past them are not counted"
                ),
            );
        }
        let total = matches.len();
        if total > MATCHES_ANSWERED as usize {
            let rest = &matches[MATCHES_ANSWERED as usize..];
            let mut listed: Vec<String> = rest.iter().take(LISTED_REST).map(cite).collect();
            if rest.len() > LISTED_REST {
                listed.push(format!("and {} more", rest.len() - LISTED_REST));
            }
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "`{name}` matched {total}{} definitions and the first {MATCHES_ANSWERED} \
                     are answered; not answered: {}. Name one by its path and line",
                    if scanned_all { "" } else { " or more" },
                    listed.join(", ")
                ),
            );
        }
        let mut located = Vec::new();
        for symbol in matches.into_iter().take(MATCHES_ANSWERED as usize) {
            // A hit is a definition of this revision's files, so its file is there.
            if let Some(at) = self.located(&symbol)? {
                located.push(at);
            }
        }
        Ok(Resolved {
            matched: Matched {
                total: total as u32,
                total_exact: scanned_all,
                answered: located.len() as u32,
            },
            located,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crosscut_contracts::evidence::{GapReason, ProviderInfo};
    use crosscut_contracts::graph::{DefinitionFact, EdgeKind, FactKey, FileFacts, SymbolKind};
    use crosscut_contracts::resource::RequestContext;
    use crosscut_contracts::revision::FileEntry;
    use crosscut_contracts::scope::{Timestamp, WorkspaceId, WorkspaceRevision};
    use crosscut_contracts::source::{ByteRange, LineSpan, WorkspacePath};
    use crosscut_contracts::store::{
        DefinitionHit, FactStore, GapFile, HitCursor, HitPage, IndexCounts, NameMatch,
        ReferenceHit, StoreResult, Sweep, SweepCursor, SymbolIndex,
    };

    use crate::edges::{Gaps, View};
    use crate::graph::StoredGraph;

    /// Definitions named `Size`, one per type `T1`, `T2`, ..., paged by position.
    struct Sizes(u32);

    impl SymbolIndex for Sizes {
        fn definitions(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            name: &NameMatch,
            _: &[SymbolKind],
            _: Option<&WorkspacePath>,
            after: Option<&HitCursor>,
            limit: u32,
        ) -> StoreResult<HitPage<DefinitionHit>> {
            if *name != NameMatch::Exact("Size".into()) {
                return Ok(HitPage {
                    hits: Vec::new(),
                    next: None,
                });
            }
            let start = after.map_or(0, |after| u32::from(after.0[0]));
            let end = (start + limit).min(self.0);
            let hits = (start..end)
                .map(|at| DefinitionHit {
                    path: WorkspacePath::new("many.toy").unwrap(),
                    content: crosscut_contracts::source::ContentId([0; 32]),
                    language: crosscut_contracts::plugin::LanguageId("toy".into()),
                    index: at,
                    definition: DefinitionFact {
                        name: "Size".into(),
                        kind: SymbolKind::Method,
                        name_range: ByteRange {
                            start: at * 10,
                            end: at * 10 + 4,
                        },
                        body_range: ByteRange {
                            start: at * 10,
                            end: at * 10 + 8,
                        },
                        name_line: at,
                        body_lines: LineSpan {
                            first: at,
                            last: at,
                        },
                        container: None,
                        signature: Default::default(),
                    },
                    containers: vec![format!("T{}", at + 1)],
                })
                .collect();
            let next = (end < self.0).then(|| HitCursor(vec![end as u8]));
            Ok(HitPage { hits, next })
        }

        fn definitions_named(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            _: &[String],
            _: u32,
        ) -> StoreResult<Vec<Vec<DefinitionHit>>> {
            unreachable!("a lookup by name reads definitions")
        }

        fn definition_names(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            _: Option<&str>,
            _: u32,
        ) -> StoreResult<Vec<String>> {
            unreachable!("a lookup by name reads definitions")
        }

        fn references_to(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            _: &str,
            _: &[EdgeKind],
            _: Option<&HitCursor>,
            _: u32,
        ) -> StoreResult<HitPage<ReferenceHit>> {
            unreachable!("a lookup by name reads definitions")
        }

        fn file_facts(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            _: &WorkspacePath,
        ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>> {
            // No file: the matches are counted, none located.
            Ok(None)
        }

        fn counts(&self, _: &RequestContext, _: WorkspaceRevision) -> StoreResult<IndexCounts> {
            unreachable!("a lookup by name reads definitions")
        }

        fn gaps(
            &self,
            _: &RequestContext,
            _: WorkspaceRevision,
            _: Option<&WorkspacePath>,
            _: Option<&WorkspacePath>,
            _: u32,
        ) -> StoreResult<Vec<GapFile>> {
            unreachable!("a lookup by name reads definitions")
        }
    }

    struct NoFacts;

    impl FactStore for NoFacts {
        fn present(&self, _: &RequestContext, _: &[FactKey]) -> StoreResult<Vec<bool>> {
            unreachable!()
        }

        fn get_many(
            &self,
            _: &RequestContext,
            _: &[FactKey],
        ) -> StoreResult<Vec<Option<Arc<FileFacts>>>> {
            unreachable!()
        }

        fn put_many(&self, _: &RequestContext, _: Vec<(FactKey, FileFacts)>) -> StoreResult<()> {
            unreachable!()
        }

        fn collect_unreferenced(
            &self,
            _: &RequestContext,
            _: Timestamp,
            _: Option<SweepCursor>,
            _: u32,
        ) -> StoreResult<Sweep> {
            unreachable!()
        }
    }

    /// What a lookup of `Size` among `defined` definitions counts when it may examine `scan`.
    fn sizes(defined: u32, scan: usize) -> (crosscut_contracts::graph::Matched, Vec<String>) {
        let graph = StoredGraph::new(
            Arc::new(Sizes(defined)),
            Arc::new(NoFacts),
            ProviderInfo {
                name: "test".into(),
                version: "0".into(),
            },
            &[],
        );
        let cx = RequestContext::interactive();
        let revision = WorkspaceRevision {
            workspace_id: WorkspaceId(1),
            sequence: 1,
        };
        let view = View::over(&graph, &cx, revision, &[]);
        let mut gaps = Gaps::default();
        let resolved = view
            .named_within(&view.symbols, "Size", scan, &mut gaps)
            .unwrap();
        let details = gaps
            .into_gaps()
            .into_iter()
            .filter(|gap| gap.reason == GapReason::LimitReached)
            .map(|gap| gap.detail)
            .collect();
        (resolved.matched, details)
    }

    #[test]
    fn a_name_with_more_definitions_than_the_scan_is_counted_that_far_and_says_so() {
        let (matched, gaps) = sizes(5, 3);
        assert_eq!((matched.total, matched.total_exact), (3, false));
        assert!(
            gaps.iter().any(
                |gap| gap.starts_with("only the first 3 definitions named by a part of `Size`")
            ),
            "{gaps:?}"
        );
        // Within the scan, every one is counted and nothing is said.
        let (matched, gaps) = sizes(5, 5);
        assert_eq!((matched.total, matched.total_exact), (5, true));
        assert!(gaps.is_empty(), "{gaps:?}");
    }
}
