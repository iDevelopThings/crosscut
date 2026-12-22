//! Which of the definitions of a name a reference means, as far as the stored facts say.
//!
//! **One symbol, several definitions.** Where a language declares a thing in one place and
//! defines it in another ([`Signature::declares`]), both are definitions of one symbol.
//! [`fold`] leaves the one that defines it: a declaration goes when a definition of the same
//! qualified name taking as many parameters is there, and repeated declarations leave one.
//! [`View::defining`] is the same for one definition a call names.
//!
//! **Narrowing.** [`View::meant`] drops the candidates a reference's own text rules out
//! ([`SiteFacts`]): those that do not take the arguments given, those that are not members of
//! the type it is reached through or of a base of that type, and for a name that stands
//! alone, members of types the site is not in and definitions a nearer scope hides. A type
//! that, or a base of which, the view does not define can have the member there, so a
//! reference through one means none of the candidates; one the view knows whole, without the
//! member, forwards to something its text does not say, and every member stays. What is left is still matched by name: edges stay inferred, and a site
//! that says nothing keeps every candidate.
//!
//! [`Signature::declares`]: crosscut_contracts::graph::Signature::declares
//! [`SiteFacts`]: crosscut_contracts::graph::SiteFacts

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::graph::{Arity, EdgeKind, ReferenceFact, Symbol, SymbolKind, Through};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{NameMatch, PAGE_LIMIT};

use crate::edges::{File, Located, View};
use crate::graph::symbol_of_hit;

/// Most definitions of one name a lookup of many names reads for each. Few names have more,
/// and [`View::all_named`] reads those for a site that says which it means.
pub(crate) const EXAMINED: u32 = 32;

/// Most types looked at for the members of one: itself, what it is another name for, and its
/// bases, nearest first.
const LINEAGE: usize = 16;

/// The definitions of one name a site can mean, declarations folded into what they declare.
#[derive(Clone, Default)]
pub(crate) struct Named {
    pub(crate) symbols: Vec<Folded>,
    /// The name has more than [`EXAMINED`] definitions, and the rest are not here.
    pub(crate) cut: bool,
}

#[derive(Clone)]
pub(crate) struct Folded {
    pub(crate) symbol: Symbol,
    /// Another definition declares it, so other files can name it.
    declared: bool,
}

impl Named {
    /// Adds `symbol` where a cut list lacks it, so a site can be asked whether it means it.
    pub(crate) fn include(&mut self, symbol: &Symbol) {
        if !self
            .symbols
            .iter()
            .any(|f| f.symbol.handle == symbol.handle)
        {
            self.symbols.push(Folded {
                symbol: symbol.clone(),
                declared: true,
            });
        }
    }
}

/// What a site means of a name's definitions.
pub(crate) struct Meant {
    pub(crate) symbols: Vec<Symbol>,
    /// The name has more definitions than were read, so there may be more.
    pub(crate) cut: bool,
}

/// The type names whose members a type has.
pub(crate) struct Lineage {
    /// Itself first, then its bases by distance.
    names: Vec<String>,
    /// The view defines each of them.
    whole: bool,
}

fn callable(kind: &SymbolKind) -> bool {
    matches!(kind, SymbolKind::Function | SymbolKind::Method)
}

/// Whether two definitions are of one symbol: alike in language, name, kind and most
/// parameters, with the same containers, or the one's ending with the other's, as where a
/// definition's file opens a namespace by another means.
fn same_symbol(a: &Symbol, b: &Symbol) -> bool {
    let most = |symbol: &Symbol| symbol.signature.parameters.map(|arity| arity.most);
    let (long, short) = if a.containers.len() >= b.containers.len() {
        (&a.containers, &b.containers)
    } else {
        (&b.containers, &a.containers)
    };
    a.language == b.language
        && a.name == b.name
        && (a.kind == b.kind || (callable(&a.kind) && callable(&b.kind)))
        && (long.len() == short.len() || !short.is_empty())
        && long.ends_with(short)
        && (most(a) == most(b) || most(a).is_none() || most(b).is_none())
}

