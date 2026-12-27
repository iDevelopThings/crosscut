//! Which of the definitions of a name a reference means, as far as the stored facts say.
//!
//! **One symbol, several definitions.** Where a language declares a thing in one place and
//! defines it in another ([`Signature::declares`]), both are definitions of one symbol.
//! [`fold`] leaves the one that defines it: a declaration goes when a definition of the same
//! qualified name taking as many parameters is there, and repeated declarations leave one.
//! [`View::defining`] is the same for one definition a call names.
//!
//! **Narrowing.** [`View::meant`] drops the candidates a reference's own text rules out
//! ([`SiteFacts`]): those that do not take the arguments given or take them less well than
//! another does, those that are not members of
//! the type it is reached through or of a base of that type, and for a name that stands
//! alone, members of types the site is not in and definitions a nearer scope hides. A type
//! that, or a base of which, the view does not define can have the member there, so a
//! reference through one means none of the candidates; one the view knows whole, without the
//! member, forwards to something its text does not say, and every member stays. What is left is still matched by name: edges stay inferred, and a site
//! that says nothing keeps every candidate.
//!
//! **What a call can run.** [`View::leads_to`] is what an incoming edge asks of each site: a
//! call of a type runs its constructor, and a call of a member that others override can run
//! each of those, so it is among the callers of all of them while the call itself leads to the
//! member it names.
//!
//! [`Signature::declares`]: crosscut_contracts::graph::Signature::declares
//! [`SiteFacts`]: crosscut_contracts::graph::SiteFacts

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crosscut_contracts::error::DomainError;
use crosscut_contracts::graph::{
    Arity, EdgeKind, ParameterType, Reach, ReferenceFact, Symbol, SymbolHandle, SymbolKind, Through,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{NameMatch, PAGE_LIMIT, SymbolIndex};

use crate::edges::{File, Located, View};
use crate::graph::symbol_of_hit;

/// Most definitions of one name a lookup of many names reads for each. Few names have more,
/// and [`View::known`] reads those for a site that says which it means.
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
    /// One a site is asked about ([`Named::include`]), whichever list it is narrowed from.
    pub(crate) included: Option<Folded>,
}

#[derive(Clone)]
pub(crate) struct Folded {
    pub(crate) symbol: Rc<Symbol>,
    /// Another definition declares it, so other files can name it.
    declared: bool,
    /// The declarations folded into it.
    declarations: Vec<SymbolHandle>,
}

impl Folded {
    /// Takes in `declaration`, one of what this defines, and what only it says.
    fn declare(&mut self, declaration: &Symbol) {
        self.declared = true;
        self.declarations.push(declaration.handle.clone());
        let own = Rc::get_mut(&mut self.symbol).expect("not shared yet");
        // Its own text does not say whether `a::b` is in a type; what declares it does.
        own.kind = declaration.kind.clone();
        own.signature.overriding |= declaration.signature.overriding;
        if let (Some(own), Some(said)) = (
            &mut own.signature.parameters,
            declaration.signature.parameters,
        ) {
            own.least = own.least.min(said.least);
        }
    }
}

impl Named {
    /// Has every site narrowed from this list asked whether it means `symbol`, which the list
    /// may lack, being cut or `symbol` being gone.
    pub(crate) fn include(&mut self, symbol: &Symbol) {
        self.included = Some(Folded {
            symbol: Rc::new(symbol.clone()),
            declared: true,
            declarations: Vec::new(),
        });
    }
}

