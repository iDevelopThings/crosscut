//! Structural facts and the graph provider interface.

use std::sync::Arc;

use crate::BoxFuture;
use crate::error::DomainError;
use crate::evidence::{Answer, Confidence, CoverageGap, Page, PageRequest};
use crate::plugin::LanguageId;
use crate::resource::{Interruption, RequestContext};
use crate::revision::Snapshot;
use crate::scope::{WorkspaceId, WorkspaceRevision};
use crate::source::{ByteRange, CharSpan, ContentId, LineSpan, WorkspacePath};
use crate::store::NameMatch;

/// Entry point of a compiled grammar, kept opaque so this crate needs no parser dependency.
#[derive(Clone, Copy, Debug)]
pub struct GrammarEntry(pub unsafe extern "C" fn() -> *const ());

/// Extraction rules a plugin supplies as data for one dialect of its language.
#[derive(Clone, Debug)]
pub struct StructuralRules {
    /// Plugin-declared dialect name. Part of the fact cache key.
    pub dialect: String,
    /// File extensions without the dot, lower case.
    pub extensions: Vec<String>,
    pub grammar: GrammarEntry,
    /// Version of the compiled grammar, as the plugin's build reports it. Part of the fact
    /// cache key, so upgrading a grammar never serves facts the old one produced.
    pub grammar_version: String,
    /// Query that captures definitions and references, in this vocabulary:
    ///
    /// - `@definition.<kind>` on a definition's whole node, its body; `<kind>` is a
    ///   [`SymbolKind`] in lower case (`type`, `function`, ...), or any other word for
    ///   [`SymbolKind::Other`].
    /// - `@reference.<kind>` on a reference's node; `<kind>` is an [`EdgeKind`] in lower case
    ///   (`calls`, `references`, `imports`, `inherits`, `implements`, `contains`), or
    ///   `member` for a `references` one of [`Reach::Member`], or `makes` for a `calls` one of
    ///   [`Reach::Type`], whose arguments its constructors take.
    ///   - `inherits` names a base. Where the base is an interface and the referring
    ///     definition is not, the edge is [`EdgeKind::Implements`], so a language whose syntax
    ///     does not tell an interface base from a class base can capture both alike.
    ///   - `implements` inside a type names an interface it implements. Inside a method or
    ///     property it is an explicit implementation: the edge targets the interface's member
    ///     of the method's own name.
    ///   - `contains` names the definition that holds the enclosing one although it is
    ///     declared outside that definition's body, such as a method declared beside its
    ///     receiver's type. The enclosing definition's qualified name then has it before its
    ///     own name, after what its body is inside. Several, as in `A::B::f`, are outermost
    ///     first, and the last is what holds the definition.
    ///   - `type` is a `references` one of [`Reach::Type`].
    /// - `@declaration.<kind>` is a `@definition.<kind>` that only says the thing exists,
    ///   which another definition defines ([`Signature::declares`]).
    /// - `@name` once in the same match: the name of the definition or reference, whose
    ///   text is its name and whose range is its site.
    /// - `@parameters` on a definition's parameter list and `@arguments` on a call's argument
    ///   list, whose named children are counted as [`StructuralRules::parameters`] says.
    /// - `@type` on the declared type of a definition ([`Signature::of_type`]) or, beside
    ///   `@binding`, of a name that is no definition, such as a local. `@binding` is on the
    ///   whole declaration, whose `@name` has that type wherever the innermost definition
    ///   holding it reaches. The type is the last name in it.
    /// - `@opaque`, beside `@name` only: a name that stands for a type nobody can look up, such
    ///   as a type parameter. A binding to it says nothing.
    /// - What a reference is reached through ([`Through`]): `@scope` on the name written
    ///   before it (`Widget` in `Widget::Make()`), `@receiver` on the value before it (`w` in
    ///   `w.Draw()`), `@own` on a receiver that is the enclosing type's own value (`this`),
    ///   `@given` on the name of the member or function whose value or result it is (`Lid` in
    ///   `box.Lid().Close()`), with `@scope`, `@receiver`, `@own` or `@bare` then saying what
    ///   that is reached through; and `@bare` on the reference itself when nothing is before
    ///   it.
    /// - `@value` on an expression, with what it is: what it is reached through, or
    ///   `(#type! "<name>")` for the type a literal has. It needs no `@name`. A `@receiver`, an
    ///   argument and a `@set` are looked up among these, and through their own receivers in
    ///   turn, so one pattern for a call describes a chain of any length.
    /// - `@address` and `@pointee` in place of `@receiver` beside `@value`: the expression it is
    ///   the address of, or that points to it.
    /// - `@set` beside `@binding`: the expression the name is set to where no type is written.
    /// - A capture whose name starts with `_` is free for the query's own predicates.
    ///
    /// One name defines one thing: of definitions at the same name, the one whose pattern
    /// comes first in the query is kept, so a general pattern can follow a specific one.
    /// A reference at a definition's own name is dropped, and so is a `references` one at a
    /// site another kind of reference also captures, so a catch-all pattern for type names
    /// does not repeat an `inherits` or `implements` site.
    ///
    /// Text predicates (`#eq?`, `#match?`, `#any-of?` and their negations) are honoured, and
    /// these directives:
    ///
    /// - `(#name! @name "<regex>")`: the name is the part of the captured text the regex's
    ///   first group matches (its whole match when it has no group), at that part's range.
    ///   Where the regex does not match, the match is dropped. For a name that is not a node
    ///   of its own, such as the last part of a dotted path inside a code span.
    /// - `(#body-from! @_from)`: the definition's body starts where the `@_from` capture
    ///   starts, inside the definition's node, and ends where that node ends. For a
    ///   declaration that holds the rest of its parent though the grammar ends it early,
    ///   such as a namespace declared for the rest of a file: what precedes it stays outside.
    /// - `(#not-in! "<kind>" ...)`: the match is dropped where the definition or reference is
    ///   directly in a node of one of these kinds, such as a declaration in a block, which
    ///   is a local.
    ///
    /// Any other capture name or predicate makes the rules unusable, so a mistake is reported
    /// rather than ignored.
    pub tags_query: String,
    /// How `@parameters` and `@arguments` count.
    pub parameters: ParameterRules,
    /// Regexes whose first group's text the parser does not see: it is read as spaces, so every
    /// offset stays. The next match is looked for from the group's end. For text a preprocessor removes that the grammar cannot place, such as a
    /// macro between `class` and its name.
    pub blanked: Vec<String>,
    /// Types that hold one value and are used as it, such as a smart pointer, by name: where
    /// `@type` captures one with type arguments, the type is its first argument.
    pub holders: Vec<String>,
    /// Scopes whose types no repository defines, such as the standard library's, so one is not
    /// taken for another type of its name.
    pub external: Vec<String>,
    /// What a convention puts before a type's name. A type looked up by name and not found is
    /// looked for under each: `Widget` finds `UWidget`.
    pub type_prefixes: Vec<String>,
    /// Further grammars for parts of the file this grammar leaves unparsed, such as the inline
    /// text of a block grammar. Their facts join this grammar's, nested by range.
    pub injections: Vec<Injection>,
    /// Bump when the query, an injection's query or their interpretation changes.
    pub rules_version: u32,
    /// Whether a type implements every interface whose methods it has, without naming it,
    /// as in a language with structural interfaces. Such implementations are found by method
    /// names alone, as other edges are.
    pub implements_by_method_set: bool,
    /// Whether this dialect's references name definitions of any language, as prose naming
    /// code does, rather than only its own language's. Its references' candidates are then
    /// the definitions of the name in every language, and they are counted among the
    /// references of every language's definitions of the name.
    pub references_any_language: bool,
}

