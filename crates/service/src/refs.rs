//! The definitions a [`SymbolRef`] names, for neighbors, traces and a symbol's source: one
//! resolver, so the three operations match a location or a name alike.
//!
//! A handle names one definition ([`View::locate`]). A location names the definitions whose
//! names start on its line, else those whose bodies do, as a listing's `at` shows them. A
//! name is never refused for being ambiguous: every match is counted and the first
//! [`MATCHES_ANSWERED`] answered, by qualified name, then path and line, and a coverage gap
//! names the rest. Names are looked up through [`SymbolIndex::definitions`], the index symbol
//! search reads, by their last part, and the hits filtered by qualified name: exactly, else
//! ending with it after a `.`.
//!
//! [`SymbolIndex::definitions`]: crosscut_contracts::store::SymbolIndex::definitions

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::GapReason;
use crosscut_contracts::graph::{MATCHES_ANSWERED, Matched, Symbol, SymbolHandle, SymbolRef};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{HitCursor, NameMatch, PAGE_LIMIT};

use crate::edges::{Gaps, Located, View};
use crate::graph::symbol_of_hit;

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
    /// them, with a gap in `gaps` for those left out.
    pub(crate) fn resolve(
        &self,
        reference: &SymbolRef,
        gaps: &mut Gaps,
    ) -> Result<Resolved, DomainError> {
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
        if name.is_empty() {
            return Err(DomainError::InvalidArgument(
                "a symbol's name must not be empty".into(),
            ));
        }
        let last = name.rsplit('.').next().unwrap_or(name);
        let lookup = NameMatch::Exact(last.to_owned());
        let suffix = format!(".{name}");
        let (mut exact, mut ending) = (Vec::new(), Vec::new());
        let mut examined = 0usize;
        let mut after: Option<HitCursor> = None;
        let scanned_all = loop {
            self.cx.check()?;
            let limit = (NAME_SCAN - examined).min(PAGE_LIMIT as usize) as u32;
            let page =
                self.symbols
                    .definitions(self.cx, self.revision, &lookup, &[], None, after.as_ref(), limit)?;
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
                None => break true,
                Some(_) if examined >= NAME_SCAN => break false,
                Some(next) => after = Some(next),
            }
        };
        let mut matches = if exact.is_empty() { ending } else { exact };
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
                    "more than {NAME_SCAN} definitions are named `{last}`; only {NAME_SCAN} \
                     were examined for `{name}`, so matches past them are not counted"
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
