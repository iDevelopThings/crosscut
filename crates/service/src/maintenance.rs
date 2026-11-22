//! The maintenance scheduler: the store's upkeep as background work the daemon schedules,
//! never on a request's path ([ADR 0002 §7](../../../docs/decisions/0002-identity-transport-and-backends.md#7-index-storage-details)).
//!
//! **A cycle**, every [`MaintenanceOptions::interval`]:
//!
//! 1. Registry upkeep ([`WorkspaceLifecycle::maintain`]) until it has nothing more to do:
//!    retire workspaces whose checkout is gone, drain what the store keeps for the retired
//!    ones, prune the drained records.
//! 2. The base sweep ([`Indexer::sweep_bases`]) until no unreferenced base is left.
//! 3. The fact sweep ([`Indexer::sweep_facts`]) to the end of the facts. After the bases, so
//!    the facts only a collected base referred to go in the same cycle.
//!
//! Every step is one bounded call under a background context, and the scheduler pauses
//! between steps, so a cycle never holds the store's writer for long and interactive work
//! goes first. [`Maintenance::stop`] interrupts the step running and ends the thread before
//! the next one. Everything a stopped cycle leaves is in the store (a retired record names
//! what remains), so the next cycle, in this process or the next, continues it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::resource::{CancelSignal, RequestContext};
use crosscut_contracts::scope::Timestamp;
use crosscut_contracts::store::PAGE_LIMIT;
use crosscut_contracts::workspace::WorkspaceLifecycle;

use crate::indexer::Indexer;

#[derive(Clone, Debug)]
pub struct MaintenanceOptions {
    /// From the start of one cycle to the start of the next. The first cycle starts after
    /// `first`.
    pub interval: Duration,
    /// Before the first cycle, so a daemon starting for a request serves it first.
    pub first: Duration,
    /// Between two steps of a cycle.
    pub pause: Duration,
    /// Fact records examined, and base entries deleted, by one sweep step. Clamped to
    /// `1..=PAGE_LIMIT`.
    pub sweep_limit: u32,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(60 * 60),
            first: Duration::from_secs(60),
            pause: Duration::from_millis(20),
            sweep_limit: PAGE_LIMIT,
        }
    }
}

pub use crosscut_contracts::manage::CycleReport;
use crosscut_contracts::manage::{Change, ChangeSink, Notifier};

/// Runs maintenance cycles on a thread of its own until stopped.
pub struct Maintenance {
    lifecycle: Arc<dyn WorkspaceLifecycle>,
    indexer: Option<Arc<Indexer>>,
    options: MaintenanceOptions,
    stop: Arc<Stop>,
    state: Mutex<State>,
    changed: Condvar,
    /// Where cycle ends go.
    changes: Notifier,
}

#[derive(Default)]
struct State {
    /// Cycles ended, whether completed or not.
    cycles: u64,
    last: Option<CycleReport>,
    last_ended_at: Option<Timestamp>,
    running: bool,
    /// A cycle is running now.
    in_cycle: bool,
    /// A client asked for a cycle now: the wait before the next one ends.
    requested: bool,
}

/// Where the scheduler stands, for [`crosscut_contracts::manage::Management::maintenance`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SchedulerState {
    pub running: bool,
    pub in_cycle: bool,
    pub cycles: u64,
    pub last: Option<CycleReport>,
    pub last_ended_at: Option<Timestamp>,
}

impl Maintenance {
    /// Starts the scheduler. Without an indexer, only registry upkeep runs.
    pub fn start(
        lifecycle: Arc<dyn WorkspaceLifecycle>,
        indexer: Option<Arc<Indexer>>,
        options: MaintenanceOptions,
    ) -> Result<Arc<Self>, DomainError> {
        let maintenance = Arc::new(Self {
            lifecycle,
            indexer,
            options,
            stop: Arc::default(),
            state: Mutex::new(State {
                running: true,
                ..State::default()
            }),
            changed: Condvar::new(),
            changes: Notifier::default(),
        });
        let running = maintenance.clone();
        std::thread::Builder::new()
            .name("crosscut-maintenance".into())
            .spawn(move || running.run())
            .map_err(|e| DomainError::Internal(format!("cannot start maintenance: {e}")))?;
        Ok(maintenance)
    }

    /// Interrupts the step running and ends the scheduler before the next one.
    pub fn stop(&self) {
        self.stop.0.store(true, Ordering::Relaxed);
        let _state = lock(&self.state);
        self.changed.notify_all();
    }

