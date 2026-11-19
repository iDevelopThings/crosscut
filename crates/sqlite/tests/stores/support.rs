//! What every suite of this binary shares: a store on its own scratch file with a clock the
//! test sets, request contexts that are already interrupted, registry setup, and the raw
//! connection that stands in for the view store when a test needs `entries` rows.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::graph::ExtractionProfile;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::{
    CheckoutKind, Clock, RepositoryId, RepositoryKind, RootIdentity, Timestamp, WorkspaceId,
};
use crosscut_contracts::store::{
    FactStore, HashCacheStore, RegistryJob, RegistryRead, RegistryStore, RepositoryRecord,
    StoreResult, WorkspaceRecord,
};
use crosscut_sqlite::{DatabaseOptions, SqliteStore};
use rusqlite::{Connection, params};

/// A clock that reads what the test last set.
pub struct ManualClock(AtomicU64);

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst))
    }
}

/// A store on a database file in its own scratch directory, removed with the store.
pub struct Scratch {
    /// `None` only while dropping: the store is closed first, because Windows does not
    /// remove a directory that holds an open database file.
    store: Option<SqliteStore>,
    dir: PathBuf,
    clock: Arc<ManualClock>,
}

/// The time a new store's clock starts at.
pub const START: u64 = 1_000;

impl Scratch {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "crosscut-sqlite-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clock = Arc::new(ManualClock(AtomicU64::new(START)));
        let store = SqliteStore::open_with_clock(
            &dir.join("store.db"),
            &DatabaseOptions::default(),
            clock.clone(),
        )
        .unwrap();
        Self {
            store: Some(store),
            dir,
            clock,
        }
    }

    fn store(&self) -> &SqliteStore {
        self.store.as_ref().expect("the store is open until drop")
    }

    pub fn facts(&self) -> &dyn FactStore {
        self.store()
    }

    pub fn hashes(&self) -> &dyn HashCacheStore {
        self.store()
    }

    pub fn registry(&self) -> &dyn RegistryStore {
        self.store()
    }

    /// Sets the time the store stamps on what it writes from now on.
    pub fn set_time(&self, ms: u64) {
        self.clock.0.store(ms, Ordering::SeqCst);
    }

    /// A second connection to the same file, for rows of tables whose store does not exist
    /// yet and for faults a test injects.
    pub fn raw(&self) -> Connection {
        let conn = Connection::open(self.dir.join("store.db")).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        conn
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(self.store.take());
        // A panicking case must not be masked by a second panic here.
        if let Err(error) = std::fs::remove_dir_all(&self.dir)
            && !std::thread::panicking()
        {
            panic!("scratch {} was not removed: {error}", self.dir.display());
        }
    }
}

impl RegistryStore for Scratch {
    fn read(
        &self,
        cx: &RequestContext,
        job: &mut dyn FnMut(&dyn RegistryRead) -> StoreResult<()>,
    ) -> StoreResult<()> {
        self.store().read(cx, job)
    }

    fn transact(&self, cx: &RequestContext, job: RegistryJob) -> StoreResult<()> {
        self.store().transact(cx, job)
    }
}

pub fn cx() -> RequestContext {
    RequestContext::interactive()
}

struct Cancelled;

impl CancelSignal for Cancelled {
    fn is_cancelled(&self) -> bool {
        true
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

/// One context already cancelled and one already past its deadline.
pub fn interrupted() -> [RequestContext; 2] {
    let mut cancelled = cx();
    cancelled.cancel = Arc::new(Cancelled);
    let mut expired = cx();
    expired.deadline = Some(Instant::now());
    [cancelled, expired]
}

/// Registers workspace `id` in a repository of its own, live or retired at `retired_at`.
pub fn register(scratch: &Scratch, id: u128, retired_at: Option<u64>) {
    let identity = RootIdentity {
        volume_serial: 1,
        file_id: id,
        created_ticks: 1,
    };
    let repository = RepositoryRecord {
        id: RepositoryId(id),
        kind: RepositoryKind::Git,
        anchor: PathBuf::from(format!(r"C:\src\r{id}\.git")),
        anchor_identity: identity,
        parent: None,
        created_at: Timestamp(1),
    };
    let workspace = WorkspaceRecord {
        id: WorkspaceId(id),
        repository: RepositoryId(id),
        kind: CheckoutKind::Primary,
        root: PathBuf::from(format!(r"C:\src\r{id}")),
        identity,
        nested: Vec::new(),
        created_at: Timestamp(1),
        last_opened_at: Timestamp(1),
        retired_at: retired_at.map(Timestamp),
    };
    scratch
        .registry()
        .update(&cx(), move |tx| {
            tx.put_repository(&repository)?;
            tx.put_workspace(&workspace)
        })
        .unwrap();
}

/// Adds an `entries` row of one base map naming `content` under `profile`, which must have
/// been stored, or under no profile. Returns its ID, for [`remove_entry`].
pub fn add_entry(raw: &Connection, content: [u8; 32], profile: Option<&ExtractionProfile>) -> i64 {
    raw.execute(
        "INSERT OR IGNORE INTO maps (id, base_key, state, created_at) \
         VALUES (1, zeroblob(32), 1, 0)",
        [],
    )
    .unwrap();
    let profile_id: Option<i64> = profile.map(|p| {
        raw.query_row(
            "SELECT id FROM profiles WHERE language = ?1 AND dialect = ?2 \
             AND grammar_version = ?3 AND rules_version = ?4 AND extractor_version = ?5",
            params![
                p.language.0,
                p.dialect,
                p.grammar_version,
                p.rules_version,
                p.extractor_version
            ],
            |row| row.get(0),
        )
        .unwrap()
    });
    raw.query_row(
        "INSERT INTO entries (map, path, added_seq, removed_seq, tombstone, content, size, \
         profile, state) \
         VALUES (1, 'p/' || hex(randomblob(8)), 0, 9223372036854775807, 0, ?1, 1, ?2, 0) \
         RETURNING id",
        params![content.as_slice(), profile_id],
        |row| row.get(0),
    )
    .unwrap()
}

pub fn remove_entry(raw: &Connection, id: i64) {
    raw.execute("DELETE FROM entries WHERE id = ?1", [id])
        .unwrap();
}