/// A second grammar for the nodes of one kind: each node of kind `node` in the file's tree
/// is parsed again by `grammar`, over its text without that of its named children, and
/// `tags_query` (in [`StructuralRules::tags_query`]'s vocabulary) runs over the result.
#[derive(Clone, Debug)]
pub struct Injection {
    pub node: String,
    pub grammar: GrammarEntry,
    pub tags_query: String,
}

/// Which children of a parameter or argument list are not one required parameter each, by the
/// grammar's node names. Every other named child is one.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ParameterRules {
    /// A parameter a call may leave out.
    pub optional: Vec<String>,
    /// Any number of parameters or arguments, so a call's count is unknown and a
    /// definition's has no upper bound. Matched by the text of unnamed nodes also (`...`).
    pub any_number: Vec<String>,
    /// A parameter that is the object the call is made on, not one the call gives.
    pub object: Vec<String>,
    /// Texts of a whole list that say it is empty, such as `(void)`.
    pub empty: Vec<String>,
    /// How a parameter's type is read, where overloads are told apart by it.
    pub typed: Option<TypedParameters>,
    /// Types any value of which is taken for any other, such as the numbers, by name.
    pub alike: Vec<String>,
}

/// How to read the type a parameter takes, by the grammar's names.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TypedParameters {
    /// The field of a parameter that is its type, and the one that is its default value.
    pub type_field: String,
    pub value_field: String,
    /// Leaves that are the parameter's own name.
    pub names: Vec<String>,
    /// Leaves that only say where a type is found, such as a namespace.
    pub scopes: Vec<String>,
    /// Texts that take a parameter by reference, and the ones that say nothing of one taken
    /// by value.
    pub references: Vec<String>,
    /// Texts between a type and a name, or right after either, that make it a pointer.
    pub pointers: Vec<String>,
    pub by_value: Vec<String>,
    /// Nodes beside the parameter list that tell overloads apart, such as a trailing `const`.
    pub qualifiers: Vec<String>,
    /// Nodes beside the parameter list, or directly in the definition, that say another
    /// definition may override it or that it overrides one.
    pub overriding: Vec<String>,
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SymbolKind {
    Namespace,
    Module,
    Type,
    Interface,
    Function,
    Method,
    Field,
    Property,
    Variable,
    Constant,
    /// A plugin-declared kind outside the common set. Never one of the common set's words.
    Other(String),
}

