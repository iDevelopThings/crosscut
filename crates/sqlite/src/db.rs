//! The connection layer: one writer connection on its own thread and a pool of read-only
//! connections, all on one WAL database file, so a read never waits behind a write.
//!
//! Every store in this crate runs its SQL through [`Database::read`] and [`Database::write`]
//! and bounds its batches and pages with [`check_batch`] and [`page_limit`].
//!
//! # Waiting
//!
//! Both the writer queue and the reader pool's waiters are [`FairQueue`]s: interactive first
//! with a guaranteed background turn, origins round-robin within a class, and a bound per
//! (class, origin) beyond which a call fails at once with [`StoreError::Busy`].
//!
//! A call checks its [`RequestContext`] before it queues and while it waits. The wait sleeps
//! until it is served, until the deadline, or for [`RequestContext::POLL`], whichever comes
//! first, then checks again: a deadline is honoured when it passes, a cancellation within one
//! poll interval. An interrupted caller withdraws its entry under the queue's lock, so either
//! it withdraws first and its job never runs, or the job was already handed over and runs to
//! its end while the caller waits for it. There is no third outcome.
//!
//! What bounds a wait: for the writer, the jobs ahead of it in the policy's order, each one
//! transaction of at most [`BATCH_LIMIT`] items; for a reader, the read jobs ahead of it,
//! each one bounded page or keyed lookup. Within those, the caller's deadline.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::store::{BATCH_LIMIT, PAGE_LIMIT, StoreError, StoreResult};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::error::SqlResultExt;
use crate::migrate;
use crosscut_contracts::fair::{FairPolicy, FairQueue, Ticket};

#[derive(Clone, Debug)]
pub struct DatabaseOptions {
    /// Read-only connections in the pool. At least one is opened.
    pub readers: usize,
    /// How long a statement waits on a lock held by another process before failing as busy.
    pub busy_timeout: Duration,
    /// Callers that may wait per work class and origin, separately for the writer and for a
    /// reader. A call beyond it fails at once with `Busy` for that origin only. At least one.
    pub queue_capacity: usize,
    /// Consecutive interactive turns, taken while background work waits, after which
    /// background work gets the next turn. At least one.
    pub background_turn_after: usize,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            readers: 8,
            busy_timeout: Duration::from_secs(5),
            // Each queued entry is one caller blocked on its result, and a caller with many
            // items sends one job, so this bounds waiting requests, not items. 64 per
            // repository and class is several times the plan's stress load of sixteen agents
            // plus background indexing; past it, failing fast beats letting latency and
            // memory grow without limit.
            queue_capacity: 64,
            // Background work keeps at least one ninth of a saturated writer.
            background_turn_after: 8,
        }
    }
}

impl DatabaseOptions {
    fn policy(&self) -> FairPolicy {
        FairPolicy {
            capacity: self.queue_capacity,
            background_turn_after: self.background_turn_after,
        }
    }
}

/// Statements cached per connection, shared by every store, so it must hold every store's
/// statements at once without evicting a hot one. The query-plan test lists them all and
/// asserts they fill at most three quarters of it, so a new statement that would crowd it
/// fails that test rather than going stale here.
pub(crate) const STATEMENT_CACHE: usize = 160;

/// Refuses a write of more than [`BATCH_LIMIT`] items before anything is written.
pub(crate) fn check_batch(items: usize) -> StoreResult<()> {
    if items > BATCH_LIMIT {
        return Err(StoreError::BatchTooLarge { items });
    }
    Ok(())
}

/// A caller's page size clamped to [`PAGE_LIMIT`], as a value to bind to `LIMIT`.
pub(crate) fn page_limit(limit: u32) -> i64 {
    i64::from(limit.min(PAGE_LIMIT))
}

pub(crate) struct Database {
    writer: Writer,
    readers: ReaderPool,
}

