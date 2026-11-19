//! The registry store: durable repository and workspace identity.
//!
//! [`RegistryRead`] is implemented once, over a borrowed connection, so the same code serves
//! a pooled read snapshot ([`RegistryStore::read`]) and a write transaction in progress
//! ([`RegistryStore::transact`]). [`RegistryTransaction`] is implemented only for the write
//! form, which is only built from a transaction on the writer.
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `repository` | `repositories` primary key |
//! | `repository_by_anchor` | `repositories_by_anchor` (volume serial, file ID); kind and creation ticks filtered in SQL |
//! | `workspace` | `workspaces` primary key |
//! | `workspaces_by_identity` | `workspaces_by_identity` (repository, volume serial, file ID, creation ticks, live first, latest retirement first), so the order needs no sort |
//! | `live_workspaces_at` | `live_workspaces_by_root_key`, partial over live rows |
//! | `repositories` | `repositories` primary key range |
//! | `live_workspaces_in` | `live_workspaces_by_repository` (repository, id), partial over live rows |
//! | `live_workspaces_opened_before` | `live_workspaces_by_opened` (last opened, id), partial over live rows |
//! | nested lists of any page | `workspace_nested` primary key, one statement for the whole page |
//! | `put_repository`, `put_workspace` | primary keys |
//! | `retired_workspaces_before` | `retired_workspaces` (retired at, id), partial over retired rows; the statement `prune_retired` selects with |
//! | `prune_retired` | `retired_workspaces` (retired at, id), partial over retired rows; primary keys to delete; `workspaces_by_identity` and `repositories_by_parent` for the emptiness checks |
//! | [`workspace_liveness`], for the stores keyed by a workspace | `workspaces` primary key |

use std::collections::{BTreeSet, HashMap};
use std::marker::PhantomData;
use std::path::Path;
use std::sync::LazyLock;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryId, RepositoryKind, RootIdentity,
    Timestamp, WorkspaceId,
};
use crosscut_contracts::store::{
    OpenedCursor, PAGE_LIMIT, RegistryJob, RegistryRead, RegistryStore, RegistryTransaction,
    RepositoryRecord, StoreError, StoreResult, WorkspaceRecord, root_key,
};
use rusqlite::{Connection, Transaction};

use crate::SqliteStore;
use crate::codec::{After, Bits64, Code, Id, IdList, Millis, PathText, RelativePath, StoredPath};
use crate::db::{check_batch, page_limit};
use crate::rows::{
    self, Columns, Record, Shape, execute, insert, query_many, query_one, query_value, returning,
    select, upsert,
};

/// The registry tables, the first part of schema version 1. Workspaces keep their nested checkouts in a child table, written with
/// the workspace in the same transaction. Foreign keys are immediate, so a transaction must
/// put a repository before anything that refers to it.
pub(crate) const REGISTRY_TABLES: &str = "
CREATE TABLE repositories (
    id BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    kind TEXT NOT NULL,
    anchor TEXT NOT NULL,
    anchor_volume_serial INTEGER NOT NULL,
    anchor_file_id BLOB NOT NULL CHECK (length(anchor_file_id) = 16),
    anchor_created_ticks INTEGER NOT NULL,
    parent BLOB REFERENCES repositories (id),
    created_at INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX repositories_by_anchor ON repositories (anchor_volume_serial, anchor_file_id);
CREATE INDEX repositories_by_parent ON repositories (parent);

CREATE TABLE workspaces (
    id BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    repository BLOB NOT NULL REFERENCES repositories (id),
    kind TEXT NOT NULL,
    root TEXT NOT NULL,
    root_key TEXT NOT NULL,
    volume_serial INTEGER NOT NULL,
    file_id BLOB NOT NULL CHECK (length(file_id) = 16),
    created_ticks INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    last_opened_at INTEGER NOT NULL,
    retired_at INTEGER
) STRICT, WITHOUT ROWID;
CREATE INDEX workspaces_by_identity ON workspaces (
    repository, volume_serial, file_id, created_ticks, retired_at IS NOT NULL, retired_at DESC
);
CREATE INDEX live_workspaces_by_root_key ON workspaces (root_key) WHERE retired_at IS NULL;
CREATE INDEX live_workspaces_by_repository ON workspaces (repository, id)
    WHERE retired_at IS NULL;
CREATE INDEX live_workspaces_by_opened ON workspaces (last_opened_at, id)
    WHERE retired_at IS NULL;
CREATE INDEX retired_workspaces ON workspaces (retired_at, id) WHERE retired_at IS NOT NULL;

CREATE TABLE workspace_nested (
    workspace BLOB NOT NULL REFERENCES workspaces (id),
    ordinal INTEGER NOT NULL,
    relative_root TEXT NOT NULL,
    kind TEXT NOT NULL,
    PRIMARY KEY (workspace, ordinal),
    UNIQUE (workspace, relative_root)
) STRICT, WITHOUT ROWID;
";

impl Shape for RepositoryRecord {
    const TABLE: &'static str = "repositories";
    const COLUMNS: &'static [&'static str] = &[
        "id",
        "kind",
        "anchor",
        "anchor_volume_serial",
        "anchor_file_id",
        "anchor_created_ticks",
        "parent",
        "created_at",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next::<Id>()?.into(),
            kind: c.next::<Code<RepositoryKind>>()?.0,
            anchor: c.next::<StoredPath>()?.0,
            anchor_identity: RootIdentity {
                volume_serial: c.next::<Bits64>()?.0,
                file_id: c.next::<Id>()?.get(),
                created_ticks: c.next::<Bits64>()?.0,
            },
            parent: c.next::<Option<Id>>()?.map(Into::into),
            created_at: c.next::<Millis>()?.0,
        })
    }
}

