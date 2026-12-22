//! Whole-view analyses for [`StoredGraph`]: architecture, fan-in and fan-out, and
//! unreferenced symbols, from a model of a revision's names.
//!
//! **The model.** Every definition of the view is kept as a small record: its name (interned
//! per language), kind, whether a member reference can name it, its entry-point rule and its
//! fan-out. Beside them each name has its counts: definitions, member definitions, reference
//! sites and their packages. Fan-in is read from a name's counts when asked; fan-out (the
//! sites inside a definition whose name the view defines) and a file's package dependencies
//! (its sites whose name only one other package defines) are kept per file. Names are matched
//! as [`crate::edges`] matches incoming edges, so every count is of candidates.
//!
//! **Sharing.** A model has two layers. The anchor is built once per base, by reading every
//! fact of the first revision asked about, and serves every worktree on that base. A revision
//! is the anchor plus a layer for the files in which it differs from the anchor's revision:
//! both revisions' differences from the base, at most twice [`BATCH_LIMIT`] paths. The layer
//! takes those files' old contributions out of the names' counts, puts the new ones in, and
//! corrects the anchor's files for each name whose being defined, or defined by one package
//! only, changed: their sites are found with [`SymbolIndex::references_to`]. A layer that
//! would change packages (a manifest added or removed) or need more corrections than
//! [`CORRECTION_LIMIT`] sites is built as an anchor of its own instead.
//!
//! **Cost.** An anchor reads every stored fact of its view twice and keeps about 12 bytes per
//! definition and a few per file and name; no reference is kept. A layer reads the facts of
//! its changed files and the sites of its changed names. Each answer then walks the records,
//! and reads the facts of the files it lists. Per repository [`KEPT_ANCHORS`] anchors, and
//! per workspace [`KEPT_LAYERS`] layers, are kept, up to [`KEPT_ANCHORS_TOTAL`] and
//! [`KEPT_LAYERS_TOTAL`] in all; each is built once however many calls ask at once, and a
//! caller cancelled while it waits leaves the build to the others.
//!
//! [`BATCH_LIMIT`]: crosscut_contracts::store::BATCH_LIMIT
//! [`SymbolIndex::references_to`]: crosscut_contracts::store::SymbolIndex::references_to

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::sync::{Arc, Condvar, Mutex};

use crosscut_contracts::analysis::{
    Architecture, ArchitectureQuery, EntryPoint, FanOrder, FanQuery, Package, PackageDependency,
    Ranked, UnreferencedQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Cursor, GapReason, Page};