impl Database {
    /// Opens or creates the file, refuses a newer schema untouched, migrates it with `steps`,
    /// then starts the writer thread and opens the readers.
    pub fn open(path: &Path, options: &DatabaseOptions, steps: &[&str]) -> StoreResult<Self> {
        let mut writer = Connection::open(path).store()?;
        writer.busy_timeout(options.busy_timeout).store()?;
        // Before any pragma that writes: a newer file must be left exactly as it was.
        migrate::refuse_newer(&writer, steps.len())?;
        let mode: String = writer
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .store()?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StoreError::Io(format!(
                "the database refused WAL mode and is in {mode} mode"
            )));
        }
        configure(&writer)?;
        migrate::migrate(&mut writer, steps)?;

        let mut idle = Vec::with_capacity(options.readers.max(1));
        for _ in 0..options.readers.max(1) {
            let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            let reader = Connection::open_with_flags(path, flags).store()?;
            reader.busy_timeout(options.busy_timeout).store()?;
            configure(&reader)?;
            reader.pragma_update(None, "query_only", true).store()?;
            idle.push(reader);
        }
        Ok(Self {
            writer: Writer::start(writer, options.policy())?,
            readers: ReaderPool {
                state: Mutex::new(PoolState {
                    idle,
                    waiters: FairQueue::new(options.policy()),
                    granted: HashMap::new(),
                }),
            },
        })
    }

    /// Runs `job` in one immediate transaction on the writer thread: committed when it
    /// returns `Ok`, rolled back when it returns `Err` or panics (a panic is `Internal`, and
    /// the writer keeps serving). The job is queued under `cx.class` and `cx.origin`.
    ///
    /// Fails at once with `Interrupted` when `cx` already is, and with `Busy` when the
    /// (class, origin) queue is full. While queued, a cancellation or deadline withdraws the
    /// job, which then never runs, and returns `Interrupted`. Once the writer has taken the
    /// job it runs to its end and this waits for it whatever `cx` says.
    ///
    /// Cost of the wait: the jobs the fair policy serves first, each one bounded transaction.
    /// The caller wakes at its deadline and at least every [`RequestContext::POLL`].
    pub fn write<T, F>(&self, cx: &RequestContext, job: F) -> StoreResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StoreResult<T> + Send + 'static,
    {
        cx.check().map_err(StoreError::Interrupted)?;
        let (reply, outcome) = mpsc::sync_channel(1);
        let ticket = self.writer.submit(
            cx,
            Box::new(move |conn: &mut Connection| {
                // The caller is waiting on `outcome` until this sends or the job is dropped.
                let _ = reply.send(in_transaction(conn, job));
            }),
        )?;
        let panicked =
            || StoreError::Internal("the write job ended without a result (it panicked)".into());
        loop {
            match outcome.recv_timeout(wait_slice(cx)) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Disconnected) => return Err(panicked()),
                Err(RecvTimeoutError::Timeout) => {
                    let Some(reason) = cx.interruption() else {
                        continue;
                    };
                    if self.writer.withdraw(ticket) {
                        return Err(StoreError::Interrupted(reason));
                    }
                    // The writer took it first: it runs to its end and we wait for it.
                    return outcome.recv().map_err(|_| panicked())?;
                }
            }
        }
    }

    /// Runs `job` on the caller's thread with a pooled read-only connection, inside one read
    /// transaction so every statement sees the same committed state. Never waits for the
    /// writer.
    ///
    /// When every connection is leased the caller queues under `cx.class` and `cx.origin`; a
    /// released connection goes to the waiter the fair policy picks. Fails at once with
    /// `Interrupted` when `cx` already is, and with `Busy` when the (class, origin) waiter
    /// queue is full. A waiter interrupted before it is handed a connection leaves the queue
    /// with `Interrupted` and `job` does not run.
    ///
    /// Cost of the wait: the read jobs served first, each one bounded lookup or page. The
    /// caller wakes when handed a connection, at its deadline and at least every
    /// [`RequestContext::POLL`].
    pub fn read<T>(
        &self,
        cx: &RequestContext,
        job: impl FnOnce(&Connection) -> StoreResult<T>,
    ) -> StoreResult<T> {
        cx.check().map_err(StoreError::Interrupted)?;
        let lease = self.readers.lease(cx)?;
        let snapshot = lease.connection()?.unchecked_transaction().store()?;
        // Dropping the read transaction ends it; there is nothing to commit.
        job(&snapshot)
    }

    #[cfg(test)]
    pub fn writer_queue_len(&self) -> usize {
        lock(&self.writer.shared.state).queue.len()
    }

    #[cfg(test)]
    pub fn reader_waiters(&self) -> usize {
        lock(&self.readers.state).waiters.len()
    }

    #[cfg(test)]
    pub fn shutdown_writer(&self) {
        self.writer.shutdown();
    }
}

fn configure(conn: &Connection) -> StoreResult<()> {
    conn.pragma_update(None, "synchronous", "NORMAL").store()?;
    conn.pragma_update(None, "foreign_keys", true).store()?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    // `rarray(?)`, so a statement can take a page of keys as one parameter.
    rusqlite::vtab::array::load_module(conn).store()?;
    Ok(())
}

