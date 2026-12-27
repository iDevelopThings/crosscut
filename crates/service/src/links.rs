//! A workspace's graph over the checkouts it links
//! ([ADR 0009](../../../docs/decisions/0009-linked-checkouts.md)).
//!
//! [`LinkedSnapshot`] is a workspace's snapshot with one of each checkout it links, and
//! [`LinkedIndex`] the lookups over them all. Both name a linked file by its path from the
//! workspace's root, so what reads them needs no notion of a link: a path is routed to the
//! checkout holding it, and a lookup by name asks the workspace first and then each link.
//! With no links both only pass calls on.
//!
//! [`Links`] is what the registry keeps per workspace: which checkouts it links, resolved
//! once and again when what named them changes.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{CoverageGap, GapReason};
use crosscut_contracts::graph::{EdgeKind, FileFacts, SymbolKind};
use crosscut_contracts::plugin::{BuildLinks, LanguageId};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{
    FileChange, FileEntry, LinkedCheckout, Snapshot, SnapshotBase, SnapshotError,
};
use crosscut_contracts::scope::{CheckoutKind, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::settings::LinkSettings;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    DefinitionHit, GapFile, HitCursor, HitPage, IndexCounts, NameMatch, ReferenceHit, StoreError,
    StoreResult, SymbolIndex, WorkspaceRecord,
};
use crosscut_contracts::workspace::LinkStatus;

use crate::registry::Registry;

/// The link of `links` holding `path`, and the path in it (`None` for its root). The longest
/// prefix, as a package lies beneath the checkout that fetched it.
fn route<'l>(
    links: &'l [LinkedCheckout],
    path: &WorkspacePath,
) -> Option<(usize, &'l LinkedCheckout, Option<WorkspacePath>)> {
    links
        .iter()
        .enumerate()
        .filter_map(|(at, link)| Some((at, link, path.beneath(&link.prefix)?)))
        .max_by_key(|(_, link, _)| link.prefix.len())
}

/// A workspace's snapshot, and those of what it links.
pub(crate) struct LinkedSnapshot {
    pub(crate) own: Arc<dyn Snapshot>,
    pub(crate) links: Vec<LinkedCheckout>,
}

impl LinkedSnapshot {
    /// The snapshot holding `path`, and the path in it.
    fn holding(
        &self,
        path: &WorkspacePath,
    ) -> Result<(&dyn Snapshot, WorkspacePath), SnapshotError> {
        match route(&self.links, path) {
            None => Ok((&*self.own, path.clone())),
            Some((_, link, Some(inner))) => Ok((&*link.snapshot, inner)),
            Some((_, _, None)) => Err(SnapshotError::NotInRevision(path.clone())),
        }
    }
}

/// `error` of a linked file, naming it as the workspace does.
fn renamed(error: SnapshotError, path: &WorkspacePath) -> SnapshotError {
    match error {
        SnapshotError::Superseded(_) => SnapshotError::Superseded(path.clone()),
        SnapshotError::NotInRevision(_) => SnapshotError::NotInRevision(path.clone()),
        other => other,
    }
}

impl Snapshot for LinkedSnapshot {
    fn revision(&self) -> WorkspaceRevision {
        self.own.revision()
    }

    fn root(&self) -> &Path {
        self.own.root()
    }

    fn entry(
        &self,
        cx: &RequestContext,
        path: &WorkspacePath,
    ) -> Result<Option<FileEntry>, SnapshotError> {
        let (snapshot, inner) = self.holding(path)?;
        let entry = snapshot.entry(cx, &inner)?;
        Ok(entry.map(|entry| FileEntry {
            path: path.clone(),
            ..entry
        }))
    }