impl SymbolKind {
    /// Every kind but `Other`.
    pub const BUILT_IN: [SymbolKind; 10] = [
        SymbolKind::Namespace,
        SymbolKind::Module,
        SymbolKind::Type,
        SymbolKind::Interface,
        SymbolKind::Function,
        SymbolKind::Method,
        SymbolKind::Field,
        SymbolKind::Property,
        SymbolKind::Variable,
        SymbolKind::Constant,
    ];

    /// The kind's word: what a plugin's query names it by ([`StructuralRules::tags_query`])
    /// and what clients see. An `Other` kind's word is its text.
    pub fn word(&self) -> &str {
        match self {
            SymbolKind::Namespace => "namespace",
            SymbolKind::Module => "module",
            SymbolKind::Type => "type",
            SymbolKind::Interface => "interface",
            SymbolKind::Function => "function",
            SymbolKind::Method => "method",
            SymbolKind::Field => "field",
            SymbolKind::Property => "property",
            SymbolKind::Variable => "variable",
            SymbolKind::Constant => "constant",
            SymbolKind::Other(text) => text,
        }
    }

    /// The kind `word` names: a built-in kind, or else `Other`. The inverse of
    /// [`SymbolKind::word`].
    pub fn from_word(word: &str) -> Self {
        Self::BUILT_IN
            .into_iter()
            .find(|kind| kind.word() == word)
            .unwrap_or_else(|| SymbolKind::Other(word.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum EdgeKind {
    Calls,
    References,
    Imports,
    Inherits,
    Implements,
    Contains,
}

/// Every input besides a file's bytes that determines what extraction yields from it. The
/// indexer builds it from the plugin and the [`StructuralRules`] it applied; nothing in it is
/// optional, so two plugins, two dialects or two grammar builds never share a record.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ExtractionProfile {
    /// The plugin whose rules were applied. Dialect names are only unique within it.
    pub language: LanguageId,
    /// The plugin-declared dialect of [`StructuralRules`] that was applied.
    pub dialect: String,
    /// [`StructuralRules::grammar_version`].
    pub grammar_version: String,
    pub rules_version: u32,
    /// Version of the extractor that interprets the query's captures.
    pub extractor_version: u32,
}

/// Key of immutable extraction results. Covers every input that determines them, so
/// checkouts with the same bytes under the same rules share one record.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct FactKey {
    pub content: ContentId,
    pub profile: ExtractionProfile,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DefinitionFact {
    pub name: String,
    pub kind: SymbolKind,
    pub name_range: ByteRange,
    pub body_range: ByteRange,
    /// The zero-based line the name starts on, as [`LineIndex`](crate::source::LineIndex)
    /// counts lines.
    pub name_line: u32,
    /// The lines of `body_range`.
    pub body_lines: LineSpan,
    /// Index of the enclosing definition in the same file, which comes before this one, so
    /// a chain of containers always ends.
    pub container: Option<u32>,
    pub signature: Signature,
}

/// What a definition's own text says that tells it apart from others of its name.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Signature {
    /// It only declares: another definition of the same qualified name and parameters, usually
    /// in another file, defines it. The two are one symbol, and edges lead to the one that
    /// defines it where the view has it.
    pub declares: bool,
    /// How many arguments a call may give it, where its rules capture that.
    pub parameters: Option<Arity>,
    /// The last name of the type a value of it has: a field's type, or what a function returns.
    pub of_type: Option<String>,
    /// That value is a pointer to one.
    pub points: bool,
    /// What each parameter takes, where its rules read that ([`ParameterRules::typed`]).
    pub types: Option<Vec<ParameterType>>,
    /// What stands beside the parameters and tells overloads apart, such as `const`.
    pub qualifiers: String,
    /// It returns the object it is called on, so what it gives is of that object's type.
    pub gives_object: bool,
    /// It overrides, or may be overridden: a call of it can run another of its name in a type
    /// below or above.
    pub overriding: bool,
}

/// What a parameter takes.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct ParameterType {
    /// As written, but for its own name, its default, spacing, scopes and what says nothing.
    pub text: String,
    /// It takes a pointer to one.
    pub points: bool,
    /// The type's last name; `None` for one nobody can look up, such as a type parameter.
    pub name: Option<String>,
}

/// How many arguments a callable takes.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Arity {
    pub least: u32,
    /// `None`: any number.
    pub most: Option<u32>,
}

