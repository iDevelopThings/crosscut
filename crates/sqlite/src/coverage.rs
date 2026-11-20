//! What a revision's lookups answer for and what they do not: one file's entry and facts,
//! the view's totals, and the files no lookup can find.
//!
//! | Operation | Index |
//! |---|---|
//! | `file_facts` | the view's entry probes; `facts` `UNIQUE (content, profile)` and primary key |
//! | `counts` | `maps` primary key for the base totals; the overlay stream, with one `(map, path, added_seq)` base probe per overlay entry |
//! | `gaps` | `entries_gaps` range merged with the overlay stream |

use std::sync::Arc;

use crosscut_contracts::graph::FileFacts;
use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::FileEntry;
use crosscut_contracts::scope::WorkspaceRevision;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{GapFile, GapKind, IndexCounts, StoreError, StoreResult};

use crate::SqliteStore;
use crate::db::page_limit;
use crate::entries::{
    BaseList, Merged, StreamStatements, View, base_entry, merge, path_range, view,
};
use crate::facts::{fact_body, fact_meta};
use crate::profiles::Loaded;
use crate::schema::state;
use crate::views::base_by_id;

/// What a posted entry contributes to `indexed` and `with_parse_errors`.
fn contribution(entry_state: i64) -> (i64, i64) {
    match entry_state {
        state::POSTED => (1, 0),
        state::POSTED_WITH_ERRORS => (1, 1),
        _ => (0, 0),
    }
}

fn total(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| StoreError::Corrupt(format!("a view total of {value}")))
}

impl SqliteStore {
    pub(crate) fn view_file_facts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<(FileEntry, Option<Arc<FileFacts>>)>> {
        self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            let Some(entry) = view.entry(conn, path.as_str())? else {
                return Ok(None);
            };
            let key = entry.content.zip(entry.profile);
            let Some(file) = entry.file(conn, &mut Loaded::default())? else {
                return Ok(None);
            };
            let facts = match key {
                Some((content, profile)) => match fact_meta(conn, content.into(), profile)? {
                    Some(meta) => fact_body(conn, meta.id)?.map(Arc::new),
                    None => None,
                },
                None => None,
            };
            Ok(Some((file, facts)))
        })
    }

    pub(crate) fn view_counts(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
    ) -> StoreResult<IndexCounts> {
        self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            let (mut indexed, mut with_errors) = match view.base {
                Some(id) => {
                    let base = base_by_id(conn, id)?.ok_or_else(|| {
                        StoreError::Corrupt(format!("base map {id} of a revision is missing"))
                    })?;
                    (
                        i64::try_from(base.indexed).unwrap_or(i64::MAX),
                        i64::try_from(base.with_errors).unwrap_or(i64::MAX),
                    )
                }
                None => (0, 0),
            };
            if view.overlay_len > 0 {
                // The overlay alone is the merge of an empty base with it.
                let alone = View { base: None, ..view };
                let mut statements = StreamStatements::prepare(conn, BaseList::Files)?;
                let (mut none, mut overlay) = statements.open(&alone, &path_range(None, None))?;
                merge(&mut none, &mut overlay, |step| {
                    let (Merged::Base(row) | Merged::Overlay(row)) = step;
                    if let Some(base) = view.base
                        && let Some(replaced) = base_entry(conn, base, row.path.as_str())?
                    {
                        let (i, e) = contribution(replaced.state);
                        indexed -= i;
                        with_errors -= e;
                    }
                    let (i, e) = contribution(row.state);
                    indexed += i;
                    with_errors += e;
                    Ok(true)
                })?;
            }
            Ok(IndexCounts {
                files: view.files,
                indexed: total(indexed)?,
                with_parse_errors: total(with_errors)?,
            })
        })
    }

    pub(crate) fn view_gaps(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<GapFile>> {
        let limit = usize::try_from(page_limit(limit)).unwrap_or(0);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            let mut statements = StreamStatements::prepare(conn, BaseList::Gaps)?;
            let (mut base, mut overlay) = statements.open(&view, &path_range(under, after))?;
            let mut profiles = Loaded::default();
            let mut page = Vec::new();
            // Every overlay entry at the revision is read, gap or not: an indexed overlay
            // file must hide the base gap it replaces.
            merge(&mut base, &mut overlay, |step| {
                let gap = match step {
                    Merged::Base(row) => Some(row),
                    Merged::Overlay(row) => row.is_gap().then_some(row),
                };
                if let Some(row) = gap {
                    let kind = if row.state == state::POSTED_WITH_ERRORS {
                        GapKind::ParseErrors
                    } else {
                        GapKind::NotIndexed
                    };
                    if let Some(file) = row.file(conn, &mut profiles)? {
                        page.push(GapFile { file, kind });
                    }
                }
                Ok(page.len() < limit)
            })?;
            Ok(page)
        })
    }
}