/// `symbols`, in order, without the declarations of those that define the same symbol and
/// without repeated declarations. What defines a symbol takes the least arguments any of its
/// declarations says, where a default is given.
pub(crate) fn fold(symbols: Vec<Symbol>) -> Vec<Folded> {
    if !symbols.iter().any(|symbol| symbol.signature.declares) {
        return symbols
            .into_iter()
            .map(|symbol| Folded {
                symbol,
                declared: false,
            })
            .collect();
    }
    // One symbol's definitions share a name and what directly holds them.
    let mut kept: Vec<Option<Folded>> = Vec::with_capacity(symbols.len());
    let mut held: HashMap<(String, Option<String>), Vec<usize>> = HashMap::new();
    let (declarations, defining): (Vec<_>, Vec<_>) = symbols
        .into_iter()
        .enumerate()
        .partition(|(_, symbol)| symbol.signature.declares);
    kept.resize_with(declarations.len() + defining.len(), || None);
    let key = |symbol: &Symbol| (symbol.name.clone(), symbol.containers.last().cloned());
    for (at, symbol) in defining {
        held.entry(key(&symbol)).or_default().push(at);
        kept[at] = Some(Folded {
            symbol,
            declared: false,
        });
    }
    for (at, symbol) in declarations {
        let alike = held.entry(key(&symbol)).or_default();
        let mut found = false;
        for &other in alike.iter() {
            let other = kept[other].as_mut().expect("only kept ones are held");
            if !same_symbol(&other.symbol, &symbol) {
                continue;
            }
            found = true;
            other.declared = true;
            if let (Some(own), Some(said)) = (
                &mut other.symbol.signature.parameters,
                symbol.signature.parameters,
            ) {
                own.least = own.least.min(said.least);
            }
        }
        if !found {
            alike.push(at);
            kept[at] = Some(Folded {
                symbol,
                declared: true,
            });
        }
    }
    kept.into_iter().flatten().collect()
}