/// What a site means of a name's definitions.
pub(crate) struct Meant {
    pub(crate) symbols: Vec<Rc<Symbol>>,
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

/// Whether `own` is a constructor of `made`.
fn constructs(own: &Symbol, made: &Symbol) -> bool {
    own.name == made.name
        && own.kind == SymbolKind::Method
        && own.language == made.language
        && matches!(made.kind, SymbolKind::Type | SymbolKind::Interface)
        && own.containers.split_last().is_some_and(|(last, holders)| {
            // One defined under a `using` says less of where it is.
            let of = made.containers.as_slice();
            *last == made.name && (of.ends_with(holders) || holders.ends_with(of))
        })
}

/// Whether two definitions of one name take the same, as their texts say it.
fn same_parameters(a: &Symbol, b: &Symbol) -> bool {
    a.signature.types == b.signature.types && a.signature.qualifiers == b.signature.qualifiers
}

/// `symbols`, in order, without the declarations of those that define the same symbol and
/// without repeated declarations. What defines a symbol takes the least arguments any of its
/// declarations says, where a default is given.
pub(crate) fn fold(symbols: Vec<Symbol>) -> Vec<Folded> {
    if !symbols.iter().any(|symbol| symbol.signature.declares) {
        return symbols
            .into_iter()
            .map(|symbol| Folded {
                symbol: Rc::new(symbol),
                declared: false,
                declarations: Vec::new(),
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
            symbol: Rc::new(symbol),
            declared: false,
            declarations: Vec::new(),
        });
    }
    // First each declaration of what takes exactly the same, then the rest, whose types are
    // spelled another way, of what none of those declares.
    let mut rest = Vec::new();
    for (at, symbol) in declarations {
        let alike = held.entry(key(&symbol)).or_default();
        let mut exact = false;
        for &other in alike.iter() {
            let other = kept[other].as_mut().expect("only kept ones are held");
            if same_symbol(&other.symbol, &symbol) && same_parameters(&other.symbol, &symbol) {
                exact = true;
                other.declare(&symbol);
            }
        }
        if !exact {
            rest.push((at, symbol));
        }
    }
    let claimed: HashSet<usize> = (0..kept.len())
        .filter(|&at| kept[at].as_ref().is_some_and(|folded| folded.declared))
        .collect();
    for (at, symbol) in rest {
        let alike = held.entry(key(&symbol)).or_default();
        let mut found = false;
        for &other in alike.iter().filter(|other| !claimed.contains(other)) {
            let other = kept[other].as_mut().expect("only kept ones are held");
            // Another declaration stands for itself unless it is this one again.
            if same_symbol(&other.symbol, &symbol)
                && (!other.symbol.signature.declares || same_parameters(&other.symbol, &symbol))
            {
                found = true;
                other.declare(&symbol);
            }
        }
        if !found {
            alike.push(at);
            kept[at] = Some(Folded {
                symbol: Rc::new(symbol),
                declared: true,
                declarations: Vec::new(),
            });
        }
    }
    kept.into_iter().flatten().collect()
}

impl View<'_> {
    /// What defines what `at` declares, if the view has it; else `at`. Several where overloads
    /// take as many parameters and the types of none are spelled as the declaration's.
    pub(crate) fn defining(&self, at: Located) -> Result<Vec<Located>, DomainError> {
        if !at.symbol.signature.declares {
            return Ok(vec![at]);
        }
        let named = self.known(&at.symbol.name, &at.symbol.language)?;
        let mut found = Vec::new();
        for folded in &named.symbols {
            let symbol = &folded.symbol;
            if !symbol.signature.declares && folded.declarations.contains(&at.symbol.handle) {
                found.extend(self.located(symbol)?);
            }
        }
        if found.is_empty() {
            found.push(at);
        }
        Ok(found)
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
    /// but for a name with more than a page. Read once per call.
    pub(crate) fn known(
        &self,
        name: &str,
        language: &LanguageId,
    ) -> Result<Rc<Named>, DomainError> {
        self.known_in(name, language, false)
    }

    /// [`View::known`], of packages too where `far`; else of one only where no checkout has
    /// the name.
    fn known_in(
        &self,
        name: &str,
        language: &LanguageId,
        far: bool,
    ) -> Result<Rc<Named>, DomainError> {
        let key = (language.clone(), name.to_owned(), far);
        if let Some(known) = self.known.borrow().get(&key) {
            return Ok(known.clone());
        }
        let index = if far {
            self.symbols
        } else {
            self.symbols.near()
        };
        let page = index.definitions(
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
            included: None,
        });
        if !far && named.symbols.is_empty() && self.symbols.has_packages() {
            let named = self.known_in(name, language, true)?;
            self.known.borrow_mut().insert(key, named.clone());
            return Ok(named);
        }
        self.known.borrow_mut().insert(key, named.clone());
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
        // A cut list can hold a type's declarations and not the type.
        let says = reference.site.through != Through::Unknown
            || named.symbols.iter().any(|f| f.symbol.signature.declares);
        let every = if self.symbols.has_packages() && self.far(path, file, reference, named)? {
            Some(self.known_in(&reference.name, &file.language, true)?)
        } else if named.cut && says {
            Some(self.known(&reference.name, &file.language)?)
        } else {
            None
        };
        let included = named.included.as_ref();
        let named = every.as_deref().unwrap_or(named);
        let cut = named.cut;
        let mut symbols = named.symbols.clone();
        if let Some(asked) = included
            && !symbols
                .iter()
                .any(|f| f.symbol.handle == asked.symbol.handle)
        {
            symbols.push(asked.clone());
        }
        let sees = |at: &SymbolHandle| self.symbols.sees(path, &at.path);
        if symbols.iter().any(|folded| sees(&folded.symbol.handle)) {
            symbols.retain(|folded| sees(&folded.symbol.handle));
        } else {
            // What a link declares for what links it to define.
            symbols.retain(|folded| folded.declarations.iter().any(sees));
        }
        let all = symbols.clone();
        symbols.retain(|folded| {
            let symbol = &folded.symbol;
            reference.reach.admits(&symbol.kind, &symbol.containers)
        });
        // A base is a type, not a constructor of its name.
        let is_type = |folded: &Folded| Reach::Type.admits(&folded.symbol.kind, &[]);
        if reference.kind == EdgeKind::Inherits && symbols.iter().any(is_type) {
            symbols.retain(is_type);
        }
        // Where the name is found comes first, then which of its overloads takes the arguments,
        // as a compiler looks.
        let plain = |mut symbols: Vec<Folded>| -> Result<Meant, DomainError> {
            self.without_packages(path, reference, &mut symbols)?;
            let symbols = self.taking(path, file, reference, symbols, &all)?;
            Ok(Meant {
                symbols: symbols.into_iter().map(|f| f.symbol).collect(),
                cut,
            })
        };
        let site = &reference.site;
        if symbols.is_empty() || !matches!(reference.kind, EdgeKind::Calls | EdgeKind::References) {
            return plain(symbols);
        }
        let language = &file.language;
        let through = match &site.through {
            Through::Unknown => return plain(symbols),
            Through::Bare => {
                return plain(self.unqualified(path, file, reference, symbols, cut)?);
            }
            of => self.type_of(path, file, reference, of)?,
        };
        if let Some(through) = through {
            let members = self.members_of(&through, language, &symbols)?;
            if !members.is_empty() {
                return plain(members);
            }
            if !cut && !self.lineage(&through, language)?.whole {
                return plain(Vec::new());
            }
        }
        // Of a type that is not known, but a member of something.
        let member = |folded: &Folded| !folded.symbol.containers.is_empty();
        if symbols.iter().any(member) {
            symbols.retain(member);
        }
        plain(symbols)
    }

