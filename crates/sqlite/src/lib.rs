//! SQLite storage for immutable extraction facts and revision-scoped workspace views.
//!
//! Keep SQL, storage migrations and write transactions inside this adapter.
//!
//! Encoding: 128-bit IDs are 16-byte big-endian BLOBs; `u64` values (volume serial, created
//! ticks) are 8-byte big-endian BLOBs so values above `i64::MAX` survive; paths are TEXT and a
//! non-Unicode path is an error, never stored lossily.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crosscut_contracts::scope::{
    CheckoutKind, NestedCheckout, NestedKind, RepositoryId, RepositoryKind, RootIdentity,
    WorkspaceId,
};
use crosscut_contracts::source::WorkspacePath;
use crosscut_contracts::store::{
    RegistryState, RegistryStore, RepositoryRecord, StoreError, StoreResult, WorkspaceRecord,
};
use rusqlite::{Connection, Row, params};

/// Ordered migration steps. Step `n` (1-based) moves `user_version` from `n - 1` to `n`.
const MIGRATIONS: &[&str] = &[
    // 1: registry
    "CREATE TABLE repositories (
        id BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
        kind TEXT NOT NULL,
        anchor TEXT NOT NULL,
        anchor_volume_serial BLOB NOT NULL CHECK (length(anchor_volume_serial) = 8),
        anchor_file_id BLOB NOT NULL CHECK (length(anchor_file_id) = 16),
        anchor_created_ticks BLOB NOT NULL CHECK (length(anchor_created_ticks) = 8),
        parent BLOB REFERENCES repositories(id)
    );
    CREATE TABLE workspaces (
        id BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
        repository BLOB NOT NULL REFERENCES repositories(id),
        kind TEXT NOT NULL,
        root TEXT NOT NULL,
        volume_serial BLOB NOT NULL CHECK (length(volume_serial) = 8),
        file_id BLOB NOT NULL CHECK (length(file_id) = 16),
        created_ticks BLOB NOT NULL CHECK (length(created_ticks) = 8),
        retired INTEGER NOT NULL CHECK (retired IN (0, 1))
    );
    CREATE INDEX workspaces_by_repository ON workspaces(repository);
    CREATE TABLE workspace_nested (
        workspace BLOB NOT NULL REFERENCES workspaces(id),
        relative_root TEXT NOT NULL,
        kind TEXT NOT NULL,
        PRIMARY KEY (workspace, relative_root)
    ) WITHOUT ROWID;",
];

fn err(e: impl std::fmt::Display) -> StoreError {
    StoreError(e.to_string())
}

/// The registry store backed by one SQLite connection.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Opens or creates a database file, enables WAL, and migrates it.
    pub fn open(path: &Path) -> StoreResult<Self> {
        let conn = Connection::open(path).map_err(err)?;
        // Returns the resulting mode as a row.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .map_err(err)?;
        Self::init(conn)
    }

    /// Opens a private in-memory database and migrates it.
    pub fn open_in_memory() -> StoreResult<Self> {
        Self::init(Connection::open_in_memory().map_err(err)?)
    }

    fn init(mut conn: Connection) -> StoreResult<Self> {
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(err)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(err)?;
        migrate(&mut conn, MIGRATIONS)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| err("sqlite connection poisoned"))
    }
}

/// Applies pending steps, each in a transaction that also bumps `user_version`.
/// Refuses a database newer than `steps`, leaving it untouched.
fn migrate(conn: &mut Connection, steps: &[&str]) -> StoreResult<()> {
    let current: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(err)?;
    let known = steps.len() as i64;
    if current > known {
        return Err(err(format!(
            "database schema version {current} is newer than this build supports ({known})"
        )));
    }
    for (index, sql) in steps.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction().map_err(err)?;
        tx.execute_batch(sql).map_err(err)?;
        tx.pragma_update(None, "user_version", index as i64 + 1)
            .map_err(err)?;
        tx.commit().map_err(err)?;
    }
    Ok(())
}

