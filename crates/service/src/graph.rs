//! A [`GraphProvider`] that answers from the stored index: the facts the indexer extracted,
//! looked up through [`SymbolIndex`] for exactly the files of one revision.
//!
//! Symbol search, neighbors and traces are served; neighbors and traces are in
//! [`crate::edges`]. The other operations are refused as [`DomainError::Unavailable`], with
//! the reason, until their milestone adds them.

use std::sync::Arc;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::capability::Operation;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::evidence::{
    Answer, Coverage, CoverageGap, Cursor, GapReason, Page, PageRequest, Provenance, ProviderInfo,
};
use crosscut_contracts::graph::{
    CoverageReport, Edge, GraphProvider, GraphResult, NeighborQuery, Symbol, SymbolHandle,
    SymbolQuery, TraceQuery,
};
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::Snapshot;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    DefinitionHit, GapFile, GapKind, HitCursor, PAGE_LIMIT, SymbolIndex,
};

/// Most files an answer lists as gaps. More are summed up in one gap that says so.
pub const LISTED_GAPS: u32 = 16;

/// Answers from the stored index.
pub struct StoredGraph {
    pub(crate) symbols: Arc<dyn SymbolIndex>,
    provider: ProviderInfo,
}

impl StoredGraph {
    /// `provider` names what extracted the facts, for every answer's provenance.
    pub fn new(symbols: Arc<dyn SymbolIndex>, provider: ProviderInfo) -> Self {
        Self { symbols, provider }
    }

    fn search(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        query: &SymbolQuery,
    ) -> GraphResult<Page<Symbol>> {
        let revision = snapshot.revision();
        let after = token_of(&query.page, revision)?
            .map(hit_cursor)
            .transpose()?;
        let limit = query.page.limit.clamp(1, PAGE_LIMIT);
        let page = self.symbols.definitions(
            cx,
            revision,
            &query.name,
            &query.kinds,
            query.under.as_ref(),
            after.as_ref(),
            limit,
        )?;
        let items = page
            .hits
            .into_iter()
            .map(|hit| symbol_of_hit(revision, hit))
            .collect();
        let next = page.next.map(|next| Cursor {
            revision,
            token: hex::encode(next.0),
        });
        self.answer(
            cx,
            snapshot,
            query.under.as_ref(),
            Vec::new(),
            Page { items, next },
        )
    }

    /// An answer at the snapshot's revision, with this provider's provenance and the store's
    /// coverage beneath `under`, plus the operation's own `extra` gaps.
    pub(crate) fn answer<T>(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        under: Option<&WorkspacePath>,
        extra: Vec<CoverageGap>,
        value: T,
    ) -> GraphResult<T> {
        let mut coverage = self.coverage_of(cx, snapshot, under)?;
        if !extra.is_empty() {
            match &mut coverage {
                Coverage::Complete => coverage = Coverage::Partial(extra),
                Coverage::Partial(gaps) => gaps.extend(extra),
            }
        }
        Ok(Answer {
            revision: snapshot.revision(),
            provenance: Provenance {
                provider: self.provider.clone(),
                project: None,
            },
            coverage,
            value,
        })
    }

    /// The files beneath `under` a lookup may have missed: one page of the store's gap list,
    /// one seek when there are none.
    fn coverage_of(
        &self,
        cx: &RequestContext,
        snapshot: &dyn Snapshot,
        under: Option<&WorkspacePath>,
    ) -> Result<Coverage, DomainError> {
        let found = self
            .symbols
            .gaps(cx, snapshot.revision(), under, None, LISTED_GAPS + 1)?;
        if found.is_empty() {
            return Ok(Coverage::Complete);
        }
        let more = found.len() > LISTED_GAPS as usize;
        let mut gaps: Vec<CoverageGap> = found
            .into_iter()
            .take(LISTED_GAPS as usize)
            .map(gap_of)
            .collect();
        if more {
            gaps.push(CoverageGap {
                reason: GapReason::LimitReached,
                path: None,
                detail: format!(
                    "more than {LISTED_GAPS} files may be missing symbols; workspace.status \
                     counts them"
                ),
            });
        }
        Ok(Coverage::Partial(gaps))
    }
}