use crosscut_contracts::graph::{
    EdgeKind, ExtractionProfile, FactKey, FileFacts, GraphResult, Reach, SiteLocation, Symbol,
    SymbolKind,
};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry, Snapshot};
use crosscut_contracts::scope::{RepositoryId, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::{ByteRange, ContentId, WorkspacePath};
use crosscut_contracts::store::{BaseMapKey, PAGE_LIMIT};

use crate::edges::{Gaps, View, answer};
use crate::graph::{StoredGraph, foreign_cursor, token_of};
use crate::semantic::snapshot_error;

/// Bases per repository whose anchor is kept: a repository's worktrees mostly share one or
/// two, its `HEAD`'s and an older one.
const KEPT_ANCHORS: usize = 2;
/// Anchors kept in all: room for the plan's target of three repositories active at once with
/// two bases each, and a fourth.
const KEPT_ANCHORS_TOTAL: usize = 8;
/// Revisions per workspace whose layer is kept, so a cursor of the last revision outlives
/// one edit.
const KEPT_LAYERS: usize = 2;
/// Layers kept in all.
const KEPT_LAYERS_TOTAL: usize = 16;
/// Most sites a layer corrects in the anchor's files before it is built as an anchor.
const CORRECTION_LIMIT: usize = 16 * PAGE_LIMIT as usize;

/// The first word of an unreferenced-symbols cursor.
const UNREFERENCED_TOKEN: &str = "unref.";

/// What every answer built on the model says it cannot see.
const UNSEEN: &str = "references are matched by name within one language, or in every \
                      language from a language whose references name any, so a use through \
                      reflection, dynamic dispatch, code generation or text, or from another \
                      repository, is not counted";

/// Whether `name` matches `pattern` as Git matches a glob: `*` any run of characters.
pub(crate) fn matches_pattern(pattern: &str, name: &str) -> bool {
    gix_glob::wildmatch(
        pattern.into(),
        name.into(),
        gix_glob::wildmatch::Mode::empty(),
    )
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The directory holding `path`, `""` at the root.
pub(crate) fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Whether a reference counts towards fan-in and fan-out: not containment, nor an explicit
/// implementation, which name where a member belongs rather than use it.
fn counted(kind: EdgeKind, enclosing: Option<&SymbolKind>) -> bool {
    kind != EdgeKind::Contains
        && !(kind == EdgeKind::Implements
            && enclosing.is_some_and(|k| matches!(k, SymbolKind::Method | SymbolKind::Property)))
}

// ---------------------------------------------------------------------------------------------
// Records.

/// A definition a member reference can name ([`Reach::Member`]).
const MEMBER: u8 = 1;
/// Inside an interface.
const IN_INTERFACE: u8 = 2;
/// A method or property.
const METHOD_LIKE: u8 = 4;
/// A namespace or module, or a definition holding an entry point: it holds what runs rather
/// than being used.
const HOLDER: u8 = 8;
/// Of a kind whose bare-name uses its language's rules do not capture.
const UNSEEN_KIND: u8 = 16;
/// It only declares ([`Signature::declares`]).
///
/// [`Signature::declares`]: crosscut_contracts::graph::Signature::declares
const DECLARES: u8 = 32;

/// One definition. 12 bytes.
#[derive(Clone, Copy, Debug)]
struct Def {
    name: u32,
    /// Sites directly inside it whose name the view defines, at the model's revision.
    fan_out: u32,
    /// Index in the model's kinds.
    kind: u16,
    flags: u8,
    /// One more than the index of its entry-point role in the model's roles; 0 for none.
    entry: u8,
}

/// The sites of one file whose name only package `to` defines: how many, and the first with
/// its line.
#[derive(Clone, Copy, Debug)]
struct Dependency {
    to: u32,
    count: u32,
    first: ByteRange,
    first_line: u32,
}

#[derive(Clone, Debug)]
struct FileModel {
    path: WorkspacePath,
    content: ContentId,
    /// Index in the model's profiles.
    profile: u16,
    /// Index in the model's languages.
    language: u16,
    package: Option<u32>,
    defs: Box<[Def]>,
    deps: Box<[Dependency]>,
}

/// Per language and name: its definitions and reference sites, with the packages defining it.
#[derive(Clone, Debug, Default, PartialEq)]
struct NameStats {
    definitions: u32,
    /// Those of `definitions` that only declare.
    declarations: u32,
    members: u32,
    interface_members: u32,
    references: u32,
    member_references: u32,
    /// Definitions per package (`None`: in no package), and member definitions.
    packages: Vec<(Option<u32>, u32)>,
    member_packages: Vec<(Option<u32>, u32)>,
}

fn bump(list: &mut Vec<(Option<u32>, u32)>, package: Option<u32>, add: bool) {
    match list.iter().position(|(p, _)| *p == package) {
        Some(at) if add => list[at].1 += 1,
        Some(at) => {
            list[at].1 -= 1;
            if list[at].1 == 0 {
                list.swap_remove(at);
            }
        }
        None if add => list.push((package, 1)),
        None => {}
    }
}

impl NameStats {
    fn defined(&self, reach: Reach) -> u32 {
        match reach {
            Reach::Any | Reach::Type => self.definitions,
            Reach::Member => self.members,
        }
    }

    /// The one package defining the name for `reach`, when exactly one does.
    fn package(&self, reach: Reach) -> Option<u32> {
        let list = match reach {
            Reach::Any | Reach::Type => &self.packages,
            Reach::Member => &self.member_packages,
        };
        match list.as_slice() {
            [(Some(package), _)] => Some(*package),
            _ => None,
        }
    }

    /// What decides a site's fan-out and dependency: changing it means correcting the sites.
    fn decides(&self) -> (bool, bool, Option<u32>, Option<u32>) {
        (
            self.definitions > 0,
            self.members > 0,
            self.package(Reach::Any),
            self.package(Reach::Member),
        )
    }
}

/// The small tables records index into, append-only so a layer extends its anchor's.
#[derive(Clone, Debug, Default)]
struct Tables {
    languages: Vec<LanguageId>,
    profiles: Vec<ExtractionProfile>,
    kinds: Vec<SymbolKind>,
    roles: Vec<String>,
}

fn intern<T: PartialEq + Clone>(list: &mut Vec<T>, value: &T) -> usize {
    match list.iter().position(|v| v == value) {
        Some(at) => at,
        None => {
            list.push(value.clone());
            list.len() - 1
        }
    }
}

/// Every name the anchor interned, per language.
#[derive(Debug, Default)]
struct Names {
    ids: HashMap<(u16, Box<str>), u32>,
    text: Vec<(u16, Box<str>)>,
}

/// Packages and what lies outside them.
#[derive(Clone, Debug, Default)]
struct Packaging {
    packages: Vec<Package>,
    ids: HashMap<(u16, String), u32>,
    /// Files with facts in no package, by language.
    unpackaged: BTreeMap<u16, u32>,
    /// Files whose plugin declares no package rules, by language.
    without_rules: BTreeMap<u16, u32>,
    /// From package, to package: sites.
    dependencies: HashMap<(u32, u32), u32>,
}

/// A view's model read in full.
struct Anchor {
    tables: Tables,
    names: Names,
    stats: Vec<NameStats>,
    /// Every file with facts, in path order.
    files: Vec<FileModel>,
    /// The manifest of each package root, by language and directory.
    manifests: HashMap<(u16, String), WorkspacePath>,
    packaging: Packaging,
    /// The base the anchor's revision is stored against, and the paths in which it differs.
    base: Option<BaseMapKey>,
    differences: BTreeSet<WorkspacePath>,
    /// The facts of the files in `differences`: the store need not keep them once the
    /// anchor's revision is collected, and a layer needs them to take them out.
    own_facts: HashMap<WorkspacePath, Arc<FileFacts>>,
}

impl Anchor {
    fn find(&self, path: &WorkspacePath) -> Option<usize> {
        self.files.binary_search_by(|f| f.path.cmp(path)).ok()
    }
}

/// A revision's model: its anchor and what differs from it.
pub(crate) struct Model {
    anchor: Arc<Anchor>,
    tables: Tables,
    /// Files that differ from the anchor's: the new file, or `None` when removed.
    replaced: BTreeMap<WorkspacePath, Option<FileModel>>,
    /// Names the anchor does not know, numbered after its own.
    names: HashMap<(u16, Box<str>), u32>,
    names_text: Vec<(u16, Box<str>)>,
    /// The counts of every name a changed file or correction touched.
    stats: HashMap<u32, NameStats>,
    /// Corrected fan-out of anchor files' definitions, by file and definition.
    fan_out: HashMap<(u32, u32), u32>,
    /// Corrected dependencies of anchor files.
    deps: HashMap<u32, Box<[Dependency]>>,
    packaging: Packaging,
}

const NO_STATS: &NameStats = &NameStats {
    definitions: 0,
    declarations: 0,
    members: 0,
    interface_members: 0,
    references: 0,
    member_references: 0,
    packages: Vec::new(),
    member_packages: Vec::new(),
};

/// One file of the model, and where the anchor keeps it.
#[derive(Clone, Copy)]
struct Item<'a> {
    file: &'a FileModel,
    anchor: Option<u32>,
}

/// One definition's counts at the model's revision.
struct Counts {
    kind: u16,
    fan_in: u32,
    sole_in: u32,
    fan_out: u32,
    entry: u8,
    dispatched: bool,
    holder: bool,
    unseen: bool,
    /// It only declares what a definition of the name can define, which is listed instead.
    declaration: bool,
}

impl Model {
    fn of_anchor(anchor: Arc<Anchor>) -> Self {
        Self {
            tables: anchor.tables.clone(),
            packaging: anchor.packaging.clone(),
            anchor,
            replaced: BTreeMap::new(),
            names: HashMap::new(),
            names_text: Vec::new(),
            stats: HashMap::new(),
            fan_out: HashMap::new(),
            deps: HashMap::new(),
        }
    }

    fn stats(&self, name: u32) -> &NameStats {
        self.stats
            .get(&name)
            .or_else(|| self.anchor.stats.get(name as usize))
            .unwrap_or(NO_STATS)
    }

    fn name_text(&self, name: u32) -> &(u16, Box<str>) {
        let known = self.anchor.names.text.len();
        match (name as usize).checked_sub(known) {
            Some(at) => &self.names_text[at],
            None => &self.anchor.names.text[name as usize],
        }
    }

    fn name_id(&mut self, language: u16, name: &str) -> u32 {
        let key = (language, Box::<str>::from(name));
        if let Some(id) = self.anchor.names.ids.get(&key) {
            return *id;
        }
        if let Some(id) = self.names.get(&key) {
            return *id;
        }
        let id = (self.anchor.names.text.len() + self.names_text.len()) as u32;
        self.names_text.push(key.clone());
        self.names.insert(key, id);
        id
    }

    fn stats_mut(&mut self, name: u32) -> &mut NameStats {
        let anchor = &self.anchor;
        self.stats
            .entry(name)
            .or_insert_with(|| anchor.stats.get(name as usize).cloned().unwrap_or_default())
    }

    /// Every file in path order.
    fn files(&self) -> impl Iterator<Item = Item<'_>> {
        let mut anchor = self.anchor.files.iter().enumerate().peekable();
        let mut replaced = self.replaced.iter().peekable();
        std::iter::from_fn(move || {
            loop {
                let next_anchor = anchor.peek().map(|(_, f)| &f.path);
                let next_replaced = replaced.peek().map(|(p, _)| *p);
                match (next_anchor, next_replaced) {
                    (None, None) => return None,
                    (Some(a), Some(r)) if a == r => {
                        anchor.next();
                        if let Some((_, Some(file))) = replaced.next() {
                            return Some(Item { file, anchor: None });
                        }
                    }
                    (Some(a), Some(r)) if r < a => {
                        if let Some((_, Some(file))) = replaced.next() {
                            return Some(Item { file, anchor: None });
                        }
                    }
                    (None, Some(_)) => {
                        if let Some((_, Some(file))) = replaced.next() {
                            return Some(Item { file, anchor: None });
                        }
                    }
                    _ => {
                        let (at, file) = anchor.next().unwrap();
                        return Some(Item {
                            file,
                            anchor: Some(at as u32),
                        });
                    }
                }
            }
        })
    }

    fn deps_of<'a>(&'a self, item: Item<'a>) -> &'a [Dependency] {
        match item.anchor.and_then(|at| self.deps.get(&at)) {
            Some(deps) => deps,
            None => &item.file.deps,
        }
    }

    fn counts(&self, item: Item<'_>, index: usize) -> Counts {
        let def = &item.file.defs[index];
        let stats = self.stats(def.name);
        let member = def.flags & MEMBER != 0;
        let mut fan_in = stats.references;
        // One definition and its declaration are one symbol.
        let paired = stats.declarations > 0 && stats.definitions - stats.declarations == 1;
        let mut sole_in = if stats.definitions == 1 || paired {
            stats.references
        } else {
            0
        };
        if member {
            fan_in += stats.member_references;
            if stats.members == 1 || paired {
                sole_in += stats.member_references;
            }
        }
        let fan_out = item
            .anchor
            .and_then(|at| self.fan_out.get(&(at, index as u32)).copied())
            .unwrap_or(def.fan_out);
        Counts {
            kind: def.kind,
            fan_in,
            sole_in,
            fan_out,
            entry: def.entry,
            dispatched: member
                && def.flags & METHOD_LIKE != 0
                && def.flags & IN_INTERFACE == 0
                && stats.interface_members > 0,
            holder: def.flags & HOLDER != 0,
            unseen: def.flags & UNSEEN_KIND != 0,
            declaration: def.flags & DECLARES != 0 && stats.definitions > stats.declarations,
        }
    }

    fn kind_admitted(&self, counts: &Counts, kinds: &[SymbolKind]) -> bool {
        kinds.is_empty() || kinds.contains(&self.tables.kinds[counts.kind as usize])
    }
}