    /// Of a link only when `under` is in it.
    fn entries(
        &self,
        cx: &RequestContext,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileEntry>, SnapshotError> {
        let Some((_, link, inner)) = under.and_then(|under| route(&self.links, under)) else {
            return self.own.entries(cx, under, after, limit);
        };
        let after = after.and_then(|after| after.beneath(&link.prefix).flatten());
        let entries = link
            .snapshot
            .entries(cx, inner.as_ref(), after.as_ref(), limit)?;
        Ok(entries
            .into_iter()
            .map(|entry| FileEntry {
                path: WorkspacePath::within(&link.prefix, &entry.path),
                ..entry
            })
            .collect())
    }

    fn base(&self) -> Option<SnapshotBase> {
        self.own.base()
    }

    fn differences(
        &self,
        cx: &RequestContext,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> Result<Vec<FileChange>, SnapshotError> {
        self.own.differences(cx, after, limit)
    }

    fn links(&self) -> &[LinkedCheckout] {
        &self.links
    }

    fn read(&self, cx: &RequestContext, path: &WorkspacePath) -> Result<Arc<[u8]>, SnapshotError> {
        let (snapshot, inner) = self.holding(path)?;
        snapshot
            .read(cx, &inner)
            .map_err(|error| renamed(error, path))
    }

    fn read_entry(
        &self,
        cx: &RequestContext,
        entry: &FileEntry,
    ) -> Result<Arc<[u8]>, SnapshotError> {
        let (snapshot, inner) = self.holding(&entry.path)?;
        let own = FileEntry {
            path: inner,
            ..entry.clone()
        };
        snapshot
            .read_entry(cx, &own)
            .map_err(|error| renamed(error, &entry.path))
    }
}

/// Lookups over a workspace and what it links. The revision a call names is the workspace's;
/// each link is read at its own.
#[derive(Clone, Copy)]
pub(crate) struct LinkedIndex<'a> {
    inner: &'a dyn SymbolIndex,
    links: &'a [LinkedCheckout],
}

/// Where a page over several checkouts continues: which one, and the store's own cursor there,
/// empty at its start. `set` names the checkouts and their revisions it was given over, so it
/// is refused over any other.
struct Position {
    layer: usize,
    set: u64,
    inner: Option<HitCursor>,
}

impl Position {
    fn decode(cursor: &HitCursor) -> StoreResult<Self> {
        let foreign = || StoreError::ForeignCursor("it names no checkout".into());
        let (layer, rest) = cursor.0.split_first_chunk::<2>().ok_or_else(foreign)?;
        let (set, inner) = rest.split_first_chunk::<8>().ok_or_else(foreign)?;
        Ok(Self {
            layer: u16::from_le_bytes(*layer) as usize,
            set: u64::from_le_bytes(*set),
            inner: (!inner.is_empty()).then(|| HitCursor(inner.to_vec())),
        })
    }

    fn encode(&self) -> HitCursor {
        let mut bytes = (self.layer as u16).to_le_bytes().to_vec();
        bytes.extend(self.set.to_le_bytes());
        if let Some(inner) = &self.inner {
            bytes.extend(&inner.0);
        }
        HitCursor(bytes)
    }
}

impl<'a> LinkedIndex<'a> {
    pub(crate) fn new(inner: &'a dyn SymbolIndex, links: &'a [LinkedCheckout]) -> Self {
        Self { inner, links }
    }

    /// The workspace's own files alone.
    pub(crate) fn own(&self) -> LinkedIndex<'a> {
        LinkedIndex::new(self.inner, &[])
    }

