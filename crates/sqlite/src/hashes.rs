//! The hash caches: what a Git blob's working bytes hash to under one set of conversion
//! settings (`blobs`), and what each untracked or modified file of a workspace looked like
//! when it was last hashed (`stats`).
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `blob_contents`, `record_blobs` | `UNIQUE (blob, conversion)`, one probe or upsert per key |
//! | `collect_blobs` | primary-key range for the page; `entries_by_content` prefix (content) for each row's reference probe |
//! | `stats`, `record_stats` | `stats` primary key (workspace, path), one probe, upsert or delete per path |
//! | `forget_workspace` | `workspaces` primary key for the live check; `stats` primary-key range for the page, its delete and the probe for what is left |

use std::sync::LazyLock;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{Timestamp, WorkspaceId};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, BlobKey, HashCacheStore, KnownContent, PAGE_LIMIT, StatRecord, StoreError,
    StoreResult, Sweep, SweepCursor,
};

use crate::codec::{Bits64, Hash32, Id, Millis, RelativePath};
use crate::db::check_batch;
use crate::rows::{self, Columns, Record, Shape, execute, query_one, query_value, select, upsert};
use crate::{SqliteStore, sweep};

/// A blob record, as written.
struct BlobRow {
    blob: Vec<u8>,
    conversion: Hash32,
    content: Hash32,
    size: Bits64,
    recorded_at: Millis,
}

impl Shape for BlobRow {
    const TABLE: &'static str = "blobs";
    const COLUMNS: &'static [&'static str] =
        &["blob", "conversion", "content", "size", "recorded_at"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            blob: c.next()?,
            conversion: c.next()?,
            content: c.next()?,
            size: c.next()?,
            recorded_at: c.next()?,
        })
    }
}

impl Record for BlobRow {
    /// The natural key; `id` is assigned on insert and kept by an upsert.
    const KEY: &'static [&'static str] = &["blob", "conversion"];

    type Values<'a> = (&'a [u8], Hash32, Hash32, Bits64, Millis);

    fn values(&self) -> Self::Values<'_> {
        (
            &self.blob,
            self.conversion,
            self.content,
            self.size,
            self.recorded_at,
        )
    }
}

impl Shape for KnownContent {
    const TABLE: &'static str = "blobs";
    const COLUMNS: &'static [&'static str] = &["content", "size"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            content: c.next::<Hash32>()?.into(),
            size: c.next::<Bits64>()?.0,
        })
    }
}

/// A stat record of one workspace, as written.
struct StatRow {
    workspace: Id,
    record: StatRecord,
}

/// The columns of a stat record without its workspace, which the lookup already knows.
impl Shape for StatRecord {
    const TABLE: &'static str = "stats";
    const COLUMNS: &'static [&'static str] =
        &["path", "size", "modified_ticks", "changed_ticks", "content"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: c.next::<RelativePath>()?.0,
            size: c.next::<Bits64>()?.0,
            modified_ticks: c.next::<Bits64>()?.0,
            changed_ticks: c.next::<Bits64>()?.0,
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

    type Values<'a> = (Id, &'a str, Bits64, Bits64, Bits64, Hash32);

    fn values(&self) -> Self::Values<'_> {
        (
            self.workspace,
            self.record.path.as_str(),
            Bits64(self.record.size),
            Bits64(self.record.modified_ticks),
            Bits64(self.record.changed_ticks),
            Hash32::from(self.record.content),
        )
    }
}

static BLOB_LOOKUP: LazyLock<String> =
    LazyLock::new(|| select::<KnownContent>("WHERE blob = ?1 AND conversion = ?2"));
/// An upsert refreshes `recorded_at`, so a blob learned again is not collected as old.
static BLOB_UPSERT: LazyLock<String> = LazyLock::new(upsert::<BlobRow>);
const BLOB_SWEEP_PAGE: &str = "SELECT id FROM blobs WHERE id > ?1 ORDER BY id LIMIT ?2";
/// A blob record is in use while any entry, of any map, profile or retained revision, has
/// its content.
const BLOB_SWEEP_DELETE: &str = "DELETE FROM blobs WHERE id > ?1 AND id <= ?2 \
     AND recorded_at < ?3 \
     AND NOT EXISTS (SELECT 1 FROM entries WHERE entries.content = blobs.content)";
static STAT_LOOKUP: LazyLock<String> =
    LazyLock::new(|| select::<StatRecord>("WHERE workspace = ?1 AND path = ?2"));
