//! The threads and places of one connection, shared fairly across the scopes its calls name.
//!
//! A call takes a place when it arrives and a thread when it runs. One connection has
//! [`CALLS_IN_FLIGHT`] places and [`CALLS_RUNNING`] threads. One scope ([`CallScope`]) holds at
//! most [`SCOPE_IN_FLIGHT`] places and [`SCOPE_RUNNING`] threads, half of each. Scopes that
//! already run calls share all but [`RESERVED_RUNNING`] threads, which only a scope running
//! nothing may take. So however many scopes are busy, a call in a scope running nothing starts
//! at once unless that many other such scopes have just spent the reserve. A freed thread goes
//! to the waiting scope running the fewest calls, and among equals to the one that has waited
//! longest. Calls that name no scope (their params do not parse, so they fail at once) share
//! one more scope.
//!
//! A scope is what a call names, not its repository: two worktrees of one repository are two
//! scopes. Inside the operation the repository's own fair queues (`RequestContext::origin`)
//! take over once it is known. Those take turns round-robin without bounding running work;
//! this scheduler must also count and cap each scope's running calls, which is why it is a
//! type of its own rather than another use of the store's fair queue.
//!
//! Every scope's state is removed when it has nothing placed, running or waiting, so a
//! connection's bookkeeping is bounded by its places, whatever scopes its calls name.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use crosscut_protocol::CallScope;
use tokio::sync::oneshot;

/// Calls of one connection running on the blocking pool at once.
pub const CALLS_RUNNING: usize = 16;
/// Calls of one connection running or waiting for a thread; one more is answered `busy`.
pub const CALLS_IN_FLIGHT: usize = 256;
/// Threads one scope may hold of its connection's [`CALLS_RUNNING`].
pub const SCOPE_RUNNING: usize = CALLS_RUNNING / 2;
/// Threads of [`CALLS_RUNNING`] that only a scope running nothing may take.
pub const RESERVED_RUNNING: usize = CALLS_RUNNING / 4;
/// Places one scope may hold of its connection's [`CALLS_IN_FLIGHT`]; one more is `busy`.
pub const SCOPE_IN_FLIGHT: usize = CALLS_IN_FLIGHT / 2;

type Key = Option<CallScope>;

/// Whether a scope running `scope_running` calls may start one more while its connection
/// runs `running`.
fn may_start(running: usize, scope_running: usize) -> bool {
    if scope_running == 0 {
        running < CALLS_RUNNING
    } else {
        scope_running < SCOPE_RUNNING && running < CALLS_RUNNING - RESERVED_RUNNING
    }
}

#[derive(Default)]
struct Scope {
    placed: usize,
    running: usize,
    /// Tickets in arrival order, each with the channel its thread is sent on.
    waiting: VecDeque<(u64, oneshot::Sender<Thread>)>,
}

impl Scope {
    fn is_empty(&self) -> bool {
        self.placed == 0 && self.running == 0 && self.waiting.is_empty()
    }
}

#[derive(Default)]
struct State {
    placed: usize,
    running: usize,
    next_ticket: u64,
    scopes: HashMap<Key, Scope>,
}

impl State {
    fn drop_if_empty(&mut self, key: &Key) {
        if self.scopes.get(key).is_some_and(Scope::is_empty) {
            self.scopes.remove(key);
        }
    }

    /// Takes a thread for the next waiter that may start, if any: the scope running the
    /// fewest calls, then the one that has waited longest.
    fn grant_next(&mut self) -> Option<(Key, oneshot::Sender<Thread>)> {
        let running = self.running;
        let key = self
            .scopes
            .iter()
            .filter(|(_, scope)| may_start(running, scope.running))
            .filter_map(|(key, scope)| {
                let (ticket, _) = scope.waiting.front()?;
                Some(((scope.running, *ticket), key))
            })
            .min_by_key(|(order, _)| *order)
            .map(|(_, key)| key.clone())?;
        let scope = self.scopes.get_mut(&key)?;
        let (_, sender) = scope.waiting.pop_front()?;
        scope.running += 1;
        self.running += 1;
        Some((key, sender))
    }
}

/// The places and threads of one connection.
#[derive(Clone, Default)]
pub struct Turns(Arc<Mutex<State>>);