impl Arity {
    pub fn admits(self, arguments: u32) -> bool {
        self.least <= arguments && self.most.is_none_or(|most| arguments <= most)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReferenceFact {
    pub name: String,
    pub kind: EdgeKind,
    pub range: ByteRange,
    /// The zero-based line `range` starts on, as [`LineIndex`](crate::source::LineIndex)
    /// counts lines.
    pub line: u32,
    /// Index of the definition the reference occurs in.
    pub enclosing: Option<u32>,
    pub reach: Reach,
    pub site: SiteFacts,
}

impl ReferenceFact {
    /// Whether a definition of the name, of `kind` inside `containers`, can be what this leads
    /// to: one its reach admits, or a constructor of the type a call makes.
    pub fn may_lead_to(&self, kind: &SymbolKind, containers: &[String]) -> bool {
        self.reach.admits(kind, containers)
            || self.kind == EdgeKind::Calls
                && self.reach == Reach::Type
                && *kind == SymbolKind::Method
                && containers.last() == Some(&self.name)
    }
}

/// What the text around a reference says about which definition of its name it means. The
/// default says nothing, and every candidate stands.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct SiteFacts {
    /// How many arguments the call gives, where known.
    pub arguments: Option<u32>,
    pub through: Through,
    /// What each argument is, as far as its text says; empty when none says.
    pub types: Vec<Through>,
}

/// What a reference is reached through.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum Through {
    /// Not known, or its rules do not capture it.
    #[default]
    Unknown,
    /// Nothing: the name stands alone, so it is found from the scopes the site is in.
    Bare,
    /// The type the site is a member of, as through `this`.
    Own,
    /// The type or namespace of this name: written before it, or the declared type of the
    /// value before it.
    Named(String),
    /// A value of this name that its file does not declare, such as a field of the enclosing
    /// type declared in another file.
    Value(String),
    /// A value whose type its declaration does not say, so only that it is a member.
    Untyped,
    /// What the member or function of this name gives, itself reached through the other: `Lid`
    /// through the value `box` in `box.Lid().Close()`, or what a value was declared with and
    /// not by its type. The number is how many arguments it was called with, where it was, as
    /// `box.Id()` and `box.Id(7)` give different things.
    Given(String, Option<u32>, Box<Through>),
    /// A pointer to the other, and what the other points to. Only an argument is one: a member
    /// is looked for in what a pointer points to.
    Pointer(Box<Through>),
    Pointee(Box<Through>),
}

/// What a reference's name can name.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Reach {
    /// Any definition of the name.
    #[default]
    Any,
    /// A member reached through a value, a pointer or `this`, or by its bare name inside its
    /// type: only a field, property, method or constant inside another definition matches.
    /// One that matches none gives no edge, since it is a member of something outside the
    /// view or a local of the same spelling.
    Member,
    /// A type, by its name where only a type can stand. One that matches none is unresolved.
    Type,
}

impl Reach {
    /// Whether a definition of `kind` inside `containers` can be what a reference of this
    /// reach names.
    pub fn admits(self, kind: &SymbolKind, containers: &[String]) -> bool {
        match self {
            Reach::Any => true,
            Reach::Member => {
                !containers.is_empty()
                    && matches!(
                        kind,
                        SymbolKind::Field
                            | SymbolKind::Property
                            | SymbolKind::Method
                            | SymbolKind::Constant
                    )
            }
            Reach::Type => matches!(kind, SymbolKind::Type | SymbolKind::Interface),
        }
    }
}

/// What one file's bytes yield. Path-free so identical bytes share one record.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FileFacts {
    pub definitions: Vec<DefinitionFact>,
    pub references: Vec<ReferenceFact>,
    /// Ranges the parser could not make sense of.
    pub error_ranges: Vec<ByteRange>,
}

impl FileFacts {
    /// Each definition's containers, outermost first: its container's and then its container,
    /// following `container` outward, then the names its [`EdgeKind::Contains`] references
    /// give, which hold it from outside its body. One pass over the record.
    pub fn containers(&self) -> Vec<Vec<String>> {
        let mut owners: Vec<Vec<&str>> = vec![Vec::new(); self.definitions.len()];
        for reference in &self.references {
            if reference.kind == EdgeKind::Contains
                && let Some(owner) = reference
                    .enclosing
                    .and_then(|at| owners.get_mut(at as usize))
            {
                owner.push(reference.name.as_str());
            }
        }
        let mut built: Vec<Vec<String>> = Vec::with_capacity(self.definitions.len());
        for (at, definition) in self.definitions.iter().enumerate() {
            let mut chain = match definition.container.map(|c| c as usize) {
                // A container comes before what it holds, so its chain is built.
                Some(container) if container < at => {
                    let mut names = built[container].clone();
                    names.push(self.definitions[container].name.clone());
                    names
                }
                _ => Vec::new(),
            };
            chain.extend(owners[at].iter().map(|&owner| owner.to_owned()));
            built.push(chain);
        }
        built
    }

