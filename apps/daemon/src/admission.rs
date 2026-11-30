//! Admission of requests: which call runs on the blocking pool next, machine-wide.
//!
//! Every call of every connection is admitted here under the share it names
//! ([`Share`]: its repository's anchor, so every worktree of a repository and every spelling of
//! a path in it are one share). The daemon runs at most [`RUNNING`] calls at once; one share
//! runs at most [`SHARE_RUNNING`] of them, and at most [`SHARE_WAITING`] more of its calls
//! wait, past which its next call is `busy` while other shares' calls are still admitted.
//! Calls whose share is not known before they run (their params do not parse, or they name a
//! workspace this daemon has not seen, or a path whose repository cannot be read from disk)
//! share one more share.
//!
//! The waiters are the daemon's one [`FairQueue`]: a freed thread goes to the next share in
//! round-robin order among those below their limit, so one share's backlog delays another's
//! next call by at most one call per other waiting share. A call starts at once when its share
//! has no waiter and both limits allow it, so no one is passed over.
//!
//! Inside the operation, the store's queues and the memory budget take turns by the same
//! repository once the operation knows it (`RequestContext::for_repository`).
//!
//! A share's state is removed when it has nothing running or waiting, so the bookkeeping is
//! bounded by the calls admitted.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crosscut_contracts::error::DomainError;
use crosscut_contracts::fair::{FairPolicy, FairQueue, Ticket};
use crosscut_contracts::resource::{Share, WorkClass};
use tokio::sync::oneshot;

/// Calls running on the blocking pool at once, across every connection.
pub const RUNNING: usize = 32;
/// Calls one share runs at once.
pub const SHARE_RUNNING: usize = RUNNING / 4;
/// Calls of one share waiting for a thread; one more is answered `busy`.
pub const SHARE_WAITING: usize = 120;
/// Calls one connection holds, resolving, waiting or running; one more is `busy`. A bound on
/// what one client can make the daemon hold, not a turn: turns are taken by share.
pub const CONNECTION_CALLS: usize = 256;

/// `None` is the share of calls whose own is not known.
type Key = Option<Share>;

struct State {
    running: usize,
    /// Running calls per share, for shares running any.
    per_share: HashMap<Key, usize>,
    waiting: FairQueue<oneshot::Sender<Thread>, Key>,
}

impl State {
    fn may_start(&self, key: &Key) -> bool {
        self.running < RUNNING && self.per_share.get(key).copied().unwrap_or(0) < SHARE_RUNNING
    }

    fn start(&mut self, key: Key) {
        self.running += 1;
        *self.per_share.entry(key).or_default() += 1;
    }

    fn stop(&mut self, key: &Key) {
        self.running -= 1;
        if let Some(count) = self.per_share.get_mut(key) {
            *count -= 1;
            if *count == 0 {
                self.per_share.remove(key);
            }
        }
    }

    /// The next waiter that may start: the next share in turn among those below their limit.
    fn grant_next(&mut self) -> Option<(Key, oneshot::Sender<Thread>)> {
        if self.running >= RUNNING {
            return None;
        }
        let per_share = &self.per_share;
        let (ticket, sender) = self
            .waiting
            .pop_where(|key| per_share.get(key).copied().unwrap_or(0) < SHARE_RUNNING)?;
        let key = ticket.origin();
        self.start(key);
        Some((key, sender))
    }
}

/// The daemon's admission of calls. Clones share it.
#[derive(Clone)]
pub struct Admission(Arc<Mutex<State>>);

impl Default for Admission {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(State {
            running: 0,
            per_share: HashMap::new(),
            waiting: FairQueue::new(FairPolicy {
                capacity: SHARE_WAITING,
                // Every call is interactive; the background turn never comes up.
                background_turn_after: 1,
            }),
        })))
    }
}

impl Admission {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding the lock; a poisoned lock still holds valid counts.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Waits for a thread for a call under `share`, or refuses it with `busy` at once when
    /// that share already has [`SHARE_WAITING`] calls waiting. Dropping the wait leaves the
    /// queue.
    pub async fn thread(&self, share: Option<Share>) -> Result<Thread, DomainError> {
        let (ticket, receiver) = {
            let mut state = self.lock();
            // Waiters queue only while they may not start, and every release starts each one
            // that then may, so starting here passes no one over.
            if !state.waiting.waits(WorkClass::Interactive, &share) && state.may_start(&share) {
                state.start(share);
                return Ok(Thread {
                    admission: self.clone(),
                    key: Some(share),
                });
            }
            let (sender, receiver) = oneshot::channel();
            let ticket = state
                .waiting
                .push(WorkClass::Interactive, share, sender)
                .map_err(|_| {
                    DomainError::Busy(format!(
                        "{SHARE_WAITING} calls of this repository are already waiting for a thread"
                    ))
                })?;
            (ticket, receiver)
        };
        let _withdraw = Withdraw {
            admission: self,
            ticket,
        };
        Ok(receiver
            .await
            .expect("a waiting ticket is granted or withdrawn, never dropped"))
    }

    /// Returns a thread of `freed` and starts every waiter that may now start. Threads are
    /// sent outside the lock; one whose waiter left after it was chosen comes back and is
    /// passed on again.
    fn release(&self, freed: Key) {
        let mut freed = vec![freed];
        while !freed.is_empty() {
            let grants = {
                let mut state = self.lock();
                for key in freed.drain(..) {
                    state.stop(&key);
                }
                let mut grants = Vec::new();
                while let Some(grant) = state.grant_next() {
                    grants.push(grant);
                }
                grants
            };
            for (key, sender) in grants {
                let thread = Thread {
                    admission: self.clone(),
                    key: Some(key),
                };
                if let Err(mut thread) = sender.send(thread) {
                    freed.push(thread.key.take().expect("an unsent thread has its share"));
                }
            }
        }
    }