    /// The link holding `path`.
    pub(crate) fn link_of(&self, path: &WorkspacePath) -> Option<&'a LinkedCheckout> {
        route(self.links, path).map(|(_, link, _)| link)
    }

    /// The workspace and the checkouts it links, without packages, which come last.
    pub(crate) fn near(&self) -> LinkedIndex<'a> {
        let checkouts = self.links.partition_point(|link| !link.package);
        LinkedIndex::new(self.inner, &self.links[..checkouts])
    }

    pub(crate) fn has_packages(&self) -> bool {
        self.links.last().is_some_and(|link| link.package)
    }

    pub(crate) fn has_links(&self) -> bool {
        !self.links.is_empty()
    }

    /// Whether a site in the file at `from` can name a definition in the one at `to`: the
    /// workspace sees everything, a link itself and what it links.
    pub(crate) fn sees(&self, from: &WorkspacePath, to: &WorkspacePath) -> bool {
        if self.links.is_empty() {
            return true;
        }
        let Some((_, link, _)) = route(self.links, from) else {
            return true;
        };
        route(self.links, to).is_some_and(|(at, _, _)| link.sees.contains(&at))
    }

    /// A name for the links and the revision each is read at.
    fn set(&self) -> u64 {
        let mut hasher = blake3::Hasher::new();
        for link in self.links {
            let revision = link.snapshot.revision();
            hasher.update(&revision.workspace_id.0.to_le_bytes());
            hasher.update(&revision.sequence.to_le_bytes());
        }
        let hash = hasher.finalize();
        u64::from_le_bytes(*hash.as_bytes().first_chunk().expect("a hash is 32 bytes"))
    }

    /// One page over the workspace (layer 0) and each link in turn, `read` giving a page of
    /// one checkout at a revision and `name` putting a hit's path under its link.
    fn paged<T>(
        &self,
        revision: WorkspaceRevision,
        after: Option<&HitCursor>,
        limit: u32,
        read: impl Fn(WorkspaceRevision, Option<&HitCursor>, u32) -> StoreResult<HitPage<T>>,
        name: impl Fn(&str, &mut T),
    ) -> StoreResult<HitPage<T>> {
        if self.links.is_empty() {
            return read(revision, after, limit);
        }
        let limit = limit.max(1) as usize;
        let set = self.set();
        let mut from = after.map(Position::decode).transpose()?;
        if from.as_ref().is_some_and(|from| from.set != set) {
            return Err(StoreError::ForeignCursor(
                "the checkouts it was given over are no longer the ones read".into(),
            ));
        }
        let start = from.as_ref().map_or(0, |from| from.layer);
        let mut hits: Vec<T> = Vec::new();
        for layer in start..=self.links.len() {
            let at = match layer.checked_sub(1) {
                None => revision,
                Some(link) => self.links[link].snapshot.revision(),
            };
            let resumed = from.take();
            if hits.len() == limit {
                let next = Position {
                    layer,
                    set,
                    inner: None,
                };
                return Ok(HitPage {
                    hits,
                    next: Some(next.encode()),
                });
            }
            let inner = resumed.and_then(|from| from.inner);
            let page = read(at, inner.as_ref(), (limit - hits.len()) as u32)?;
            hits.extend(page.hits.into_iter().map(|mut hit| {
                if let Some(link) = layer.checked_sub(1) {
                    name(&self.links[link].prefix, &mut hit);
                }
                hit
            }));
            if let Some(next) = page.next {
                let next = Position {
                    layer,
                    set,
                    inner: Some(next),
                };
                return Ok(HitPage {
                    hits,
                    next: Some(next.encode()),
                });
            }
        }
        Ok(HitPage { hits, next: None })
    }
}

fn under_link(prefix: &str, path: &mut WorkspacePath) {
    *path = WorkspacePath::within(prefix, path);
}

