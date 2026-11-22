//! The stat cache: what each file of a workspace looked like when it was last hashed
//! (`stats`). Every file's content is learned by hashing its working bytes; none is taken
//! from Git's index.
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `stats`, `record_stats` | `stats` primary key (workspace, path), one probe, upsert or delete per path |
//! | `forget_workspace` | `workspaces` primary key for the live check; `stats` primary-key range for the page, its delete and the probe for what is left |

use std::sync::LazyLock;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, HashCacheStore, PAGE_LIMIT, StatRecord, StoreError, StoreResult,
};

use crate::codec::{Bits64, Hash32, Id, RelativePath};
use crate::db::check_batch;
use crate::rows::{self, Columns, Record, Shape, execute, query_one, query_value, select, upsert};
use crate::{SqliteStore, registry};

/// A stat record of one workspace, as written.
struct StatRow {
    workspace: Id,
    record: StatRecord,
}

/// The columns of a stat record without its workspace, which the lookup already knows.
impl Shape for StatRecord {
    const TABLE: &'static str = "stats";
    const COLUMNS: &'static [&'static str] = &[
        "path",
        "size",
        "modified_ticks",
        "changed_ticks",
        "taken_ticks",
        "content",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: c.next::<RelativePath>()?.0,
            size: c.next::<Bits64>()?.0,
            modified_ticks: c.next::<Bits64>()?.0,
            changed_ticks: c.next::<Bits64>()?.0,
            taken_ticks: c.next::<Bits64>()?.0,
            content: c.next::<Hash32>()?.into(),
        })
    }
}

/// The workspace column, then [`StatRecord`]'s columns in its order.
impl Shape for StatRow {
    const TABLE: &'static str = "stats";
    const COLUMNS: &'static [&'static str] = &[
        "workspace",
        "path",
        "size",
        "modified_ticks",
        "changed_ticks",
        "taken_ticks",
        "content",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            workspace: c.next()?,
            record: StatRecord::decode(c)?,
        })
    }
}

impl Record for StatRow {
    const KEY: &'static [&'static str] = &["workspace", "path"];

    type Values<'a> = (Id, &'a str, Bits64, Bits64, Bits64, Bits64, Hash32);

    fn values(&self) -> Self::Values<'_> {
        (
            self.workspace,
            self.record.path.as_str(),
            Bits64(self.record.size),
            Bits64(self.record.modified_ticks),
            Bits64(self.record.changed_ticks),
            Bits64(self.record.taken_ticks),
            Hash32::from(self.record.content),
        )
    }
}

static STAT_LOOKUP: LazyLock<String> =
    LazyLock::new(|| select::<StatRecord>("WHERE workspace = ?1 AND path = ?2"));
static STAT_UPSERT: LazyLock<String> = LazyLock::new(upsert::<StatRow>);
const STAT_DELETE: &str = "DELETE FROM stats WHERE workspace = ?1 AND path = ?2";
/// Deletes the first `?2` stat rows of a workspace in path order, which `stats` primary key
/// serves without a sort.
const STATS_FORGET: &str = "DELETE FROM stats WHERE workspace = ?1 AND path IN \
     (SELECT path FROM stats WHERE workspace = ?1 ORDER BY path LIMIT ?2)";
const STATS_LEFT: &str = "SELECT 1 FROM stats WHERE workspace = ?1 LIMIT 1";

/// Every statement of this store, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("stat_lookup", STAT_LOOKUP.clone()),
        ("stat_upsert", STAT_UPSERT.clone()),
        ("stat_delete", STAT_DELETE.to_owned()),
        ("stats_forget", STATS_FORGET.to_owned()),
        ("stats_left", STATS_LEFT.to_owned()),
    ]
}

/// Refuses a key list longer than [`PAGE_LIMIT`].
fn check_keys(len: usize) -> StoreResult<()> {
    if len > PAGE_LIMIT as usize {
        return Err(StoreError::BatchTooLarge { items: len });
    }
    Ok(())
}

impl HashCacheStore for SqliteStore {
    fn stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        paths: &[WorkspacePath],
    ) -> StoreResult<Vec<Option<StatRecord>>> {
        check_keys(paths.len())?;
        let workspace = Id::from(workspace);
        self.db.read(cx, |conn| {
            paths
                .iter()
                .map(|path| query_one(conn, &STAT_LOOKUP, (workspace, path.as_str())))
                .collect()
        })
    }

    /// Deletes the workspace's rows in path order, so each call starts at the front of what
    /// is left. A workspace with no record has no rows, since `stats.workspace` refers to
    /// it by foreign key.
    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool> {
        // Clamped to `1..=BATCH_LIMIT`: zero would delete nothing and could only report the
        // end falsely or not at all.
        let limit = i64::try_from(
            usize::try_from(limit)
                .unwrap_or(BATCH_LIMIT)
                .clamp(1, BATCH_LIMIT),
        )
        .map_err(|_| StoreError::Internal("batch limit".into()))?;
        self.db.write(cx, move |tx| {
            if !registry::forgettable(tx, workspace)? {
                return Ok(true);
            }
            let workspace = Id::from(workspace);
            execute(tx, STATS_FORGET, (workspace, limit))?;
            Ok(query_value::<i64>(tx, STATS_LEFT, [workspace])?.is_none())
        })
    }

    /// Upserts first, then removals, so a path in both lists ends up removed.
    fn record_stats(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        upserts: Vec<StatRecord>,
        removals: Vec<WorkspacePath>,
    ) -> StoreResult<()> {
        check_batch(upserts.len().saturating_add(removals.len()))?;
        self.db.write(cx, move |tx| {
            registry::require_live(tx, workspace)?;
            let workspace = Id::from(workspace);
            for record in upserts {
                rows::write(tx, &STAT_UPSERT, &StatRow { workspace, record })?;
            }
            for path in &removals {
                execute(tx, STAT_DELETE, (workspace, path.as_str()))?;
            }
            Ok(())
        })
    }
}