// ---------------------------------------------------------------------------------------------
// Building.

/// What a file contributes to its names' counts, and the records read from it.
struct Read {
    defs: Vec<Def>,
    /// Counted sites: name, reach, enclosing definition, range and its line.
    sites: Vec<(u32, Reach, Option<u32>, ByteRange, u32)>,
}

/// A changed file read again: its entry, language, reading and package.
type NewRead = (FileEntry, u16, Read, Option<u32>);

/// Turns names into IDs, for an anchor being built or a layer.
trait Namer {
    fn id(&mut self, language: u16, name: &str) -> u32;
}

impl Namer for Names {
    fn id(&mut self, language: u16, name: &str) -> u32 {
        let key = (language, Box::<str>::from(name));
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        let id = self.text.len() as u32;
        self.text.push(key.clone());
        self.ids.insert(key, id);
        id
    }
}

impl Namer for Model {
    fn id(&mut self, language: u16, name: &str) -> u32 {
        self.name_id(language, name)
    }
}

impl StoredGraph {
    /// One file's records: its definitions with their flags and entry points, and its counted
    /// sites. Fan-out is filled in once the names are counted.
    fn read_file(
        &self,
        tables: &mut Tables,
        namer: &mut dyn Namer,
        language: u16,
        path: &WorkspacePath,
        facts: &FileFacts,
    ) -> Read {
        let rules = self.architecture.get(&tables.languages[language as usize]);
        let containers = facts.containers();
        let mut defs: Vec<Def> = facts
            .definitions
            .iter()
            .enumerate()
            .map(|(index, definition)| {
                let mut flags = 0;
                if Reach::Member.admits(&definition.kind, &containers[index]) {
                    flags |= MEMBER;
                }
                if definition
                    .container
                    .is_some_and(|c| facts.definitions[c as usize].kind == SymbolKind::Interface)
                {
                    flags |= IN_INTERFACE;
                }
                if matches!(definition.kind, SymbolKind::Method | SymbolKind::Property) {
                    flags |= METHOD_LIKE;
                }
                if definition.signature.declares {
                    flags |= DECLARES;
                }
                if matches!(definition.kind, SymbolKind::Namespace | SymbolKind::Module) {
                    flags |= HOLDER;
                }
                if rules.is_some_and(|rules| rules.unseen_kinds.contains(&definition.kind)) {
                    flags |= UNSEEN_KIND;
                }
                let entry = rules
                    .and_then(|rules| {
                        rules.entry_points.iter().find(|rule| {
                            rule.kind
                                .as_ref()
                                .is_none_or(|kind| *kind == definition.kind)
                                && (rule.nested || definition.container.is_none())
                                && matches_pattern(&rule.name, &definition.name)
                                && rule.file.as_ref().is_none_or(|pattern| {
                                    matches_pattern(pattern, file_name(path.as_str()))
                                })
                        })
                    })
                    .map_or(0, |rule| {
                        (intern(&mut tables.roles, &rule.role) + 1).min(u8::MAX as usize) as u8
                    });
                Def {
                    name: namer.id(language, &definition.name),
                    fan_out: 0,
                    kind: intern(&mut tables.kinds, &definition.kind) as u16,
                    flags,
                    entry,
                }
            })
            .collect();
        // What holds an entry point, as `Program` holds `Main`, runs with it.
        for at in 0..defs.len() {
            if defs[at].entry != 0 {
                let mut container = facts.definitions[at].container;
                while let Some(up) = container {
                    defs[up as usize].flags |= HOLDER;
                    container = facts.definitions[up as usize].container;
                }
            }
        }
        let counted_references = facts.references.iter().filter(|reference| {
            counted(
                reference.kind,
                reference
                    .enclosing
                    .map(|i| &facts.definitions[i as usize].kind),
            )
        });
        let sites = if !self
            .any_language
            .contains(&tables.languages[language as usize])
        {
            counted_references
                .map(|reference| {
                    (
                        namer.id(language, &reference.name),
                        reference.reach,
                        reference.enclosing,
                        reference.range,
                        reference.line,
                    )
                })
                .collect()
        } else {
            // A site of a language whose references name any language counts towards the
            // name in each language with rules, as its edges' candidates are found in each.
            // Only such a file pays for it; a code-only view reads as it did.
            let named: Vec<u16> = self
                .languages
                .iter()
                .map(|other| intern(&mut tables.languages, other) as u16)
                .collect();
            let mut sites = Vec::new();
            for reference in counted_references {
                for &each in &named {
                    sites.push((
                        namer.id(each, &reference.name),
                        reference.reach,
                        reference.enclosing,
                        reference.range,
                        reference.line,
                    ));
                }
            }
            sites
        };
        Read { defs, sites }
    }
}

/// Where a file's contribution to its names' counts goes.
trait StatsMut {
    fn stats_of(&mut self, name: u32) -> &mut NameStats;
}

impl StatsMut for Vec<NameStats> {
    fn stats_of(&mut self, name: u32) -> &mut NameStats {
        if name as usize >= self.len() {
            self.resize_with(name as usize + 1, NameStats::default);
        }
        &mut self[name as usize]
    }
}

impl StatsMut for Model {
    fn stats_of(&mut self, name: u32) -> &mut NameStats {
        self.stats_mut(name)
    }
}

/// Adds or takes out a file's contribution to its names' counts.
fn contribute(stats: &mut dyn StatsMut, package: Option<u32>, read: &Read, add: bool) {
    let step = |n: &mut u32| {
        if add { *n += 1 } else { *n -= 1 }
    };
    for def in &read.defs {
        let s = stats.stats_of(def.name);
        step(&mut s.definitions);
        if def.flags & DECLARES != 0 {
            step(&mut s.declarations);
        }
        // A thing is of the package that defines it, not of each that declares it.
        let defines = def.flags & DECLARES == 0;
        if defines {
            bump(&mut s.packages, package, add);
        }
        if def.flags & MEMBER != 0 {
            step(&mut s.members);
            if defines {
                bump(&mut s.member_packages, package, add);
            }
        }
        if def.flags & IN_INTERFACE != 0 {
            step(&mut s.interface_members);
        }
    }
    for (name, reach, _, _, _) in &read.sites {
        let s = stats.stats_of(*name);
        match reach {
            Reach::Any | Reach::Type => step(&mut s.references),
            Reach::Member => step(&mut s.member_references),
        }
    }
}

