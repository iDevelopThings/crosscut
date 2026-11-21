//! The view store: base maps built in batches and sealed, revisions published as a base plus
//! a versioned overlay, and the reads of one revision. Posting names is
//! [`postings`](crate::postings); deleting what nothing refers to is
//! [`collect`](crate::collect). The storage model is described in [`schema`](crate::schema).
//!
//! Index behind each operation:
//!
//! | Operation | Index |
//! |---|---|
//! | `base_state`, `extend_base`, `seal_base` | `maps.base_key` unique; `(map, path, added_seq)` unique for each insert |
//! | `publish` | `workspaces` primary key; `maps.workspace` unique; `revisions` primary key, newest first; per change one `(map, path, added_seq)` probe in the base and one in the overlay; a `Replace` reads the overlay map's rows once by `(map, ...)` |
//! | `latest` | `maps.workspace` unique, then `revisions` primary key, newest first |
//! | `entry` | the [`View`] resolution, then `(map, path, added_seq)` in the overlay and the base |
//! | `entries`, `overlay` | the [`View`] resolution, then a [`merge`] of two `(map, path, added_seq)` range seeks |

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::revision::{FileChange, FileEntry, SnapshotBase, TreeId};
use crosscut_contracts::scope::{Timestamp, WorkspaceId, WorkspaceRevision};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapKey, BaseMapState, BaseOrigin, IndexCursor, IndexProgress, IndexTarget,
    Overlay, Publication, PublishedRevision, StoreError, StoreResult, ViewStore,
};
use rusqlite::{Connection, Transaction};

use crate::codec::{Bits64, Hash32, Id, Millis};
use crate::db::{check_batch, page_limit};
use crate::entries::{
    BaseList, EntryRow, Merged, NewEntry, StreamStatements, View, base_entry, merge, newest_at,
    path_range, sequence, view,
};
use crate::profiles::{Interner, Loaded};
use crate::rows::{
    self, Columns, Shape, execute, insert, query_many, query_one, query_value, select,
};
use crate::schema::{CURRENT, state};
use crate::{SqliteStore, collect, postings, registry};

/// A base map's row, as the view store reads it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BaseMap {
    pub id: i64,
    pub state: i64,
    pub files: u64,
    pub indexed: u64,
    pub with_errors: u64,
}

impl Shape for BaseMap {
    const TABLE: &'static str = "maps";
    const COLUMNS: &'static [&'static str] = &["id", "state", "files", "indexed", "with_errors"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            state: c.next()?,
            files: c.next::<Bits64>()?.0,
            indexed: c.next::<Bits64>()?.0,
            with_errors: c.next::<Bits64>()?.0,
        })
    }
}

/// A base's key and origin.
struct OriginRow {
    key: Hash32,
    tree: Option<String>,
    conversion: Hash32,
}

impl Shape for OriginRow {
    const TABLE: &'static str = "maps";
    const COLUMNS: &'static [&'static str] = &["base_key", "tree", "conversion"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            key: c.next()?,
            tree: c.next()?,
            conversion: c.next()?,
        })
    }
}

impl OriginRow {
    fn origin(&self) -> BaseOrigin {
        BaseOrigin {
            tree: self.tree.clone().map(TreeId),
            conversion: self.conversion.0,
        }
    }
}

fn origin_by_id(conn: &Connection, id: i64) -> StoreResult<OriginRow> {
    query_one::<OriginRow>(conn, &ORIGIN_BY_ID, [id])?
        .ok_or_else(|| StoreError::Corrupt(format!("base map {id} has no origin")))
}

/// A workspace's overlay map.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OverlayMap {
    pub id: i64,
    /// The highest sequence ever published to it; see [`schema`](crate::schema).
    pub last_sequence: Option<i64>,
}

impl Shape for OverlayMap {
    const TABLE: &'static str = "maps";
    const COLUMNS: &'static [&'static str] = &["id", "last_sequence"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: c.next()?,
            last_sequence: c.next()?,
        })
    }
}

