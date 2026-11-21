//! What every suite of this binary shares: a store on its own scratch file with a clock the
//! test sets, request contexts that are already interrupted, registry setup, file and
//! revision values, publication shorthands, and a raw connection for injected faults.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use crosscut_contracts::BoxFuture;
use crosscut_contracts::graph::ExtractionProfile;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::{
    CheckoutKind, Clock, RepositoryId, RepositoryKind, RootIdentity, Timestamp, WorkspaceId,
    WorkspaceRevision,
};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_contracts::store::BaseOrigin;
use crosscut_contracts::store::{
    BATCH_LIMIT, BaseMapKey, FactStore, HashCacheStore, IndexTarget, Overlay, Publication,
    RegistryJob, RegistryRead, RegistryStore, RepositoryRecord, StoreResult, SymbolIndex,
    ViewStore, WorkspaceRecord,
};
use crosscut_sqlite::{DatabaseOptions, SqliteStore};
use rusqlite::Connection;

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

    pub fn views(&self) -> &dyn ViewStore {
        self.store()
    }

    pub fn index(&self) -> &dyn SymbolIndex {
        self.store()
    }

    /// Sets the time the store stamps on what it writes from now on.
    pub fn set_time(&self, ms: u64) {
        self.clock.0.store(ms, Ordering::SeqCst);
    }

    /// A second connection to the same file, for faults a test injects and for the sizes
    /// the scale run reports.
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

/// Marks workspace `id`, registered by [`register`], retired at `retired_at`, or live again.
pub fn set_retired(scratch: &Scratch, id: u128, retired_at: Option<u64>) {
    scratch
        .registry()
        .update(&cx(), move |tx| {
            let mut record = tx.workspace(WorkspaceId(id))?.expect("registered");
            record.retired_at = retired_at.map(Timestamp);
            tx.put_workspace(&record)
        })
        .unwrap();
}

pub fn path(text: &str) -> WorkspacePath {
    WorkspacePath::new(text).unwrap()
}

/// A profile of the one test plugin, told apart by its dialect.
pub fn profile(dialect: &str) -> ExtractionProfile {
    ExtractionProfile {
        language: LanguageId("lang-a".into()),
        dialect: dialect.into(),
        grammar_version: "2.0".into(),
        rules_version: 3,
        extractor_version: 4,
    }
}

/// Content `n`: distinct `n`, distinct bytes.
pub fn content(n: u32) -> ContentId {
    let mut bytes = [0xc0; 32];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    ContentId(bytes)
}

/// A file at `at` with content `n` and size `n`, extracted under `profile` if any.
pub fn file(at: &str, n: u32, profile: Option<ExtractionProfile>) -> FileEntry {
    FileEntry {
        path: path(at),
        content: content(n),
        size: u64::from(n),
        extraction: profile,
    }
}

pub fn rev(workspace: u128, sequence: u64) -> WorkspaceRevision {
    WorkspaceRevision {
        workspace_id: WorkspaceId(workspace),
        sequence,
    }
}

pub fn base_key(n: u8) -> BaseMapKey {
    BaseMapKey([n; 32])
}

pub fn replace(
    views: &dyn ViewStore,
    workspace: u128,
    sequence: u64,
    base: Option<BaseMapKey>,
    changes: Vec<FileChange>,
) -> StoreResult<()> {
    views.publish(
        &cx(),
        Publication {
            revision: rev(workspace, sequence),
            overlay: Overlay::Replace { base, changes },
        },
    )
}

pub fn amend(
    views: &dyn ViewStore,
    workspace: u128,
    from: u64,
    sequence: u64,
    changes: Vec<FileChange>,
) -> StoreResult<()> {
    views.publish(
        &cx(),
        Publication {
            revision: rev(workspace, sequence),
            overlay: Overlay::Amend { from, changes },
        },
    )
}

/// Builds and seals base `key` from `files`, in batches.
pub fn sealed_base(views: &dyn ViewStore, key: BaseMapKey, files: &[FileEntry]) {
    for batch in files.chunks(BATCH_LIMIT) {
        views
            .extend_base(&cx(), key, &listing(), batch.to_vec())
            .unwrap();
    }
    if files.is_empty() {
        views
            .extend_base(&cx(), key, &listing(), Vec::new())
            .unwrap();
    }
    views.seal_base(&cx(), key).unwrap();
}

/// Runs whole passes of `index_names` until one posts nothing. Returns the files posted.
pub fn index_all(views: &dyn ViewStore, target: IndexTarget) -> u32 {
    let mut total = 0;
    let mut after = None;
    for _ in 0..100_000 {
        let progress = views.index_names(&cx(), target, after).unwrap();
        total += progress.posted;
        after = progress.next;
        if after.is_none() {
            return total;
        }
    }
    panic!("index_names never ended a pass");
}

/// The origin every test base is built with, unless a test is about origins.
pub fn listing() -> BaseOrigin {
    BaseOrigin {
        tree: None,
        conversion: [0; 32],
    }
}