impl Record for RepositoryRecord {
    const KEY: &'static [&'static str] = &["id"];

    type Values<'a> = (
        Id,
        Code<RepositoryKind>,
        PathText<'a>,
        Bits64,
        Id,
        Bits64,
        Option<Id>,
        Millis,
    );

    fn values(&self) -> Self::Values<'_> {
        (
            self.id.into(),
            Code(self.kind),
            PathText(&self.anchor),
            Bits64(self.anchor_identity.volume_serial),
            Id::new(self.anchor_identity.file_id),
            Bits64(self.anchor_identity.created_ticks),
            self.parent.map(Id::from),
            Millis(self.created_at),
        )
    }
}

/// The workspace row. Its nested checkouts are [`NestedRow`]s, loaded by [`with_nested`].
impl Shape for WorkspaceRecord {
    const TABLE: &'static str = "workspaces";
    const COLUMNS: &'static [&'static str] = &[
        "id",
        "repository",
        "kind",
        "root",
        "root_key",
        "volume_serial",
        "file_id",
        "created_ticks",
        "created_at",
        "last_opened_at",
        "retired_at",
    ];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        let id = c.next::<Id>()?.into();
        let repository = c.next::<Id>()?.into();
        let kind = c.next::<Code<_>>()?.0;
        let root = c.next::<StoredPath>()?.0;
        c.skip(); // root_key is derived from root.
        Ok(Self {
            id,
            repository,
            kind,
            root,
            identity: RootIdentity {
                volume_serial: c.next::<Bits64>()?.0,
                file_id: c.next::<Id>()?.get(),
                created_ticks: c.next::<Bits64>()?.0,
            },
            nested: Vec::new(),
            created_at: c.next::<Millis>()?.0,
            last_opened_at: c.next::<Millis>()?.0,
            retired_at: c.next::<Option<Millis>>()?.map(|m| m.0),
        })
    }
}

impl Record for WorkspaceRecord {
    const KEY: &'static [&'static str] = &["id"];

    type Values<'a> = (
        Id,
        Id,
        Code<CheckoutKind>,
        PathText<'a>,
        String,
        Bits64,
        Id,
        Bits64,
        Millis,
        Millis,
        Option<Millis>,
    );

    fn values(&self) -> Self::Values<'_> {
        (
            self.id.into(),
            self.repository.into(),
            Code(self.kind),
            PathText(&self.root),
            root_key(&self.root),
            Bits64(self.identity.volume_serial),
            Id::new(self.identity.file_id),
            Bits64(self.identity.created_ticks),
            Millis(self.created_at),
            Millis(self.last_opened_at),
            self.retired_at.map(Millis),
        )
    }
}

/// One nested checkout of a workspace, at its position in the workspace's list.
struct NestedRow {
    workspace: Id,
    ordinal: i64,
    checkout: NestedCheckout,
}

impl Shape for NestedRow {
    const TABLE: &'static str = "workspace_nested";
    const COLUMNS: &'static [&'static str] = &["workspace", "ordinal", "relative_root", "kind"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            workspace: c.next()?,
            ordinal: c.next()?,
            checkout: NestedCheckout {
                relative_root: c.next::<RelativePath>()?.0,
                kind: c.next::<Code<_>>()?.0,
            },
        })
    }
}