/// A revision row as `latest` reports it, with its base's key.
struct LatestRow {
    sequence: i64,
    base_key: Option<Hash32>,
    files: u64,
    overlay_len: u32,
}

impl Shape for LatestRow {
    const TABLE: &'static str = "revisions";
    const COLUMNS: &'static [&'static str] = &["sequence", "base_key", "files", "overlay_len"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            sequence: c.next()?,
            base_key: c.next()?,
            files: c.next::<Bits64>()?.0,
            overlay_len: c.next()?,
        })
    }
}

/// A revision as inserted.
struct RevisionRow {
    map: i64,
    sequence: i64,
    base: Option<i64>,
    files: u64,
    overlay_len: u32,
}

impl Shape for RevisionRow {
    const TABLE: &'static str = "revisions";
    const COLUMNS: &'static [&'static str] = &["map", "sequence", "base", "files", "overlay_len"];

    fn decode(c: &mut Columns<'_, '_>) -> rusqlite::Result<Self> {
        Ok(Self {
            map: c.next()?,
            sequence: c.next()?,
            base: c.next()?,
            files: c.next::<Bits64>()?.0,
            overlay_len: c.next()?,
        })
    }
}

impl rows::Record for RevisionRow {
    const KEY: &'static [&'static str] = &["map", "sequence"];

    type Values<'a> = (i64, i64, Option<i64>, Bits64, u32);

    fn values(&self) -> Self::Values<'_> {
        (
            self.map,
            self.sequence,
            self.base,
            Bits64(self.files),
            self.overlay_len,
        )
    }
}

static BASE_BY_KEY: LazyLock<String> = LazyLock::new(|| select::<BaseMap>("WHERE base_key = ?1"));
static BASE_BY_ID: LazyLock<String> = LazyLock::new(|| select::<BaseMap>("WHERE id = ?1"));
static OVERLAY_BY_WORKSPACE: LazyLock<String> =
    LazyLock::new(|| select::<OverlayMap>("WHERE workspace = ?1"));
const CREATE_BASE: &str = "INSERT INTO maps (base_key, state, created_at, tree, conversion) \
     VALUES (?1, 0, ?2, ?3, ?4) RETURNING id";
static ORIGIN_BY_ID: LazyLock<String> = LazyLock::new(|| select::<OriginRow>("WHERE id = ?1"));
const CREATE_OVERLAY: &str = "INSERT INTO maps (workspace, state, created_at) \
     VALUES (?1, 1, ?2) RETURNING id";
const SEAL_BASE: &str = "UPDATE maps SET state = 1 WHERE id = ?1";
/// A map ID no row has, since row IDs start at one: the overlay of a base read alone.
const NO_MAP: i64 = 0;
const ADD_FILES: &str = "UPDATE maps SET files = files + ?2 WHERE id = ?1";
const SET_LAST_SEQUENCE: &str = "UPDATE maps SET last_sequence = ?2 WHERE id = ?1";
static INSERT_ENTRY: LazyLock<String> = LazyLock::new(insert::<NewEntry>);
/// Closes an entry at a sequence. An unposted entry leaves the unposted list: a later
/// revision no longer holds it, so posting it would serve nothing new.
const CLOSE_ENTRY: &str = "UPDATE entries SET removed_seq = ?2, \
     state = CASE WHEN state = 0 THEN 3 ELSE state END WHERE id = ?1";
static OPEN_ENTRIES: LazyLock<String> =
    LazyLock::new(|| select::<EntryRow>(&format!("WHERE map = ?1 AND removed_seq = {CURRENT}")));
static LATEST_OF_MAP: LazyLock<String> =
    LazyLock::new(|| select::<View>("WHERE map = ?1 ORDER BY sequence DESC LIMIT 1"));
const LATEST_PUBLISHED: &str = "SELECT r.sequence, b.base_key, r.files, r.overlay_len \
     FROM maps AS m JOIN revisions AS r ON r.map = m.id LEFT JOIN maps AS b ON b.id = r.base \
     WHERE m.workspace = ?1 ORDER BY r.sequence DESC LIMIT 1";