impl SymbolIndex for LinkedIndex<'_> {
    fn definitions(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &NameMatch,
        kinds: &[SymbolKind],
        under: Option<&WorkspacePath>,
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<DefinitionHit>> {
        if let Some(under) = under {
            // A directory is in one checkout, whose cursors are its own.
            let Some((_, link, inner)) = route(self.links, under) else {
                return self.inner.definitions(
                    cx,
                    revision,
                    name,
                    kinds,
                    Some(under),
                    after,
                    limit,
                );
            };
            let mut page = self.inner.definitions(
                cx,
                link.snapshot.revision(),
                name,
                kinds,
                inner.as_ref(),
                after,
                limit,
            )?;
            for hit in &mut page.hits {
                under_link(&link.prefix, &mut hit.path);
            }
            return Ok(page);
        }
        self.paged(
            revision,
            after,
            limit,
            |at, after, limit| {
                self.inner
                    .definitions(cx, at, name, kinds, None, after, limit)
            },
            |prefix, hit| under_link(prefix, &mut hit.path),
        )
    }

    fn definitions_named(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        names: &[String],
        limit_each: u32,
    ) -> StoreResult<Vec<Vec<DefinitionHit>>> {
        let mut lists = self
            .inner
            .definitions_named(cx, revision, names, limit_each)?;
        for link in self.links {
            let more =
                self.inner
                    .definitions_named(cx, link.snapshot.revision(), names, limit_each)?;
            for (list, more) in lists.iter_mut().zip(more) {
                let room = (limit_each as usize).saturating_sub(list.len());
                list.extend(more.into_iter().take(room).map(|mut hit| {
                    under_link(&link.prefix, &mut hit.path);
                    hit
                }));
            }
        }
        Ok(lists)
    }

    fn definition_names(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        after: Option<&str>,
        limit: u32,
    ) -> StoreResult<Vec<String>> {
        let mut names = self.inner.definition_names(cx, revision, after, limit)?;
        if self.links.is_empty() {
            return Ok(names);
        }
        for link in self.links {
            names.extend(self.inner.definition_names(
                cx,
                link.snapshot.revision(),
                after,
                limit,
            )?);
        }
        // The store's order: the lower-case fold, then the name.
        let fold = |name: &str| -> String { name.chars().flat_map(char::to_lowercase).collect() };
        names.sort_by_cached_key(|name| (fold(name), name.clone()));
        names.dedup();
        names.truncate(limit.max(1) as usize);
        Ok(names)
    }

    fn references_to(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        name: &str,
        kinds: &[EdgeKind],
        after: Option<&HitCursor>,
        limit: u32,
    ) -> StoreResult<HitPage<ReferenceHit>> {
        self.paged(
            revision,
            after,
            limit,
            |at, after, limit| self.inner.references_to(cx, at, name, kinds, after, limit),
            |prefix, hit| under_link(prefix, &mut hit.path),
        )
    }

    fn file_facts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>> {
        let Some((_, link, inner)) = route(self.links, path) else {
            return self.inner.file_facts(cx, revision, path);
        };
        let Some(inner) = inner else {
            return Ok(None);
        };
        let found = self
            .inner
            .file_facts(cx, link.snapshot.revision(), &inner)?;
        Ok(found.map(|(entry, facts)| {
            let entry = FileEntry {
                path: path.clone(),
                ..entry
            };
            (entry, facts)
        }))
    }

    /// The workspace's alone.
    fn counts(&self, cx: &RequestContext, revision: WorkspaceRevision) -> StoreResult<IndexCounts> {
        self.inner.counts(cx, revision)
    }

    /// The workspace's alone, or a link's when `under` is in it.
    fn gaps(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<GapFile>> {
        let Some((_, link, inner)) = under.and_then(|under| route(self.links, under)) else {
            return self.inner.gaps(cx, revision, under, after, limit);
        };
        let after = after.and_then(|after| after.beneath(&link.prefix).flatten());
        let mut gaps = self.inner.gaps(
            cx,
            link.snapshot.revision(),
            inner.as_ref(),
            after.as_ref(),
            limit,
        )?;
        for gap in &mut gaps {
            under_link(&link.prefix, &mut gap.file.path);
        }
        Ok(gaps)
    }
}

/// What names a workspace's links; equal means they need not be resolved again.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct Named {
    pub(crate) settings: LinkSettings,
    pub(crate) detected: HashMap<LanguageId, BuildLinks>,
}

/// A checkout a workspace links, opened.
pub(crate) struct OpenLink {
    pub(crate) record: WorkspaceRecord,
    pub(crate) prefix: String,
    pub(crate) package: bool,
    pub(crate) sees: Vec<usize>,
}

/// A workspace's links, resolved.
#[derive(Default)]
pub(crate) struct Links {
    /// What named them, by the root of each checkout whose links were followed.
    pub(crate) named: Vec<(PathBuf, Named)>,
    pub(crate) open: Vec<OpenLink>,
    /// Those that could not be opened: declared ones are a gap in every answer.
    pub(crate) unopened: Vec<Unopened>,
    /// Whether passes of the packages were asked for since they were resolved.
    packages_asked: AtomicBool,
}

pub(crate) struct Unopened {
    pub(crate) path: String,
    pub(crate) package: bool,
    pub(crate) declared: bool,
    pub(crate) problem: String,
    /// Where it would be, so it is opened once it is there.
    pub(crate) wanted: Vec<PathBuf>,
}

impl Links {
    pub(crate) fn status(&self) -> Vec<LinkStatus> {
        let open = self.open.iter().map(|link| LinkStatus {
            path: link.prefix.clone(),
            workspace: Some(link.record.id),
            package: link.package,
            problem: None,
        });
        let unopened = self.unopened.iter().map(|link| LinkStatus {
            path: link.path.clone(),
            workspace: None,
            package: link.package,
            problem: Some(link.problem.clone()),
        });
        open.chain(unopened).collect()
    }
}

/// `to` as a path from the directory `from`: relative on one drive, else absolute.
pub(crate) fn prefix_of(from: &Path, to: &Path) -> String {
    let path = pathdiff::diff_paths(to, from).unwrap_or_else(|| to.to_owned());
    path.to_string_lossy().replace('\\', "/")
}