impl Record for NestedRow {
    const KEY: &'static [&'static str] = &["workspace", "ordinal"];

    type Values<'a> = (Id, i64, &'a str, Code<NestedKind>);

    fn values(&self) -> Self::Values<'_> {
        (
            self.workspace,
            self.ordinal,
            self.checkout.relative_root.as_str(),
            Code(self.checkout.kind),
        )
    }
}

/// A retired workspace chosen for pruning, and its repository.
struct RetiredRow {
    workspace: Id,
    repository: Id,
}

impl Shape for RetiredRow {
    const TABLE: &'static str = "workspaces";
    const COLUMNS: &'static [&'static str] = &["id", "repository"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            workspace: c.next()?,
            repository: c.next()?,
        })
    }
}

/// What deleting an unused repository returns: its superproject, which may now be unused.
struct ParentRow(Option<Id>);

impl Shape for ParentRow {
    const TABLE: &'static str = "repositories";
    const COLUMNS: &'static [&'static str] = &["parent"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self(c.next()?))
    }
}

static REPOSITORY_BY_ID: LazyLock<String> =
    LazyLock::new(|| select::<RepositoryRecord>("WHERE id = ?1"));
static REPOSITORY_BY_ANCHOR: LazyLock<String> = LazyLock::new(|| {
    select::<RepositoryRecord>(
        "WHERE anchor_volume_serial = ?1 AND anchor_file_id = ?2 \
         AND anchor_created_ticks = ?3 AND kind = ?4 ORDER BY id LIMIT 1",
    )
});
static REPOSITORIES_PAGE: LazyLock<String> =
    LazyLock::new(|| select::<RepositoryRecord>("WHERE id > ?1 ORDER BY id LIMIT ?2"));
static WORKSPACE_BY_ID: LazyLock<String> =
    LazyLock::new(|| select::<WorkspaceRecord>("WHERE id = ?1"));
static WORKSPACES_BY_IDENTITY: LazyLock<String> = LazyLock::new(|| {
    select::<WorkspaceRecord>(&format!(
        "WHERE repository = ?1 AND volume_serial = ?2 AND file_id = ?3 AND created_ticks = ?4 \
         ORDER BY retired_at IS NOT NULL, retired_at DESC, id LIMIT {PAGE_LIMIT}"
    ))
});
static LIVE_WORKSPACES_AT: LazyLock<String> = LazyLock::new(|| {
    select::<WorkspaceRecord>(&format!(
        "WHERE root_key = ?1 AND retired_at IS NULL ORDER BY id LIMIT {PAGE_LIMIT}"
    ))
});
static LIVE_WORKSPACES_IN: LazyLock<String> = LazyLock::new(|| {
    select::<WorkspaceRecord>(
        "WHERE repository = ?1 AND retired_at IS NULL AND id > ?2 ORDER BY id LIMIT ?3",
    )
});
/// The cursor is the row value (`?2`, `?3`); the first page binds (0, empty BLOB), which
/// sorts before every stored pair.
static LIVE_WORKSPACES_OPENED_BEFORE: LazyLock<String> = LazyLock::new(|| {
    select::<WorkspaceRecord>(
        "WHERE retired_at IS NULL AND last_opened_at < ?1 \
         AND (last_opened_at, id) > (?2, ?3) ORDER BY last_opened_at, id LIMIT ?4",
    )
});
static NESTED_OF_PAGE: LazyLock<String> = LazyLock::new(|| {
    select::<NestedRow>("WHERE workspace IN rarray(?1) ORDER BY workspace, ordinal")
});
static UPSERT_REPOSITORY: LazyLock<String> = LazyLock::new(upsert::<RepositoryRecord>);
static UPSERT_WORKSPACE: LazyLock<String> = LazyLock::new(upsert::<WorkspaceRecord>);
static INSERT_NESTED: LazyLock<String> = LazyLock::new(insert::<NestedRow>);
const DELETE_NESTED: &str = "DELETE FROM workspace_nested WHERE workspace = ?1";
static RETIRED_PAGE: LazyLock<String> = LazyLock::new(|| {
    select::<RetiredRow>(
        "WHERE retired_at IS NOT NULL AND retired_at < ?1 ORDER BY retired_at, id LIMIT ?2",
    )
});
const DELETE_WORKSPACE: &str = "DELETE FROM workspaces WHERE id = ?1";
/// `Some(true)` for a live workspace, `Some(false)` for a retired one, no row for neither.
const WORKSPACE_LIVE: &str = "SELECT retired_at IS NULL FROM workspaces WHERE id = ?1";
/// Deletes the repository only if nothing refers to it, returning its parent when it did.
static DELETE_UNUSED_REPOSITORY: LazyLock<String> = LazyLock::new(|| {
    format!(
        "DELETE FROM repositories WHERE id = ?1 \
         AND NOT EXISTS (SELECT 1 FROM workspaces WHERE repository = ?1) \
         AND NOT EXISTS (SELECT 1 FROM repositories AS child WHERE child.parent = ?1) {}",
        returning::<ParentRow>()
    )
});