/// The token of the page's cursor, checked to name the revision being read.
pub(crate) fn token_of(
    page: &PageRequest,
    revision: WorkspaceRevision,
) -> Result<Option<&str>, DomainError> {
    match &page.after {
        None => Ok(None),
        Some(cursor) if cursor.revision != revision => Err(DomainError::InvalidArgument(
            "the cursor names another revision than the one being read".into(),
        )),
        Some(cursor) => Ok(Some(&cursor.token)),
    }
}

/// A cursor token this provider did not issue.
pub(crate) fn foreign() -> DomainError {
    DomainError::InvalidArgument("the cursor was not issued by this provider".into())
}

/// The store's cursor a token carries.
pub(crate) fn hit_cursor(token: &str) -> Result<HitCursor, DomainError> {
    hex::decode(token).map(HitCursor).map_err(|_| foreign())
}

pub(crate) fn symbol_of_hit(revision: WorkspaceRevision, hit: DefinitionHit) -> Symbol {
    Symbol {
        handle: SymbolHandle {
            revision,
            path: hit.path,
            name_range: hit.definition.name_range,
            qualified_name: SymbolHandle::qualify(&hit.containers, &hit.definition.name),
        },
        name: hit.definition.name,
        containers: hit.containers,
        kind: hit.definition.kind,
        language: hit.language,
        body: hit.definition.body_range,
        name_line: hit.definition.name_line,
        body_lines: hit.definition.body_lines,
    }
}

fn gap_of(gap: GapFile) -> CoverageGap {
    let (reason, detail) = match gap.kind {
        GapKind::ParseErrors => (
            GapReason::ParseError,
            "the parser could not read part of the file, so definitions there may be missing",
        ),
        GapKind::NotIndexed => (
            GapReason::BackendLoading,
            "the file is not indexed yet, or its facts could not be extracted",
        ),
    };
    CoverageGap {
        reason,
        path: Some(gap.file.path),
        detail: detail.to_owned(),
    }
}

fn unavailable<T>(operation: Operation) -> GraphResult<T> {
    Err(DomainError::Unavailable {
        operation,
        reason: "the stored index does not answer this operation yet".into(),
    })
}

impl GraphProvider for StoredGraph {
    fn search_symbols<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: SymbolQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>> {
        Box::pin(async move { self.search(cx, &*snapshot, &query) })
    }

    fn file_outline<'a>(
        &'a self,
        _cx: &'a RequestContext,
        _snapshot: Arc<dyn Snapshot>,
        _path: WorkspacePath,
        _page: PageRequest,
    ) -> BoxFuture<'a, GraphResult<Page<Symbol>>> {
        Box::pin(async { unavailable(Operation::FileOutline) })
    }

    fn neighbors<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: NeighborQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Edge>>> {
        Box::pin(async move { crate::edges::neighbors(self, cx, &*snapshot, &query) })
    }

    fn trace_paths<'a>(
        &'a self,
        cx: &'a RequestContext,
        snapshot: Arc<dyn Snapshot>,
        query: TraceQuery,
    ) -> BoxFuture<'a, GraphResult<Vec<Vec<Edge>>>> {
        Box::pin(async move { crate::edges::trace(self, cx, &*snapshot, &query) })
    }

    fn coverage<'a>(
        &'a self,
        _cx: &'a RequestContext,
        _snapshot: Arc<dyn Snapshot>,
        _under: Option<WorkspacePath>,
        _gaps: PageRequest,
    ) -> BoxFuture<'a, GraphResult<CoverageReport>> {
        Box::pin(async { unavailable(Operation::IndexCoverage) })
    }
}