fn path_text(path: &Path) -> StoreResult<&str> {
    path.to_str()
        .ok_or_else(|| err(format!("path is not valid Unicode: {}", path.display())))
}

fn repo_kind_text(kind: RepositoryKind) -> &'static str {
    match kind {
        RepositoryKind::Git => "git",
        RepositoryKind::Plain => "plain",
    }
}

fn repo_kind_parse(text: &str) -> StoreResult<RepositoryKind> {
    match text {
        "git" => Ok(RepositoryKind::Git),
        "plain" => Ok(RepositoryKind::Plain),
        other => Err(err(format!("unknown repository kind {other:?}"))),
    }
}

fn checkout_kind_text(kind: CheckoutKind) -> &'static str {
    match kind {
        CheckoutKind::Primary => "primary",
        CheckoutKind::LinkedWorktree => "linked_worktree",
        CheckoutKind::Submodule => "submodule",
        CheckoutKind::Plain => "plain",
    }
}

fn checkout_kind_parse(text: &str) -> StoreResult<CheckoutKind> {
    match text {
        "primary" => Ok(CheckoutKind::Primary),
        "linked_worktree" => Ok(CheckoutKind::LinkedWorktree),
        "submodule" => Ok(CheckoutKind::Submodule),
        "plain" => Ok(CheckoutKind::Plain),
        other => Err(err(format!("unknown checkout kind {other:?}"))),
    }
}

fn nested_kind_text(kind: NestedKind) -> &'static str {
    match kind {
        NestedKind::Submodule => "submodule",
        NestedKind::Repository => "repository",
    }
}

fn nested_kind_parse(text: &str) -> StoreResult<NestedKind> {
    match text {
        "submodule" => Ok(NestedKind::Submodule),
        "repository" => Ok(NestedKind::Repository),
        other => Err(err(format!("unknown nested checkout kind {other:?}"))),
    }
}

fn blob<const N: usize>(bytes: &[u8]) -> StoreResult<[u8; N]> {
    <[u8; N]>::try_from(bytes)
        .map_err(|_| err(format!("expected a {N}-byte value, found {}", bytes.len())))
}

fn get_u128(row: &Row<'_>, idx: usize) -> StoreResult<u128> {
    let bytes: Vec<u8> = row.get(idx).map_err(err)?;
    Ok(u128::from_be_bytes(blob(&bytes)?))
}

fn get_u64(row: &Row<'_>, idx: usize) -> StoreResult<u64> {
    let bytes: Vec<u8> = row.get(idx).map_err(err)?;
    Ok(u64::from_be_bytes(blob(&bytes)?))
}

fn get_identity(row: &Row<'_>, first: usize) -> StoreResult<RootIdentity> {
    Ok(RootIdentity {
        volume_serial: get_u64(row, first)?,
        file_id: get_u128(row, first + 1)?,
        created_ticks: get_u64(row, first + 2)?,
    })
}

fn repository_from_row(row: &Row<'_>) -> StoreResult<RepositoryRecord> {
    let parent: Option<Vec<u8>> = row.get(6).map_err(err)?;
    let kind: String = row.get(1).map_err(err)?;
    let anchor: String = row.get(2).map_err(err)?;
    Ok(RepositoryRecord {
        id: RepositoryId(get_u128(row, 0)?),
        kind: repo_kind_parse(&kind)?,
        anchor: PathBuf::from(anchor),
        anchor_identity: get_identity(row, 3)?,
        parent: parent
            .map(|b| blob(&b).map(|b| RepositoryId(u128::from_be_bytes(b))))
            .transpose()?,
    })
}