/// Fills in a file's fan-out and returns its dependencies, given the names' counts.
fn derive<'a>(
    stats: impl Fn(u32) -> &'a NameStats,
    package: Option<u32>,
    read: &mut Read,
) -> Box<[Dependency]> {
    let mut deps: Vec<Dependency> = Vec::new();
    for (name, reach, enclosing, range, line) in &read.sites {
        let s = stats(*name);
        if s.defined(*reach) == 0 {
            continue;
        }
        if let Some(enclosing) = enclosing {
            read.defs[*enclosing as usize].fan_out += 1;
        }
        if let (Some(from), Some(to)) = (package, s.package(*reach))
            && from != to
        {
            match deps.iter_mut().find(|d| d.to == to) {
                Some(d) => d.count += 1,
                None => deps.push(Dependency {
                    to,
                    count: 1,
                    first: *range,
                    first_line: *line,
                }),
            }
        }
    }
    deps.into_boxed_slice()
}

/// One revision's model, or an anchor, being built by one call and waited for by the rest.
struct Shared<T> {
    state: Mutex<(bool, Option<Arc<T>>)>,
    done: Condvar,
}

impl<T> Shared<T> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, None)),
            done: Condvar::new(),
        })
    }

    /// The value: built, being built by another call (waited for while `cx` lasts), or built
    /// here.
    fn get(
        &self,
        cx: &RequestContext,
        build: impl FnOnce() -> Result<Arc<T>, DomainError>,
    ) -> Result<Arc<T>, DomainError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(value) = &state.1 {
                return Ok(value.clone());
            }
            if !state.0 {
                break;
            }
            cx.check()?;
            state = self
                .done
                .wait_timeout(state, RequestContext::POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.0 = true;
        drop(state);
        let built = build();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = false;
        if let Ok(value) = &built {
            state.1 = Some(value.clone());
        }
        self.done.notify_all();
        built
    }
}

/// The anchors of the last bases and the layers of the last revisions asked about.
#[derive(Default)]
pub(crate) struct Models {
    anchors: Mutex<Vec<(AnchorKey, Arc<Shared<Anchor>>)>>,
    layers: Mutex<Vec<(WorkspaceRevision, Arc<Shared<Model>>)>>,
}

/// An anchor's base, and the repository that asked for it (`None` for a request that names
/// none), whose share of the kept anchors it counts against.
type AnchorKey = (Option<RepositoryId>, BaseMapKey);

impl Models {
    fn anchor_slot(&self, key: AnchorKey) -> Arc<Shared<Anchor>> {
        let mut kept = self.anchors.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = kept.iter().position(|(k, _)| *k == key) {
            let entry = kept.remove(at);
            let shared = entry.1.clone();
            kept.push(entry);
            return shared;
        }
        let same = |kept: &Vec<(AnchorKey, _)>| kept.iter().filter(|(k, _)| k.0 == key.0).count();
        while same(&kept) >= KEPT_ANCHORS {
            let oldest = kept.iter().position(|(k, _)| k.0 == key.0).unwrap();
            kept.remove(oldest);
        }
        if kept.len() >= KEPT_ANCHORS_TOTAL {
            kept.remove(0);
        }
        let shared = Shared::new();
        kept.push((key, shared.clone()));
        shared
    }

    fn layer_slot(&self, revision: WorkspaceRevision) -> Arc<Shared<Model>> {
        let mut kept = self.layers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = kept.iter().position(|(r, _)| *r == revision) {
            let entry = kept.remove(at);
            let shared = entry.1.clone();
            kept.push(entry);
            return shared;
        }
        let same = |w: WorkspaceId, kept: &Vec<(WorkspaceRevision, _)>| {
            kept.iter().filter(|(r, _)| r.workspace_id == w).count()
        };
        while same(revision.workspace_id, &kept) >= KEPT_LAYERS {
            let oldest = kept
                .iter()
                .position(|(r, _)| r.workspace_id == revision.workspace_id)
                .unwrap();
            kept.remove(oldest);
        }
        if kept.len() >= KEPT_LAYERS_TOTAL {
            kept.remove(0);
        }
        let shared = Shared::new();
        kept.push((revision, shared.clone()));
        shared
    }
}

