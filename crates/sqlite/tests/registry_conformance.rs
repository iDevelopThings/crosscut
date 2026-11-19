//! The shared `RegistryStore` conformance suite against the SQLite store, each case on a new
//! database file. The same suite runs against the service tests' in-memory store.

#[path = "../../../tests/support/registry_store_conformance.rs"]
#[macro_use]
mod conformance;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::store::{RegistryJob, RegistryRead, RegistryStore, StoreResult};
use crosscut_sqlite::SqliteStore;

/// A store on a database file in its own scratch directory, removed with the store.
struct Scratch {
    /// `None` only while dropping: the store is closed first, because Windows does not
    /// remove a directory that holds an open database file.
    store: Option<SqliteStore>,
    dir: PathBuf,
}

impl Scratch {
    fn store(&self) -> &SqliteStore {
        self.store.as_ref().expect("the store is open until drop")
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

fn sqlite() -> Arc<dyn RegistryStore> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "crosscut-sqlite-conformance-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = SqliteStore::open(&dir.join("registry.db")).unwrap();
    Arc::new(Scratch {
        store: Some(store),
        dir,
    })
}

registry_store_conformance!(sqlite_conformance, conformance, sqlite);
