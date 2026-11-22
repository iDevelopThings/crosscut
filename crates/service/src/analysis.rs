//! Whole-view analyses for [`StoredGraph`]: architecture, fan-in and fan-out, and
//! unreferenced symbols, from one model of a revision built by reading its facts.
//!
//! **The model.** A revision's files are listed in path order, each given a package by its
//! plugin's [`ArchitectureRules`], and their facts read twice in batches: once to count each
//! name's definitions and references per language, once to give every definition its fan-in
//! (the reference sites of its name and language its kind admits), fan-out (the sites directly
//! inside it whose name the view defines) and the package dependencies of each site whose
//! name only one package defines. Names are matched as [`crate::edges`] matches incoming
//! edges, so every count is of candidates. The model is kept for the last few revisions asked
//! about, built once per revision however many calls ask at once; a caller cancelled while it
//! waits leaves the build to the others, and a builder cancelled leaves it to the next.
//!
//! **Cost.** Two reads of every stored fact of the view, then each answer reads the facts of
//! the files it lists. Nothing is written.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};

use crosscut_contracts::analysis::{
    Architecture, ArchitectureQuery, EntryPoint, FanOrder, FanQuery, Package, PackageDependency,
    Ranked, UnreferencedQuery,
};
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{Cursor, GapReason, Page};
use crosscut_contracts::graph::{EdgeKind, FactKey, GraphResult, Reach, Symbol, SymbolKind};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::{SourceLocation, WorkspacePath};
use crosscut_contracts::store::PAGE_LIMIT;

use crate::edges::{Gaps, View, answer};
use crate::graph::{StoredGraph, foreign_cursor, token_of};

/// Revisions whose model is kept.
const KEPT_MODELS: usize = 4;

/// The first word of an unreferenced-symbols cursor.
const UNREFERENCED_TOKEN: &str = "unref.";

/// What every answer built on the model says it cannot see.
const UNSEEN: &str = "references are matched by name within one language, so a use through \
                      reflection, dynamic dispatch, code generation or text, or from another \
                      repository, is not counted";

/// One definition's counts.
#[derive(Clone, Debug)]
struct Counts {
    kind: SymbolKind,
    fan_in: u32,
    sole_in: u32,
    fan_out: u32,
    /// Entry point rule's role, by index in the model's roles.
    entry: Option<u16>,
    /// A member whose name an interface of its language declares, which a call through the
    /// interface reaches unseen.
    dispatched: bool,
    /// A namespace or module, or a definition holding an entry point: it holds what runs
    /// rather than being used.
    holder: bool,
    /// Of a kind whose bare-name uses its language's rules do not capture.
    unseen: bool,
}

struct ModelFile {
    path: WorkspacePath,
    package: Option<u32>,
    definitions: Vec<Counts>,
}

/// A revision's analysis.
pub(crate) struct Model {
    files: Vec<ModelFile>,
    packages: Vec<Package>,
    /// From package, to package: references and one site.
    dependencies: HashMap<(u32, u32), (u32, SourceLocation)>,
    roles: Vec<String>,
    /// Files with facts in no package, by language.
    unpackaged: BTreeMap<LanguageId, u32>,
    /// Languages with indexed files whose plugin declares no package rules.
    without_rules: BTreeSet<LanguageId>,
}

/// Per language and name: definitions and reference sites.
#[derive(Default)]
struct NameStats {
    definitions: u32,
    /// Definitions a member reference can name ([`Reach::Member`]).
    members: u32,
    /// The package of every definition, when there is one; `None` once two differ.
    package: Option<Option<u32>>,
    member_package: Option<Option<u32>>,
    references: u32,
    member_references: u32,
}