    /// Whether a link declares what `at` defines, for it to define.
    pub(crate) fn declared_by_link(&self, at: &Symbol) -> Result<bool, DomainError> {
        let known = self.known(&at.name, &at.language)?;
        let mut own = known
            .symbols
            .iter()
            .filter(|f| f.symbol.handle == at.handle);
        let linked = |at: &SymbolHandle| self.symbols.link_of(&at.path).is_some();
        Ok(own.any(|f| f.declarations.iter().any(linked)))
    }

    /// Whether what `reference` means may be a package's: no checkout defines the name, or it
    /// is reached through a type or a namespace of one.
    fn far(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        named: &Named,
    ) -> Result<bool, DomainError> {
        if named.symbols.is_empty() {
            return Ok(true);
        }
        let package = |name: &str| -> Result<bool, DomainError> {
            let known = self.known(name, &file.language)?;
            let mut paths = known.symbols.iter().map(|f| &f.symbol.handle.path);
            Ok(paths.any(|path| self.symbols.link_of(path).is_some_and(|link| link.package)))
        };
        match reference.site.through {
            Through::Unknown => return Ok(false),
            Through::Bare => {
                // A member of a type around the site may be a package's, through a base.
                for around in self.types_around(file, reference) {
                    for base in &self.lineage(&around, &file.language)?.names {
                        if package(base)? {
                            return Ok(true);
                        }
                    }
                }
                return Ok(false);
            }
            _ => {}
        }
        let Some(of) = self.type_of(path, file, reference, &reference.site.through)? else {
            return Ok(false);
        };
        package(&of)
    }