impl View<'_> {
    /// The definition that defines what `at` declares, if the view has it; else `at`.
    pub(crate) fn defining(&self, at: Located) -> Result<Located, DomainError> {
        if !at.symbol.signature.declares {
            return Ok(at);
        }
        let named = self.known(&at.symbol.name, &at.symbol.language)?;
        let found = named
            .symbols
            .iter()
            .map(|folded| &folded.symbol)
            .find(|symbol| !symbol.signature.declares && same_symbol(symbol, &at.symbol));
        match found {
            Some(symbol) => Ok(self.located(symbol)?.unwrap_or(at)),
            None => Ok(at),
        }
    }

    /// The definitions of one name a reference in a file of `language` can name.
    pub(crate) fn named_one(
        &self,
        name: &str,
        language: &LanguageId,
    ) -> Result<Named, DomainError> {
        Ok(self
            .named_each(vec![name.to_owned()], language)?
            .remove(name)
            .unwrap_or_default())
    }

    /// The definitions of one name a reference in a file of `language` can name, all of them
    /// but for a name with more than a page.
    fn known(&self, name: &str, language: &LanguageId) -> Result<Rc<Named>, DomainError> {
        let named = self.named_one(name, language)?;
        if named.cut {
            self.all_named(name, language)
        } else {
            Ok(Rc::new(named))
        }
    }

    /// [`View::named_one`] of a name with more definitions than [`EXAMINED`]: a page of them,
    /// read once per call.
    fn all_named(&self, name: &str, language: &LanguageId) -> Result<Rc<Named>, DomainError> {
        let key = (language.clone(), name.to_owned());
        if let Some(known) = self.common.borrow().get(&key) {
            return Ok(known.clone());
        }
        let page = self.symbols.definitions(
            self.cx,
            self.revision,
            &NameMatch::Exact(name.to_owned()),
            &[],
            None,
            None,
            PAGE_LIMIT,
        )?;
        let symbols = page
            .hits
            .into_iter()
            .filter(|hit| self.names(language, &hit.language))
            .map(|hit| symbol_of_hit(self.revision, hit))
            .collect();
        let named = Rc::new(Named {
            symbols: fold(symbols),
            cut: page.next.is_some(),
        });
        self.common.borrow_mut().insert(key, named.clone());
        Ok(named)
    }

    /// The candidates `reference`, in `file` at `path`, means of the definitions of its name.
    /// See the module documentation.
    pub(crate) fn meant(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        named: &Named,
    ) -> Result<Meant, DomainError> {
        let every = if named.cut && reference.site.through != Through::Unknown {
            Some(self.all_named(&reference.name, &file.language)?)
        } else {
            None
        };
        let named = every.as_deref().unwrap_or(named);
        let cut = named.cut;
        let mut symbols = named.symbols.clone();
        symbols.retain(|folded| {
            let symbol = &folded.symbol;
            reference.reach.admits(&symbol.kind, &symbol.containers)
        });
        // Where the name is found comes first, then which of its overloads takes the arguments,
        // as a compiler looks.
        let plain = |mut symbols: Vec<Folded>| {
            if let Some(given) = reference.site.arguments {
                let takes = |arity: Option<Arity>| arity.is_none_or(|arity| arity.admits(given));
                let fits = |folded: &Folded| takes(folded.symbol.signature.parameters);
                // None fitting says the count is not what the call gives, as through a macro.
                if symbols.iter().any(fits) {
                    symbols.retain(fits);
                }
            }
            Meant {
                symbols: symbols.into_iter().map(|f| f.symbol).collect(),
                cut,
            }
        };
        let site = &reference.site;
        if symbols.is_empty() || !matches!(reference.kind, EdgeKind::Calls | EdgeKind::References) {
            return Ok(plain(symbols));
        }
        let language = &file.language;
        let through = match &site.through {
            Through::Unknown => return Ok(plain(symbols)),
            Through::Bare => {
                return Ok(plain(
                    self.unqualified(path, file, reference, symbols, cut)?,
                ));
            }
            Through::Own => self.types_around(file, reference).into_iter().next(),
            Through::Named(name) => Some(name.clone()),
            Through::Value(value) => self.type_of_value(file, reference, value)?,
            Through::Untyped => None,
            Through::Given(name) => self.type_given(name, language)?,
        };
        if let Some(through) = through {
            let members = self.members_of(&through, language, &symbols)?;
            if !members.is_empty() {
                return Ok(plain(members));
            }
            if !cut && !self.lineage(&through, language)?.whole {
                return Ok(plain(Vec::new()));
            }
        }
        // Of a type that is not known, but a member of something.
        let member = |folded: &Folded| !folded.symbol.containers.is_empty();
        if symbols.iter().any(member) {
            symbols.retain(member);
        }
        Ok(plain(symbols))
    }

    /// Those of `symbols` directly inside the nearest of type `name` and its bases that holds
    /// any.
    fn members_of(
        &self,
        name: &str,
        language: &LanguageId,
        symbols: &[Folded],
    ) -> Result<Vec<Folded>, DomainError> {
        let within = |holder: &str| -> Vec<Folded> {
            symbols
                .iter()
                .filter(|f| {
                    f.symbol
                        .containers
                        .last()
                        .is_some_and(|last| last == holder)
                })
                .cloned()
                .collect()
        };
        let direct = within(name);
        if !direct.is_empty() {
            return Ok(direct);
        }
        for holder in self.lineage(name, language)?.names.iter() {
            let members = within(holder);
            if !members.is_empty() {
                return Ok(members);
            }
        }
        Ok(Vec::new())
    }

    /// The candidates of a name that stands alone: members of the innermost type around the
    /// site that has one, itself or through a base; else those no type holds, the ones in the
    /// innermost namespace around the site that has any, and of two alike the file's own,
    /// unless the other is declared for other files.
    fn unqualified(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        mut symbols: Vec<Folded>,
        cut: bool,
    ) -> Result<Vec<Folded>, DomainError> {
        let member = |folded: &Folded| {
            matches!(
                folded.symbol.kind,
                SymbolKind::Method | SymbolKind::Field | SymbolKind::Property
            )
        };
        let (members, others): (Vec<Folded>, Vec<Folded>) = symbols.drain(..).partition(member);
        if !members.is_empty() {
            for around in self.types_around(file, reference) {
                let own = self.members_of(&around, &file.language, &members)?;
                if !own.is_empty() {
                    return Ok(own);
                }
            }
        }
        symbols = others;
        if symbols.is_empty() {
            return Ok(if cut { members } else { Vec::new() });
        }
        let chain = reference
            .enclosing
            .map_or(&[][..], |at| file.containers[at as usize].as_slice());
        let depth = |folded: &Folded| {
            let holders = &folded.symbol.containers;
            chain.starts_with(holders).then_some(holders.len())
        };
        if let Some(nearest) = symbols.iter().filter_map(depth).max().filter(|&n| n > 0) {
            symbols.retain(|folded| depth(folded) == Some(nearest));
        }
        let here = |folded: &Folded| folded.symbol.handle.path == *path;
        if symbols.iter().any(here) {
            symbols.retain(|folded| here(folded) || folded.declared);
        }
        Ok(symbols)
    }

    /// The names of what holds the site that can be types, innermost first.
    fn types_around(&self, file: &File, reference: &ReferenceFact) -> Vec<String> {
        let Some(at) = reference.enclosing else {
            return Vec::new();
        };
        let own = &file.facts.definitions[at as usize];
        let itself =
            matches!(own.kind, SymbolKind::Type | SymbolKind::Interface).then(|| own.name.clone());
        itself
            .into_iter()
            .chain(file.containers[at as usize].iter().rev().cloned())
            .collect()
    }

    /// The type of the value `value` names at the site, a member of a type around it that
    /// says its own.
    fn type_of_value(
        &self,
        file: &File,
        reference: &ReferenceFact,
        value: &str,
    ) -> Result<Option<String>, DomainError> {
        let around = self.types_around(file, reference);
        if around.is_empty() {
            return Ok(None);
        }
        let named = self.known(value, &file.language)?;
        for name in around {
            let members = self.members_of(&name, &file.language, &named.symbols)?;
            if let Some(found) = members.first() {
                return Ok(found.symbol.signature.of_type.clone());
            }
        }
        Ok(None)
    }

    /// The type every member and function called `name` gives, when they all say the same.
    fn type_given(&self, name: &str, language: &LanguageId) -> Result<Option<String>, DomainError> {
        let named = self.known(name, language)?;
        if named.cut {
            return Ok(None);
        }
        // A type of the name is what a call of it makes.
        let given = |folded: &Folded| match folded.symbol.kind {
            SymbolKind::Type => Some(folded.symbol.name.clone()),
            _ => folded.symbol.signature.of_type.clone(),
        };
        let constructor =
            |folded: &Folded| folded.symbol.containers.last() == Some(&folded.symbol.name);
        let mut types = named.symbols.iter().filter(|f| !constructor(f)).map(given);
        let Some(first) = types.next().flatten() else {
            return Ok(None);
        };
        Ok(types
            .all(|other| other.as_ref() == Some(&first))
            .then_some(first))
    }

    /// What type `name` and its bases are called, nearest first, at most [`LINEAGE`]. A type
    /// that is another name for one has that one's members. Read once per call.
    fn lineage(&self, name: &str, language: &LanguageId) -> Result<Rc<Lineage>, DomainError> {
        let key = (language.clone(), name.to_owned());
        if let Some(known) = self.lineages.borrow().get(&key) {
            return Ok(known.clone());
        }
        let mut names = vec![name.to_owned()];
        let mut seen: HashSet<String> = names.iter().cloned().collect();
        let mut at = 0;
        let mut whole = true;
        while at < names.len() && names.len() < LINEAGE {
            let of = names[at].clone();
            at += 1;
            let mut defined = false;
            for folded in &self.known(&of, language)?.symbols {
                let symbol = &folded.symbol;
                if !matches!(symbol.kind, SymbolKind::Type | SymbolKind::Interface) {
                    continue;
                }
                defined |= !symbol.signature.declares;
                let mut next: Vec<String> = symbol.signature.of_type.iter().cloned().collect();
                if let Some(located) = self.located(symbol)? {
                    next.extend(
                        located
                            .file
                            .facts
                            .references
                            .iter()
                            .filter(|r| {
                                r.enclosing == Some(located.index)
                                    && matches!(r.kind, EdgeKind::Inherits | EdgeKind::Implements)
                            })
                            .map(|r| r.name.clone()),
                    );
                }
                for name in next {
                    if seen.insert(name.clone()) {
                        names.push(name);
                    }
                }
            }
            whole &= defined;
        }
        let lineage = Rc::new(Lineage { names, whole });
        self.lineages.borrow_mut().insert(key, lineage.clone());
        Ok(lineage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::graph::{Signature, SymbolHandle};
    use crosscut_contracts::scope::{WorkspaceId, WorkspaceRevision};
    use crosscut_contracts::source::{ByteRange, LineSpan};

    fn symbol(qualified: &str, declares: bool, least: u32, most: u32) -> Symbol {
        let mut containers: Vec<String> = qualified.split('.').map(str::to_owned).collect();
        let name = containers.pop().unwrap();
        Symbol {
            handle: SymbolHandle {
                revision: WorkspaceRevision {
                    workspace_id: WorkspaceId(1),
                    sequence: 1,
                },
                path: WorkspacePath::new(if declares { "a.h" } else { "a.cpp" }).unwrap(),
                name_range: ByteRange { start: 0, end: 1 },
                qualified_name: qualified.to_owned(),
            },
            name,
            containers,
            kind: SymbolKind::Function,
            language: LanguageId("toy".into()),
            body: ByteRange { start: 0, end: 1 },
            name_line: 0,
            body_lines: LineSpan { first: 0, last: 0 },
            signature: Box::new(Signature {
                declares,
                parameters: Some(Arity {
                    least,
                    most: Some(most),
                }),
                of_type: None,
            }),
        }
    }

    /// Qualified name, whether it declares, and the arguments it takes, of what is left.
    fn folded(symbols: Vec<Symbol>) -> Vec<(String, bool, u32, Option<u32>)> {
        fold(symbols)
            .into_iter()
            .map(|f| {
                let arity = f.symbol.signature.parameters.unwrap();
                (
                    f.symbol.handle.qualified_name,
                    f.symbol.signature.declares,
                    arity.least,
                    arity.most,
                )
            })
            .collect()
    }

    #[test]
    fn a_declaration_folds_into_its_definition_and_gives_it_its_defaults() {
        assert_eq!(
            folded(vec![
                symbol("ui.Box.Draw", true, 1, 2),
                symbol("ui.Box.Draw", false, 2, 2),
            ]),
            [("ui.Box.Draw".to_owned(), false, 1, Some(2))]
        );
        // The definition's file opens the namespace by another means.
        assert_eq!(
            folded(vec![
                symbol("ui.Box.Draw", true, 0, 0),
                symbol("Box.Draw", false, 0, 0),
            ])
            .len(),
            1
        );
    }

    #[test]
    fn another_overload_another_holder_and_a_global_are_not_what_is_declared() {
        for other in [
            symbol("ui.Box.Draw", false, 3, 3),
            symbol("ui.Lid.Draw", false, 1, 1),
            symbol("Draw", false, 1, 1),
        ] {
            assert_eq!(
                folded(vec![symbol("ui.Box.Draw", true, 1, 1), other.clone()]).len(),
                2,
                "{other:?}"
            );
        }
    }

    #[test]
    fn repeated_declarations_leave_one_and_two_definitions_stay() {
        assert_eq!(
            folded(vec![symbol("f", true, 0, 0), symbol("f", true, 0, 0)]),
            [("f".to_owned(), true, 0, Some(0))]
        );
        assert_eq!(
            folded(vec![symbol("f", false, 0, 0), symbol("f", false, 0, 0)]).len(),
            2
        );
    }
}