impl StoredGraph {
    /// The revision's model: its layer over its base's anchor, kept or built here.
    pub(crate) fn model(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<Arc<Model>, DomainError> {
        let slot = self.models.layer_slot(snapshot.revision());
        slot.get(cx, || {
            let Some(base) = snapshot.base() else {
                return Ok(Arc::new(Model::of_anchor(Arc::new(
                    self.build_anchor(cx, snapshot)?,
                ))));
            };
            let anchor = self
                .models
                .anchor_slot((cx.origin, base.map))
                .get(cx, || self.build_anchor(cx, snapshot).map(Arc::new))?;
            match self.layer(cx, snapshot, &anchor)? {
                Some(model) => Ok(Arc::new(model)),
                None => Ok(Arc::new(Model::of_anchor(Arc::new(
                    self.build_anchor(cx, snapshot)?,
                )))),
            }
        })
    }

    /// The package root of a file of `language`, and its manifest.
    fn package_root(
        &self,
        manifests: &HashMap<(u16, String), WorkspacePath>,
        tables: &Tables,
        language: u16,
        path: &str,
    ) -> Option<(String, Option<WorkspacePath>)> {
        let rules = self
            .architecture
            .get(&tables.languages[language as usize])?;
        let own = directory(path);
        if rules.package_per_directory {
            let manifest = manifests.get(&(language, own.to_owned())).cloned();
            return Some((own.to_owned(), manifest));
        }
        let mut dir = own;
        loop {
            if let Some(manifest) = manifests.get(&(language, dir.to_owned())) {
                return Some((dir.to_owned(), Some(manifest.clone())));
            }
            if dir.is_empty() {
                return None;
            }
            dir = directory(dir);
        }
    }

    fn has_package_rules(&self, tables: &Tables, language: u16) -> bool {
        self.architecture
            .get(&tables.languages[language as usize])
            .is_some_and(|rules| !rules.package_manifests.is_empty() || rules.package_per_directory)
    }

    /// Whether `path` is named as some plugin's package manifest.
    fn is_manifest(&self, path: &WorkspacePath) -> bool {
        let name = file_name(path.as_str());
        self.architecture.values().any(|rules| {
            rules
                .package_manifests
                .iter()
                .any(|pattern| matches_pattern(pattern, name))
        })
    }

    /// Puts a file in its package, adding the package when it is new, and counts it.
    fn place(
        &self,
        packaging: &mut Packaging,
        manifests: &HashMap<(u16, String), WorkspacePath>,
        tables: &Tables,
        (language, path): (u16, &WorkspacePath),
        definitions: u32,
        add: bool,
    ) -> Option<u32> {
        let step = |n: &mut u32, by: u32| {
            if add { *n += by } else { *n -= by }
        };
        if !self.has_package_rules(tables, language) {
            step(packaging.without_rules.entry(language).or_default(), 1);
            return None;
        }
        let Some((root, manifest)) = self.package_root(manifests, tables, language, path.as_str())
        else {
            step(packaging.unpackaged.entry(language).or_default(), 1);
            return None;
        };
        let id = *packaging
            .ids
            .entry((language, root.clone()))
            .or_insert_with(|| {
                packaging.packages.push(Package {
                    language: tables.languages[language as usize].clone(),
                    root,
                    manifest,
                    files: 0,
                    definitions: 0,
                });
                packaging.packages.len() as u32 - 1
            });
        let package = &mut packaging.packages[id as usize];
        step(&mut package.files, 1);
        step(&mut package.definitions, definitions);
        Some(id)
    }

    /// A model of the whole view, read from every stored fact.
    fn build_anchor(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<Anchor, DomainError> {
        let base = snapshot.base().map(|b| b.map);
        let mut differences = BTreeSet::new();
        if base.is_some() {
            let mut after: Option<WorkspacePath> = None;
            loop {
                let page = snapshot
                    .differences(cx, after.as_ref(), PAGE_LIMIT)
                    .map_err(snapshot_error)?;
                let Some(last) = page.last() else { break };
                after = Some(change_path(last).clone());
                differences.extend(page.iter().map(|c| change_path(c).clone()));
            }
        }
        // The view's files, in path order, with the manifests that root packages.
        let mut tables = Tables::default();
        let mut listed: Vec<(FileEntry, u16)> = Vec::new();
        let mut manifests: HashMap<(u16, String), WorkspacePath> = HashMap::new();
        let mut after: Option<WorkspacePath> = None;
        let rules: Vec<(u16, Vec<String>)> = self
            .architecture
            .iter()
            .map(|(language, rules)| {
                (
                    intern(&mut tables.languages, language) as u16,
                    rules.package_manifests.clone(),
                )
            })
            .collect();
        loop {
            cx.check()?;
            let page = snapshot
                .entries(cx, None, after.as_ref(), PAGE_LIMIT)
                .map_err(snapshot_error)?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            for entry in page {
                let name = file_name(entry.path.as_str());
                for (language, patterns) in &rules {
                    if patterns
                        .iter()
                        .any(|pattern| matches_pattern(pattern, name))
                    {
                        manifests
                            .entry((*language, directory(entry.path.as_str()).to_owned()))
                            .or_insert_with(|| entry.path.clone());
                    }
                }
                if let Some(profile) = &entry.extraction {
                    let language = intern(&mut tables.languages, &profile.language) as u16;
                    listed.push((entry, language));
                }
            }
        }
        let keys: Vec<FactKey> = listed
            .iter()
            .map(|(entry, _)| entry.fact_key().unwrap())
            .collect();

        // First read: each file's records and its names' counts.
        let mut names = Names::default();
        let mut stats: Vec<NameStats> = Vec::new();
        let mut packaging = Packaging::default();
        let mut files: Vec<FileModel> = Vec::with_capacity(listed.len());
        let mut own_facts = HashMap::new();
        let mut reads: Vec<Option<Read>> = Vec::new();
        let mut at = 0;
        for chunk in keys.chunks(PAGE_LIMIT as usize) {
            cx.check()?;
            for facts in self.facts.get_all(cx, chunk)? {
                let (entry, language) = &listed[at];
                at += 1;
                let empty = FileFacts::default();
                let read = self.read_file(
                    &mut tables,
                    &mut names,
                    *language,
                    &entry.path,
                    facts.as_deref().unwrap_or(&empty),
                );
                let package = self.place(
                    &mut packaging,
                    &manifests,
                    &tables,
                    (*language, &entry.path),
                    read.defs.len() as u32,
                    true,
                );
                contribute(&mut stats, package, &read, true);
                if differences.contains(&entry.path)
                    && let Some(facts) = &facts
                {
                    own_facts.insert(entry.path.clone(), facts.clone());
                }
                files.push(FileModel {
                    path: entry.path.clone(),
                    content: entry.content,
                    profile: intern(&mut tables.profiles, entry.extraction.as_ref().unwrap())
                        as u16,
                    language: *language,
                    package,
                    defs: Box::new([]),
                    deps: Box::new([]),
                });
                // Sites are dropped after the second pass: kept only for the file being read.
                reads.push(Some(Read {
                    defs: read.defs,
                    sites: Vec::new(),
                }));
            }
        }
        // Second read: each file's fan-out and dependencies, now that every name is counted.
        let mut at = 0;
        for chunk in keys.chunks(PAGE_LIMIT as usize) {
            cx.check()?;
            for facts in self.facts.get_all(cx, chunk)? {
                let index = at;
                at += 1;
                let mut read = reads[index].take().unwrap();
                if let Some(facts) = facts {
                    let language = files[index].language;
                    let sites = self
                        .read_file(
                            &mut tables,
                            &mut names,
                            language,
                            &files[index].path,
                            &facts,
                        )
                        .sites;
                    read.sites = sites;
                }
                stats.resize_with(names.text.len(), NameStats::default);
                let file = &mut files[index];
                file.deps = derive(|name| &stats[name as usize], file.package, &mut read);
                for dep in file.deps.iter() {
                    if let Some(from) = file.package {
                        *packaging.dependencies.entry((from, dep.to)).or_default() += dep.count;
                    }
                }
                file.defs = read.defs.into_boxed_slice();
            }
        }
        Ok(Anchor {
            tables,
            names,
            stats,
            files,
            manifests,
            packaging,
            base,
            differences,
            own_facts,
        })
    }

    /// The revision as `anchor` plus the files in which they differ, or `None` when it is
    /// better built as an anchor of its own.
    fn layer(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        anchor: &Arc<Anchor>,
    ) -> Result<Option<Model>, DomainError> {
        let revision = snapshot.revision();
        if snapshot.base().map(|b| b.map) != anchor.base {
            return Ok(None);
        }
        // The paths in which either revision differs from the base: elsewhere both hold the
        // base's files.
        let mut ours: BTreeMap<WorkspacePath, Option<FileEntry>> = BTreeMap::new();
        let mut after: Option<WorkspacePath> = None;
        loop {
            let page = snapshot
                .differences(cx, after.as_ref(), PAGE_LIMIT)
                .map_err(snapshot_error)?;
            let Some(last) = page.last() else { break };
            after = Some(change_path(last).clone());
            for change in page {
                match change {
                    FileChange::Upsert(entry) => {
                        ours.insert(entry.path.clone(), Some(entry));
                    }
                    FileChange::Remove(path) => {
                        ours.insert(path, None);
                    }
                }
            }
        }
        let mut paths: BTreeSet<&WorkspacePath> = anchor.differences.iter().collect();
        paths.extend(ours.keys());
        let mut model = Model::of_anchor(anchor.clone());
        // (path, the anchor's file, the revision's entry)
        let mut changes: Vec<(WorkspacePath, Option<usize>, Option<FileEntry>)> = Vec::new();
        for path in paths {
            cx.check()?;
            let entry = match ours.get(path) {
                Some(entry) => entry.clone(),
                None => snapshot.entry(cx, path).map_err(snapshot_error)?,
            };
            let old = anchor.find(path);
            if self.is_manifest(path) {
                let had = anchor.manifests.values().any(|m| m == path);
                if had != entry.is_some() {
                    return Ok(None);
                }
            }
            let entry = entry.filter(|e| e.extraction.is_some());
            let same = match (old, &entry) {
                (None, None) => true,
                (Some(at), Some(entry)) => {
                    let file = &anchor.files[at];
                    file.content == entry.content
                        && anchor.tables.profiles[file.profile as usize]
                            == *entry.extraction.as_ref().unwrap()
                }
                _ => false,
            };
            if !same {
                changes.push((path.clone(), old, entry));
            }
        }
        if changes.is_empty() {
            return Ok(Some(model));
        }

        // The old files' facts, to take them out, and the new files', to put them in.
        let mut old_facts: Vec<Option<Arc<FileFacts>>> = vec![None; changes.len()];
        let mut base_keys = Vec::new();
        for (at, (path, old, _)) in changes.iter().enumerate() {
            let Some(old) = old else { continue };
            match anchor.own_facts.get(path) {
                Some(facts) => old_facts[at] = Some(facts.clone()),
                None => {
                    let file = &anchor.files[*old];
                    base_keys.push((
                        at,
                        FactKey {
                            content: file.content,
                            profile: anchor.tables.profiles[file.profile as usize].clone(),
                        },
                    ));
                }
            }
        }
        let keys: Vec<FactKey> = base_keys.iter().map(|(_, k)| k.clone()).collect();
        for ((at, _), facts) in base_keys.iter().zip(self.facts.get_all(cx, &keys)?) {
            match facts {
                Some(facts) => old_facts[*at] = Some(facts),
                // An anchor file whose facts are gone cannot be taken out.
                None => return Ok(None),
            }
        }
        let new_keys: Vec<FactKey> = changes
            .iter()
            .filter_map(|(_, _, entry)| entry.as_ref().and_then(FileEntry::fact_key))
            .collect();
        let mut new_facts = self.facts.get_all(cx, &new_keys)?.into_iter();

        let empty = FileFacts::default();
        let mut tables = model.tables.clone();
        let mut new_reads: Vec<(WorkspacePath, Option<NewRead>)> = Vec::new();
        let mut packaging = model.packaging.clone();
        for ((path, old, entry), old_facts) in changes.into_iter().zip(old_facts) {
            if let Some(old) = old {
                let file = &anchor.files[old];
                let read = self.read_file(
                    &mut tables,
                    &mut model,
                    file.language,
                    &file.path,
                    old_facts.as_deref().unwrap_or(&empty),
                );
                self.place(
                    &mut packaging,
                    &anchor.manifests,
                    &tables,
                    (file.language, &file.path),
                    read.defs.len() as u32,
                    false,
                );
                contribute(&mut model, file.package, &read, false);
                if let Some(from) = file.package {
                    for dep in file.deps.iter() {
                        take(&mut packaging.dependencies, (from, dep.to), dep.count);
                    }
                }
            }
            let new = match entry {
                Some(entry) => {
                    let facts = new_facts.next().flatten();
                    let language = intern(
                        &mut tables.languages,
                        &entry.extraction.as_ref().unwrap().language,
                    ) as u16;
                    let read = self.read_file(
                        &mut tables,
                        &mut model,
                        language,
                        &entry.path,
                        facts.as_deref().unwrap_or(&empty),
                    );
                    let package = self.place(
                        &mut packaging,
                        &anchor.manifests,
                        &tables,
                        (language, &entry.path),
                        read.defs.len() as u32,
                        true,
                    );
                    contribute(&mut model, package, &read, true);
                    Some((entry, language, read, package))
                }
                None => None,
            };
            new_reads.push((path, new));
        }
        model.tables = tables;

        // Names whose being defined, or defined by one package, changed: the anchor's sites
        // of each are corrected.
        let changed: Vec<u32> = model
            .stats
            .iter()
            .filter(|(name, stats)| {
                anchor
                    .stats
                    .get(**name as usize)
                    .unwrap_or(NO_STATS)
                    .decides()
                    != stats.decides()
            })
            .map(|(name, _)| *name)
            .collect();
        let replaced: BTreeSet<&WorkspacePath> = new_reads.iter().map(|(p, _)| p).collect();
        let mut corrected = 0usize;
        let mut fan_out: HashMap<(u32, u32), i64> = HashMap::new();
        // Anchor files a correction moves a site of between packages: their dependencies are
        // derived again, so each keeps its first site as a build from every fact would.
        let mut rederive: BTreeSet<u32> = BTreeSet::new();
        for name in changed {
            let (language, text) = model.name_text(name).clone();
            let language_id = &model.tables.languages[language as usize];
            let before = anchor.stats.get(name as usize).unwrap_or(NO_STATS);
            let now = model.stats(name).clone();
            let mut after = None;
            loop {
                cx.check()?;
                let page = self.symbols.references_to(
                    cx,
                    revision,
                    &text,
                    &[],
                    after.as_ref(),
                    PAGE_LIMIT,
                )?;
                corrected += page.hits.len();
                if corrected > CORRECTION_LIMIT {
                    return Ok(None);
                }
                for hit in &page.hits {
                    let names =
                        hit.language == *language_id || self.any_language.contains(&hit.language);
                    if !names || replaced.contains(&hit.path) {
                        continue;
                    }
                    let Some(at) = anchor.find(&hit.path) else {
                        continue;
                    };
                    if !counted(hit.reference.kind, hit.enclosing.as_ref().map(|d| &d.kind)) {
                        continue;
                    }
                    let reach = hit.reference.reach;
                    let was = before.defined(reach) > 0;
                    let is = now.defined(reach) > 0;
                    if let Some(enclosing) = hit.reference.enclosing
                        && was != is
                    {
                        *fan_out.entry((at as u32, enclosing)).or_default() +=
                            if is { 1 } else { -1 };
                    }
                    let file = &anchor.files[at];
                    let Some(from) = file.package else { continue };
                    let old_to = before.package(reach).filter(|to| *to != from && was);
                    let new_to = now.package(reach).filter(|to| *to != from && is);
                    if old_to != new_to {
                        rederive.insert(at as u32);
                    }
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
        }
        for ((at, index), delta) in fan_out {
            let base = anchor.files[at as usize].defs[index as usize].fan_out as i64;
            model
                .fan_out
                .insert((at, index), (base + delta).max(0) as u32);
        }
        let mut facts_of: Vec<Option<Arc<FileFacts>>> = vec![None; rederive.len()];
        let mut keys = Vec::new();
        for (slot, at) in rederive.iter().enumerate() {
            let file = &anchor.files[*at as usize];
            match anchor.own_facts.get(&file.path) {
                Some(facts) => facts_of[slot] = Some(facts.clone()),
                None => keys.push((
                    slot,
                    FactKey {
                        content: file.content,
                        profile: anchor.tables.profiles[file.profile as usize].clone(),
                    },
                )),
            }
        }
        let wanted: Vec<FactKey> = keys.iter().map(|(_, k)| k.clone()).collect();
        for ((slot, _), facts) in keys.iter().zip(self.facts.get_all(cx, &wanted)?) {
            match facts {
                Some(facts) => facts_of[*slot] = Some(facts),
                None => return Ok(None),
            }
        }
        let mut tables = model.tables.clone();
        for (at, facts) in rederive.into_iter().zip(facts_of) {
            let file = &anchor.files[at as usize];
            let mut read = self.read_file(
                &mut tables,
                &mut model,
                file.language,
                &file.path,
                facts.as_deref().unwrap_or(&FileFacts::default()),
            );
            let list = derive(|name| model.stats(name), file.package, &mut read);
            if let Some(from) = file.package {
                for dep in file.deps.iter() {
                    take(&mut packaging.dependencies, (from, dep.to), dep.count);
                }
                for dep in list.iter() {
                    *packaging.dependencies.entry((from, dep.to)).or_default() += dep.count;
                }
            }
            model.deps.insert(at, list);
        }
        model.tables = tables;

        // The changed files, counted against the revision's names.
        for (path, new) in new_reads {
            let file = new.map(|(entry, language, mut read, package)| {
                let deps = derive(|name| model.stats(name), package, &mut read);
                if let Some(from) = package {
                    for dep in deps.iter() {
                        *packaging.dependencies.entry((from, dep.to)).or_default() += dep.count;
                    }
                }
                FileModel {
                    path: entry.path,
                    content: entry.content,
                    profile: intern(
                        &mut model.tables.profiles,
                        entry.extraction.as_ref().unwrap(),
                    ) as u16,
                    language,
                    package,
                    defs: read.defs.into_boxed_slice(),
                    deps,
                }
            });
            model.replaced.insert(path, file);
        }
        packaging.dependencies.retain(|_, n| *n > 0);
        model.packaging = packaging;
        Ok(Some(model))
    }
}

fn take(map: &mut HashMap<(u32, u32), u32>, key: (u32, u32), by: u32) {
    if let Some(n) = map.get_mut(&key) {
        *n = n.saturating_sub(by);
    }
}

fn change_path(change: &FileChange) -> &WorkspacePath {
    match change {
        FileChange::Upsert(entry) => &entry.path,
        FileChange::Remove(path) => path,
    }
}

// ---------------------------------------------------------------------------------------------
// Answers.

impl StoredGraph {
    pub(crate) fn fan(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        query: &FanQuery,
    ) -> GraphResult<Vec<Ranked>> {
        let model = self.model(cx, snapshot)?;
        let view = View::new(self, cx, snapshot.revision());
        let limit = query.limit.clamp(1, PAGE_LIMIT) as usize;
        let ranked = top(&model, limit, query.order, |counts| {
            model.kind_admitted(counts, &query.kinds)
        });
        let items = ranked_symbols(&view, ranked)?;
        let mut gaps = Gaps::default();
        gaps.push(GapReason::Other, UNSEEN.into());
        answer(self, cx, snapshot, gaps, items)
    }

    pub(crate) fn unreferenced(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        query: &UnreferencedQuery,
    ) -> GraphResult<Page<Symbol>> {
        let revision = snapshot.revision();
        // A cursor names its query, so one of another call is refused rather than read as a
        // position among other symbols.
        let mut words: Vec<&str> = query.kinds.iter().map(|kind| kind.word()).collect();
        words.sort_unstable();
        let mark = format!(
            "{UNREFERENCED_TOKEN}{}.",
            &blake3::hash(
                format!(
                    "{}\0{}",
                    words.join(","),
                    query.under.as_ref().map_or("", |u| u.as_str())
                )
                .as_bytes()
            )
            .to_hex()[..16]
        );
        let start: (usize, usize) = match token_of(&query.page, revision)? {
            None => (0, 0),
            Some(token) => token
                .strip_prefix(mark.as_str())
                .and_then(|rest| rest.split_once('.'))
                .and_then(|(file, def)| Some((file.parse().ok()?, def.parse().ok()?)))
                .ok_or_else(foreign_cursor)?,
        };
        let model = self.model(cx, snapshot)?;
        let view = View::new(self, cx, revision);
        let limit = query.page.limit.clamp(1, PAGE_LIMIT) as usize;
        let under = query.under.as_ref().map(|u| format!("{}/", u.as_str()));
        let (mut entry_points, mut dispatched, mut unseen) = (0u32, 0u32, 0u32);
        let mut items = Vec::new();
        let mut next = None;
        'files: for (at, item) in model.files().enumerate().skip(start.0) {
            let file = item.file;
            if under
                .as_deref()
                .is_some_and(|under| !file.path.as_str().starts_with(under))
            {
                continue;
            }
            let first = if at == start.0 { start.1 } else { 0 };
            for index in first..file.defs.len() {
                let counts = model.counts(item, index);
                if counts.fan_in != 0
                    || counts.declaration
                    || !model.kind_admitted(&counts, &query.kinds)
                {
                    continue;
                }
                let entry = counts.entry != 0;
                entry_points += entry as u32;
                dispatched += (!entry && counts.dispatched) as u32;
                unseen += (!entry && !counts.dispatched && counts.unseen) as u32;
                if entry || counts.dispatched || counts.holder || counts.unseen {
                    continue;
                }
                if items.len() == limit {
                    next = Some(Cursor {
                        revision,
                        token: format!("{mark}{at}.{index}"),
                    });
                    break 'files;
                }
                let Some(loaded) = view.file(&file.path)? else {
                    continue 'files;
                };
                items.push(view.symbol(&file.path, &loaded, index as u32));
            }
        }
        let mut gaps = Gaps::default();
        gaps.push(GapReason::Other, UNSEEN.into());
        let read = if next.is_some() {
            ", in the files this page read"
        } else {
            ""
        };
        if entry_points > 0 || dispatched > 0 {
            gaps.push(
                GapReason::Other,
                format!(
                    "left out, as run without a caller in the workspace: {entry_points} entry \
                     points by their language's conventions and {dispatched} members whose name \
                     an interface declares, reached through it{read}"
                ),
            );
        }
        if unseen > 0 {
            gaps.push(
                GapReason::Other,
                format!(
                    "left out: {unseen} definitions of kinds whose uses by bare name their \
                     language's rules do not capture, such as a variable read where it is in \
                     scope{read}"
                ),
            );
        }
        answer(self, cx, snapshot, gaps, Page { items, next })
    }

    pub(crate) fn architecture(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        query: &ArchitectureQuery,
    ) -> GraphResult<Architecture> {
        let model = self.model(cx, snapshot)?;
        let view = View::new(self, cx, snapshot.revision());
        let all = &model.packaging.packages;
        // A package every file left is no longer one.
        let mut order: Vec<u32> = (0..all.len() as u32)
            .filter(|p| all[*p as usize].files > 0)
            .collect();
        let total = order.len();
        order.sort_by(|a, b| {
            let (pa, pb) = (&all[*a as usize], &all[*b as usize]);
            pb.files
                .cmp(&pa.files)
                .then_with(|| pa.root.cmp(&pb.root))
                .then_with(|| pa.language.cmp(&pb.language))
        });
        order.truncate(query.max_packages as usize);
        let listed: HashMap<u32, u32> = order
            .iter()
            .enumerate()
            .map(|(at, package)| (*package, at as u32))
            .collect();
        let packages: Vec<Package> = order
            .iter()
            .map(|package| all[*package as usize].clone())
            .collect();
        // Every dependency between listed packages, most references first: cycles come from
        // all of them, the answer lists the first `max_dependencies`.
        let mut between: Vec<((u32, u32), u32)> = model
            .packaging
            .dependencies
            .iter()
            .filter_map(|((from, to), references)| {
                Some(((*listed.get(from)?, *listed.get(to)?), *references))
            })
            .collect();
        between.sort_by(|(a, ra), (b, rb)| rb.cmp(ra).then_with(|| a.cmp(b)));
        let mut graph = petgraph::graphmap::DiGraphMap::<u32, ()>::new();
        for at in 0..packages.len() as u32 {
            graph.add_node(at);
        }
        for ((from, to), _) in &between {
            graph.add_edge(*from, *to, ());
        }
        let mut cycles: Vec<Vec<u32>> = petgraph::algo::tarjan_scc(&graph)
            .into_iter()
            .filter(|set| set.len() > 1)
            .map(|mut set| {
                set.sort_unstable();
                set
            })
            .collect();
        cycles.sort();
        let dependencies_total = between.len();
        between.truncate(query.max_dependencies as usize);
        // Each listed dependency's first site, in path order, by the packages' own indexes.
        let wanted: HashMap<(u32, u32), (u32, u32)> = between
            .iter()
            .map(|((from, to), _)| ((order[*from as usize], order[*to as usize]), (*from, *to)))
            .collect();
        let mut examples: HashMap<(u32, u32), SiteLocation> = HashMap::new();
        if !wanted.is_empty() {
            for item in model.files() {
                let Some(from) = item.file.package else {
                    continue;
                };
                if !listed.contains_key(&from) {
                    continue;
                }
                for dep in model.deps_of(item) {
                    if let Some(at) = wanted.get(&(from, dep.to)) {
                        examples.entry(*at).or_insert_with(|| SiteLocation {
                            path: item.file.path.clone(),
                            range: dep.first,
                            line: dep.first_line,
                        });
                    }
                }
                if examples.len() == wanted.len() {
                    break;
                }
            }
        }
        let dependencies: Vec<PackageDependency> = between
            .into_iter()
            .filter_map(|((from, to), references)| {
                Some(PackageDependency {
                    from,
                    to,
                    references,
                    example: examples.get(&(from, to))?.clone(),
                })
            })
            .collect();
        let mut entry_points = Vec::new();
        let mut entry_points_total = 0u32;
        for item in model.files() {
            for (index, def) in item.file.defs.iter().enumerate() {
                if def.entry == 0 {
                    continue;
                }
                entry_points_total += 1;
                if entry_points.len() < query.max_entry_points as usize
                    && let Some(loaded) = view.file(&item.file.path)?
                {
                    entry_points.push(EntryPoint {
                        symbol: view.symbol(&item.file.path, &loaded, index as u32),
                        role: model.tables.roles[def.entry as usize - 1].clone(),
                    });
                }
            }
        }
        let ranked = top(&model, query.max_symbols as usize, FanOrder::Total, |_| {
            true
        });
        let most_connected = ranked_symbols(&view, ranked)?;
        let mut gaps = Gaps::default();
        gaps.push(
            GapReason::Other,
            "a dependency counts the reference sites whose name only the other package \
             defines in their language, so a dependency through shared names is not seen; \
             UNSEEN"
                .replace("UNSEEN", UNSEEN),
        );
        for (language, files) in &model.packaging.without_rules {
            if *files > 0 {
                let language = &model.tables.languages[*language as usize];
                gaps.push(
                    GapReason::Other,
                    format!(
                        "the `{language}` plugin declares no packages or entry points, so its \
                         files are in none"
                    ),
                );
            }
        }
        for (language, files) in &model.packaging.unpackaged {
            if *files > 0 {
                let language = &model.tables.languages[*language as usize];
                gaps.push(
                    GapReason::Other,
                    format!(
                        "{files} `{language}` files are beneath no package manifest, so they \
                         are in no package"
                    ),
                );
            }
        }
        if total > packages.len() {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "{} of {total} packages are listed, most files first; dependencies and \
                     cycles are among those listed",
                    packages.len(),
                ),
            );
        }
        if dependencies_total > dependencies.len() {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "{} of {dependencies_total} dependencies between listed packages are \
                     listed, most references first; cycles are from all of them",
                    dependencies.len()
                ),
            );
        }
        if entry_points_total as usize > entry_points.len() {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "{} of {entry_points_total} entry points are listed",
                    entry_points.len()
                ),
            );
        }
        let value = Architecture {
            packages_total: total as u32,
            packages,
            dependencies,
            dependencies_total: dependencies_total as u32,
            cycles,
            entry_points,
            entry_points_total,
            most_connected,
        };
        answer(self, cx, snapshot, gaps, value)
    }
}