    /// The name of the definition holding definition `index` from outside its body, if any:
    /// the last [`EdgeKind::Contains`] reference inside it.
    pub fn owner_of(&self, index: u32) -> Option<&str> {
        self.references
            .iter()
            .rev()
            .find(|r| r.kind == EdgeKind::Contains && r.enclosing == Some(index))
            .map(|r| r.name.as_str())
    }
}

/// One file to extract.
#[derive(Clone, Copy, Debug)]
pub struct ExtractInput<'a> {
    pub content: ContentId,
    pub bytes: &'a [u8],
    /// What the same path held when last extracted under the same profile, if known. An
    /// extractor may start from what it kept of that extraction, such as a syntax tree it
    /// parses incrementally from; the facts are those a fresh extraction would give.
    pub previous: Option<ContentId>,
}

/// Which rules apply to a file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProfileChoice {
    Rules(ExtractionProfile),
    /// The plugin has no rules for this file.
    NoRules,
    /// The plugin has rules for this file, but they cannot be used. A coverage gap.
    Unavailable(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtractError {
    Interrupted(Interruption),
    /// More than `u32::MAX` bytes, beyond what a [`ByteRange`] can address.
    TooLarge,
    /// No rules of this extractor have this profile.
    UnknownProfile,
    /// The rules ran out of an internal limit, so the facts would be incomplete. A coverage
    /// gap.
    Incomplete(String),
}

/// Turns a file's bytes into [`FileFacts`] under a plugin's [`StructuralRules`]. CPU work
/// that does not wait: call it off the async runtime. Honours `cx` while it runs.
pub trait FactExtractor: Send + Sync {
    /// The rules for a file `language` owns at `path`, chosen by its extension.
    fn profile(&self, language: &LanguageId, path: &WorkspacePath) -> ProfileChoice;

    fn extract(
        &self,
        cx: &RequestContext,
        profile: &ExtractionProfile,
        input: ExtractInput<'_>,
    ) -> Result<FileFacts, ExtractError>;
}

/// Identifies a symbol inside the revision that returned it. Presented at a later revision,
/// it names the definition in the same file with the same qualified name: the one at the
/// same range, else the only one, else none.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SymbolHandle {
    pub revision: WorkspaceRevision,
    pub path: WorkspacePath,
    pub name_range: ByteRange,
    /// The names of the definitions it is inside, outermost first, then its own, joined by
    /// `.`. What finds it again at a later revision, after an edit moved its range.
    pub qualified_name: String,
}

impl SymbolHandle {
    /// [`SymbolHandle::qualified_name`] of a definition `name` inside `containers`.
    pub fn qualify(containers: &[String], name: &str) -> String {
        containers
            .iter()
            .map(String::as_str)
            .chain([name])
            .collect::<Vec<_>>()
            .join(".")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Symbol {
    pub handle: SymbolHandle,
    pub name: String,
    /// The names of the definitions it is inside, outermost first.
    pub containers: Vec<String>,
    pub kind: SymbolKind,
    pub language: LanguageId,
    pub body: ByteRange,
    /// The zero-based line the name starts on.
    pub name_line: u32,
    /// The lines of `body`.
    pub body_lines: LineSpan,
    pub signature: Box<Signature>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EdgeTarget {
    Symbol(Symbol),
    /// A name with no candidate in the workspace view.
    Unresolved(String),
}

/// Where an edge was found: the file, the bytes of the reference (or of the contained
/// definition's name), and the zero-based line they start on, as
/// [`LineIndex`](crate::source::LineIndex) counts lines, so a site can be cited without
/// reading its file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SiteLocation {
    pub path: WorkspacePath,
    pub range: ByteRange,
    pub line: u32,
}

/// One relationship between two symbols, found at `site`.
///
/// A [`Confidence::Inferred`] edge was matched by name alone: `to` is one of `candidates`
/// definitions of the referenced name in the view, in a language the referring file's
/// references name ([`StructuralRules::references_any_language`]), and each of them is its
/// own edge from the same site. Only `candidates == 1` names one
/// definition, and even then a compiler may disagree. A [`Confidence::Resolved`] edge is a
/// fact of the parse itself, such as a definition containing another.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Edge {
    /// The definition the site is inside; `None` at file level, outside every definition.
    pub from: Option<Symbol>,
    pub to: EdgeTarget,
    pub kind: EdgeKind,
    pub confidence: Confidence,
    /// How many definitions the referenced name matched, up to the lookup's limit; 0 for an
    /// unresolved name. More than one means the edge is ambiguous.
    pub candidates: u32,
    pub site: SiteLocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Incoming,
    Outgoing,
}

/// Definitions whose name matches, optionally only of some kinds and beneath a directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolQuery {
    pub name: NameMatch,
    /// Empty means every kind.
    pub kinds: Vec<SymbolKind>,
    pub under: Option<WorkspacePath>,
    pub page: PageRequest,
}