/// Closes each list of what a checkout links over what those link, itself included.
pub(crate) fn close(direct: &[Vec<usize>]) -> Vec<Vec<usize>> {
    (0..direct.len())
        .map(|start| {
            let mut seen = vec![start];
            let mut next = 0;
            while let Some(&at) = seen.get(next) {
                next += 1;
                for &link in &direct[at] {
                    if !seen.contains(&link) {
                        seen.push(link);
                    }
                }
            }
            seen
        })
        .collect()
}

/// A workspace's links, resolved by the first call that needs them while others wait. What was
/// resolved is under a lock of its own, so status and a release never wait for a resolve.
#[derive(Default)]
pub(crate) struct LinkState {
    resolving: Mutex<()>,
    links: Mutex<Option<Arc<Links>>>,
}

pub(crate) type LinkSlot = Arc<LinkState>;

/// Which links the pages after one read, and at which revisions: those the first page read.
#[derive(Default)]
pub(crate) struct PagedLinks(VecDeque<(WorkspaceRevision, Vec<PagedLink>)>);

struct PagedLink {
    record: WorkspaceRecord,
    prefix: String,
    package: bool,
    sees: Vec<usize>,
    at: WorkspaceRevision,
}

/// A link's prefix, whether it is a package, and what it sees.
type LinkedParts = (String, bool, Vec<usize>);

/// Most first pages remembered; a cursor older than that is refused, and the call made again.
const PAGED: usize = 64;

/// A workspace's snapshot with what it links, and what is left out.
pub(crate) struct Linked {
    pub(crate) snapshot: Arc<dyn Snapshot>,
    pub(crate) gaps: Vec<CoverageGap>,
    pub(crate) links: Arc<Links>,
}

/// A link a checkout names: where it may be, best first.
struct Asked {
    path: String,
    wanted: Vec<PathBuf>,
    package: bool,
    declared: bool,
}

/// Whether `outer`'s own view holds the checkout `inner`, as a submodule or a nested
/// repository of it.
fn holds(outer: &WorkspaceRecord, inner: &WorkspaceRecord) -> bool {
    outer.nested.iter().any(|nested| {
        let relative = nested.relative_root.as_str().split('/');
        relative.fold(outer.root.clone(), |at, part| at.join(part)) == inner.root
    })
}

