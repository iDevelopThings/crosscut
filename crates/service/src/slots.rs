//! A fixed number of slots handed out interactive first and fairly by repository, with a
//! guaranteed background turn. Index passes share one set for extraction (ADR 0006 §4); each
//! semantic worker has one for its concurrent requests (ADR 0003 §4).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crosscut_contracts::resource::RequestContext;
use crosscut_contracts::scope::RepositoryId;

/// Interactive turns granted in a row while background work waits, before a background turn
/// is guaranteed.
pub(crate) const INTERACTIVE_RUN: u32 = 3;

/// Longest a waiter sleeps between two checks of its request.
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Interactive waiters go first, taking turns by repository; background waiters take the
/// rest, with a guaranteed turn after [`INTERACTIVE_RUN`] interactive grants in a row, so
/// one repository's burst never holds up another's call and an interactive flood never
/// starves background work.
pub(crate) struct Slots {
    state: Mutex<SlotState>,
    returned: Condvar,
}

struct SlotState {
    free: usize,
    next_ticket: u64,
    /// Waiters in arrival order.
    waiting: Vec<Ticket>,
    /// When each repository was last granted a slot, by grant count.
    served: HashMap<Option<RepositoryId>, u64>,
    grants: u64,
    /// Interactive grants in a row while background work waited.
    interactive_run: u32,
}

struct Ticket {
    id: u64,
    repository: Option<RepositoryId>,
    interactive: Arc<AtomicBool>,
}

impl Slots {
    pub(crate) fn new(count: usize) -> Self {
        Self {
            state: Mutex::new(SlotState {
                free: count,
                next_ticket: 0,
                waiting: Vec::new(),
                served: HashMap::new(),
                grants: 0,
                interactive_run: 0,
            }),
            returned: Condvar::new(),
        }
    }

    /// A slot, or `None` once the request is interrupted. The class is read from
    /// `interactive` at each grant, since a call may start waiting for background work.
    pub(crate) fn acquire<'s>(
        &'s self,
        cx: &RequestContext,
        interactive: Arc<AtomicBool>,
    ) -> Option<SlotGuard<'s>> {
        let mut state = lock(&self.state);
        let id = state.next_ticket;
        state.next_ticket += 1;
        state.waiting.push(Ticket {
            id,
            repository: cx.origin,
            interactive,
        });
        loop {
            if state.free > 0 && state.choose() == Some(id) {
                state.grant(id);
                state.free -= 1;
                // Another waiter may be next now.
                self.returned.notify_all();
                return Some(SlotGuard(self));
            }
            if cx.interruption().is_some() {
                state.waiting.retain(|t| t.id != id);
                self.returned.notify_all();
                return None;
            }
            state = self
                .returned
                .wait_timeout(state, WAIT_SLICE)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

impl SlotState {
    /// The ticket the next free slot goes to.
    fn choose(&self) -> Option<u64> {
        let interactive = |t: &&Ticket| t.interactive.load(Ordering::Relaxed);
        let any_interactive = self.waiting.iter().any(|t| interactive(&t));
        let any_background = self.waiting.iter().any(|t| !interactive(&t));
        let take_interactive =
            any_interactive && !(any_background && self.interactive_run >= INTERACTIVE_RUN);
        self.waiting
            .iter()
            .filter(|t| interactive(t) == take_interactive)
            // The repository served longest ago first, then arrival order.
            .min_by_key(|t| (self.served.get(&t.repository).copied().unwrap_or(0), t.id))
            .map(|t| t.id)
    }

    /// Removes the waiting ticket `id`, recording the grant for the turns that follow.
    fn grant(&mut self, id: u64) {
        let at = self
            .waiting
            .iter()
            .position(|t| t.id == id)
            .expect("waiting");
        let ticket = self.waiting.remove(at);
        let interactive = ticket.interactive.load(Ordering::Relaxed);
        let background_waits = self
            .waiting
            .iter()
            .any(|t| !t.interactive.load(Ordering::Relaxed));
        self.interactive_run = if interactive && background_waits {
            self.interactive_run + 1
        } else {
            0
        };
        self.grants += 1;
        self.served.insert(ticket.repository, self.grants);
    }
}

pub(crate) struct SlotGuard<'s>(&'s Slots);

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).free += 1;
        self.0.returned.notify_all();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    fn state() -> SlotState {
        SlotState {
            free: 1,
            next_ticket: 0,
            waiting: Vec::new(),
            served: HashMap::new(),
            grants: 0,
            interactive_run: 0,
        }
    }

    fn wait(state: &mut SlotState, repository: u128, interactive: bool) -> u64 {
        let id = state.next_ticket;
        state.next_ticket += 1;
        state.waiting.push(Ticket {
            id,
            repository: Some(RepositoryId(repository)),
            interactive: Arc::new(AtomicBool::new(interactive)),
        });
        id
    }

    fn next(state: &mut SlotState) -> u64 {
        let id = state.choose().expect("a waiter");
        state.grant(id);
        id
    }

    /// An interactive flood that never ends still lets a waiting background extraction
    /// through after [`INTERACTIVE_RUN`] grants.
    #[test]
    fn an_interactive_flood_does_not_starve_background_work() {
        let mut state = state();
        let background = wait(&mut state, 2, false);
        for _ in 0..4 {
            wait(&mut state, 1, true);
        }
        let mut granted = Vec::new();
        while !granted.contains(&background) {
            granted.push(next(&mut state));
            wait(&mut state, 1, true);
            assert!(granted.len() <= INTERACTIVE_RUN as usize + 1, "{granted:?}");
        }
        assert_eq!(granted.len(), INTERACTIVE_RUN as usize + 1);
    }

    /// Interactive work goes before background work that arrived earlier.
    #[test]
    fn interactive_work_goes_first() {
        let mut state = state();
        wait(&mut state, 1, false);
        let interactive = wait(&mut state, 2, true);
        assert_eq!(next(&mut state), interactive);
    }

    /// One repository's backlog of interactive work does not hold up another's: the
    /// repository served longest ago goes next.
    #[test]
    fn repositories_take_turns_within_a_class() {
        let mut state = state();
        for _ in 0..10 {
            wait(&mut state, 1, true);
        }
        assert_eq!(next(&mut state), 0);
        let other = wait(&mut state, 2, true);
        assert_eq!(next(&mut state), other, "the other repository is next");
        let turns: Vec<u64> = (0..2).map(|_| next(&mut state)).collect();
        assert!(turns.iter().all(|&id| id < 10), "{turns:?}");
    }
}