/// How a call names the symbol it is about. A handle names one definition; a location or a
/// name may match several, and the call answers for each of them, up to
/// [`MATCHES_ANSWERED`], never refusing a name for being ambiguous.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SymbolRef {
    /// Found again at the revision being read, as [`SymbolHandle`] says.
    Handle(SymbolHandle),
    /// The definitions whose names start on the zero-based `line` of `path`, else those whose
    /// bodies start on it (the first line a listing shows). With `name`, only those whose name
    /// or qualified name it is, which tells apart two definitions on one line.
    At {
        path: WorkspacePath,
        line: u32,
        name: Option<String>,
    },
    /// The definitions whose qualified name ([`SymbolHandle::qualified_name`]) it is; when
    /// none is, those whose qualified name ends with it after a `.`, so `render` finds
    /// `Widget.render`. Looked up through the same name index symbol search reads.
    Named(String),
}

impl SymbolRef {
    /// The workspace a handle belongs to; a location or a name belongs to the call's.
    pub fn owner(&self) -> Option<WorkspaceId> {
        match self {
            Self::Handle(handle) => Some(handle.revision.workspace_id),
            Self::At { .. } | Self::Named(_) => None,
        }
    }
}

/// Most definitions one [`SymbolRef`] is answered for, and most pairs one trace follows. The
/// same bound as the definitions an edge counts as its candidates: overloads and same-named
/// members rarely pass it, a name with more is too common to be what a caller means by it,
/// and each answer costs a full neighbors page or trace. The rest are named in a coverage
/// gap.
pub const MATCHES_ANSWERED: u32 = 8;

/// How many definitions a [`SymbolRef`] matched and how many of them the answer is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Matched {
    /// Every definition that matched, or at least this many when not `total_exact`.
    pub total: u32,
    /// Whether `total` counts every match; a name with very many definitions is counted only
    /// as far as a bounded scan, which the answer's coverage then says.
    pub total_exact: bool,
    /// How many have an answer, at most [`MATCHES_ANSWERED`].
    pub answered: u32,
}

impl Matched {
    /// One definition, named by a handle.
    pub const ONE: Self = Self {
        total: 1,
        total_exact: true,
        answered: 1,
    };
}

/// One answered definition's page of edges.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolEdges {
    pub symbol: Symbol,
    pub edges: Page<Edge>,
}

/// A neighbors answer: what the reference matched, and each answered definition's edges, in
/// the order of [`SymbolRef`]'s matches (by qualified name, then path and line).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Neighbors {
    pub matched: Matched,
    pub answers: Vec<SymbolEdges>,
}

/// The paths found between one pair of a trace's ends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TracePair {
    pub from: Symbol,
    pub to: Symbol,
    pub paths: Vec<Vec<Edge>>,
}

/// A trace answer: what each end matched, and the paths of each pair traced, every `from`
/// with every `to`, at most [`MATCHES_ANSWERED`] pairs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Traces {
    pub from: Matched,
    pub to: Matched,
    pub answers: Vec<TracePair>,
}

/// A source answer: what the reference matched, and each answered definition's text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sources {
    pub matched: Matched,
    pub answers: Vec<SymbolSource>,
}

/// The edges into (`Incoming`) or out of (`Outgoing`) one symbol, optionally only of some
/// kinds. Outgoing edges start at sites directly inside the symbol, not inside a definition
/// it contains, plus the definitions it contains directly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NeighborQuery {
    pub symbol: SymbolRef,
    pub direction: Direction,
    pub kinds: Vec<EdgeKind>,
    pub page: PageRequest,
}

/// Paths of outgoing edges from `from` to `to`, each at most `max_depth` edges and visiting
/// no symbol twice, at most `max_paths` of them, shortest first. Edges of every kind but
/// [`EdgeKind::Contains`] are followed, except a member's [`EdgeKind::Implements`] edge to an
/// interface's member, which leads to a declaration rather than along the code. An answer cut
/// short by either bound, or by the provider's own budget, is partial with one
/// [`GapReason::LimitReached`] gap per bound, saying how much it cut, never a complete list.
///
/// [`GapReason::LimitReached`]: crate::evidence::GapReason::LimitReached
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TraceQuery {
    pub from: SymbolRef,
    pub to: SymbolRef,
    pub max_depth: u32,
    pub max_paths: u32,
}