static INSERT_REVISION: LazyLock<String> = LazyLock::new(insert::<RevisionRow>);

/// Every statement of this module, for the query-plan test.
#[cfg(test)]
pub(crate) fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("base_by_key", BASE_BY_KEY.clone()),
        ("base_by_id", BASE_BY_ID.clone()),
        ("overlay_by_workspace", OVERLAY_BY_WORKSPACE.clone()),
        ("create_base", CREATE_BASE.to_owned()),
        ("origin_by_id", ORIGIN_BY_ID.clone()),
        ("create_overlay", CREATE_OVERLAY.to_owned()),
        ("seal_base", SEAL_BASE.to_owned()),
        ("add_files", ADD_FILES.to_owned()),
        ("set_last_sequence", SET_LAST_SEQUENCE.to_owned()),
        ("insert_entry", INSERT_ENTRY.clone()),
        ("close_entry", CLOSE_ENTRY.to_owned()),
        ("open_entries", OPEN_ENTRIES.clone()),
        ("latest_of_map", LATEST_OF_MAP.clone()),
        ("latest_published", LATEST_PUBLISHED.to_owned()),
        ("insert_revision", INSERT_REVISION.clone()),
    ]
}

pub(crate) fn base_by_key(conn: &Connection, key: BaseMapKey) -> StoreResult<Option<BaseMap>> {
    query_one(conn, &BASE_BY_KEY, [Hash32(key.0)])
}

pub(crate) fn base_by_id(conn: &Connection, id: i64) -> StoreResult<Option<BaseMap>> {
    query_one(conn, &BASE_BY_ID, [id])
}

pub(crate) fn overlay_of(
    conn: &Connection,
    workspace: WorkspaceId,
) -> StoreResult<Option<OverlayMap>> {
    query_one(conn, &OVERLAY_BY_WORKSPACE, [Id::from(workspace)])
}

/// The base with this key, which must exist and not be being deleted.
pub(crate) fn usable_base(conn: &Connection, key: BaseMapKey) -> StoreResult<BaseMap> {
    match base_by_key(conn, key)? {
        None => Err(StoreError::Constraint(format!(
            "base map {} is not stored",
            hex(&key.0)
        ))),
        Some(base) if base.state == state::DELETING => Err(deleting(&key.0)),
        Some(base) => Ok(base),
    }
}