fn in_transaction<T>(
    conn: &mut Connection,
    job: impl FnOnce(&Transaction<'_>) -> StoreResult<T>,
) -> StoreResult<T> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .store()?;
    // On `Err`, and while unwinding from a panic, dropping `tx` rolls it back.
    let value = job(&tx)?;
    tx.commit().store()?;
    Ok(value)
}

/// How long a waiter sleeps before checking `cx` again: until its deadline, at most
/// [`RequestContext::POLL`].
fn wait_slice(cx: &RequestContext) -> Duration {
    match cx.deadline {
        Some(at) => RequestContext::POLL.min(at.saturating_duration_since(Instant::now())),
        None => RequestContext::POLL,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded values are queues and lists whose every update completes without a panic
    // in between.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

struct WriterState {
    queue: FairQueue<Job>,
    closed: bool,
}

struct Shared {
    state: Mutex<WriterState>,
    ready: Condvar,
}

struct Writer {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Writer {
    fn start(mut conn: Connection, policy: FairPolicy) -> StoreResult<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(WriterState {
                queue: FairQueue::new(policy),
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("crosscut-sqlite-writer".into())
            .spawn(move || {
                while let Some(job) = next_job(&worker) {
                    // A panicking job drops its reply sender, which its caller reports, and
                    // its transaction rolls back while unwinding. The writer keeps serving.
                    let _ = catch_unwind(AssertUnwindSafe(|| job(&mut conn)));
                }
            })
            .map_err(|error| StoreError::Io(format!("cannot start the writer: {error}")))?;
        Ok(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn submit(&self, cx: &RequestContext, job: Job) -> StoreResult<Ticket> {
        let mut state = lock(&self.shared.state);
        if state.closed {
            return Err(StoreError::Io("the store is shut down".into()));
        }
        let ticket = state.queue.push(cx.class, cx.origin, job)?;
        drop(state);
        self.shared.ready.notify_one();
        Ok(ticket)
    }

    /// Removes a queued job so it never runs. `false` when the writer has already taken it.
    fn withdraw(&self, ticket: Ticket) -> bool {
        lock(&self.shared.state).queue.remove(ticket).is_some()
    }

    /// Refuses new jobs, lets the queued ones finish, then joins the thread.
    fn shutdown(&self) {
        lock(&self.shared.state).closed = true;
        self.shared.ready.notify_one();
        if let Some(thread) = lock(&self.thread).take() {
            // A panic outside a job is impossible; jobs are caught above.
            let _ = thread.join();
        }
    }
}

fn next_job(shared: &Shared) -> Option<Job> {
    let mut state = lock(&shared.state);
    loop {
        if let Some((_, job)) = state.queue.pop() {
            return Some(job);
        }
        if state.closed {
            return None;
        }
        state = shared
            .ready
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Idle connections, the queue of callers waiting for one, and connections handed to a
/// waiter that has not woken yet. A connection is idle only while nobody waits.
struct PoolState {
    idle: Vec<Connection>,
    /// Each waiter sleeps on its own condition variable, so a hand-over wakes exactly the
    /// waiter the policy picked.
    waiters: FairQueue<Arc<Condvar>>,
    granted: HashMap<Ticket, Connection>,
}

impl PoolState {
    /// Gives a free connection to the waiter whose turn it is, or keeps it idle.
    fn hand_over(&mut self, conn: Connection) {
        match self.waiters.pop() {
            Some((ticket, wake)) => {
                self.granted.insert(ticket, conn);
                wake.notify_one();
            }
            None => self.idle.push(conn),
        }
    }
}

struct ReaderPool {
    state: Mutex<PoolState>,
}

impl ReaderPool {
    fn lease(&self, cx: &RequestContext) -> StoreResult<Lease<'_>> {
        let mut state = lock(&self.state);
        if let Some(conn) = state.idle.pop() {
            return Ok(self.leased(conn));
        }
        let wake = Arc::new(Condvar::new());
        let ticket = state.waiters.push(cx.class, cx.origin, wake.clone())?;
        loop {
            let granted = state.granted.remove(&ticket);
            if let Some(reason) = cx.interruption() {
                match granted {
                    // Handed over, but the job has not started: pass the connection on.
                    Some(conn) => state.hand_over(conn),
                    None => {
                        state.waiters.remove(ticket);
                    }
                }
                return Err(StoreError::Interrupted(reason));
            }
            if let Some(conn) = granted {
                return Ok(self.leased(conn));
            }
            state = wake
                .wait_timeout(state, wait_slice(cx))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn leased(&self, conn: Connection) -> Lease<'_> {
        Lease {
            pool: self,
            conn: Some(conn),
        }
    }
}

/// A pooled connection, handed over when dropped, including during a panic.
struct Lease<'p> {
    pool: &'p ReaderPool,
    conn: Option<Connection>,
}

impl Lease<'_> {
    /// `conn` is `Some` from construction until `drop` takes it, so the error is unreachable
    /// unless that invariant is broken.
    fn connection(&self) -> StoreResult<&Connection> {
        self.conn
            .as_ref()
            .ok_or_else(|| StoreError::Internal("a reader lease lost its connection".into()))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            lock(&self.pool.state).hand_over(conn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Cancel, PATIENCE, Scratch, wait_until};
    use crosscut_contracts::resource::{Interruption, WorkClass};
    use crosscut_contracts::scope::RepositoryId;
    use std::sync::atomic::{AtomicBool, Ordering};

    const SCHEMA: &[&str] = &["CREATE TABLE log (n INTEGER NOT NULL) STRICT;"];
    type Order = Arc<Mutex<Vec<String>>>;

    fn open_with(scratch: &Scratch, options: DatabaseOptions) -> Arc<Database> {
        Arc::new(Database::open(&scratch.file("db.sqlite"), &options, SCHEMA).unwrap())
    }

    fn open(scratch: &Scratch, readers: usize) -> Arc<Database> {
        open_with(
            scratch,
            DatabaseOptions {
                readers,
                ..DatabaseOptions::default()
            },
        )
    }

    fn cx(class: WorkClass, origin: Option<u128>) -> RequestContext {
        let base = match class {
            WorkClass::Interactive => RequestContext::interactive(),
            WorkClass::Background => RequestContext::background(),
        };
        match origin {
            Some(id) => base.for_repository(RepositoryId(id)),
            None => base,
        }
    }

    fn interactive() -> RequestContext {
        RequestContext::interactive()
    }

    fn rows(db: &Database) -> Vec<i64> {
        db.read(&interactive(), |c| {
            let mut statement = c.prepare("SELECT n FROM log ORDER BY n").store()?;
            let rows = statement.query_map([], |r| r.get(0)).store()?;
            rows.collect::<rusqlite::Result<_>>().store()
        })
        .unwrap()
    }

    fn count(db: &Database) -> usize {
        rows(db).len()
    }

    /// Starts a write job that inserts a row and then waits for `release`. Returns once the
    /// job is inside its transaction, so the writer is busy until `release` is sent.
    fn hold_writer(db: &Arc<Database>) -> (mpsc::Sender<()>, JoinHandle<StoreResult<()>>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let writer = db.clone();
        let handle = std::thread::spawn(move || {
            writer.write(&interactive(), move |tx| {
                tx.execute("INSERT INTO log (n) VALUES (0)", []).store()?;
                entered_tx.send(()).ok();
                release_rx.recv_timeout(PATIENCE).ok();
                Ok(())
            })
        });
        entered.recv_timeout(PATIENCE).unwrap();
        (release, handle)
    }

    /// Starts a read job that holds its pooled connection until `release` is sent.
    fn hold_reader(db: &Arc<Database>) -> (mpsc::Sender<()>, JoinHandle<StoreResult<()>>) {
        let (entered_tx, entered) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let holder = db.clone();
        let handle = std::thread::spawn(move || {
            holder.read(&interactive(), |_| {
                entered_tx.send(()).ok();
                release_rx.recv_timeout(PATIENCE).ok();
                Ok(())
            })
        });
        entered.recv_timeout(PATIENCE).unwrap();
        (release, handle)
    }

    /// Queues a write that records `label` when it runs, and returns once it is queued, so
    /// the queue order of successive calls is known.
    fn queue_write(
        db: &Arc<Database>,
        cx: RequestContext,
        label: &str,
        order: &Order,
    ) -> JoinHandle<StoreResult<()>> {
        let before = db.writer_queue_len();
        let (submitter, order, label) = (db.clone(), order.clone(), label.to_owned());
        let handle = std::thread::spawn(move || {
            submitter.write(&cx, move |_| {
                lock(&order).push(label);
                Ok(())
            })
        });
        wait_until("the write is queued", || db.writer_queue_len() > before);
        handle
    }

    /// Queues a read that records `label` when it gets a connection, and returns once it
    /// waits.
    fn queue_read(
        db: &Arc<Database>,
        cx: RequestContext,
        label: &str,
        order: &Order,
    ) -> JoinHandle<StoreResult<()>> {
        let before = db.reader_waiters();
        let (reader, order, label) = (db.clone(), order.clone(), label.to_owned());
        let handle = std::thread::spawn(move || {
            reader.read(&cx, move |_| {
                lock(&order).push(label);
                Ok(())
            })
        });
        wait_until("the read waits", || db.reader_waiters() > before);
        handle
    }

    fn finish(release: mpsc::Sender<()>, holder: JoinHandle<StoreResult<()>>) {
        release.send(()).ok();
        holder.join().unwrap().unwrap();
    }

    fn join_all(handles: Vec<JoinHandle<StoreResult<()>>>) {
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
    }

    fn taken(order: &Order) -> Vec<String> {
        lock(order).clone()
    }

    #[test]
    fn a_read_completes_while_a_write_is_held_open_and_sees_the_state_before_it() {
        let scratch = Scratch::new("read-during-write");
        let db = open(&scratch, 2);
        let (release, writer) = hold_writer(&db);

        let reader = db.clone();
        let (seen_tx, seen) = mpsc::channel();
        std::thread::spawn(move || seen_tx.send(count(&reader)).ok());
        let during = seen.recv_timeout(Duration::from_secs(2));

        finish(release, writer);
        assert_eq!(during, Ok(0), "the read waited for the writer");
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn queued_interactive_jobs_run_before_queued_background_jobs() {
        let scratch = Scratch::new("priority");
        let db = open(&scratch, 1);
        let (release, holder) = hold_writer(&db);
        let order = Order::default();
        let queued = vec![
            queue_write(&db, cx(WorkClass::Background, None), "background-1", &order),
            queue_write(&db, cx(WorkClass::Background, None), "background-2", &order),
            queue_write(
                &db,
                cx(WorkClass::Interactive, None),
                "interactive-1",
                &order,
            ),
            queue_write(
                &db,
                cx(WorkClass::Interactive, None),
                "interactive-2",
                &order,
            ),
        ];
        finish(release, holder);
        join_all(queued);
        assert_eq!(
            taken(&order),
            [
                "interactive-1",
                "interactive-2",
                "background-1",
                "background-2"
            ]
        );
    }

    #[test]
    fn a_full_class_queue_refuses_a_submit_as_busy_while_the_other_class_still_queues() {
        let scratch = Scratch::new("bounded");
        let db = open_with(
            &scratch,
            DatabaseOptions {
                readers: 1,
                queue_capacity: 2,
                ..DatabaseOptions::default()
            },
        );
        let (release, holder) = hold_writer(&db);
        let order = Order::default();
        let mut queued = vec![
            queue_write(&db, interactive(), "1", &order),
            queue_write(&db, interactive(), "2", &order),
        ];

        // Refused on the caller's thread without waiting, and nothing joins the queue.
        let refused = db.write(&interactive(), |_| -> StoreResult<()> {
            panic!("a refused job ran")
        });
        assert_eq!(refused, Err(StoreError::Busy));
        assert_eq!(db.writer_queue_len(), 2);

        queued.push(queue_write(&db, RequestContext::background(), "3", &order));
        finish(release, holder);
        join_all(queued);
        assert_eq!(taken(&order), ["1", "2", "3"]);
    }

    #[test]
    fn a_full_origin_queue_refuses_that_origin_as_busy_while_another_origin_queues_and_runs() {
        let scratch = Scratch::new("per-origin");
        let db = open_with(
            &scratch,
            DatabaseOptions {
                readers: 1,
                queue_capacity: 2,
                ..DatabaseOptions::default()
            },
        );
        let (release, holder) = hold_writer(&db);
        let order = Order::default();
        let a = || cx(WorkClass::Background, Some(1));
        let mut queued = vec![
            queue_write(&db, a(), "a1", &order),
            queue_write(&db, a(), "a2", &order),
        ];
        let refused = db.write(&a(), |_| -> StoreResult<()> { panic!("a refused job ran") });
        assert_eq!(refused, Err(StoreError::Busy));

        queued.push(queue_write(
            &db,
            cx(WorkClass::Background, Some(2)),
            "b1",
            &order,
        ));
        finish(release, holder);
        join_all(queued);
        assert_eq!(taken(&order), ["a1", "b1", "a2"]);
    }

    #[test]
    fn an_origin_behind_another_origins_backlog_runs_after_at_most_one_more_backlog_job() {
        let scratch = Scratch::new("writer-fair");
        let db = open(&scratch, 1);
        let (release, holder) = hold_writer(&db);
        let order = Order::default();
        let mut queued: Vec<_> = (1..=5)
            .map(|n| {
                let label = format!("a{n}");
                queue_write(&db, cx(WorkClass::Background, Some(1)), &label, &order)
            })
            .collect();
        queued.push(queue_write(
            &db,
            cx(WorkClass::Background, Some(2)),
            "b1",
            &order,
        ));
        finish(release, holder);
        join_all(queued);
        assert_eq!(taken(&order), ["a1", "b1", "a2", "a3", "a4", "a5"]);
    }

    #[test]
    fn a_queued_background_write_runs_after_at_most_the_configured_interactive_streak() {
        let scratch = Scratch::new("no-starvation");
        let db = open_with(
            &scratch,
            DatabaseOptions {
                readers: 1,
                background_turn_after: 3,
                ..DatabaseOptions::default()
            },
        );
        let (release, holder) = hold_writer(&db);
        let order = Order::default();
        let mut queued = vec![queue_write(
            &db,
            cx(WorkClass::Background, Some(1)),
            "background",
            &order,
        )];
        for n in 0..12 {
            let origin = Some(2 + n % 3);
            let label = format!("interactive-{n}");
            queued.push(queue_write(
                &db,
                cx(WorkClass::Interactive, origin),
                &label,
                &order,
            ));
        }
        finish(release, holder);
        join_all(queued);
        let position = taken(&order).iter().position(|label| label == "background");
        assert_eq!(position, Some(3), "{:?}", taken(&order));
    }

    /// How a test interrupts a waiting call.
    #[derive(Clone, Copy)]
    enum Stop {
        Cancel,
        /// A deadline this long after the call starts.
        Deadline(Duration),
    }

    impl Stop {
        /// The call's context, and what fires the interruption once the call is seen waiting.
        fn context(self, started: Instant) -> (RequestContext, Box<dyn FnOnce() + Send>) {
            match self {
                Stop::Cancel => {
                    let (context, cancel) = Cancel::context(WorkClass::Interactive);
                    (context, Box::new(move || cancel.fire()))
                }
                Stop::Deadline(after) => {
                    let mut context = interactive();
                    context.deadline = Some(started + after);
                    (context, Box::new(|| {}))
                }
            }
        }

        fn reason(self) -> Interruption {
            match self {
                Stop::Cancel => Interruption::Cancelled,
                Stop::Deadline(_) => Interruption::DeadlineExceeded,
            }
        }
    }

    /// Long enough that the test sees the call queued before it passes, even on a loaded
    /// machine; the deadline tests take this long.
    const DEADLINE: Duration = Duration::from_millis(500);

    /// Queues an insert behind a held writer, interrupts it, and checks the caller returns
    /// `Interrupted` while the writer is still held, then that the row was never written.
    fn interrupt_a_queued_write(tag: &str, stop: Stop) {
        let scratch = Scratch::new(tag);
        let db = open(&scratch, 1);
        let (release, holder) = hold_writer(&db);
        let (result_tx, result) = mpsc::channel();
        let submitter = db.clone();
        let (context, fire) = stop.context(Instant::now());
        std::thread::spawn(move || {
            let outcome = submitter.write(&context, |tx| {
                tx.execute("INSERT INTO log (n) VALUES (7)", []).store()?;
                Ok(())
            });
            result_tx.send(outcome).ok();
        });
        wait_until("the write is queued", || db.writer_queue_len() == 1);
        fire();

        // The writer is still held, so this result cannot come from the job having run.
        let outcome = result.recv_timeout(PATIENCE);
        assert_eq!(db.writer_queue_len(), 0, "the entry left the queue");
        finish(release, holder);
        // A write queued now runs after anything still queued, so its completion proves the
        // interrupted job had its chance to run and did not.
        db.write(&interactive(), |_| Ok(())).unwrap();
        assert_eq!(outcome, Ok(Err(StoreError::Interrupted(stop.reason()))));
        assert_eq!(rows(&db), [0]);
    }

    #[test]
    fn a_queued_write_whose_caller_is_cancelled_returns_interrupted_and_never_runs() {
        interrupt_a_queued_write("write-cancel", Stop::Cancel);
    }

    #[test]
    fn a_queued_write_whose_deadline_passes_returns_interrupted_and_never_runs() {
        interrupt_a_queued_write("write-deadline", Stop::Deadline(DEADLINE));
    }

    #[test]
    fn a_call_already_interrupted_is_refused_before_it_waits_or_runs() {
        let scratch = Scratch::new("pre-interrupted");
        let db = open(&scratch, 1);
        let (context, cancel) = Cancel::context(WorkClass::Interactive);
        cancel.fire();
        let write = db.write(&context, |_| -> StoreResult<()> { panic!("ran") });
        assert_eq!(write, Err(StoreError::Interrupted(Interruption::Cancelled)));
        let read = db.read(&context, |_| -> StoreResult<()> { panic!("ran") });
        assert_eq!(read, Err(StoreError::Interrupted(Interruption::Cancelled)));
        let mut late = interactive();
        late.deadline = Some(Instant::now());
        let read = db.read(&late, |_| -> StoreResult<()> { panic!("ran") });
        assert_eq!(
            read,
            Err(StoreError::Interrupted(Interruption::DeadlineExceeded))
        );
    }

    /// Waits for a read behind a held pool, interrupts it, and checks it returns
    /// `Interrupted` while the pool is still held, that its job never ran and that the pool
    /// serves reads afterwards. Returns how long after the interruption fired (cancellation)
    /// or the call started (deadline) the caller returned.
    fn interrupt_a_waiting_read(tag: &str, stop: Stop) -> Duration {
        let scratch = Scratch::new(tag);
        let db = open(&scratch, 1);
        let (release, holder) = hold_reader(&db);
        let ran = Arc::new(AtomicBool::new(false));
        let (result_tx, result) = mpsc::channel();
        let (reader, flag) = (db.clone(), ran.clone());
        let started = Instant::now();
        let (context, fire) = stop.context(started);
        std::thread::spawn(move || {
            let outcome = reader.read(&context, |_| {
                flag.store(true, Ordering::SeqCst);
                Ok(())
            });
            result_tx.send((outcome, Instant::now())).ok();
        });
        wait_until("the read waits", || db.reader_waiters() == 1);
        let fired = Instant::now();
        fire();

        // The pool is still held, so the read cannot have been served.
        let (outcome, returned) = result.recv_timeout(PATIENCE).unwrap();
        assert_eq!(outcome, Err(StoreError::Interrupted(stop.reason())));
        assert_eq!(db.reader_waiters(), 0, "the waiter left the queue");
        finish(release, holder);
        assert!(!ran.load(Ordering::SeqCst), "the job ran");
        assert_eq!(count(&db), 0, "the pool still serves reads");
        match stop {
            Stop::Cancel => returned.duration_since(fired),
            Stop::Deadline(_) => returned.duration_since(started),
        }
    }

    #[test]
    fn a_waiting_reader_is_interrupted_promptly_by_cancellation_and_its_job_never_runs() {
        let took = interrupt_a_waiting_read("read-cancel", Stop::Cancel);
        // One poll interval, with ample room for a loaded test machine.
        assert!(took < Duration::from_secs(1), "took {took:?}");
    }

    #[test]
    fn a_waiting_reader_is_interrupted_at_its_deadline_and_its_job_never_runs() {
        let took = interrupt_a_waiting_read("read-deadline", Stop::Deadline(DEADLINE));
        assert!(
            took >= DEADLINE && took < DEADLINE + Duration::from_secs(1),
            "took {took:?}"
        );
    }

    #[test]
    fn a_released_reader_goes_to_the_waiter_the_policy_picks() {
        let scratch = Scratch::new("pool-fair");
        let db = open(&scratch, 1);
        let (release, holder) = hold_reader(&db);
        let order = Order::default();
        let mut waiting = Vec::new();
        for label in ["a1", "a2", "a3"] {
            waiting.push(queue_read(
                &db,
                cx(WorkClass::Interactive, Some(1)),
                label,
                &order,
            ));
        }
        waiting.push(queue_read(
            &db,
            cx(WorkClass::Background, Some(3)),
            "background",
            &order,
        ));
        waiting.push(queue_read(
            &db,
            cx(WorkClass::Interactive, Some(2)),
            "b1",
            &order,
        ));
        finish(release, holder);
        join_all(waiting);
        assert_eq!(taken(&order), ["a1", "b1", "a2", "a3", "background"]);
    }

    #[test]
    fn a_full_origin_waiter_queue_refuses_that_origin_while_another_origin_waits_and_reads() {
        let scratch = Scratch::new("pool-bound");
        let db = open_with(
            &scratch,
            DatabaseOptions {
                readers: 1,
                queue_capacity: 1,
                ..DatabaseOptions::default()
            },
        );
        let (release, holder) = hold_reader(&db);
        let order = Order::default();
        let a = || cx(WorkClass::Interactive, Some(1));
        let mut waiting = vec![queue_read(&db, a(), "a1", &order)];
        let refused = db.read(&a(), |_| -> StoreResult<()> { panic!("a refused job ran") });
        assert_eq!(refused, Err(StoreError::Busy));
        waiting.push(queue_read(
            &db,
            cx(WorkClass::Interactive, Some(2)),
            "b1",
            &order,
        ));
        finish(release, holder);
        join_all(waiting);
        assert_eq!(taken(&order), ["a1", "b1"]);
    }

    #[test]
    fn an_err_rolls_back_ok_commits_and_a_panic_rolls_back_without_stopping_the_writer() {
        let scratch = Scratch::new("tx");
        let db = open(&scratch, 1);
        let refused = db.write(&interactive(), |tx| {
            tx.execute("INSERT INTO log (n) VALUES (1)", []).store()?;
            Err::<(), _>(StoreError::Busy)
        });
        assert_eq!(refused, Err(StoreError::Busy));
        assert_eq!(count(&db), 0);

        let panicked = db.write(&interactive(), |tx| -> StoreResult<()> {
            tx.execute("INSERT INTO log (n) VALUES (2)", []).store()?;
            panic!("job failed");
        });
        assert!(
            matches!(panicked, Err(StoreError::Internal(_))),
            "{panicked:?}"
        );
        assert_eq!(count(&db), 0);

        db.write(&RequestContext::background(), |tx| {
            tx.execute("INSERT INTO log (n) VALUES (3)", []).store()
        })
        .unwrap();
        assert_eq!(rows(&db), [3]);
    }

    #[test]
    fn a_job_submitted_after_shutdown_is_an_error_not_a_hang() {
        let scratch = Scratch::new("shutdown");
        let db = open(&scratch, 1);
        db.shutdown_writer();
        let (result_tx, result) = mpsc::channel();
        let late = db.clone();
        std::thread::spawn(move || result_tx.send(late.write(&interactive(), |_| Ok(()))).ok());
        assert!(matches!(
            result.recv_timeout(PATIENCE),
            Ok(Err(StoreError::Io(_)))
        ));
        // Reads still work after the writer stopped.
        assert_eq!(count(&db), 0);
    }

    #[test]
    fn a_reader_waits_for_a_free_connection_when_all_are_busy() {
        let scratch = Scratch::new("pool");
        let db = open(&scratch, 1);
        let (release, holder) = hold_reader(&db);
        let order = Order::default();
        let waiter = queue_read(&db, interactive(), "waiter", &order);
        // It is queued and has not run while the only connection is leased.
        assert_eq!(db.reader_waiters(), 1);
        assert!(taken(&order).is_empty());
        finish(release, holder);
        waiter.join().unwrap().unwrap();
        assert_eq!(taken(&order), ["waiter"]);
    }

    #[test]
    fn wal_and_the_other_pragmas_apply_to_the_writer_and_every_reader() {
        let scratch = Scratch::new("pragmas");
        let db = open(&scratch, 2);
        type Pragmas = (String, i64, i64, i64, i64);
        fn pragmas(c: &Connection) -> StoreResult<Pragmas> {
            let get = |name: &str| -> StoreResult<i64> {
                c.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
                    .store()
            };
            let mode: String = c
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .store()?;
            Ok((
                mode,
                get("synchronous")?,
                get("foreign_keys")?,
                get("busy_timeout")?,
                get("query_only")?,
            ))
        }
        let writer = db.write(&interactive(), |tx| pragmas(tx)).unwrap();
        assert_eq!(writer, ("wal".to_owned(), 1, 1, 5000, 0));

        // Hold both readers at once so each one is checked.
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let (db, barrier) = (db.clone(), barrier.clone());
                std::thread::spawn(move || {
                    db.read(&interactive(), |c| {
                        barrier.wait();
                        pragmas(c)
                    })
                })
            })
            .collect();
        for reader in readers {
            let seen = reader.join().unwrap().unwrap();
            assert_eq!(seen, ("wal".to_owned(), 1, 1, 5000, 1));
        }
        let write_through_reader = db.read(&interactive(), |c| {
            c.execute("INSERT INTO log (n) VALUES (9)", [])
                .store()
                .map(drop)
        });
        assert!(write_through_reader.is_err());
    }

    #[test]
    fn a_batch_above_the_limit_is_refused_and_a_page_is_clamped() {
        assert_eq!(check_batch(0), Ok(()));
        assert_eq!(check_batch(BATCH_LIMIT), Ok(()));
        assert_eq!(
            check_batch(BATCH_LIMIT + 1),
            Err(StoreError::BatchTooLarge {
                items: BATCH_LIMIT + 1
            })
        );
        assert_eq!(page_limit(0), 0);
        assert_eq!(page_limit(PAGE_LIMIT), i64::from(PAGE_LIMIT));
        assert_eq!(page_limit(PAGE_LIMIT + 1), i64::from(PAGE_LIMIT));
        assert_eq!(page_limit(u32::MAX), i64::from(PAGE_LIMIT));
    }
}