fn workspace_from_row(row: &Row<'_>) -> StoreResult<WorkspaceRecord> {
    let kind: String = row.get(2).map_err(err)?;
    let root: String = row.get(3).map_err(err)?;
    let retired: i64 = row.get(7).map_err(err)?;
    Ok(WorkspaceRecord {
        id: WorkspaceId(get_u128(row, 0)?),
        repository: RepositoryId(get_u128(row, 1)?),
        kind: checkout_kind_parse(&kind)?,
        root: PathBuf::from(root),
        identity: get_identity(row, 4)?,
        retired: retired != 0,
        nested: Vec::new(),
    })
}

impl RegistryStore for SqliteStore {
    fn load(&self) -> StoreResult<RegistryState> {
        let conn = self.conn()?;
        let mut repositories = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, anchor, anchor_volume_serial, anchor_file_id,
                        anchor_created_ticks, parent
                 FROM repositories ORDER BY rowid",
            )
            .map_err(err)?;
        let mut rows = stmt.query([]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            repositories.push(repository_from_row(row)?);
        }
        let mut workspaces = Vec::new();
        let mut stmt = conn
            .prepare(
                "SELECT id, repository, kind, root, volume_serial, file_id, created_ticks, retired
                 FROM workspaces ORDER BY rowid",
            )
            .map_err(err)?;
        let mut rows = stmt.query([]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            workspaces.push(workspace_from_row(row)?);
        }
        // Primary-key order: stable, and sorted by path within each workspace.
        let mut stmt = conn
            .prepare("SELECT workspace, relative_root, kind FROM workspace_nested ORDER BY 1, 2")
            .map_err(err)?;
        let mut rows = stmt.query([]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            let owner = WorkspaceId(get_u128(row, 0)?);
            let relative_root: String = row.get(1).map_err(err)?;
            let kind: String = row.get(2).map_err(err)?;
            let nested = NestedCheckout {
                relative_root: WorkspacePath::new(&relative_root)
                    .map_err(|e| err(format!("stored nested path {relative_root:?}: {e:?}")))?,
                kind: nested_kind_parse(&kind)?,
            };
            workspaces
                .iter_mut()
                .find(|w| w.id == owner)
                .ok_or_else(|| err(format!("nested checkout names missing workspace {owner:?}")))?
                .nested
                .push(nested);
        }
        Ok(RegistryState {
            repositories,
            workspaces,
        })
    }

    fn put_repository(&self, record: &RepositoryRecord) -> StoreResult<()> {
        let anchor = path_text(&record.anchor)?;
        let parent = record.parent.map(|p| p.0.to_be_bytes().to_vec());
        let identity = &record.anchor_identity;
        self.conn()?
            .execute(
                "INSERT INTO repositories
                   (id, kind, anchor, anchor_volume_serial, anchor_file_id,
                    anchor_created_ticks, parent)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   kind = excluded.kind, anchor = excluded.anchor,
                   anchor_volume_serial = excluded.anchor_volume_serial,
                   anchor_file_id = excluded.anchor_file_id,
                   anchor_created_ticks = excluded.anchor_created_ticks,
                   parent = excluded.parent",
                params![
                    record.id.0.to_be_bytes().as_slice(),
                    repo_kind_text(record.kind),
                    anchor,
                    identity.volume_serial.to_be_bytes().as_slice(),
                    identity.file_id.to_be_bytes().as_slice(),
                    identity.created_ticks.to_be_bytes().as_slice(),
                    parent,
                ],
            )
            .map_err(err)?;
        Ok(())
    }

    fn put_workspace(&self, record: &WorkspaceRecord) -> StoreResult<()> {
        let root = path_text(&record.root)?;
        let identity = &record.identity;
        let id = record.id.0.to_be_bytes();
        let mut conn = self.conn()?;
        let tx = conn.transaction().map_err(err)?;
        tx.execute(
            "INSERT INTO workspaces
                   (id, repository, kind, root, volume_serial, file_id, created_ticks, retired)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   repository = excluded.repository, kind = excluded.kind,
                   root = excluded.root, volume_serial = excluded.volume_serial,
                   file_id = excluded.file_id, created_ticks = excluded.created_ticks,
                   retired = excluded.retired",
            params![
                id.as_slice(),
                record.repository.0.to_be_bytes().as_slice(),
                checkout_kind_text(record.kind),
                root,
                identity.volume_serial.to_be_bytes().as_slice(),
                identity.file_id.to_be_bytes().as_slice(),
                identity.created_ticks.to_be_bytes().as_slice(),
                record.retired as i64,
            ],
        )
        .map_err(err)?;
        // Replace semantics: the record's list is the whole list.
        tx.execute(
            "DELETE FROM workspace_nested WHERE workspace = ?1",
            [id.as_slice()],
        )
        .map_err(err)?;
        for nested in &record.nested {
            tx.execute(
                "INSERT INTO workspace_nested (workspace, relative_root, kind) VALUES (?1, ?2, ?3)",
                params![
                    id.as_slice(),
                    nested.relative_root.as_str(),
                    nested_kind_text(nested.kind),
                ],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OptionalExtension;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "crosscut-sqlite-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("registry.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn identity(seed: u64) -> RootIdentity {
        RootIdentity {
            volume_serial: u64::MAX - seed,
            file_id: (1u128 << 127) | seed as u128,
            created_ticks: (1u64 << 63) | (seed & 0xffff),
        }
    }

    fn repo(id: u128, parent: Option<u128>) -> RepositoryRecord {
        RepositoryRecord {
            id: RepositoryId(id),
            kind: RepositoryKind::Git,
            anchor: PathBuf::from(format!("C:\\src\\repo{id}\\.git")),
            anchor_identity: identity(id as u64),
            parent: parent.map(RepositoryId),
        }
    }

    fn workspace(id: u128, repository: u128) -> WorkspaceRecord {
        WorkspaceRecord {
            id: WorkspaceId(id),
            repository: RepositoryId(repository),
            kind: CheckoutKind::Primary,
            root: PathBuf::from(format!("C:\\src\\repo{repository}")),
            identity: identity((id as u64).wrapping_add(100)),
            retired: false,
            nested: Vec::new(),
        }
    }

    fn nested(relative_root: &str, kind: NestedKind) -> NestedCheckout {
        NestedCheckout {
            relative_root: WorkspacePath::new(relative_root).unwrap(),
            kind,
        }
    }

    #[test]
    fn records_survive_reopen_including_high_bit_values() {
        let dir = TempDir::new("reopen");
        let big = u128::MAX - 3;
        let repos = vec![repo(big, None), repo(5, None)];
        let mut linked = workspace(u128::MAX, big);
        linked.kind = CheckoutKind::LinkedWorktree;
        linked.retired = true;
        let mut primary = workspace(1 << 127, big);
        // Inserted out of order; `load` returns them sorted by path.
        primary.nested = vec![
            nested("vendor/inner", NestedKind::Repository),
            nested("libs/a", NestedKind::Submodule),
        ];
        let spaces = vec![primary, linked];
        {
            let store = SqliteStore::open(&dir.db()).unwrap();
            for r in &repos {
                store.put_repository(r).unwrap();
            }
            for w in &spaces {
                store.put_workspace(w).unwrap();
            }
        }
        let state = SqliteStore::open(&dir.db()).unwrap().load().unwrap();
        let mut expected = spaces;
        expected[0].nested.reverse();
        assert_eq!(state.repositories, repos);
        assert_eq!(state.workspaces, expected);
        assert!(state.workspaces[0].identity.volume_serial > i64::MAX as u64);
        assert!(state.workspaces[0].identity.created_ticks > i64::MAX as u64);
    }

    #[test]
    fn put_with_existing_id_replaces_the_record() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.put_repository(&repo(1, None)).unwrap();
        let mut with_nested = workspace(10, 1);
        with_nested.nested = vec![
            nested("a", NestedKind::Submodule),
            nested("b", NestedKind::Submodule),
        ];
        store.put_workspace(&with_nested).unwrap();
        assert_eq!(store.load().unwrap().workspaces, vec![with_nested]);

        // A shorter list replaces the stored one; an empty list clears it.
        let mut moved = workspace(10, 1);
        moved.root = PathBuf::from("D:\\elsewhere");
        moved.retired = true;
        moved.nested = vec![nested("b", NestedKind::Submodule)];
        store.put_workspace(&moved).unwrap();
        assert_eq!(store.load().unwrap().workspaces, vec![moved.clone()]);
        moved.nested.clear();
        store.put_workspace(&moved).unwrap();

        let mut recloned = repo(1, None);
        recloned.anchor_identity = identity(999);
        store.put_repository(&recloned).unwrap();

        let state = store.load().unwrap();
        assert_eq!(state.workspaces, vec![moved]);
        assert_eq!(state.repositories, vec![recloned]);
    }

    #[test]
    fn submodule_parent_round_trips_and_dangling_references_are_rejected() {
        let store = SqliteStore::open_in_memory().unwrap();
        store.put_repository(&repo(1, None)).unwrap();
        store.put_repository(&repo(2, Some(1))).unwrap();
        let state = store.load().unwrap();
        assert_eq!(state.repositories[1].parent, Some(RepositoryId(1)));

        assert!(store.put_workspace(&workspace(10, 77)).is_err());
        assert!(store.put_repository(&repo(3, Some(77))).is_err());
        let state = store.load().unwrap();
        assert!(state.workspaces.is_empty());
        assert_eq!(state.repositories.len(), 2);
    }

    #[test]
    fn non_unicode_paths_are_rejected_not_stored_lossily() {
        #[cfg(windows)]
        let path = {
            use std::os::windows::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_wide(&[0x43, 0x3a, 0x5c, 0xd800]))
        };
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(std::ffi::OsStr::from_bytes(&[0x2f, 0xff]))
        };
        let store = SqliteStore::open_in_memory().unwrap();
        let mut bad = repo(1, None);
        bad.anchor = path;
        let error = store.put_repository(&bad).unwrap_err();
        assert!(error.0.contains("not valid Unicode"), "{error:?}");
        assert!(store.load().unwrap().repositories.is_empty());
    }

    #[test]
    fn migrating_twice_is_a_no_op() {
        let dir = TempDir::new("twice");
        let store = SqliteStore::open(&dir.db()).unwrap();
        store.put_repository(&repo(1, None)).unwrap();
        drop(store);
        let store = SqliteStore::open(&dir.db()).unwrap();
        assert_eq!(store.load().unwrap().repositories, vec![repo(1, None)]);
        let mut conn = store.conn().unwrap();
        migrate(&mut conn, MIGRATIONS).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
    }

    #[test]
    fn newer_schema_is_refused_and_left_unchanged() {
        let dir = TempDir::new("newer");
        let future = MIGRATIONS.len() as i64 + 5;
        {
            let conn = Connection::open(dir.db()).unwrap();
            conn.pragma_update(None, "user_version", future).unwrap();
        }
        let error = SqliteStore::open(&dir.db()).err().expect("must refuse");
        assert!(error.0.contains("newer"), "{error:?}");
        let conn = Connection::open(dir.db()).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(version, future);
        assert_eq!(tables, 0);
    }

    #[test]
    fn failed_migration_step_rolls_back_and_keeps_the_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        let steps = [
            "CREATE TABLE a (x INTEGER);",
            "CREATE TABLE b (x); NOT SQL;",
        ];
        assert!(migrate(&mut conn, &steps).is_err());
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let b: Option<String> = conn
            .query_row("SELECT name FROM sqlite_master WHERE name = 'b'", [], |r| {
                r.get(0)
            })
            .optional()
            .unwrap();
        assert_eq!(version, 1);
        assert!(b.is_none());
    }

    #[test]
    fn file_database_uses_wal() {
        let dir = TempDir::new("wal");
        let store = SqliteStore::open(&dir.db()).unwrap();
        let mode: String = store
            .conn()
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }
}