/// A symbol's declaration as its file holds it at the answer's revision: the bytes of its
/// body range, which are the whole definition the rules captured, or for a definition longer
/// than [`LONG_DEFINITION_LINES`] with members, unless the whole was asked for, its head and
/// one line per member.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolSource {
    /// The symbol, found again at the answer's revision as [`SymbolHandle`] says.
    pub symbol: Symbol,
    /// The text of `symbol.body`, with any bytes that are not UTF-8 replaced by U+FFFD; with
    /// `members`, only its head, up to the line its first member starts on. `None` when the
    /// file's bytes on disk are no longer the revision's, which the answer's coverage then
    /// names.
    pub text: Option<String>,
    /// The definitions directly inside a long one, in file order, when its text is only its
    /// head.
    pub members: Option<Vec<SourceMember>>,
}

/// Lines a definition spans beyond which its source answer is its head and its members,
/// unless the whole text is asked for.
pub const LONG_DEFINITION_LINES: u32 = 150;

/// A member of a long definition, named by its place: the line of its declaration where its
/// name is, trimmed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceMember {
    pub name: String,
    pub kind: SymbolKind,
    /// The zero-based line its name is on.
    pub name_line: u32,
    /// Its zero-based lines.
    pub body_lines: crate::source::LineSpan,
    /// The line its name is on, trimmed, and cut at [`SIGNATURE_CHARS`] characters.
    pub signature: String,
}

/// Characters of a member's signature line kept.
pub const SIGNATURE_CHARS: usize = 160;

/// Text or a regular expression to find in the files of a workspace's view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextQuery {
    /// Not empty. Literal text unless `regex`.
    pub pattern: String,
    /// Whether `pattern` is a regular expression, in the syntax of Rust's `regex` crate, with
    /// `^` and `$` matching at line ends.
    pub regex: bool,
    pub case_sensitive: bool,
    pub under: Option<WorkspacePath>,
    /// `limit` counts matches.
    pub page: PageRequest,
}

/// One match of a [`TextQuery`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMatch {
    pub path: WorkspacePath,
    pub range: ByteRange,
    /// Where `range` starts and ends, as language servers count characters.
    pub span: CharSpan,
    /// Part of the line the match starts on, without its line ending or its indentation
    /// (unless the match starts in it): the rest of the line, or a bounded window of a long
    /// one.
    pub preview: String,
    /// The zero-based character column on that line where `preview` starts.
    pub preview_column: u32,
    /// The innermost definition the match starts inside, when the file's facts are known;
    /// `None` at file level or in a file no rules index.
    pub symbol: Option<Symbol>,
}

/// Definitions whose names are closest to a name that need not be exact or a prefix of
/// theirs, closest first, optionally only of some kinds and beneath a directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RankQuery {
    /// Not empty.
    pub name: String,
    /// Empty means every kind.
    pub kinds: Vec<SymbolKind>,
    pub under: Option<WorkspacePath>,
    pub page: PageRequest,
}

/// Why a name ranked where it did. The variants are in rank order: every name of an
/// earlier basis ranks before every name of a later one. Case is ignored throughout.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RankBasis {
    /// The name, ignoring case. One spelt with the same case first.
    Exact,
    /// A name that starts with it; shorter names first.
    Prefix,
    /// A name that holds it; earlier, then shorter, first.
    Substring,
    /// A name holding its characters in order, such as the starts of camel-case words
    /// (`gsn` in `GetSymbolName`); the matcher's score, which favours word starts and
    /// adjacent characters, highest first.
    Subsequence,
    /// A name within a few edits of it (an insertion, deletion, substitution or swap of
    /// adjacent characters, each one edit); fewest edits first.
    Misspelling { edits: u32 },
}

/// One answer of a [`RankQuery`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RankedSymbol {
    pub symbol: Symbol,
    pub basis: RankBasis,
}

/// Totals for the whole view, plus one page of the gaps behind them. The totals are kept by
/// the store, so they are never narrowed to a directory; `under` narrows only the gaps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageReport {
    /// Every file in the view, whether or not structural rules apply to it.
    pub files: u64,
    /// Files whose definitions are findable.
    pub files_indexed: u64,
    /// Indexed files whose facts record a range the parser could not read.
    pub files_with_parse_errors: u64,
    /// The files beneath `under` that rules apply to but a lookup may miss, in path order.
    pub gaps: Page<CoverageGap>,
    /// Files beneath `under` that no language plugin owns, by extension, most files first:
    /// not indexed, so text search is the way to them.
    pub unsupported: Vec<UnsupportedFiles>,
    /// Whether the scan for them stopped at its bound, so the counts are lower bounds.
    pub unsupported_scan_cut: bool,
}

/// The files of one extension that no language plugin owns.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnsupportedFiles {
    /// The extension with its dot, lower case; empty for files with none.
    pub extension: String,
    pub files: u64,
    /// The first of them in path order.
    pub example: WorkspacePath,
}

pub type GraphResult<T> = Result<Answer<T>, DomainError>;

/// Structural queries over one workspace revision. Results are candidates unless marked resolved.
pub trait GraphProvider: Send + Sync {
    fn search_symbols<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: SymbolQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>>;

    fn file_outline<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        path: WorkspacePath,
        page: PageRequest,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>>;