impl Registry {
    /// `own` with each checkout `record`'s workspace links that has an index, and what the
    /// rest leave out. `whole` when the answer is of the whole view, so files a link could
    /// not read are said too.
    pub(crate) fn linked(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
        own: Arc<dyn Snapshot>,
        whole: bool,
    ) -> Result<Linked, DomainError> {
        let Some((indexer, _)) = self.structure() else {
            return Ok(Linked {
                snapshot: own,
                gaps: Vec::new(),
                links: Arc::default(),
            });
        };
        let resolved = self.links_of(cx, record)?;
        let links = &*resolved;
        let mut gaps = Vec::new();
        let gap = |reason, detail: String| CoverageGap {
            reason,
            path: None,
            detail,
        };
        for link in links.unopened.iter().filter(|link| link.declared) {
            gaps.push(gap(
                GapReason::NotSearched,
                format!(
                    "the linked checkout `{}` is not read: {}",
                    link.path, link.problem
                ),
            ));
        }
        let mut read: Vec<(usize, LinkedCheckout)> = Vec::new();
        let mut packages_behind = 0usize;
        let mut checkouts_behind = false;
        for (at, link) in links.open.iter().enumerate() {
            let views = &indexer.parts().views;
            if views.latest(cx, link.record.id)?.is_none() {
                if link.package {
                    packages_behind += 1;
                } else {
                    checkouts_behind = true;
                    indexer.request(link.record.clone());
                    gaps.push(gap(
                        GapReason::BackendLoading,
                        format!(
                            "the linked checkout `{}` is being indexed for the first time, so \
                             nothing in it is known yet",
                            link.prefix
                        ),
                    ));
                }
                continue;
            }
            let snapshot = if link.package {
                indexer.snapshot(cx, link.record.clone(), None)?
            } else {
                let current = indexer.current(cx, link.record.clone())?;
                gaps.extend(current.gaps.into_iter().map(|own| CoverageGap {
                    detail: format!("in the linked checkout `{}`: {}", link.prefix, own.detail),
                    ..own
                }));
                current.snapshot
            };
            if whole && !link.package {
                let counts = indexer.parts().symbols.counts(cx, snapshot.revision())?;
                let missing = counts.with_parse_errors;
                if missing > 0 {
                    gaps.push(gap(
                        GapReason::ParseError,
                        format!(
                            "the parser could not read part of {missing} files of the linked \
                             checkout `{}`, so definitions there may be missing",
                            link.prefix
                        ),
                    ));
                }
            }
            let linked = LinkedCheckout {
                prefix: link.prefix.clone(),
                package: link.package,
                snapshot: Arc::new(snapshot),
                sees: Vec::new(),
            };
            read.push((at, linked));
        }
        // Packages wait for the checkouts, which are asked about more.
        if !checkouts_behind && !links.packages_asked.swap(true, Ordering::Relaxed) {
            for link in links.open.iter().filter(|link| link.package) {
                indexer.request(link.record.clone());
            }
        }
        if packages_behind > 0 {
            gaps.push(gap(
                GapReason::BackendLoading,
                format!(
                    "{packages_behind} packages the build uses are being indexed for the first \
                     time, so nothing in them is known yet"
                ),
            ));
        }
        if read.is_empty() {
            return Ok(Linked {
                snapshot: own,
                gaps,
                links: resolved,
            });
        }
        // Packages last, and what a link sees by place among those read.
        read.sort_by_key(|(_, link)| link.package);
        let place: HashMap<usize, usize> = read
            .iter()
            .enumerate()
            .map(|(place, (at, _))| (*at, place))
            .collect();
        let links = read
            .into_iter()
            .map(|(at, link)| LinkedCheckout {
                sees: links.open[at]
                    .sees
                    .iter()
                    .filter_map(|seen| place.get(seen).copied())
                    .collect(),
                ..link
            })
            .collect();
        Ok(Linked {
            snapshot: Arc::new(LinkedSnapshot { own, links }),
            gaps,
            links: resolved,
        })
    }

    /// The links of `record`'s workspace, resolved again when what named them changed.
    fn links_of(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
    ) -> Result<Arc<Links>, DomainError> {
        if !self.attached(record.id) {
            // Nobody would let their watches go.
            return Ok(Arc::new(self.resolve_links(cx, record)?));
        }
        let slot = lock(&self.links).entry(record.id).or_default().clone();
        let resolving = lock(&slot.resolving);
        let held = lock(&slot.links).clone();
        if let Some(links) = held
            && self.unchanged(cx, &links)?
        {
            return Ok(links);
        }
        let links = Arc::new(self.resolve_links(cx, record)?);
        if let Some((indexer, _)) = self.structure() {
            // The new are watched before the old are let go, so one in both never stops, and
            // each before its pass begins (ADR 0006 §3).
            for link in links.open.iter() {
                if !link.package {
                    indexer.watch(cx, &link.record);
                    indexer.request(link.record.clone());
                }
            }
        }
        let old = lock(&slot.links).replace(links.clone());
        drop(resolving);
        if let Some(old) = old {
            self.unwatch_links(&old);
        }
        // Released meanwhile, before there was anything to let go of.
        if !self.attached(record.id)
            && let Some(links) = lock(&slot.links).take()
        {
            self.unwatch_links(&links);
        }
        Ok(links)
    }

    fn unwatch_links(&self, links: &Links) {
        if let Some((indexer, _)) = self.structure() {
            for link in links.open.iter().filter(|link| !link.package) {
                indexer.unwatch(link.record.id);
            }
        }
    }

    /// Forgets what `workspace` links and lets its links' watches go.
    pub(crate) fn release_links(&self, workspace: WorkspaceId) {
        let slot = lock(&self.links).remove(&workspace);
        if let Some(links) = slot.and_then(|slot| lock(&slot.links).take()) {
            self.unwatch_links(&links);
        }
    }

    /// The links as last resolved.
    pub(crate) fn link_status(&self, workspace: WorkspaceId) -> Vec<LinkStatus> {
        let slot = lock(&self.links).get(&workspace).cloned();
        slot.and_then(|slot| lock(&slot.links).as_ref().map(|links| links.status()))
            .unwrap_or_default()
    }