    /// Drops from `symbols` the definitions of packages, whose names are not the project's own,
    /// where a definition of a checkout is left, or where the site does not lead to them: a
    /// member of what nothing says the type of, or a bare name of a namespace the site is not
    /// in (ADR 0009 §3).
    fn without_packages(
        &self,
        path: &WorkspacePath,
        reference: &ReferenceFact,
        symbols: &mut Vec<Folded>,
    ) -> Result<(), DomainError> {
        let package = |folded: &Folded| {
            let link = self.symbols.link_of(&folded.symbol.handle.path);
            link.is_some_and(|link| link.package)
        };
        // Within a package its own names are its own.
        let from = self.symbols.link_of(path);
        if !self.symbols.has_links() || from.is_some_and(|link| link.package) {
            return Ok(());
        }
        if !symbols.iter().all(package) {
            symbols.retain(|folded| !package(folded));
            return Ok(());
        }
        if reference.reach == Reach::Type {
            return Ok(());
        }
        let mut kept = Vec::new();
        for folded in symbols.drain(..) {
            let leads = match &reference.site.through {
                // A member is one of a base of a type around the site.
                Through::Bare => {
                    folded.symbol.containers.is_empty() || self.is_member(&folded.symbol)?
                }
                Through::Unknown | Through::Untyped => !self.is_member(&folded.symbol)?,
                through => self.told_at(path, reference, through)?,
            };
            if leads {
                kept.push(folded);
            }
        }
        *symbols = kept;
        Ok(())
    }

    /// Whether what `through` is can be told at a site in the file at `path`.
    fn told_at(
        &self,
        path: &WorkspacePath,
        reference: &ReferenceFact,
        through: &Through,
    ) -> Result<bool, DomainError> {
        let Some(file) = self.file(path)? else {
            return Ok(false);
        };
        Ok(self.type_of(path, &file, reference, through)?.is_some())
    }