/// Every statement this store issues, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("repository_by_id", REPOSITORY_BY_ID.clone()),
        ("repository_by_anchor", REPOSITORY_BY_ANCHOR.clone()),
        ("repositories_page", REPOSITORIES_PAGE.clone()),
        ("workspace_by_id", WORKSPACE_BY_ID.clone()),
        ("workspaces_by_identity", WORKSPACES_BY_IDENTITY.clone()),
        ("live_workspaces_at", LIVE_WORKSPACES_AT.clone()),
        ("live_workspaces_in", LIVE_WORKSPACES_IN.clone()),
        (
            "live_workspaces_opened_before",
            LIVE_WORKSPACES_OPENED_BEFORE.clone(),
        ),
        ("nested_of_page", NESTED_OF_PAGE.clone()),
        ("upsert_repository", UPSERT_REPOSITORY.clone()),
        ("upsert_workspace", UPSERT_WORKSPACE.clone()),
        ("insert_nested", INSERT_NESTED.clone()),
        ("delete_nested", DELETE_NESTED.to_owned()),
        ("retired_page", RETIRED_PAGE.clone()),
        ("delete_workspace", DELETE_WORKSPACE.to_owned()),
        ("delete_unused_repository", DELETE_UNUSED_REPOSITORY.clone()),
        ("workspace_live", WORKSPACE_LIVE.to_owned()),
    ]
}

/// Whether a workspace is registered and live, for the stores keyed by a workspace:
/// `Some(true)` live, `Some(false)` retired, `None` unknown. One primary-key probe.
pub(crate) fn workspace_liveness(conn: &Connection, id: WorkspaceId) -> StoreResult<Option<bool>> {
    query_value(conn, WORKSPACE_LIVE, [Id::from(id)])
}

/// The check before adding to what a store keeps for a workspace: refused with
/// [`StoreError::Constraint`] unless the workspace is registered and live, so nothing is
/// added to a workspace maintenance is draining.
pub(crate) fn require_live(conn: &Connection, id: WorkspaceId) -> StoreResult<()> {
    match workspace_liveness(conn, id)? {
        Some(true) => Ok(()),
        None => Err(StoreError::Constraint(format!(
            "workspace {:032x} is not registered",
            id.0
        ))),
        Some(false) => Err(StoreError::Constraint(format!(
            "workspace {:032x} is retired",
            id.0
        ))),
    }
}

/// The check before deleting what a store keeps for a workspace: `true` for a retired
/// workspace, `false` for an unknown one (nothing can be stored for it, since every such
/// row refers to its record), and [`StoreError::Constraint`] for a live one.
pub(crate) fn forgettable(conn: &Connection, id: WorkspaceId) -> StoreResult<bool> {
    match workspace_liveness(conn, id)? {
        None => Ok(false),
        Some(false) => Ok(true),
        Some(true) => Err(StoreError::Constraint(format!(
            "workspace {:032x} is live; only a retired workspace is forgotten",
            id.0
        ))),
    }
}

/// Fills the nested list of every record of a page with one statement for the whole page.
fn with_nested(
    conn: &Connection,
    mut records: Vec<WorkspaceRecord>,
) -> StoreResult<Vec<WorkspaceRecord>> {
    if records.is_empty() {
        return Ok(records);
    }
    let page = IdList::new(records.iter().map(|record| Id::from(record.id)));
    let mut nested: HashMap<u128, Vec<NestedCheckout>> = HashMap::new();
    // Ordered by workspace, then ordinal, so each list is built in its stored order.
    for row in query_many::<NestedRow>(conn, &NESTED_OF_PAGE, [page])? {
        nested
            .entry(row.workspace.get())
            .or_default()
            .push(row.checkout);
    }
    for record in &mut records {
        record.nested = nested.remove(&record.id.0).unwrap_or_default();
    }
    Ok(records)
}

