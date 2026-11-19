//! Test-only helpers: scratch directories, a cancellation signal the test fires, and a
//! bounded wait for a state that must come about.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::resource::{CancelSignal, RequestContext, WorkClass};

/// The longest a test waits for something that must happen. Never used to create a race.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);

pub(crate) struct Scratch(PathBuf);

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
        Self(dir)
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A cancellation the test fires. The store only polls [`CancelSignal::is_cancelled`], so
/// the future form is never awaited here and does not resolve.
#[derive(Default)]
pub(crate) struct Cancel(AtomicBool);

impl Cancel {
    /// A context of `class` cancelled by the returned signal.
    pub fn context(class: WorkClass) -> (RequestContext, Arc<Cancel>) {
        let cancel = Arc::new(Cancel::default());
        let mut context = match class {
            WorkClass::Interactive => RequestContext::interactive(),
            WorkClass::Background => RequestContext::background(),
        };
        context.cancel = cancel.clone();
        (context, cancel)
    }

    pub fn fire(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl CancelSignal for Cancel {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

/// Yields until `done` holds, failing the test after [`PATIENCE`].
pub(crate) fn wait_until(what: &str, done: impl Fn() -> bool) {
    let give_up = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < give_up, "timed out waiting until {what}");
        std::thread::yield_now();
    }
}