    /// Waits until `cycles` cycles have ended, or the scheduler has, or `timeout` passes.
    /// Returns the report of the last cycle that ended, if any.
    pub fn wait_for(&self, cycles: u64, timeout: Duration) -> Option<CycleReport> {
        let until = Instant::now() + timeout;
        let mut state = lock(&self.state);
        while state.cycles < cycles && state.running {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        state.last.clone()
    }

    /// Sends each cycle's end to `sink`.
    pub fn notify_to(&self, sink: Arc<dyn ChangeSink>) {
        self.changes.set(sink);
    }

    /// Where the scheduler stands.
    pub fn state(&self) -> SchedulerState {
        let state = lock(&self.state);
        SchedulerState {
            running: state.running,
            in_cycle: state.in_cycle,
            cycles: state.cycles,
            last: state.last.clone(),
            last_ended_at: state.last_ended_at,
        }
    }

    pub fn interval(&self) -> Duration {
        self.options.interval
    }

    /// Asks for a cycle now and waits until one that started after the request has ended,
    /// or the scheduler has. A cycle already running finishes first; the requested one
    /// follows it at once. Cancelling `cx` ends the wait and leaves the request standing.
    pub fn run_now(&self, cx: &RequestContext) -> Result<SchedulerState, DomainError> {
        let target = {
            let mut state = lock(&self.state);
            if !state.running {
                return Err(DomainError::Internal(
                    "the maintenance scheduler has stopped".into(),
                ));
            }
            state.requested = true;
            self.changed.notify_all();
            // The cycle running now started before the request, so the one after it counts.
            state.cycles + if state.in_cycle { 2 } else { 1 }
        };
        let mut state = lock(&self.state);
        while state.cycles < target && state.running {
            cx.check()?;
            state = self
                .changed
                .wait_timeout(state, RequestContext::POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        Ok(self.state())
    }

    /// Waits until the scheduler's thread has ended, or `timeout` passes. Whether it has.
    pub fn wait_stopped(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut state = lock(&self.state);
        while state.running {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn run(&self) {
        // Marks the scheduler ended however the thread ends, a panic included, so no waiter
        // waits for a thread that is gone.
        struct Ended<'a>(&'a Maintenance);
        impl Drop for Ended<'_> {
            fn drop(&mut self) {
                lock(&self.0.state).running = false;
                self.0.changed.notify_all();
            }
        }
        let _ended = Ended(self);
        let mut wait = self.options.first;
        while self.sleep(wait) {
            let started = Instant::now();
            {
                let mut state = lock(&self.state);
                state.in_cycle = true;
                state.requested = false;
            }
            let report = self.cycle();
            if let Some(error) = &report.failed
                && !self.stopped()
            {
                eprintln!("crosscutd: maintenance stopped early: {error}");
            }
            {
                let mut state = lock(&self.state);
                state.cycles += 1;
                state.last = Some(report);
                state.last_ended_at = Some(now());
                state.in_cycle = false;
                self.changed.notify_all();
            }
            self.changes.send(Change::Maintenance);
            wait = self.options.interval.saturating_sub(started.elapsed());
        }
    }

    /// Waits `period` unless stopped first, or a cycle is asked for. Whether to go on.
    fn sleep(&self, period: Duration) -> bool {
        let until = Instant::now() + period;
        let mut state = lock(&self.state);
        loop {
            if self.stopped() {
                return false;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() || state.requested {
                return true;
            }
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    fn cycle(&self) -> CycleReport {
        let mut report = CycleReport::default();
        if let Err(error) = self.steps(&mut report) {
            // The first failure is the one to report.
            report.failed.get_or_insert(error);
        }
        report
    }

    fn steps(&self, report: &mut CycleReport) -> Result<(), DomainError> {
        let cx = RequestContext {
            cancel: self.stop.clone(),
            ..RequestContext::background()
        };
        // A failure of registry upkeep is reported, and the sweeps still run.
        loop {
            match self.lifecycle.maintain(&cx) {
                Ok(step) => {
                    report.retired += step.retired;
                    report.pruned.extend(step.pruned);
                    if !step.more {
                        break;
                    }
                }
                Err(DomainError::Cancelled) => return Err(DomainError::Cancelled),
                Err(error) => {
                    report.failed = Some(error);
                    break;
                }
            }
            self.pause()?;
        }
        let Some(indexer) = &self.indexer else {
            return Ok(());
        };
        let limit = self.options.sweep_limit.clamp(1, PAGE_LIMIT);
        loop {
            self.pause()?;
            if indexer.sweep_bases(&cx, limit)? {
                report.bases_swept = true;
                break;
            }
        }
        let mut after = None;
        loop {
            self.pause()?;
            let sweep = indexer.sweep_facts(&cx, after, limit)?;
            report.facts_deleted += u64::from(sweep.deleted);
            match sweep.next {
                Some(next) => after = Some(next),
                None => return Ok(()),
            }
        }
    }

    /// Lets other work at the store between two steps, unless stopped.
    fn pause(&self) -> Result<(), DomainError> {
        if !self.sleep(self.options.pause) {
            return Err(DomainError::Cancelled);
        }
        Ok(())
    }
}

/// The scheduler's cancellation, set by [`Maintenance::stop`].
#[derive(Default)]
struct Stop(AtomicBool);

impl CancelSignal for Stop {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn cancelled(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            while !self.is_cancelled() {
                std::thread::sleep(RequestContext::POLL);
            }
        })
    }
}

/// Wall-clock time of a report. Not injected: no decision reads it.
fn now() -> Timestamp {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        });
    Timestamp(millis)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