/// The first `limit` workspaces retired before `retired_before`, oldest retirement first,
/// then by ID: the one statement both the listing and the prune select with, so the
/// listing is exactly what the prune deletes.
fn retired_page(
    conn: &Connection,
    retired_before: Timestamp,
    limit: i64,
) -> StoreResult<Vec<RetiredRow>> {
    query_many(conn, &RETIRED_PAGE, (Millis(retired_before), limit))
}

/// Whether a [`Registry`] may write.
pub(crate) enum Reading {}
pub(crate) enum Writing {}

/// The registry over one borrowed connection: a read snapshot, or with [`Writing`] the write
/// transaction in progress.
pub(crate) struct Registry<'c, M> {
    conn: &'c Connection,
    /// Items the transaction has written so far: one per put and one per pruned workspace.
    /// The whole transaction is one batch, bounded by
    /// [`crosscut_contracts::store::BATCH_LIMIT`].
    writes: usize,
    mode: PhantomData<M>,
}

impl<'c> Registry<'c, Reading> {
    pub fn reading(conn: &'c Connection) -> Self {
        Self {
            conn,
            writes: 0,
            mode: PhantomData,
        }
    }
}

impl<'c> Registry<'c, Writing> {
    /// Only a transaction can write, so only a transaction builds the writing form. One is
    /// built per transaction, so its count covers exactly that transaction.
    pub fn writing(tx: &'c Transaction<'_>) -> Self {
        Self {
            conn: tx,
            writes: 0,
            mode: PhantomData,
        }
    }

    /// Counts `items` toward the transaction's batch, refusing it past
    /// [`crosscut_contracts::store::BATCH_LIMIT`]. The caller returns the error, so the job fails and the transaction rolls back.
    fn count(&mut self, items: usize) -> StoreResult<()> {
        self.writes = self.writes.saturating_add(items);
        check_batch(self.writes)
    }
}