impl Turns {
    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing panics while holding the lock; a poisoned lock still holds valid counts.
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A place for a call naming `scope`, or `None` when the connection or that scope holds
    /// all it may, which the transport answers `busy`.
    pub fn admit(&self, scope: Option<CallScope>) -> Option<Place> {
        let mut guard = self.lock();
        let state = &mut *guard;
        if state.placed >= CALLS_IN_FLIGHT {
            return None;
        }
        let entry = state.scopes.entry(scope.clone()).or_default();
        if entry.placed >= SCOPE_IN_FLIGHT {
            return None;
        }
        entry.placed += 1;
        state.placed += 1;
        Some(Place {
            turns: self.clone(),
            key: scope,
        })
    }

    /// Returns a thread of `freed` and starts every waiter that may now start, so no waiter is
    /// ever left queued while it may start. Threads are sent outside the lock; one whose
    /// waiter left after it was chosen comes back and is passed on again.
    fn release(&self, freed: Key) {
        let mut freed = vec![freed];
        while !freed.is_empty() {
            let grants = {
                let mut guard = self.lock();
                let state = &mut *guard;
                for key in &freed {
                    state.running -= 1;
                    if let Some(scope) = state.scopes.get_mut(key) {
                        scope.running -= 1;
                    }
                }
                let mut grants = Vec::new();
                while let Some(grant) = state.grant_next() {
                    grants.push(grant);
                }
                for key in freed.drain(..) {
                    state.drop_if_empty(&key);
                }
                grants
            };
            for (key, sender) in grants {
                let thread = Thread {
                    turns: self.clone(),
                    key: Some(key),
                };
                if let Err(mut thread) = sender.send(thread) {
                    freed.push(thread.key.take().expect("an unsent thread has its scope"));
                }
            }
        }
    }
}

/// A call's place among its connection's. Dropping it frees the place.
pub struct Place {
    turns: Turns,
    key: Key,
}

impl Place {
    /// Waits for a thread for this call. Dropping the wait leaves the queue.
    pub async fn thread(&self) -> Thread {
        let (ticket, receiver) = {
            let mut guard = self.turns.lock();
            let state = &mut *guard;
            let ticket = state.next_ticket;
            state.next_ticket += 1;
            let running = state.running;
            let scope = state
                .scopes
                .get_mut(&self.key)
                .expect("a place keeps its scope");
            // Waiters queue only while they may not start, and every release starts each one
            // that then may, so starting here passes no one over.
            if scope.waiting.is_empty() && may_start(running, scope.running) {
                scope.running += 1;
                state.running += 1;
                return Thread {
                    turns: self.turns.clone(),
                    key: Some(self.key.clone()),
                };
            }
            let (sender, receiver) = oneshot::channel();
            scope.waiting.push_back((ticket, sender));
            (ticket, receiver)
        };
        let _withdraw = Withdraw {
            turns: &self.turns,
            key: &self.key,
            ticket,
        };
        receiver
            .await
            .expect("a waiting ticket is granted or withdrawn, never dropped")
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut state = self.turns.lock();
        state.placed -= 1;
        if let Some(scope) = state.scopes.get_mut(&self.key) {
            scope.placed -= 1;
        }
        state.drop_if_empty(&self.key);
    }
}

/// Removes a ticket from its queue unless it was already granted.
struct Withdraw<'a> {
    turns: &'a Turns,
    key: &'a Key,
    ticket: u64,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        let mut state = self.turns.lock();
        if let Some(scope) = state.scopes.get_mut(self.key) {
            scope.waiting.retain(|(ticket, _)| *ticket != self.ticket);
        }
    }
}

/// One of the connection's threads, held by a running call. Dropping it passes it on.
pub struct Thread {
    turns: Turns,
    key: Option<Key>,
}