/// Whether `name` matches `pattern`, where `*` matches any run of characters.
pub(crate) fn matches_pattern(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if name.len() < first.len() + last.len() || !name.starts_with(first) || !name.ends_with(last) {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// One revision's model: whether a call is building it, and the model once built.
struct Shared {
    state: Mutex<(bool, Option<Arc<Model>>)>,
    done: Condvar,
}

/// The models of the last revisions asked about.
#[derive(Default)]
pub(crate) struct Models {
    kept: Mutex<Vec<(WorkspaceRevision, Arc<Shared>)>>,
}

impl Models {
    fn slot(&self, revision: WorkspaceRevision) -> Arc<Shared> {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = kept.iter().position(|(r, _)| *r == revision) {
            let entry = kept.remove(at);
            let shared = entry.1.clone();
            kept.push(entry);
            return shared;
        }
        if kept.len() >= KEPT_MODELS {
            kept.remove(0);
        }
        let shared = Arc::new(Shared {
            state: Mutex::new((false, None)),
            done: Condvar::new(),
        });
        kept.push((revision, shared.clone()));
        shared
    }
}

impl StoredGraph {
    /// The revision's model: kept, being built by another call (waited for while `cx` lasts),
    /// or built here.
    pub(crate) fn model(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
    ) -> Result<Arc<Model>, DomainError> {
        let shared = self.models.slot(snapshot.revision());
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(model) = &state.1 {
                return Ok(model.clone());
            }
            if !state.0 {
                break;
            }
            cx.check()?;
            state = shared
                .done
                .wait_timeout(state, RequestContext::POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.0 = true;
        drop(state);
        let built = self.build(cx, snapshot).map(Arc::new);
        let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = false;
        if let Ok(model) = &built {
            state.1 = Some(model.clone());
        }
        shared.done.notify_all();
        built
    }

    fn build(&self, cx: &RequestContext, snapshot: &dyn Snapshot) -> Result<Model, DomainError> {
        // The view's files, in path order, with the manifests that root packages.
        let mut listed = Vec::new();
        let mut manifests: HashMap<(LanguageId, String), WorkspacePath> = HashMap::new();
        let mut after: Option<WorkspacePath> = None;
        loop {
            cx.check()?;
            let page = snapshot
                .entries(cx, None, after.as_ref(), PAGE_LIMIT)
                .map_err(crate::semantic::snapshot_error)?;
            let Some(last) = page.last() else { break };
            after = Some(last.path.clone());
            for entry in page {
                let name = file_name(entry.path.as_str());
                for (language, rules) in &self.architecture {
                    if rules
                        .package_manifests
                        .iter()
                        .any(|pattern| matches_pattern(pattern, name))
                    {
                        manifests
                            .entry((language.clone(), directory(entry.path.as_str()).to_owned()))
                            .or_insert_with(|| entry.path.clone());
                    }
                }
                if let Some(key) = entry.fact_key() {
                    listed.push((entry.path, key));
                }
            }
        }
        let mut packages: Vec<Package> = Vec::new();
        let mut package_ids: HashMap<(LanguageId, String), u32> = HashMap::new();
        let mut unpackaged: BTreeMap<LanguageId, u32> = BTreeMap::new();
        let mut without_rules = BTreeSet::new();
        let package_of =
            |language: &LanguageId, path: &str| -> Option<(String, Option<WorkspacePath>)> {
                let rules = self.architecture.get(language)?;
                let own = directory(path);
                if rules.package_per_directory {
                    let manifest = manifests.get(&(language.clone(), own.to_owned())).cloned();
                    return Some((own.to_owned(), manifest));
                }
                let mut dir = own;
                loop {
                    if let Some(manifest) = manifests.get(&(language.clone(), dir.to_owned())) {
                        return Some((dir.to_owned(), Some(manifest.clone())));
                    }
                    if dir.is_empty() {
                        return None;
                    }
                    dir = directory(dir);
                }
            };
        let mut files: Vec<ModelFile> = Vec::with_capacity(listed.len());
        let mut languages: Vec<LanguageId> = Vec::with_capacity(listed.len());
        for (path, key) in &listed {
            let language = &key.profile.language;
            let has_rules = self.architecture.get(language).is_some_and(|rules| {
                !rules.package_manifests.is_empty() || rules.package_per_directory
            });
            let package = if has_rules {
                package_of(language, path.as_str()).map(|(root, manifest)| {
                    *package_ids
                        .entry((language.clone(), root.clone()))
                        .or_insert_with(|| {
                            packages.push(Package {
                                language: language.clone(),
                                root,
                                manifest,
                                files: 0,
                                definitions: 0,
                            });
                            packages.len() as u32 - 1
                        })
                })
            } else {
                without_rules.insert(language.clone());
                None
            };
            match package {
                Some(package) => packages[package as usize].files += 1,
                None if has_rules => *unpackaged.entry(language.clone()).or_default() += 1,
                None => {}
            }
            files.push(ModelFile {
                path: path.clone(),
                package,
                definitions: Vec::new(),
            });
            languages.push(language.clone());
        }
        let keys: Vec<FactKey> = listed.into_iter().map(|(_, key)| key).collect();

        // First read: each name's definitions and references, per language.
        let mut names: HashMap<(LanguageId, String), NameStats> = HashMap::new();
        let mut interface_members: HashSet<(LanguageId, String)> = HashSet::new();
        self.each_facts(cx, &keys, |at, facts| {
            let language = &languages[at];
            let package = files[at].package;
            let containers = facts.containers();
            for (index, definition) in facts.definitions.iter().enumerate() {
                let stats = names
                    .entry((language.clone(), definition.name.clone()))
                    .or_default();
                stats.definitions += 1;
                let same = |seen: &mut Option<Option<u32>>| {
                    *seen = match *seen {
                        None => Some(package),
                        Some(p) if p == package => Some(p),
                        Some(_) => Some(None),
                    };
                };
                same(&mut stats.package);
                if Reach::Member.admits(&definition.kind, &containers[index]) {
                    stats.members += 1;
                    same(&mut stats.member_package);
                }
                if let Some(container) = definition.container
                    && facts.definitions[container as usize].kind == SymbolKind::Interface
                {
                    interface_members.insert((language.clone(), definition.name.clone()));
                }
            }
            for reference in &facts.references {
                if !counted(
                    reference.kind,
                    reference
                        .enclosing
                        .map(|i| &facts.definitions[i as usize].kind),
                ) {
                    continue;
                }
                let stats = names
                    .entry((language.clone(), reference.name.clone()))
                    .or_default();
                match reference.reach {
                    Reach::Any => stats.references += 1,
                    Reach::Member => stats.member_references += 1,
                }
            }
        })?;

        // Second read: each definition's counts and each site's package dependency.
        let mut dependencies: HashMap<(u32, u32), (u32, SourceLocation)> = HashMap::new();
        let mut roles: Vec<String> = Vec::new();
        let rules_of = |language: &LanguageId| self.architecture.get(language);
        let mut counts_of: Vec<Vec<Counts>> = Vec::with_capacity(files.len());
        self.each_facts(cx, &keys, |at, facts| {
            let language = &languages[at];
            let file = &files[at];
            let containers = facts.containers();
            let mut counts: Vec<Counts> = facts
                .definitions
                .iter()
                .enumerate()
                .map(|(index, definition)| {
                    let stats = names.get(&(language.clone(), definition.name.clone()));
                    let member = Reach::Member.admits(&definition.kind, &containers[index]);
                    let (mut fan_in, mut sole_in) = (0, 0);
                    if let Some(stats) = stats {
                        fan_in += stats.references;
                        if stats.definitions == 1 {
                            sole_in += stats.references;
                        }
                        if member {
                            fan_in += stats.member_references;
                            if stats.members == 1 {
                                sole_in += stats.member_references;
                            }
                        }
                    }
                    let entry = rules_of(language).and_then(|rules| {
                        rules.entry_points.iter().find(|rule| {
                            rule.kind
                                .as_ref()
                                .is_none_or(|kind| *kind == definition.kind)
                                && (rule.nested || definition.container.is_none())
                                && matches_pattern(&rule.name, &definition.name)
                                && rule.file.as_ref().is_none_or(|pattern| {
                                    matches_pattern(pattern, file_name(file.path.as_str()))
                                })
                        })
                    });
                    let entry =
                        entry.map(
                            |rule| match roles.iter().position(|role| *role == rule.role) {
                                Some(at) => at as u16,
                                None => {
                                    roles.push(rule.role.clone());
                                    roles.len() as u16 - 1
                                }
                            },
                        );
                    Counts {
                        kind: definition.kind.clone(),
                        fan_in,
                        sole_in,
                        fan_out: 0,
                        entry,
                        dispatched: member
                            && matches!(definition.kind, SymbolKind::Method | SymbolKind::Property)
                            && definition.container.is_none_or(|c| {
                                facts.definitions[c as usize].kind != SymbolKind::Interface
                            })
                            && interface_members
                                .contains(&(language.clone(), definition.name.clone())),
                        holder: matches!(
                            definition.kind,
                            SymbolKind::Namespace | SymbolKind::Module
                        ),
                        unseen: rules_of(language)
                            .is_some_and(|rules| rules.unseen_kinds.contains(&definition.kind)),
                    }
                })
                .collect();
            // What holds an entry point, as `Program` holds `Main`, runs with it.
            for at in 0..counts.len() {
                if counts[at].entry.is_some() {
                    let mut container = facts.definitions[at].container;
                    while let Some(up) = container {
                        counts[up as usize].holder = true;
                        container = facts.definitions[up as usize].container;
                    }
                }
            }
            for reference in &facts.references {
                let enclosing_kind = reference
                    .enclosing
                    .map(|i| &facts.definitions[i as usize].kind);
                if !counted(reference.kind, enclosing_kind) {
                    continue;
                }
                let Some(stats) = names.get(&(language.clone(), reference.name.clone())) else {
                    continue;
                };
                let (defined, package) = match reference.reach {
                    Reach::Any => (stats.definitions, stats.package),
                    Reach::Member => (stats.members, stats.member_package),
                };
                if defined == 0 {
                    continue;
                }
                if let Some(enclosing) = reference.enclosing {
                    counts[enclosing as usize].fan_out += 1;
                }
                if let (Some(from), Some(Some(to))) = (file.package, package)
                    && from != to
                {
                    dependencies
                        .entry((from, to))
                        .or_insert_with(|| {
                            (
                                0,
                                SourceLocation {
                                    path: file.path.clone(),
                                    range: reference.range,
                                },
                            )
                        })
                        .0 += 1;
                }
            }
            counts_of.push(counts);
        })?;
        for (file, counts) in files.iter_mut().zip(counts_of) {
            if let Some(package) = file.package {
                packages[package as usize].definitions += counts.len() as u32;
            }
            file.definitions = counts;
        }
        Ok(Model {
            files,
            packages,
            dependencies,
            roles,
            unpackaged,
            without_rules,
        })
    }

    /// Calls `each` with every key's position and facts, read in batches. A key whose facts
    /// are not stored is passed over: the store's gaps name it.
    fn each_facts(
        &self,
        cx: &RequestContext,
        keys: &[FactKey],
        mut each: impl FnMut(usize, &crosscut_contracts::graph::FileFacts),
    ) -> Result<(), DomainError> {
        let mut at = 0;
        for chunk in keys.chunks(PAGE_LIMIT as usize) {
            cx.check()?;
            for facts in self.facts.get_all(cx, chunk)? {
                if let Some(facts) = facts {
                    each(at, &facts);
                }
                at += 1;
            }
        }
        Ok(())
    }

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
            query.kinds.is_empty() || query.kinds.contains(&counts.kind)
        });
        let items = ranked_symbols(&view, &model, ranked)?;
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
        let start = match token_of(&query.page, revision)? {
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
        let wanted = |counts: &Counts| {
            counts.fan_in == 0
                && counts.entry.is_none()
                && !counts.dispatched
                && !counts.holder
                && !counts.unseen
                && (query.kinds.is_empty() || query.kinds.contains(&counts.kind))
        };
        let (mut entry_points, mut dispatched, mut unseen) = (0u32, 0u32, 0u32);
        let mut items = Vec::new();
        let mut next = None;
        'files: for (at, file) in model.files.iter().enumerate().skip(start.0) {
            if under
                .as_deref()
                .is_some_and(|under| !file.path.as_str().starts_with(under))
            {
                continue;
            }
            let first = if at == start.0 { start.1 } else { 0 };
            for (index, counts) in file.definitions.iter().enumerate().skip(first) {
                if counts.fan_in == 0
                    && (query.kinds.is_empty() || query.kinds.contains(&counts.kind))
                {
                    entry_points += counts.entry.is_some() as u32;
                    dispatched += (counts.entry.is_none() && counts.dispatched) as u32;
                    unseen +=
                        (counts.entry.is_none() && !counts.dispatched && counts.unseen) as u32;
                }
                if !wanted(counts) {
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
        let mut order: Vec<u32> = (0..model.packages.len() as u32).collect();
        order.sort_by(|a, b| {
            let (pa, pb) = (&model.packages[*a as usize], &model.packages[*b as usize]);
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
            .map(|package| model.packages[*package as usize].clone())
            .collect();
        let mut dependencies: Vec<PackageDependency> = model
            .dependencies
            .iter()
            .filter_map(|((from, to), (references, example))| {
                Some(PackageDependency {
                    from: *listed.get(from)?,
                    to: *listed.get(to)?,
                    references: *references,
                    example: example.clone(),
                })
            })
            .collect();
        dependencies.sort_by(|a, b| {
            b.references
                .cmp(&a.references)
                .then_with(|| (a.from, a.to).cmp(&(b.from, b.to)))
        });
        let mut graph = petgraph::graphmap::DiGraphMap::<u32, ()>::new();
        for at in 0..packages.len() as u32 {
            graph.add_node(at);
        }
        for dependency in &dependencies {
            graph.add_edge(dependency.from, dependency.to, ());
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
        let mut entry_points = Vec::new();
        let mut entry_points_total = 0u32;
        for file in &model.files {
            for (index, counts) in file.definitions.iter().enumerate() {
                let Some(role) = counts.entry else { continue };
                entry_points_total += 1;
                if entry_points.len() < query.max_entry_points as usize
                    && let Some(loaded) = view.file(&file.path)?
                {
                    entry_points.push(EntryPoint {
                        symbol: view.symbol(&file.path, &loaded, index as u32),
                        role: model.roles[role as usize].clone(),
                    });
                }
            }
        }
        let ranked = top(&model, query.max_symbols as usize, FanOrder::Total, |_| {
            true
        });
        let most_connected = ranked_symbols(&view, &model, ranked)?;
        let mut gaps = Gaps::default();
        gaps.push(
            GapReason::Other,
            "a dependency counts the reference sites whose name only the other package \
             defines in their language, so a dependency through shared names is not seen; \
             UNSEEN"
                .replace("UNSEEN", UNSEEN),
        );
        for language in &model.without_rules {
            gaps.push(
                GapReason::Other,
                format!("the `{language}` plugin declares no packages or entry points, so its files are in none"),
            );
        }
        for (language, files) in &model.unpackaged {
            gaps.push(
                GapReason::Other,
                format!("{files} `{language}` files are beneath no package manifest, so they are in no package"),
            );
        }
        if model.packages.len() > packages.len() {
            gaps.push(
                GapReason::LimitReached,
                format!(
                    "{} of {} packages are listed, most files first; dependencies and cycles are \
                     among those listed",
                    packages.len(),
                    model.packages.len()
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
            packages_total: model.packages.len() as u32,
            packages,
            dependencies,
            cycles,
            entry_points,
            entry_points_total,
            most_connected,
        };
        answer(self, cx, snapshot, gaps, value)
    }
}

/// Whether a reference counts towards fan-in and fan-out: not containment, nor an explicit
/// implementation, which name where a member belongs rather than use it.
fn counted(kind: EdgeKind, enclosing: Option<&SymbolKind>) -> bool {
    kind != EdgeKind::Contains
        && !(kind == EdgeKind::Implements
            && enclosing.is_some_and(|k| matches!(k, SymbolKind::Method | SymbolKind::Property)))
}

/// The `limit` definitions `keep` admits that rank highest by `order`, highest first, ties in
/// path order: (file, definition) positions.
fn top(
    model: &Model,
    limit: usize,
    order: FanOrder,
    keep: impl Fn(&Counts) -> bool,
) -> Vec<(usize, usize)> {
    let score = |counts: &Counts| match order {
        FanOrder::In => counts.fan_in as u64,
        FanOrder::Out => counts.fan_out as u64,
        FanOrder::Total => counts.fan_in as u64 + counts.fan_out as u64,
    };
    // A min-heap of the best so far: the lowest score, and among equals the latest position.
    let mut heap: BinaryHeap<(Reverse<u64>, usize, usize)> = BinaryHeap::new();
    for (at, file) in model.files.iter().enumerate() {
        for (index, counts) in file.definitions.iter().enumerate() {
            let value = score(counts);
            if value == 0 || !keep(counts) {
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
    best.into_iter().map(|(_, at, index)| (at, index)).collect()
}

fn ranked_symbols(
    view: &View<'_>,
    model: &Model,
    ranked: Vec<(usize, usize)>,
) -> Result<Vec<Ranked>, DomainError> {
    let mut items = Vec::with_capacity(ranked.len());
    for (at, index) in ranked {
        let file = &model.files[at];
        let Some(loaded) = view.file(&file.path)? else {
            continue;
        };
        let counts = &file.definitions[index];
        items.push(Ranked {
            symbol: view.symbol(&file.path, &loaded, index as u32),
            fan_in: counts.fan_in,
            sole_fan_in: counts.sole_in,
            fan_out: counts.fan_out,
        });
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::matches_pattern;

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