static STAT_UPSERT: LazyLock<String> = LazyLock::new(upsert::<StatRow>);
const STAT_DELETE: &str = "DELETE FROM stats WHERE workspace = ?1 AND path = ?2";
/// `Some(true)` for a live workspace, `Some(false)` for a retired one, no row for neither.
const WORKSPACE_LIVE: &str = "SELECT retired_at IS NULL FROM workspaces WHERE id = ?1";
/// Deletes the first `?2` stat rows of a workspace in path order, which `stats` primary key
/// serves without a sort.
const STATS_FORGET: &str = "DELETE FROM stats WHERE workspace = ?1 AND path IN \
     (SELECT path FROM stats WHERE workspace = ?1 ORDER BY path LIMIT ?2)";
const STATS_LEFT: &str = "SELECT 1 FROM stats WHERE workspace = ?1 LIMIT 1";

/// Every statement of this store, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("blob_lookup", BLOB_LOOKUP.clone()),
        ("blob_upsert", BLOB_UPSERT.clone()),
        ("blob_sweep_page", BLOB_SWEEP_PAGE.to_owned()),
        ("blob_sweep_delete", BLOB_SWEEP_DELETE.to_owned()),
        ("stat_lookup", STAT_LOOKUP.clone()),
        ("stat_upsert", STAT_UPSERT.clone()),
        ("stat_delete", STAT_DELETE.to_owned()),
        ("workspace_live", WORKSPACE_LIVE.to_owned()),
        ("stats_forget", STATS_FORGET.to_owned()),
        ("stats_left", STATS_LEFT.to_owned()),
    ]
}

/// A Git object ID is 20 bytes (SHA-1) or 32 (SHA-256). Anything else is refused rather than
/// stored under a key no lookup would make.
fn object_id(key: &BlobKey) -> StoreResult<&[u8]> {
    match key.blob.len() {
        20 | 32 => Ok(&key.blob),
        other => Err(StoreError::Unrepresentable(format!(
            "a Git object ID of {other} bytes"
        ))),
    }
}

/// Refuses a key list longer than [`PAGE_LIMIT`].
fn check_keys(len: usize) -> StoreResult<()> {
    if len > PAGE_LIMIT as usize {
        return Err(StoreError::BatchTooLarge { items: len });
    }
    Ok(())
}

impl HashCacheStore for SqliteStore {
    fn blob_contents(
        &self,
        cx: &RequestContext,
        keys: &[BlobKey],
    ) -> StoreResult<Vec<Option<KnownContent>>> {
        check_keys(keys.len())?;
        for key in keys {
            object_id(key)?;
        }
        self.db.read(cx, |conn| {
            keys.iter()
                .map(|key| query_one(conn, &BLOB_LOOKUP, (&key.blob, Hash32(key.conversion))))
                .collect()
        })
    }

    fn record_blobs(
        &self,
        cx: &RequestContext,
        known: Vec<(BlobKey, KnownContent)>,
    ) -> StoreResult<()> {
        check_batch(known.len())?;
        let recorded_at = Millis(self.now());
        let rows = known
            .into_iter()
            .map(|(key, content)| {
                object_id(&key)?;
                Ok(BlobRow {
                    blob: key.blob,
                    conversion: Hash32(key.conversion),
                    content: Hash32::from(content.content),
                    size: Bits64(content.size),
                    recorded_at,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;
        self.db.write(cx, move |tx| {
            for row in &rows {
                rows::write(tx, &BLOB_UPSERT, row)?;
            }
            Ok(())
        })
    }

    fn collect_blobs(
        &self,
        cx: &RequestContext,
        recorded_before: Timestamp,
        after: Option<SweepCursor>,
        limit: u32,
    ) -> StoreResult<Sweep> {
        self.db.write(cx, move |tx| {
            sweep::step(
                tx,
                BLOB_SWEEP_PAGE,
                BLOB_SWEEP_DELETE,
                recorded_before,
                after,
                limit,
            )
        })
    }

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
        let workspace = Id::from(workspace);
        let limit = i64::try_from(
            usize::try_from(limit)
                .unwrap_or(BATCH_LIMIT)
                .min(BATCH_LIMIT),
        )
        .map_err(|_| StoreError::Internal("batch limit".into()))?;
        self.db.write(cx, move |tx| {
            match query_value::<bool>(tx, WORKSPACE_LIVE, [workspace])? {
                None => return Ok(true),
                Some(true) => {
                    return Err(StoreError::Constraint(format!(
                        "workspace {:032x} is live; only a retired workspace is forgotten",
                        workspace.get()
                    )));
                }
                Some(false) => {}
            }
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
        let workspace = Id::from(workspace);
        self.db.write(cx, move |tx| {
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