    /// Remembers what `snapshot` links for the pages after the one it was read for, and keeps
    /// each link's revision as the cursor's own is.
    pub(crate) fn keep_links(&self, snapshot: &dyn Snapshot, links: &Links) {
        let Some((indexer, _)) = self.structure() else {
            return;
        };
        let mut set = Vec::new();
        for link in snapshot.links() {
            let at = link.snapshot.revision();
            indexer.keep_cursor(at);
            let of = |open: &&OpenLink| open.record.id == at.workspace_id;
            let Some(open) = links.open.iter().find(of) else {
                return;
            };
            set.push(PagedLink {
                record: open.record.clone(),
                prefix: link.prefix.clone(),
                package: link.package,
                sees: link.sees.clone(),
                at,
            });
        }
        let revision = snapshot.revision();
        let mut paged = lock(&self.paged);
        paged.0.retain(|(at, _)| *at != revision);
        paged.0.push_back((revision, set));
        if paged.0.len() > PAGED {
            paged.0.pop_front();
        }
    }

    /// `own`, a later page's, with the links its first page read, at their revisions then;
    /// `None` when that is no longer known.
    pub(crate) fn linked_again(
        &self,
        cx: &RequestContext,
        own: &Arc<dyn Snapshot>,
    ) -> Result<Option<Arc<dyn Snapshot>>, DomainError> {
        let Some((indexer, _)) = self.structure() else {
            return Ok(None);
        };
        let set: Vec<(WorkspaceRecord, WorkspaceRevision, LinkedParts)> = {
            let paged = lock(&self.paged);
            let of = paged.0.iter().find(|(at, _)| *at == own.revision());
            let Some((_, set)) = of else {
                return Ok(None);
            };
            let parts = |link: &PagedLink| {
                let parts = (link.prefix.clone(), link.package, link.sees.clone());
                (link.record.clone(), link.at, parts)
            };
            set.iter().map(parts).collect()
        };
        let mut links = Vec::new();
        for (record, at, (prefix, package, sees)) in set {
            indexer.keep_cursor(at);
            links.push(LinkedCheckout {
                prefix,
                package,
                snapshot: Arc::new(indexer.snapshot(cx, record, Some(at))?),
                sees,
            });
        }
        Ok(Some(Arc::new(LinkedSnapshot {
            own: own.clone(),
            links,
        })))
    }

    /// Whether resolving `links` again would give the same: nothing that named them changed
    /// and none that was missing is there.
    fn unchanged(&self, cx: &RequestContext, links: &Links) -> Result<bool, DomainError> {
        for (root, named) in &links.named {
            if self.names(cx, root, Some(named))? != *named {
                return Ok(false);
            }
        }
        let mut missing = links.unopened.iter().flat_map(|link| &link.wanted);
        Ok(!missing.any(|wanted| wanted.is_dir()))
    }

    /// What names the links of the checkout at `root`. A settings file that is wrong names
    /// none: the pass that reads it reports why.
    fn names(
        &self,
        cx: &RequestContext,
        root: &Path,
        known: Option<&Named>,
    ) -> Result<Named, DomainError> {
        let Some((indexer, _)) = self.structure() else {
            return Ok(Named::default());
        };
        let settings = match indexer.parts().settings.read(cx, root) {
            Ok(settings) => settings.links,
            Err(error @ (DomainError::Cancelled | DomainError::DeadlineExceeded)) => {
                return Err(error);
            }
            Err(_) => LinkSettings::default(),
        };
        let mut detected = HashMap::new();
        if settings.detect {
            for plugin in &self.plugins {
                let id = plugin.id();
                let found = plugin.links(root, known.and_then(|known| known.detected.get(&id)));
                if found != BuildLinks::default() {
                    detected.insert(id, found);
                }
            }
        }
        Ok(Named { settings, detected })
    }

    /// The root of the main checkout of `record`'s repository, when it is another.
    fn main_root(
        &self,
        cx: &RequestContext,
        record: &WorkspaceRecord,
    ) -> Result<Option<PathBuf>, DomainError> {
        if record.kind != CheckoutKind::LinkedWorktree {
            return Ok(None);
        }
        let repository = self
            .store
            .view(cx, |registry| registry.repository(record.repository))?;
        Ok(repository
            .map(|repository| repository.anchor)
            .filter(|anchor| anchor.file_name().is_some_and(|name| name == ".git"))
            .and_then(|anchor| anchor.parent().map(Path::to_owned)))
    }