impl<M> RegistryRead for Registry<'_, M> {
    fn repository(&self, id: RepositoryId) -> StoreResult<Option<RepositoryRecord>> {
        query_one(self.conn, &REPOSITORY_BY_ID, [Id::from(id)])
    }

    fn repository_by_anchor(
        &self,
        kind: RepositoryKind,
        anchor_identity: &RootIdentity,
    ) -> StoreResult<Option<RepositoryRecord>> {
        let params = (
            Bits64(anchor_identity.volume_serial),
            Id::new(anchor_identity.file_id),
            Bits64(anchor_identity.created_ticks),
            Code(kind),
        );
        query_one(self.conn, &REPOSITORY_BY_ANCHOR, params)
    }

    fn workspace(&self, id: WorkspaceId) -> StoreResult<Option<WorkspaceRecord>> {
        let found = query_one::<WorkspaceRecord>(self.conn, &WORKSPACE_BY_ID, [Id::from(id)])?;
        Ok(with_nested(self.conn, found.into_iter().collect())?.pop())
    }

    fn workspaces_by_identity(
        &self,
        repository: RepositoryId,
        identity: &RootIdentity,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        let params = (
            Id::from(repository),
            Bits64(identity.volume_serial),
            Id::new(identity.file_id),
            Bits64(identity.created_ticks),
        );
        let found = query_many(self.conn, &WORKSPACES_BY_IDENTITY, params)?;
        with_nested(self.conn, found)
    }

    fn live_workspaces_at(&self, root: &Path) -> StoreResult<Vec<WorkspaceRecord>> {
        let found = query_many(self.conn, &LIVE_WORKSPACES_AT, [root_key(root)])?;
        with_nested(self.conn, found)
    }

    fn repositories(
        &self,
        after: Option<RepositoryId>,
        limit: u32,
    ) -> StoreResult<Vec<RepositoryRecord>> {
        let params = (After(after.map(Id::from)), page_limit(limit));
        query_many(self.conn, &REPOSITORIES_PAGE, params)
    }

    fn live_workspaces_in(
        &self,
        repository: RepositoryId,
        after: Option<WorkspaceId>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        let params = (
            Id::from(repository),
            After(after.map(Id::from)),
            page_limit(limit),
        );
        let found = query_many(self.conn, &LIVE_WORKSPACES_IN, params)?;
        with_nested(self.conn, found)
    }

    fn live_workspaces_opened_before(
        &self,
        before: Timestamp,
        after: Option<OpenedCursor>,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceRecord>> {
        let (opened, workspace) = match after {
            Some(cursor) => (cursor.last_opened_at, Some(Id::from(cursor.workspace))),
            None => (Timestamp(0), None),
        };
        let params = (
            Millis(before),
            Millis(opened),
            After(workspace),
            page_limit(limit),
        );
        let found = query_many(self.conn, &LIVE_WORKSPACES_OPENED_BEFORE, params)?;
        with_nested(self.conn, found)
    }

    fn retired_workspaces_before(
        &self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>> {
        let found = retired_page(self.conn, retired_before, page_limit(limit))?;
        Ok(found.into_iter().map(|row| row.workspace.into()).collect())
    }
}

impl RegistryTransaction for Registry<'_, Writing> {
    fn put_repository(&mut self, record: &RepositoryRecord) -> StoreResult<()> {
        self.count(1)?;
        rows::write(self.conn, &UPSERT_REPOSITORY, record)
    }

    /// One item of the transaction's batch. The nested list is written as one row each, so
    /// it is bounded as a batch of its own.
    fn put_workspace(&mut self, record: &WorkspaceRecord) -> StoreResult<()> {
        check_batch(record.nested.len())?;
        self.count(1)?;
        rows::write(self.conn, &UPSERT_WORKSPACE, record)?;
        let workspace = Id::from(record.id);
        execute(self.conn, DELETE_NESTED, [workspace])?;
        for (ordinal, checkout) in (0..).zip(&record.nested) {
            let row = NestedRow {
                workspace,
                ordinal,
                checkout: checkout.clone(),
            };
            rows::write(self.conn, &INSERT_NESTED, &row)?;
        }
        Ok(())
    }

    /// `limit` is the batch: above [`crosscut_contracts::store::BATCH_LIMIT`] it is refused, never clamped, since a
    /// clamped result shorter than `limit` would claim none are left. Each deleted workspace
    /// counts toward the transaction's batch.
    ///
    /// A workspace that still has rows keyed by it in the store tables cannot be deleted:
    /// `stats` refers to `workspaces (id)` by an immediate foreign key without a cascade, and
    /// its overlay map, which the delete cascades to, is still referred to by its revisions
    /// and entries the same way. Either fails the delete with
    /// [`crosscut_contracts::store::StoreError::Constraint`] and the whole transaction, every
    /// workspace of the page included, rolls back. Only an emptied overlay map, kept to hold
    /// the workspace's last sequence, goes with the record. Maintenance drains them first with
    /// [`crosscut_contracts::store::HashCacheStore::forget_workspace`] and
    /// [`crosscut_contracts::store::ViewStore::forget_workspace`].
    fn prune_retired(
        &mut self,
        retired_before: Timestamp,
        limit: u32,
    ) -> StoreResult<Vec<WorkspaceId>> {
        check_batch(usize::try_from(limit).unwrap_or(usize::MAX))?;
        let doomed = retired_page(self.conn, retired_before, i64::from(limit))?;
        self.count(doomed.len())?;
        let mut candidates = BTreeSet::new();
        for row in &doomed {
            execute(self.conn, DELETE_NESTED, [row.workspace])?;
            execute(self.conn, DELETE_WORKSPACE, [row.workspace])?;
            candidates.insert(row.repository.get());
        }
        // A deleted repository may leave its superproject with nothing referring to it. A
        // parent tried before its last child is tried again once the child goes.
        while let Some(repository) = candidates.pop_first() {
            let deleted = query_one::<ParentRow>(
                self.conn,
                &DELETE_UNUSED_REPOSITORY,
                [Id::new(repository)],
            )?;
            if let Some(ParentRow(Some(parent))) = deleted {
                candidates.insert(parent.get());
            }
        }
        Ok(doomed.iter().map(|row| row.workspace.into()).collect())
    }
}

impl RegistryStore for SqliteStore {
    fn read(
        &self,
        cx: &RequestContext,
        job: &mut dyn FnMut(&dyn RegistryRead) -> StoreResult<()>,
    ) -> StoreResult<()> {
        self.db.read(cx, |conn| job(&Registry::reading(conn)))
    }

    fn transact(&self, cx: &RequestContext, job: RegistryJob) -> StoreResult<()> {
        self.db.write(cx, move |tx| job(&mut Registry::writing(tx)))
    }
}