impl Drop for Thread {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.turns.release(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use crosscut_contracts::scope::WorkspaceId;
    use tokio::task::JoinHandle;

    type Grant = (Place, Thread);

    fn scope(n: u128) -> Option<CallScope> {
        Some(CallScope::Workspace(WorkspaceId(n)))
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    async fn run(turns: &Turns, scope: Option<CallScope>) -> Grant {
        let place = turns.admit(scope).expect("a place");
        let thread = place.thread().await;
        (place, thread)
    }

    /// Runs `count` calls in each listed scope, in order, and holds them.
    async fn hold(turns: &Turns, scopes: &[(u128, usize)]) -> Vec<(u128, Grant)> {
        let mut held = Vec::new();
        for &(n, count) in scopes {
            for _ in 0..count {
                let grant = tokio::time::timeout(Duration::from_secs(1), run(turns, scope(n)))
                    .await
                    .unwrap_or_else(|_| panic!("scope {n} could not start"));
                held.push((n, grant));
            }
        }
        held
    }

    /// Ends one held call of scope `n`.
    fn end_one(held: &mut Vec<(u128, Grant)>, n: u128) {
        let index = held.iter().position(|(m, _)| *m == n).unwrap();
        drop(held.remove(index));
    }

    fn wait(turns: &Turns, scope: Option<CallScope>) -> JoinHandle<Grant> {
        let place = turns.admit(scope).expect("a place");
        tokio::spawn(async move {
            let thread = place.thread().await;
            (place, thread)
        })
    }

    /// The grant if `waiting` gets its thread within a short time. The caller holds it.
    async fn granted(waiting: &mut JoinHandle<Grant>) -> Option<Grant> {
        match tokio::time::timeout(Duration::from_millis(50), waiting).await {
            Ok(grant) => Some(grant.unwrap()),
            Err(_) => None,
        }
    }

    #[test]
    fn one_scope_runs_half_the_threads_and_another_runs_beside_it() {
        block_on(async {
            let turns = Turns::default();
            let mut held = hold(&turns, &[(1, SCOPE_RUNNING)]).await;
            let mut over = wait(&turns, scope(1));
            assert!(
                granted(&mut over).await.is_none(),
                "a scope ran past its share"
            );
            let mut other = wait(&turns, scope(2));
            let _other = granted(&mut other)
                .await
                .expect("another scope waited behind a full one");
            // The first scope's freed thread goes to its own waiter.
            end_one(&mut held, 1);
            assert!(granted(&mut over).await.is_some());
        });
    }

    #[test]
    fn two_busy_scopes_leave_threads_for_scopes_running_nothing() {
        block_on(async {
            let turns = Turns::default();
            let shared = CALLS_RUNNING - RESERVED_RUNNING;
            // Two busy scopes take what the busy may share: one its half, the other the rest.
            let _held = hold(&turns, &[(1, SCOPE_RUNNING), (2, shared - SCOPE_RUNNING)]).await;
            let mut busier = wait(&turns, scope(2));
            assert!(
                granted(&mut busier).await.is_none(),
                "a busy scope took the reserve"
            );
            // Each scope running nothing still starts at once, until the reserve is spent.
            let mut idle = Vec::new();
            for n in 0..RESERVED_RUNNING as u128 {
                let mut call = wait(&turns, scope(10 + n));
                let grant = granted(&mut call)
                    .await
                    .expect("a scope running nothing waited behind busy scopes");
                idle.push(grant);
            }
            // A second call in one of them is a busy scope's call, and so is the next idle
            // scope's once every thread is held.
            let mut second = wait(&turns, scope(10));
            assert!(granted(&mut second).await.is_none());
            let mut late = wait(&turns, scope(20));
            assert!(
                granted(&mut late).await.is_none(),
                "the connection ran past its limit"
            );
            // A freed reserved thread goes to the scope running nothing.
            idle.pop();
            assert!(granted(&mut late).await.is_some());
            assert!(granted(&mut second).await.is_none());
        });
    }

    #[test]
    fn a_freed_thread_goes_to_the_waiting_scope_running_fewest() {
        block_on(async {
            let turns = Turns::default();
            let shared = CALLS_RUNNING - RESERVED_RUNNING;
            // The busy share is full: scope 1 runs 8, scope 2 runs 3 and scope 3 runs 1.
            let mut held = hold(
                &turns,
                &[(1, SCOPE_RUNNING), (2, shared - SCOPE_RUNNING - 1), (3, 1)],
            )
            .await;
            // Scope 2 waits first and scope 3 after it, but scope 3 runs fewer.
            let mut second = wait(&turns, scope(2));
            let mut third = wait(&turns, scope(3));
            assert!(granted(&mut second).await.is_none());
            assert!(granted(&mut third).await.is_none());
            end_one(&mut held, 1);
            let _third = granted(&mut third)
                .await
                .expect("the scope running fewest was passed over");
            assert!(granted(&mut second).await.is_none());
            end_one(&mut held, 1);
            assert!(granted(&mut second).await.is_some());
        });
    }

    #[test]
    fn equal_scopes_take_turns_in_the_order_they_waited() {
        block_on(async {
            let turns = Turns::default();
            let shared = CALLS_RUNNING - RESERVED_RUNNING;
            let mut held = hold(
                &turns,
                &[
                    (1, SCOPE_RUNNING),
                    (2, shared - SCOPE_RUNNING - 2),
                    (3, 1),
                    (4, 1),
                ],
            )
            .await;
            let mut later = wait(&turns, scope(4));
            assert!(granted(&mut later).await.is_none());
            let mut earlier = wait(&turns, scope(3));
            assert!(granted(&mut earlier).await.is_none());
            end_one(&mut held, 1);
            let _first = granted(&mut later)
                .await
                .expect("the longest waiter goes first");
            assert!(granted(&mut earlier).await.is_none());
        });
    }

    /// Fills every thread: the busy share and then the reserve, one call per idle scope.
    async fn fill(turns: &Turns) -> Vec<(u128, Grant)> {
        let shared = CALLS_RUNNING - RESERVED_RUNNING;
        let mut scopes = vec![(1, SCOPE_RUNNING), (2, shared - SCOPE_RUNNING)];
        scopes.extend((0..RESERVED_RUNNING as u128).map(|n| (10 + n, 1)));
        hold(turns, &scopes).await
    }

    #[test]
    fn a_withdrawn_waiter_is_never_granted_and_its_scope_is_forgotten() {
        block_on(async {
            let turns = Turns::default();
            let mut held = fill(&turns).await;
            let mut gone = wait(&turns, scope(30));
            assert!(granted(&mut gone).await.is_none());
            gone.abort();
            assert!(gone.await.is_err_and(|e| e.is_cancelled()));
            let mut kept = wait(&turns, scope(31));
            assert!(granted(&mut kept).await.is_none());
            end_one(&mut held, 1);
            let kept = granted(&mut kept)
                .await
                .expect("the thread went to a withdrawn waiter");
            drop(kept);
            drop(held);
            let state = turns.lock();
            assert_eq!((state.placed, state.running), (0, 0));
            assert!(state.scopes.is_empty(), "a scope with nothing left is kept");
        });
    }

    #[test]
    fn a_thread_granted_to_a_waiter_that_then_leaves_goes_to_the_next() {
        block_on(async {
            let turns = Turns::default();
            let mut held = fill(&turns).await;
            let mut first = wait(&turns, scope(30));
            assert!(granted(&mut first).await.is_none());
            let mut next = wait(&turns, scope(31));
            assert!(granted(&mut next).await.is_none());
            // The thread is sent to the first waiter, which leaves before it ever reads it.
            end_one(&mut held, 1);
            first.abort();
            assert!(first.await.is_err_and(|e| e.is_cancelled()));
            let _next = granted(&mut next)
                .await
                .expect("a thread sent to a waiter that left was lost");
            let state = turns.lock();
            assert_eq!(state.running, CALLS_RUNNING);
        });
    }

    #[test]
    fn one_scope_holds_half_the_places_and_the_connection_all_of_them() {
        let turns = Turns::default();
        let first: Vec<_> = (0..SCOPE_IN_FLIGHT)
            .map(|_| turns.admit(scope(1)).unwrap())
            .collect();
        assert!(
            turns.admit(scope(1)).is_none(),
            "a scope took more than half"
        );
        let second: Vec<_> = (0..CALLS_IN_FLIGHT - SCOPE_IN_FLIGHT)
            .map(|_| turns.admit(scope(2)).unwrap())
            .collect();
        assert!(
            turns.admit(scope(3)).is_none(),
            "the connection took more than all"
        );
        assert!(turns.admit(None).is_none());
        drop(first);
        assert!(turns.admit(scope(3)).is_some());
        drop(second);
        assert!(turns.lock().scopes.is_empty());
    }
}