/// A ranked definition: its file, its index and its counts.
struct Pick {
    path: WorkspacePath,
    index: u32,
    fan_in: u32,
    sole_in: u32,
    fan_out: u32,
}

/// The `limit` definitions `keep` admits that rank highest by `order`, highest first, ties in
/// path order.
fn top(model: &Model, limit: usize, order: FanOrder, keep: impl Fn(&Counts) -> bool) -> Vec<Pick> {
    let score = |counts: &Counts| match order {
        FanOrder::In => counts.fan_in as u64,
        FanOrder::Out => counts.fan_out as u64,
        FanOrder::Total => counts.fan_in as u64 + counts.fan_out as u64,
    };
    // A min-heap of the best so far: the lowest score, and among equals the latest position.
    let mut heap: BinaryHeap<(Reverse<u64>, usize, usize)> = BinaryHeap::new();
    let mut seen: Vec<Item<'_>> = Vec::new();
    for (at, item) in model.files().enumerate() {
        seen.push(item);
        for index in 0..item.file.defs.len() {
            let counts = model.counts(item, index);
            let value = score(&counts);
            if value == 0 || counts.declaration || !keep(&counts) {
                continue;
            }
            heap.push((Reverse(value), at, index));
            if heap.len() > limit {
                heap.pop();
            }
        }
    }
    let mut best: Vec<(Reverse<u64>, usize, usize)> = heap.into_vec();
    best.sort();
    best.into_iter()
        .map(|(_, at, index)| {
            let item = seen[at];
            let counts = model.counts(item, index);
            Pick {
                path: item.file.path.clone(),
                index: index as u32,
                fan_in: counts.fan_in,
                sole_in: counts.sole_in,
                fan_out: counts.fan_out,
            }
        })
        .collect()
}