    #[cfg(test)]
    fn counts(&self) -> (usize, usize, usize) {
        let state = self.lock();
        (state.running, state.per_share.len(), state.waiting.len())
    }
}

/// Removes a ticket from the queue unless it was already granted.
struct Withdraw<'a> {
    admission: &'a Admission,
    ticket: Ticket<Key>,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.admission.lock().waiting.remove(self.ticket);
    }
}

/// One of the daemon's threads, held by a running call. Dropping it passes it on.
pub struct Thread {
    admission: Admission,
    key: Option<Key>,
}

impl Drop for Thread {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.admission.release(key);
        }
    }
}

/// The calls one connection holds, up to [`CONNECTION_CALLS`].
#[derive(Clone, Default)]
pub struct Places(Arc<AtomicUsize>);

impl Places {
    /// A place, or `None` when the connection holds all it may.
    pub fn take(&self) -> Option<Place> {
        self.0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                (held < CONNECTION_CALLS).then_some(held + 1)
            })
            .ok()?;
        Some(Place(self.clone()))
    }
}

/// A call's place among its connection's. Dropping it frees the place.
pub struct Place(Places);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use crosscut_contracts::scope::RootIdentity;
    use tokio::task::JoinHandle;

    fn share(n: u128) -> Option<Share> {
        Some(Share::Repository(RootIdentity {
            volume_serial: 1,
            file_id: n,
            created_ticks: 0,
        }))
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    async fn hold(admission: &Admission, n: u128, count: usize) -> Vec<Thread> {
        let mut held = Vec::new();
        for _ in 0..count {
            let thread = tokio::time::timeout(Duration::from_secs(1), admission.thread(share(n)))
                .await
                .unwrap_or_else(|_| panic!("share {n} could not start"))
                .unwrap();
            held.push(thread);
        }
        held
    }

    fn wait(admission: &Admission, n: u128) -> JoinHandle<Result<Thread, DomainError>> {
        let admission = admission.clone();
        tokio::spawn(async move { admission.thread(share(n)).await })
    }

    async fn granted(waiting: &mut JoinHandle<Result<Thread, DomainError>>) -> Option<Thread> {
        match tokio::time::timeout(Duration::from_millis(50), waiting).await {
            Ok(thread) => Some(thread.unwrap().unwrap()),
            Err(_) => None,
        }
    }

    #[test]
    fn a_share_runs_its_limit_and_a_freed_thread_goes_round_robin_to_shares_below_theirs() {
        block_on(async {
            let admission = Admission::default();
            let mut first = hold(&admission, 1, SHARE_RUNNING).await;
            let mut over = wait(&admission, 1);
            assert!(
                granted(&mut over).await.is_none(),
                "a share ran past its limit"
            );
            // Other shares fill the rest of the daemon's threads.
            let mut rest = Vec::new();
            for n in 0..(RUNNING - SHARE_RUNNING) as u128 / SHARE_RUNNING as u128 {
                rest.push(hold(&admission, 10 + n, SHARE_RUNNING).await);
            }
            let mut idle = wait(&admission, 99);
            assert!(
                granted(&mut idle).await.is_none(),
                "the daemon ran past its limit"
            );
            // A thread freed by another share goes to the share below its limit, not to
            // share 1, which is still at its own.
            rest[0].pop();
            let _idle = granted(&mut idle)
                .await
                .expect("the waiting share was passed over");
            assert!(granted(&mut over).await.is_none());
            first.pop();
            assert!(granted(&mut over).await.is_some());
        });
    }

    #[test]
    fn a_share_past_its_waiting_limit_is_busy_and_another_is_still_admitted() {
        block_on(async {
            let admission = Admission::default();
            let _running = hold(&admission, 1, SHARE_RUNNING).await;
            let mut waiting: Vec<_> = (0..SHARE_WAITING).map(|_| wait(&admission, 1)).collect();
            tokio::time::sleep(Duration::from_millis(50)).await;
            let refused = admission.thread(share(1)).await;
            assert!(matches!(refused, Err(DomainError::Busy(_))));
            assert!(admission.thread(share(2)).await.is_ok());
            for call in &mut waiting {
                call.abort();
            }
            for call in waiting {
                assert!(call.await.is_err_and(|e| e.is_cancelled()));
            }
            assert_eq!(admission.counts().2, 0, "a withdrawn waiter stayed queued");
        });
    }

    #[test]
    fn a_thread_granted_to_a_waiter_that_then_leaves_goes_to_the_next_and_all_is_forgotten() {
        block_on(async {
            let admission = Admission::default();
            let mut held = hold(&admission, 1, SHARE_RUNNING).await;
            let mut first = wait(&admission, 1);
            let mut next = wait(&admission, 1);
            assert!(granted(&mut first).await.is_none());
            assert!(granted(&mut next).await.is_none());
            held.pop();
            first.abort();
            assert!(first.await.is_err_and(|e| e.is_cancelled()));
            let next = granted(&mut next)
                .await
                .expect("a thread sent to a waiter that left was lost");
            drop(next);
            drop(held);
            assert_eq!(admission.counts(), (0, 0, 0));
        });
    }

    #[test]
    fn a_connection_holds_its_places_and_no_more() {
        let places = Places::default();
        let held: Vec<_> = (0..CONNECTION_CALLS)
            .map(|_| places.take().unwrap())
            .collect();
        assert!(places.take().is_none());
        drop(held);
        assert!(places.take().is_some());
    }
}