    /// Opens what `owner` links and what those link, each once, checkouts before packages.
    fn resolve_links(
        &self,
        cx: &RequestContext,
        owner: &WorkspaceRecord,
    ) -> Result<Links, DomainError> {
        let mut links = Links::default();
        // What each link names itself, by place, and the same for the owner at the end.
        let mut direct: Vec<Vec<usize>> = Vec::new();
        let mut next: VecDeque<(Option<usize>, WorkspaceRecord)> =
            VecDeque::from([(None, owner.clone())]);
        while let Some((from, record)) = next.pop_front() {
            let main = self.main_root(cx, &record)?;
            let mut named = self.names(cx, &record.root, None)?;
            links.named.push((record.root.clone(), named.clone()));
            if named.settings.detect
                && named.detected.is_empty()
                && let Some(main) = &main
            {
                // A worktree nobody has built is built from what its repository's is.
                let built = self.names(cx, main, None)?;
                links.named.push((main.clone(), built.clone()));
                named.detected = built.detected;
            }
            let declared = named.settings.checkouts.iter().map(|path| Asked {
                path: path.replace('\\', "/"),
                wanted: std::iter::once(&record.root)
                    .chain(&main)
                    .map(|root| root.join(path))
                    .collect(),
                package: false,
                declared: true,
            });
            let detected = named.detected.values().flat_map(|found| &found.links);
            let detected = detected.map(|link| Asked {
                path: prefix_of(&owner.root, &link.root),
                wanted: vec![link.root.clone()],
                package: link.package,
                declared: false,
            });
            let mut asked: Vec<Asked> = declared.chain(detected).collect();
            asked.sort_by_key(|asked| (asked.package, !asked.declared));
            for asked in asked {
                cx.check()?;
                let found = match self.open_link(cx, &asked)? {
                    Ok(found) => found,
                    Err((problem, missing)) => {
                        if !links.unopened.iter().any(|link| link.path == asked.path) {
                            links.unopened.push(Unopened {
                                path: asked.path,
                                package: asked.package,
                                declared: asked.declared,
                                problem,
                                wanted: if missing { asked.wanted } else { Vec::new() },
                            });
                        }
                        continue;
                    }
                };
                let inside = |outer: &WorkspaceRecord| outer.id == found.id || holds(outer, &found);
                if inside(owner) {
                    continue;
                }
                let place = links
                    .open
                    .iter()
                    .position(|link| link.record.id == found.id);
                let place = match place {
                    Some(place) => place,
                    None if links.open.iter().any(|link| inside(&link.record)) => continue,
                    None => {
                        links.open.push(OpenLink {
                            prefix: prefix_of(&owner.root, &found.root),
                            record: found.clone(),
                            package: asked.package,
                            sees: Vec::new(),
                        });
                        direct.push(Vec::new());
                        // What a package is built from is what its project's build says.
                        if !asked.package {
                            next.push_back((Some(links.open.len() - 1), found));
                        }
                        links.open.len() - 1
                    }
                };
                if let Some(from) = from {
                    direct[from].push(place);
                }
            }
        }
        for (link, sees) in links.open.iter_mut().zip(close(&direct)) {
            link.sees = sees;
        }
        Ok(links)
    }

    /// The registered checkout `asked` names, or why there is none and whether that is because
    /// nothing is there.
    fn open_link(
        &self,
        cx: &RequestContext,
        asked: &Asked,
    ) -> Result<Result<WorkspaceRecord, (String, bool)>, DomainError> {
        let Some(at) = asked.wanted.iter().find(|path| path.is_dir()) else {
            return Ok(Err(("no such directory".into(), true)));
        };
        // A package a build unpacked, not cloned, is no checkout: what encloses it ignores it.
        let alone = asked.package && !at.join(".git").exists();
        let record = match self.registered(cx, at, alone) {
            Ok((record, _)) => record,
            Err(error @ (DomainError::Cancelled | DomainError::DeadlineExceeded)) => {
                return Err(error);
            }
            Err(error) => return Ok(Err((error.to_string(), false))),
        };
        Ok(Ok(record))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