    /// Those of `symbols` that take the call's arguments best. A type called is made by its
    /// constructors, which are among `all` the name's definitions.
    fn taking(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        mut symbols: Vec<Folded>,
        all: &[Folded],
    ) -> Result<Vec<Folded>, DomainError> {
        let Some(given) = reference.site.arguments else {
            return Ok(symbols);
        };
        let mut made: Vec<Folded> = Vec::new();
        symbols.retain(|of| {
            if !matches!(of.symbol.kind, SymbolKind::Type | SymbolKind::Interface) {
                return true;
            }
            let before = made.len();
            made.extend(
                all.iter()
                    .filter(|f| constructs(&f.symbol, &of.symbol))
                    .cloned(),
            );
            made.len() == before
        });
        for folded in made {
            if !symbols
                .iter()
                .any(|f| f.symbol.handle == folded.symbol.handle)
            {
                symbols.push(folded);
            }
        }
        let takes = |arity: Option<Arity>| arity.is_none_or(|arity| arity.admits(given));
        let fits = |folded: &Folded| takes(folded.symbol.signature.parameters);
        // None fitting says the count is not what the call gives, as through a macro.
        if symbols.iter().any(fits) {
            symbols.retain(fits);
        }
        if symbols.len() < 2 || reference.site.types.is_empty() {
            return Ok(symbols);
        }
        // An overload goes when another takes every argument as well and one better.
        let mut ranks: Vec<Vec<u8>> = vec![Vec::new(); symbols.len()];
        for (at, through) in reference.site.types.iter().enumerate() {
            let is = self.told(path, file, reference, through)?;
            for (folded, ranks) in symbols.iter().zip(&mut ranks) {
                let types = &folded.symbol.signature.types;
                let takes = types.as_ref().and_then(|types| types.get(at));
                ranks.push(match (&is, takes) {
                    (Some((is, points)), Some(takes)) => {
                        self.taken_as(is, *points, takes, &file.language)?
                    }
                    _ => 0,
                });
            }
        }
        let beaten = |own: &[u8]| {
            ranks.iter().any(|other| {
                let as_well = other.iter().zip(own).all(|(other, own)| other >= own);
                as_well && other.as_slice() != own
            })
        };
        let kept: Vec<bool> = ranks.iter().map(|own| !beaten(own)).collect();
        let mut kept = kept.into_iter();
        symbols.retain(|_| kept.next().unwrap_or(true));
        Ok(symbols)
    }

    /// How well a value of type `is` is taken by a parameter: as its own type or another name
    /// for it, by a type parameter, as one of its bases, as a type alike, or not known to be.
    fn taken_as(
        &self,
        is: &str,
        points: bool,
        takes: &ParameterType,
        language: &LanguageId,
    ) -> Result<u8, DomainError> {
        let Some(name) = &takes.name else {
            // A type parameter is a pointer too, unless only pointers fit it.
            return Ok(if takes.points && !points { 0 } else { 3 });
        };
        if takes.points != points {
            return Ok(0);
        }
        if name == is {
            return Ok(4);
        }
        let another = |of: &str, name: &str| -> Result<bool, DomainError> {
            let known = self.known(of, language)?;
            let mut named = known.symbols.iter().map(|f| &f.symbol);
            Ok(named.any(|s| {
                s.kind == SymbolKind::Type && s.signature.of_type.as_deref() == Some(name)
            }))
        };
        if another(name, is)? || another(is, name)? {
            return Ok(4);
        }
        if self.lineage(is, language)?.names.contains(name) {
            return Ok(2);
        }
        let alike = |name: &str| {
            let names = self.alike.get(language);
            names.is_some_and(|names| names.contains(name))
        };
        Ok(u8::from(!points && alike(is) && alike(name)))
    }

    /// Whether `own` overrides `base`: takes the same, in a type below, where either says it
    /// can be.
    fn overrides(&self, own: &Symbol, base: &Symbol) -> Result<bool, DomainError> {
        let (Some(below), Some(above)) = (own.containers.last(), base.containers.last()) else {
            return Ok(false);
        };
        let same = own.name == base.name
            && own.language == base.language
            && callable(&own.kind)
            && callable(&base.kind)
            && (own.signature.overriding || base.signature.overriding)
            && own.signature.parameters.map(|arity| arity.most)
                == base.signature.parameters.map(|arity| arity.most)
            && own.signature.qualifiers == base.signature.qualifiers;
        Ok(same && below != above && {
            // A type parameter in one is a type in the other, so only known names are compared.
            let names = |symbol: &Symbol| symbol.signature.types.clone().unwrap_or_default();
            let types = names(own).into_iter().zip(names(base));
            let mut differ = types.filter(|(a, b)| a.name.is_some() && b.name.is_some());
            !differ.any(|(a, b)| a.name != b.name)
                && self.lineage(below, &own.language)?.names.contains(above)
        })
    }