    fn neighbors<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: NeighborQuery,
    ) -> BoxFuture<'a, GraphResult<Neighbors>>;

    fn trace_paths<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: TraceQuery,
    ) -> BoxFuture<'a, GraphResult<Traces>>;

    fn coverage<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        under: Option<WorkspacePath>,
        gaps: PageRequest,
    ) -> BoxFuture<'a, GraphResult<CoverageReport>>;

    /// The declaration text of each definition `symbol` names at the snapshot's revision:
    /// whole when `full`, else a long definition's head and members ([`SymbolSource`]).
    fn symbol_source<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        symbol: SymbolRef,
        full: bool,
    ) -> BoxFuture<'a, GraphResult<Sources>>;

    /// One page of matches in the snapshot's files, in path and then byte order.
    fn search_text<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: TextQuery,
    ) -> BoxFuture<'a, GraphResult<Page<TextMatch>>>;

    /// One page of the definitions whose names are closest to the query's.
    fn rank_symbols<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: RankQuery,
    ) -> BoxFuture<'a, GraphResult<Page<RankedSymbol>>>;
}

/// The structural operations as transports see them. The service answers them over the
/// workspace's latest revision, or over the revision a cursor names. Every call names its
/// workspace and validates it before any work, as [`WorkspaceLifecycle::resolve`] does.
///
/// [`WorkspaceLifecycle::resolve`]: crate::workspace::WorkspaceLifecycle::resolve
pub trait StructuralQueries: Send + Sync {
    /// Definitions whose name matches, in the store's order. A workspace with no revision
    /// yet waits for its first index pass. A cursor from another workspace is refused as
    /// [`DomainError::WrongScope`], and one whose revision was collected as
    /// [`DomainError::RevisionExpired`]; neither is answered with a restarted list.
    fn search_symbols(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: SymbolQuery,
    ) -> GraphResult<Page<Symbol>>;

    /// The definitions of one file, in the order its facts record them, with their kinds
    /// and ranges, under the same freshness and cursor rules as [`Self::search_symbols`]. A
    /// file whose facts record unreadable ranges, or that has none, answers with a coverage
    /// gap that names it; a path the revision does not hold is
    /// [`DomainError::InvalidArgument`].
    fn file_outline(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        path: WorkspacePath,
        page: PageRequest,
    ) -> GraphResult<Page<Symbol>>;

    /// What the workspace's latest revision indexes: its totals and one page of the files
    /// beneath `under` a lookup may miss. The answer's own coverage holds the workspace-wide
    /// gaps, such as a language whose rules cannot be used or a change not yet caught up.
    fn coverage(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        under: Option<WorkspacePath>,
        gaps: PageRequest,
    ) -> GraphResult<CoverageReport>;
    /// One page of edges of each definition the query's [`SymbolRef`] matches, at the
    /// workspace's latest revision, or at the revision the cursor names. A handle is found
    /// again at that revision as [`SymbolHandle`] says, and refused as
    /// [`DomainError::InvalidArgument`] when it names nothing there; a location where no
    /// definition starts is [`DomainError::NoSymbolAt`]; a name is never refused, and one
    /// that matches nothing is a complete answer for no definition. A handle or cursor of
    /// another workspace is [`DomainError::WrongScope`]. With a cursor, only the definition
    /// whose page it continues is answered.
    fn neighbors(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: NeighborQuery,
    ) -> GraphResult<Neighbors>;

    /// The paths [`TraceQuery`] describes, at the workspace's latest revision, for each pair
    /// of the definitions its ends match, as [`StructuralQueries::neighbors`] matches them.
    fn trace_paths(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: TraceQuery,
    ) -> GraphResult<Traces>;

    /// The declaration text of each definition `symbol` matches, at the workspace's latest
    /// revision, as [`StructuralQueries::neighbors`] matches it: the whole text when `full`,
    /// else a long definition's head and members ([`SymbolSource`]).
    fn symbol_source(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        symbol: SymbolRef,
        full: bool,
    ) -> GraphResult<Sources>;

    /// One page of the matches of a text or a regular expression in the files of the
    /// workspace's view: its own files as they stand after every edit made before the call,
    /// ignored files left out as the index leaves them out. Every file is searched whether
    /// or not rules index it, but for files holding a NUL byte, which are not text. A page
    /// reads a bounded number of files and bytes, so it can hold fewer matches than its
    /// limit, even none, and still continue. A pattern that is not a valid expression is
    /// [`DomainError::InvalidArgument`].
    fn search_text(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: TextQuery,
    ) -> GraphResult<Page<TextMatch>>;

    /// One page of definitions ranked by how close their names are to the query's, as
    /// [`RankBasis`] orders them; names matching none of its bases are left out.
    fn rank_symbols(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        query: RankQuery,
    ) -> GraphResult<Page<RankedSymbol>>;
}