fn ranked_symbols(view: &View<'_>, ranked: Vec<Pick>) -> Result<Vec<Ranked>, DomainError> {
    let mut items = Vec::with_capacity(ranked.len());
    for pick in ranked {
        let Some(loaded) = view.file(&pick.path)? else {
            continue;
        };
        items.push(Ranked {
            symbol: view.symbol(&pick.path, &loaded, pick.index),
            fan_in: pick.fan_in,
            sole_fan_in: pick.sole_in,
            fan_out: pick.fan_out,
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crosscut_contracts::scope::RepositoryId;
    use crosscut_contracts::store::BaseMapKey;

    use super::{KEPT_ANCHORS, Models, matches_pattern};

    #[test]
    fn three_repositories_keep_their_anchors_and_one_evicts_only_its_own_oldest() {
        let models = Models::default();
        let key =
            |repository: u128, base: u8| (Some(RepositoryId(repository)), BaseMapKey([base; 32]));
        let mut first = Vec::new();
        for repository in 1..=3 {
            for base in 0..KEPT_ANCHORS as u8 {
                first.push((
                    key(repository, base),
                    models.anchor_slot(key(repository, base)),
                ));
            }
        }
        // Each is kept: asked again, the same slot.
        for (key, slot) in &first {
            assert!(Arc::ptr_eq(slot, &models.anchor_slot(*key)));
        }
        // A third base in repository 1 evicts repository 1's least recently used base only.
        models.anchor_slot(key(1, 9));
        let kept: Vec<_> = models
            .anchors
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| *k)
            .collect();
        let mut expected: Vec<_> = first
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| *k != key(1, 0))
            .collect();
        expected.push(key(1, 9));
        assert_eq!(kept, expected);
    }

    #[test]
    fn a_pattern_matches_runs_of_characters_at_its_stars() {
        assert!(matches_pattern("toy.manifest", "toy.manifest"));
        assert!(!matches_pattern("toy.manifest", "toy.lock"));
        assert!(matches_pattern("*.toyproj", "Probe.toyproj"));
        assert!(!matches_pattern("*.toyproj", "Probe.toyproj.user"));
        assert!(matches_pattern("Test*", "TestArea"));
        assert!(matches_pattern("*_check.toy", "shapes_check.toy"));
        assert!(matches_pattern("a*b*c", "abxbc"));
        assert!(!matches_pattern("a*b*c", "acb"));
        assert!(!matches_pattern("ab*ba", "aba"));
    }
}