    /// `symbol` with what its declarations say of it.
    fn whole(&self, symbol: &Symbol) -> Result<Rc<Symbol>, DomainError> {
        let known = self.known(&symbol.name, &symbol.language)?;
        let mut same = known.symbols.iter().map(|f| &f.symbol);
        Ok(same
            .find(|s| s.handle == symbol.handle)
            .cloned()
            .unwrap_or_else(|| Rc::new(symbol.clone())))
    }

    /// Whether a call that means `found` can run `at` or make it: they are one, `found`
    /// constructs `at`, or `at` overrides `found`.
    pub(crate) fn leads_to(&self, found: &Symbol, at: &Symbol) -> Result<bool, DomainError> {
        if found.handle == at.handle || constructs(found, at) {
            return Ok(true);
        }
        if found.signature == Default::default() || !callable(&at.kind) {
            return Ok(false);
        }
        let at = self.whole(at)?;
        self.overrides(&at, found)
    }

    /// Says so where a name has more definitions than are looked at for what overrides `at`.
    pub(crate) fn crowded_overrides(
        &self,
        at: &Symbol,
        gaps: &mut crate::edges::Gaps,
    ) -> Result<(), DomainError> {
        if callable(&at.kind)
            && at.signature.parameters.is_some()
            && self.known(&at.name, &at.language)?.cut
        {
            gaps.crowded(&at.name);
        }
        Ok(())
    }

