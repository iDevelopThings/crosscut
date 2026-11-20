//! A [`GraphProvider`] that answers from the stored index: the facts the indexer extracted,
//! looked up through [`SymbolIndex`] for exactly the files of one revision.
//!
//! Only symbol search is served so far. The other operations are refused as
//! [`DomainError::Unavailable`], with the reason, until their milestone adds them.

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
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{GapFile, GapKind, HitCursor, PAGE_LIMIT, SymbolIndex};

/// Most files an answer lists as gaps. More are summed up in one gap that says so.
pub const LISTED_GAPS: u32 = 16;

/// Answers from the stored index.
pub struct StoredGraph {
    symbols: Arc<dyn SymbolIndex>,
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
        let after = match &query.page.after {
            None => None,
            Some(cursor) if cursor.revision != revision => {
                return Err(DomainError::InvalidArgument(
                    "the cursor names another revision than the one being read".into(),
                ));
            }
            Some(cursor) => Some(HitCursor(hex::decode(&cursor.token).map_err(|_| {
                DomainError::InvalidArgument("the cursor was not issued by this provider".into())
            })?)),
        };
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
            .map(|hit| Symbol {
                handle: SymbolHandle {
                    revision,
                    path: hit.path,
                    name_range: hit.definition.name_range,
                },
                name: hit.definition.name,
                containers: hit.containers,
                kind: hit.definition.kind,
                language: hit.language,
                body: hit.definition.body_range,
                name_line: hit.definition.name_line,
                body_lines: hit.definition.body_lines,
            })
            .collect();
        let next = page.next.map(|next| Cursor {
            revision,
            token: hex::encode(next.0),
        });
        Ok(Answer {
            revision,
            provenance: Provenance {
                provider: self.provider.clone(),
                project: None,
            },
            coverage: self.coverage_of(cx, snapshot, query.under.as_ref())?,
            value: Page { items, next },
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
        _cx: &'a RequestContext,
        _snapshot: Arc<dyn Snapshot>,
        _query: NeighborQuery,
    ) -> BoxFuture<'a, GraphResult<Page<Edge>>> {
        Box::pin(async { unavailable(Operation::GraphNeighbors) })
    }

    fn trace_paths<'a>(
        &'a self,
        _cx: &'a RequestContext,
        _snapshot: Arc<dyn Snapshot>,
        _query: TraceQuery,
    ) -> BoxFuture<'a, GraphResult<Vec<Vec<Edge>>>> {
        Box::pin(async { unavailable(Operation::TracePaths) })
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