fn deleting(key: &[u8; 32]) -> StoreError {
    StoreError::Constraint(format!("base map {} is being deleted", hex(key)))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn last_id(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> StoreResult<i64> {
    query_value(conn, sql, params)?
        .ok_or_else(|| StoreError::Internal("an insert returned no ID".into()))
}

/// The overlay entry a change asks for, relative to the base. The overlay is kept minimal:
/// a file equal to the base's needs no entry, and neither does removing a file the base
/// lacks.
#[derive(Clone, Copy, Debug)]
enum Desired {
    Nothing,
    Tombstone,
    File {
        content: Hash32,
        size: u64,
        profile: Option<i64>,
    },
}

impl Desired {
    fn matches(self, current: Option<&EntryRow>) -> bool {
        match (self, current) {
            (Desired::Nothing, None) => true,
            (Desired::Tombstone, Some(entry)) => entry.is_tombstone(),
            (
                Desired::File {
                    content,
                    size,
                    profile,
                },
                Some(entry),
            ) => entry.content == Some(content) && entry.size == size && entry.profile == profile,
            _ => false,
        }
    }

    fn entry(self, map: i64, path: &str, added: i64) -> Option<NewEntry> {
        let (content, size, profile) = match self {
            Desired::Nothing => return None,
            Desired::Tombstone => (None, 0, None),
            Desired::File {
                content,
                size,
                profile,
            } => (Some(content), size, profile),
        };
        Some(NewEntry {
            map,
            path: path.to_owned(),
            added,
            content,
            size,
            profile,
        })
    }
}

/// A publication checked before it is queued.
struct Checked {
    workspace: WorkspaceId,
    seq: i64,
    /// `Some(from)` for an `Amend`.
    amend_from: Option<i64>,
    base: Option<BaseMapKey>,
    changes: Vec<FileChange>,
}

fn change_path(change: &FileChange) -> &str {
    match change {
        FileChange::Upsert(entry) => entry.path.as_str(),
        FileChange::Remove(path) => path.as_str(),
    }
}

fn check_publication(publication: Publication) -> StoreResult<Checked> {
    let Publication { revision, overlay } = publication;
    let seq = sequence(revision.sequence)?;
    let (amend_from, base, changes) = match overlay {
        Overlay::Amend { from, changes } => (Some(sequence(from)?), None, changes),
        Overlay::Replace { base, changes } => (None, base, changes),
    };
    check_batch(changes.len())?;
    let mut seen = HashSet::with_capacity(changes.len());
    if let Some(twice) = changes.iter().map(change_path).find(|p| !seen.insert(*p)) {
        return Err(StoreError::Constraint(format!(
            "the publication changes {twice} twice"
        )));
    }
    Ok(Checked {
        workspace: revision.workspace_id,
        seq,
        amend_from,
        base,
        changes,
    })
}

/// Publishes inside the writer's transaction. See [`ViewStore::publish`] and the brief of
/// [`schema`](crate::schema): each change costs one probe in the base and one in the
/// overlay, and writes at most two entry rows.
fn publish_in(tx: &Transaction<'_>, p: Checked, now: Timestamp) -> StoreResult<()> {
    registry::require_live(tx, p.workspace)?;
    let map = match overlay_of(tx, p.workspace)? {
        Some(map) => map,
        None => OverlayMap {
            id: last_id(tx, CREATE_OVERLAY, (Id::from(p.workspace), Millis(now)))?,
            last_sequence: None,
        },
    };
    if let Some(last) = map.last_sequence
        && p.seq <= last
    {
        return Err(StoreError::Constraint(format!(
            "sequence {} is not above the workspace's latest, {last}",
            p.seq
        )));
    }
    let s = p.seq;
    let changed: HashSet<&str> = p.changes.iter().map(change_path).collect();
    // Replace: the open entries named by a change, which the change may keep as they are.
    let mut open: HashMap<String, EntryRow> = HashMap::new();
    let (base, mut files, mut overlay_len) = match p.amend_from {
        Some(from) => {
            let latest = query_one::<View>(tx, &LATEST_OF_MAP, [map.id])?
                .filter(|latest| latest.seq == from && map.last_sequence == Some(from))
                .ok_or_else(|| {
                    StoreError::Constraint(format!(
                        "an amendment must start from the workspace's latest revision, not {from}"
                    ))
                })?;
            if let Some(base) = latest.base {
                let sealed = base_by_id(tx, base)?.is_some_and(|b| b.state == state::SEALED);
                if !sealed {
                    return Err(StoreError::Constraint(format!(
                        "the base of revision {from} is not sealed"
                    )));
                }
            }
            (
                latest.base,
                signed(latest.files)?,
                i64::from(latest.overlay_len),
            )
        }
        None => {
            let base = match p.base {
                Some(key) => {
                    let base = usable_base(tx, key)?;
                    if base.state != state::SEALED {
                        return Err(StoreError::Constraint(format!(
                            "base map {} is not sealed",
                            hex(&key.0)
                        )));
                    }
                    Some(base)
                }
                None => None,
            };
            // The overlay starts empty: every open entry closes, except one a change names,
            // which the change keeps when it asks for exactly that entry again, so its
            // postings survive.
            for entry in query_many::<EntryRow>(tx, &OPEN_ENTRIES, [map.id])? {
                if changed.contains(entry.path.as_str()) {
                    open.insert(entry.path.as_str().to_owned(), entry);
                } else {
                    execute(tx, CLOSE_ENTRY, (entry.id, s))?;
                }
            }
            let files = base.map_or(Ok(0), |b| signed(b.files))?;
            let kept = i64::try_from(open.len()).map_err(|_| internal("open entries"))?;
            (base.map(|b| b.id), files, kept)
        }
    };

    let mut profiles = Interner::default();
    for change in &p.changes {
        let path = change_path(change);
        let in_base = match base {
            Some(base) => base_entry(tx, base, path)?,
            None => None,
        };
        let desired = match change {
            FileChange::Upsert(file) => {
                let profile = match &file.extraction {
                    Some(profile) => Some(profiles.id(tx, profile)?),
                    None => None,
                };
                let content = Hash32::from(file.content);
                let same = in_base.as_ref().is_some_and(|b| {
                    b.content == Some(content) && b.size == file.size && b.profile == profile
                });
                if same {
                    Desired::Nothing
                } else {
                    Desired::File {
                        content,
                        size: file.size,
                        profile,
                    }
                }
            }
            FileChange::Remove(_) if in_base.is_some() => Desired::Tombstone,
            FileChange::Remove(_) => Desired::Nothing,
        };
        let current = match p.amend_from {
            Some(_) => newest_at(tx, map.id, path, CURRENT)?.filter(|e| e.removed == CURRENT),
            None => open.remove(path),
        };
        // Whether the path is a file of the view the counts start from: the previous
        // revision for an amendment, the bare base for a replacement.
        let before = match (&current, p.amend_from) {
            (Some(entry), Some(_)) => !entry.is_tombstone(),
            _ => in_base.is_some(),
        };
        let after = matches!(change, FileChange::Upsert(_));
        files += i64::from(after) - i64::from(before);
        if desired.matches(current.as_ref()) {
            continue;
        }
        if let Some(entry) = current {
            execute(tx, CLOSE_ENTRY, (entry.id, s))?;
            overlay_len -= 1;
        }
        if let Some(entry) = desired.entry(map.id, path, s) {
            rows::write(tx, &INSERT_ENTRY, &entry)?;
            overlay_len += 1;
        }
    }

    let overlay_len = usize::try_from(overlay_len).map_err(|_| internal("overlay length"))?;
    if overlay_len > BATCH_LIMIT {
        return Err(StoreError::BatchTooLarge { items: overlay_len });
    }
    let revision = RevisionRow {
        map: map.id,
        sequence: s,
        base,
        files: u64::try_from(files).map_err(|_| internal("file count"))?,
        overlay_len: u32::try_from(overlay_len).map_err(|_| internal("overlay length"))?,
    };
    rows::write(tx, &INSERT_REVISION, &revision)?;
    execute(tx, SET_LAST_SEQUENCE, (map.id, s))?;
    Ok(())
}

fn signed(n: u64) -> StoreResult<i64> {
    i64::try_from(n).map_err(|_| internal("a count beyond i64"))
}

fn internal(what: &str) -> StoreError {
    StoreError::Internal(format!("{what} out of range"))
}

impl ViewStore for SqliteStore {
    fn base_state(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
    ) -> StoreResult<Option<BaseMapState>> {
        let Some(base) = self.db.read(cx, |conn| base_by_key(conn, key))? else {
            return Ok(None);
        };
        match base.state {
            state::BASE_BUILDING => Ok(Some(BaseMapState::Building)),
            state::SEALED => Ok(Some(BaseMapState::Sealed)),
            state::DELETING => Ok(Some(BaseMapState::Deleting)),
            other => Err(StoreError::Corrupt(format!("base map state {other}"))),
        }
    }

    fn extend_base(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        origin: &BaseOrigin,
        entries: Vec<FileEntry>,
    ) -> StoreResult<()> {
        check_batch(entries.len())?;
        let now = self.now();
        let origin = origin.clone();
        self.db.write(cx, move |tx| {
            let map = match base_by_key(tx, key)? {
                None => last_id(
                    tx,
                    CREATE_BASE,
                    (
                        Hash32(key.0),
                        Millis(now),
                        origin.tree.as_ref().map(|tree| tree.0.as_str()),
                        Hash32(origin.conversion),
                    ),
                )?,
                Some(base) if base.state == state::BASE_BUILDING => {
                    if origin_by_id(tx, base.id)?.origin() != origin {
                        return Err(StoreError::Constraint(format!(
                            "base map {} was created with another origin",
                            hex(&key.0)
                        )));
                    }
                    base.id
                }
                Some(base) if base.state == state::DELETING => return Err(deleting(&key.0)),
                Some(_) => {
                    return Err(StoreError::Constraint(format!(
                        "base map {} is sealed",
                        hex(&key.0)
                    )));
                }
            };
            let mut profiles = Interner::default();
            let mut stored = Loaded::default();
            let mut added: i64 = 0;
            for file in &entries {
                // A base's key determines its entries, so one already stored is accepted
                // when equal: a build that was interrupted is finished by running it again.
                if let Some(existing) = base_entry(tx, map, file.path.as_str())? {
                    if existing.file(tx, &mut stored)?.as_ref() == Some(file) {
                        continue;
                    }
                    return Err(StoreError::Constraint(format!(
                        "base map {} already holds {} with a different entry",
                        hex(&key.0),
                        file.path
                    )));
                }
                added += 1;
                let profile = match &file.extraction {
                    Some(profile) => Some(profiles.id(tx, profile)?),
                    None => None,
                };
                let entry = NewEntry {
                    map,
                    path: file.path.as_str().to_owned(),
                    added: 0,
                    content: Some(file.content.into()),
                    size: file.size,
                    profile,
                };
                rows::write(tx, &INSERT_ENTRY, &entry)?;
            }
            execute(tx, ADD_FILES, (map, added))?;
            Ok(())
        })
    }

    fn base_entries(
        &self,
        cx: &RequestContext,
        key: BaseMapKey,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>> {
        let limit = usize::try_from(page_limit(limit)).unwrap_or(0);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.db.read(cx, |conn| {
            let Some(base) = base_by_key(conn, key)? else {
                return Ok(Vec::new());
            };
            // The base alone is the merge of it with an overlay map that holds nothing.
            let view = View {
                overlay: NO_MAP,
                seq: 0,
                base: Some(base.id),
                files: base.files,
                overlay_len: 0,
            };
            let range = path_range(None, after);
            let mut statements = StreamStatements::prepare(conn, BaseList::Files)?;
            let (mut base, mut overlay) = statements.open(&view, &range)?;
            let mut profiles = Loaded::default();
            let mut page = Vec::new();
            merge(&mut base, &mut overlay, |step| {
                let (Merged::Base(row) | Merged::Overlay(row)) = step;
                if let Some(file) = row.file(conn, &mut profiles)? {
                    page.push(file);
                }
                Ok(page.len() < limit)
            })?;
            Ok(page)
        })
    }

    fn seal_base(&self, cx: &RequestContext, key: BaseMapKey) -> StoreResult<()> {
        self.db.write(cx, move |tx| {
            let base = usable_base(tx, key)?;
            execute(tx, SEAL_BASE, [base.id])?;
            Ok(())
        })
    }

    fn publish(&self, cx: &RequestContext, publication: Publication) -> StoreResult<()> {
        let checked = check_publication(publication)?;
        let now = self.now();
        self.db.write(cx, move |tx| publish_in(tx, checked, now))
    }

    fn latest(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
    ) -> StoreResult<Option<PublishedRevision>> {
        let found = self.db.read(cx, |conn| {
            query_one::<LatestRow>(conn, LATEST_PUBLISHED, [Id::from(workspace)])
        })?;
        Ok(found.map(|row| PublishedRevision {
            revision: crosscut_contracts::scope::WorkspaceRevision {
                workspace_id: workspace,
                sequence: row.sequence.cast_unsigned(),
            },
            base: row.base_key.map(|key| BaseMapKey(key.0)),
            files: row.files,
            overlay_len: row.overlay_len,
        }))
    }

    fn revision_base(
        &self,
        cx: &RequestContext,
        revision: WorkspaceRevision,
    ) -> StoreResult<Option<SnapshotBase>> {
        self.db.read(cx, |conn| {
            let Some(id) = view(conn, revision)?.base else {
                return Ok(None);
            };
            let row = origin_by_id(conn, id)?;
            let origin = row.origin();
            Ok(Some(SnapshotBase {
                map: BaseMapKey(row.key.0),
                tree: origin.tree,
                conversion: origin.conversion,
            }))
        })
    }

    fn entry(
        &self,
        cx: &RequestContext,
        revision: crosscut_contracts::scope::WorkspaceRevision,
        path: &WorkspacePath,
    ) -> StoreResult<Option<FileEntry>> {
        self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            match view.entry(conn, path.as_str())? {
                Some(entry) => entry.file(conn, &mut Loaded::default()),
                None => Ok(None),
            }
        })
    }

    fn entries(
        &self,
        cx: &RequestContext,
        revision: crosscut_contracts::scope::WorkspaceRevision,
        under: Option<&WorkspacePath>,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileEntry>> {
        let limit = usize::try_from(page_limit(limit)).unwrap_or(0);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.db.read(cx, |conn| {
            let view = view(conn, revision)?;
            let range = path_range(under, after);
            let mut statements = StreamStatements::prepare(conn, BaseList::Files)?;
            let (mut base, mut overlay) = statements.open(&view, &range)?;
            let mut profiles = Loaded::default();
            let mut page = Vec::new();
            merge(&mut base, &mut overlay, |step| {
                let (Merged::Base(row) | Merged::Overlay(row)) = step;
                if let Some(file) = row.file(conn, &mut profiles)? {
                    page.push(file);
                }
                Ok(page.len() < limit)
            })?;
            Ok(page)
        })
    }

    fn index_names(
        &self,
        cx: &RequestContext,
        target: IndexTarget,
        after: Option<IndexCursor>,
    ) -> StoreResult<IndexProgress> {
        self.db
            .write(cx, move |tx| postings::index_names(tx, target, after))
    }

    fn overlay(
        &self,
        cx: &RequestContext,
        revision: crosscut_contracts::scope::WorkspaceRevision,
        after: Option<&WorkspacePath>,
        limit: u32,
    ) -> StoreResult<Vec<FileChange>> {
        let limit = usize::try_from(page_limit(limit)).unwrap_or(0);
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.db.read(cx, |conn| {
            // The overlay alone is the merge of an empty base with it.
            let view = View {
                base: None,
                ..view(conn, revision)?
            };
            let range = path_range(None, after);
            let mut statements = StreamStatements::prepare(conn, BaseList::Files)?;
            let (mut base, mut overlay) = statements.open(&view, &range)?;
            let mut profiles = Loaded::default();
            let mut page = Vec::new();
            merge(&mut base, &mut overlay, |step| {
                let (Merged::Base(row) | Merged::Overlay(row)) = step;
                let path = row.path.clone();
                page.push(match row.file(conn, &mut profiles)? {
                    Some(file) => FileChange::Upsert(file),
                    None => FileChange::Remove(path),
                });
                Ok(page.len() < limit)
            })?;
            Ok(page)
        })
    }

    fn collect_revisions(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        keep: &[u64],
        limit: u32,
    ) -> StoreResult<bool> {
        let keep = keep.to_vec();
        self.db.write(cx, move |tx| {
            collect::revisions(tx, workspace, &keep, limit)
        })
    }

    fn forget_workspace(
        &self,
        cx: &RequestContext,
        workspace: WorkspaceId,
        limit: u32,
    ) -> StoreResult<bool> {
        self.db
            .write(cx, move |tx| collect::workspace(tx, workspace, limit))
    }

    fn collect_bases(
        &self,
        cx: &RequestContext,
        created_before: Timestamp,
        limit: u32,
    ) -> StoreResult<bool> {
        self.db
            .write(cx, move |tx| collect::bases(tx, created_before, limit))
    }
}