    /// The members `at` overrides, or with `below` those that override it.
    pub(crate) fn overridden(&self, at: &Symbol, below: bool) -> Result<Vec<Symbol>, DomainError> {
        if !callable(&at.kind) || at.signature.parameters.is_none() {
            return Ok(Vec::new());
        }
        let at = self.whole(at)?;
        let mut found = Vec::new();
        for folded in &self.known(&at.name, &at.language)?.symbols {
            let other = &folded.symbol;
            let (own, base) = if below { (other, &at) } else { (&at, other) };
            if self.overrides(own, base)? {
                found.push((**other).clone());
            }
        }
        Ok(found)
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
        // A namespace also gives what an inline one inside it holds, but no type's members.
        let mut inside = Vec::new();
        if self.is_namespace(name, language)? {
            'symbols: for folded in symbols {
                let holders = &folded.symbol.containers;
                let Some(at) = holders.iter().rposition(|holder| holder == name) else {
                    continue;
                };
                for holder in &holders[at + 1..] {
                    if !self.is_namespace(holder, language)? {
                        continue 'symbols;
                    }
                }
                inside.push(folded.clone());
            }
        }
        Ok(inside)
    }

    /// Whether the view has a namespace called `name` and no type.
    fn is_namespace(&self, name: &str, language: &LanguageId) -> Result<bool, DomainError> {
        let named = self.known(name, language)?;
        let any =
            |kinds: &[SymbolKind]| named.symbols.iter().any(|f| kinds.contains(&f.symbol.kind));
        Ok(any(&[SymbolKind::Namespace]) && !any(&[SymbolKind::Type, SymbolKind::Interface]))
    }

    /// Whether `symbol` is a type's member. A function defined as `a::b` is stored as a method,
    /// since its own text does not say what `a` is.
    fn is_member(&self, symbol: &Symbol) -> Result<bool, DomainError> {
        Ok(match symbol.kind {
            SymbolKind::Field | SymbolKind::Property => true,
            SymbolKind::Method => match symbol.containers.last() {
                Some(holder) => !self.is_namespace(holder, &symbol.language)?,
                None => false,
            },
            _ => false,
        })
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
        let (mut members, mut others) = (Vec::new(), Vec::new());
        for folded in symbols.drain(..) {
            if self.is_member(&folded.symbol)? {
                members.push(folded);
            } else {
                others.push(folded);
            }
        }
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
        // A function outside every namespace overloads those a `using` brings in; a type does not.
        let least = usize::from(reference.reach != Reach::Type);
        let nearest = symbols.iter().filter_map(depth).max();
        if let Some(nearest) = nearest.filter(|&n| n >= least) {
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
    ) -> Result<Option<(String, bool)>, DomainError> {
        let around = self.types_around(file, reference);
        if around.is_empty() {
            return Ok(None);
        }
        let named = self.known(value, &file.language)?;
        for name in around {
            let members = self.members_of(&name, &file.language, &named.symbols)?;
            if let Some(found) = members.first() {
                let signature = &found.symbol.signature;
                return Ok(signature
                    .of_type
                    .clone()
                    .map(|name| (name, signature.points)));
            }
        }
        Ok(None)
    }

    /// The name of the type a site in `file` is reached through, where it can be told.
    fn type_of(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        through: &Through,
    ) -> Result<Option<String>, DomainError> {
        let told = self.told(path, file, reference, through)?;
        Ok(told.map(|(name, _)| name))
    }

    /// The name of the type of what `through` is, and whether it is a pointer to one.
    fn told(
        &self,
        path: &WorkspacePath,
        file: &File,
        reference: &ReferenceFact,
        through: &Through,
    ) -> Result<Option<(String, bool)>, DomainError> {
        Ok(match through {
            Through::Unknown | Through::Untyped | Through::Bare => None,
            Through::Own => {
                let around = self.types_around(file, reference).into_iter().next();
                around.map(|name| (name, true))
            }
            Through::Named(name) => Some((name.clone(), false)),
            Through::Pointer(of) => {
                let of = self.type_of(path, file, reference, of)?;
                of.map(|name| (name, true))
            }
            Through::Pointee(of) => {
                let of = self.type_of(path, file, reference, of)?;
                of.map(|name| (name, false))
            }
            Through::Value(value) => self.type_of_value(file, reference, value)?,
            Through::Given(name, arguments, of) => {
                let named = self.known(name, &file.language)?;
                let mut holder = None;
                let mut givers = if **of == Through::Bare {
                    let symbols = named.symbols.clone();
                    self.unqualified(path, file, reference, symbols, named.cut)?
                } else {
                    // Which of the name's definitions gives it is known only by its holder.
                    let Some(name) = self.type_of(path, file, reference, of)? else {
                        return Ok(None);
                    };
                    let members = self.members_of(&name, &file.language, &named.symbols)?;
                    holder = Some(name);
                    members
                };
                // `Id()` reads what `Id(7)` sets, and they give different things.
                let fits = |f: &Folded| match (arguments, f.symbol.signature.parameters) {
                    (Some(given), Some(arity)) => arity.admits(*given),
                    _ => true,
                };
                if givers.iter().any(fits) {
                    givers.retain(fits);
                }
                if !givers.is_empty() && givers.iter().all(|f| f.symbol.signature.gives_object) {
                    return Ok(holder.map(|name| (name, false)));
                }
                // A type of the name is what a call of it makes, as its constructors do.
                let constructs = |f: &&Folded| f.symbol.containers.last() != Some(&f.symbol.name);
                let mut types =
                    givers
                        .iter()
                        .filter(constructs)
                        .map(|folded| match folded.symbol.kind {
                            SymbolKind::Type => Some((&folded.symbol.name, false)),
                            _ => {
                                let signature = &folded.symbol.signature;
                                let of = signature.of_type.as_ref();
                                of.map(|name| (name, signature.points))
                            }
                        });
                let first = types.next().flatten();
                let one = first.filter(|_| types.all(|other| other == first));
                one.map(|(name, points)| (name.clone(), points))
            }
        })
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
                if symbol.kind == SymbolKind::Namespace {
                    // Another name for a namespace says which.
                    if let Some(name) = &symbol.signature.of_type
                        && seen.insert(name.clone())
                    {
                        names.push(name.clone());
                    }
                }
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
    use crosscut_contracts::graph::Signature;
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
                ..Signature::default()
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
                    f.symbol.handle.qualified_name.clone(),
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
