//! The one fair queue: the store's writer queue and reader pool and the daemon's admission of
//! requests all wait in it, so the policy is written once.
//!
//! Entries wait in one FIFO per work class and origin (whom an entry works for: the store
//! keys it by repository, `None` being machine-wide work; admission keys it by the
//! repository a call names). The next entry is chosen as follows:
//!
//! - **Class.** Interactive first. While background entries are waiting, after
//!   [`FairPolicy::background_turn_after`] consecutive interactive turns the next turn is
//!   background, so a steady stream of interactive work cannot starve background work.
//! - **Origin.** Within a class, origins take turns round-robin, one entry per turn, so one
//!   origin's backlog delays another's next entry by at most one entry per other origin.
//!   [`FairQueue::pop_where`] passes over origins its owner may not serve now (one already
//!   running all it may), which keep their place in the turn order.
//! - **Bound.** Each (class, origin) FIFO holds at most [`FairPolicy::capacity`] entries. A
//!   push beyond it is [`StoreError::Busy`] for that origin only.
//!
//! An origin whose FIFO empties is forgotten, so the structure holds only origins that are
//! waiting now, never every origin ever seen. Every operation is O(log n) in the entries of
//! one origin plus O(waiting origins) to find the origin served next or to drop an emptied
//! one from the turn order.
//!
//! The queue holds no lock and wakes no one. Its owner keeps it under a mutex and decides how
//! the chosen entry is handed over.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;

use crate::resource::WorkClass;
use crate::scope::RepositoryId;
use crate::store::{StoreError, StoreResult};

/// The repository a store entry works for. `None` is machine-wide work.
pub type Origin = Option<RepositoryId>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FairPolicy {
    /// Entries one (class, origin) FIFO holds. At least one.
    pub capacity: usize,
    /// Consecutive interactive turns, taken while background entries wait, after which a
    /// background entry gets the next turn. At least one.
    pub background_turn_after: usize,
}

/// Names one queued entry, for withdrawing it. Unique for the queue's lifetime.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Ticket<O = Origin> {
    class: WorkClass,
    origin: O,
    seq: u64,
}

impl<O: Copy> Ticket<O> {
    pub fn origin(&self) -> O {
        self.origin
    }
}

pub struct FairQueue<T, O = Origin> {
    policy: FairPolicy,
    interactive: Lane<T, O>,
    background: Lane<T, O>,
    /// Interactive turns taken in a row while background entries were waiting.
    streak: usize,
    next_seq: u64,
}

/// One class: a FIFO per origin and the order in which origins take turns.
struct Lane<T, O> {
    /// Keyed by sequence number, so FIFO order is key order and a withdrawal is O(log n).
    queues: HashMap<O, BTreeMap<u64, T>>,
    /// Every origin with a non-empty FIFO, exactly once, the next to be served first.
    turns: VecDeque<O>,
    len: usize,
}

impl<T, O: Copy + Eq + Hash> Lane<T, O> {
    fn new() -> Self {
        Self {
            queues: HashMap::new(),
            turns: VecDeque::new(),
            len: 0,
        }
    }

    fn push(&mut self, origin: O, seq: u64, value: T, capacity: usize) -> StoreResult<()> {
        let queue = self.queues.entry(origin).or_default();
        if queue.len() >= capacity {
            return Err(StoreError::Busy);
        }
        if queue.is_empty() {
            self.turns.push_back(origin);
        }
        queue.insert(seq, value);
        self.len += 1;
        Ok(())
    }

    /// Serves the first origin in turn order that `eligible` accepts.
    fn pop_where(&mut self, eligible: &mut impl FnMut(&O) -> bool) -> Option<(u64, O, T)> {
        let at = self.turns.iter().position(eligible)?;
        let origin = self.turns.remove(at)?;
        let queue = self.queues.get_mut(&origin)?;
        let (seq, value) = queue.pop_first()?;
        if queue.is_empty() {
            self.queues.remove(&origin);
        } else {
            // Served one; it waits behind every other origin for its next turn.
            self.turns.push_back(origin);
        }
        self.len -= 1;
        Some((seq, origin, value))
    }

    fn remove(&mut self, origin: O, seq: u64) -> Option<T> {
        let queue = self.queues.get_mut(&origin)?;
        let value = queue.remove(&seq)?;
        if queue.is_empty() {
            self.queues.remove(&origin);
            self.turns.retain(|waiting| *waiting != origin);
        }
        self.len -= 1;
        Some(value)
    }
}

impl<T, O: Copy + Eq + Hash> FairQueue<T, O> {
    pub fn new(policy: FairPolicy) -> Self {
        Self {
            policy: FairPolicy {
                capacity: policy.capacity.max(1),
                background_turn_after: policy.background_turn_after.max(1),
            },
            interactive: Lane::new(),
            background: Lane::new(),
            streak: 0,
            next_seq: 0,
        }
    }

    fn lane(&mut self, class: WorkClass) -> &mut Lane<T, O> {
        match class {
            WorkClass::Interactive => &mut self.interactive,
            WorkClass::Background => &mut self.background,
        }
    }

    /// Queues `value` at the back of its (class, origin) FIFO, or refuses it with `Busy` when
    /// that FIFO is full. Other origins and the other class are unaffected.
    pub fn push(&mut self, class: WorkClass, origin: O, value: T) -> StoreResult<Ticket<O>> {
        let seq = self.next_seq;
        let capacity = self.policy.capacity;
        self.lane(class).push(origin, seq, value, capacity)?;
        self.next_seq += 1;
        Ok(Ticket { class, origin, seq })
    }

    /// Takes the entry whose turn it is.
    pub fn pop(&mut self) -> Option<(Ticket<O>, T)> {
        self.pop_where(|_| true)
    }

    /// Takes the entry whose turn it is among the origins `eligible` accepts. An origin passed
    /// over keeps its place, so it is served first once it is eligible again. When the class
    /// whose turn it is has no eligible origin, the other class is served.
    pub fn pop_where(&mut self, mut eligible: impl FnMut(&O) -> bool) -> Option<(Ticket<O>, T)> {
        let background_waits = self.background.len > 0;
        let first = if self.interactive.len == 0
            || (background_waits && self.streak >= self.policy.background_turn_after)
        {
            WorkClass::Background
        } else {
            WorkClass::Interactive
        };
        let second = match first {
            WorkClass::Interactive => WorkClass::Background,
            WorkClass::Background => WorkClass::Interactive,
        };
        let (class, (seq, origin, value)) = [first, second].into_iter().find_map(|class| {
            self.lane(class)
                .pop_where(&mut eligible)
                .map(|taken| (class, taken))
        })?;
        self.streak = match class {
            WorkClass::Interactive if background_waits => self.streak + 1,
            _ => 0,
        };
        Some((Ticket { class, origin, seq }, value))
    }

    /// Withdraws a queued entry. `None` when it has already been taken by [`FairQueue::pop`].
    pub fn remove(&mut self, ticket: Ticket<O>) -> Option<T> {
        self.lane(ticket.class).remove(ticket.origin, ticket.seq)
    }

    /// Whether `origin` has an entry waiting in `class`.
    pub fn waits(&self, class: WorkClass, origin: &O) -> bool {
        match class {
            WorkClass::Interactive => self.interactive.queues.contains_key(origin),
            WorkClass::Background => self.background.queues.contains_key(origin),
        }
    }

    pub fn len(&self) -> usize {
        self.interactive.len + self.background.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Origins with a queue in either class. Only waiting origins are kept.
    pub fn origins(&self) -> usize {
        self.interactive.queues.len() + self.background.queues.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WorkClass::{Background, Interactive};

    const A: Origin = Some(RepositoryId(1));
    const B: Origin = Some(RepositoryId(2));
    const C: Origin = Some(RepositoryId(3));

    fn queue(capacity: usize, background_turn_after: usize) -> FairQueue<&'static str> {
        FairQueue::new(FairPolicy {
            capacity,
            background_turn_after,
        })
    }

    fn drain(queue: &mut FairQueue<&'static str>) -> Vec<&'static str> {
        std::iter::from_fn(|| queue.pop().map(|(_, value)| value)).collect()
    }

    #[test]
    fn origins_take_turns_within_a_class_and_each_origin_stays_fifo() {
        let mut q = queue(64, 8);
        for label in ["a1", "a2", "a3", "a4"] {
            q.push(Interactive, A, label).unwrap();
        }
        q.push(Interactive, B, "b1").unwrap();
        q.push(Interactive, None, "n1").unwrap();
        q.push(Interactive, B, "b2").unwrap();
        assert_eq!(drain(&mut q), ["a1", "b1", "n1", "a2", "b2", "a3", "a4"]);
        assert_eq!(q.origins(), 0, "empty origins are forgotten");
    }

    #[test]
    fn an_origin_arriving_behind_a_backlog_is_served_after_at_most_one_more_backlog_entry() {
        let mut q = queue(64, 8);
        for label in ["a1", "a2", "a3", "a4", "a5"] {
            q.push(Background, A, label).unwrap();
        }
        assert_eq!(q.pop().map(|(_, v)| v), Some("a1"));
        q.push(Background, B, "b1").unwrap();
        assert_eq!(drain(&mut q), ["a2", "b1", "a3", "a4", "a5"]);
    }

    #[test]
    fn interactive_goes_first_but_waiting_background_gets_a_turn_after_the_configured_streak() {
        let mut q = queue(64, 3);
        q.push(Background, A, "bg1").unwrap();
        q.push(Background, B, "bg2").unwrap();
        for label in ["i1", "i2", "i3", "i4", "i5", "i6", "i7"] {
            q.push(Interactive, C, label).unwrap();
        }
        assert_eq!(
            drain(&mut q),
            ["i1", "i2", "i3", "bg1", "i4", "i5", "i6", "bg2", "i7"]
        );
    }

    #[test]
    fn a_continuous_interactive_supply_cannot_starve_one_background_entry() {
        let mut q = queue(64, 4);
        q.push(Background, A, "bg").unwrap();
        q.push(Interactive, B, "i").unwrap();
        // One new interactive entry arrives for every one served.
        let mut served = Vec::new();
        for _ in 0..10 {
            let (_, value) = q.pop().unwrap();
            served.push(value);
            if value == "bg" {
                break;
            }
            q.push(Interactive, B, "i").unwrap();
        }
        assert_eq!(served, ["i", "i", "i", "i", "bg"]);
    }

    #[test]
    fn interactive_turns_taken_while_no_background_waits_do_not_count_toward_the_streak() {
        let mut q = queue(64, 2);
        for label in ["i1", "i2", "i3"] {
            q.push(Interactive, A, label).unwrap();
        }
        assert_eq!(q.pop().map(|(_, v)| v), Some("i1"));
        assert_eq!(q.pop().map(|(_, v)| v), Some("i2"));
        q.push(Background, A, "bg").unwrap();
        q.push(Interactive, A, "i4").unwrap();
        assert_eq!(drain(&mut q), ["i3", "i4", "bg"]);
    }

    #[test]
    fn capacity_is_per_class_and_origin() {
        let mut q = queue(2, 8);
        q.push(Interactive, A, "a1").unwrap();
        q.push(Interactive, A, "a2").unwrap();
        assert_eq!(q.push(Interactive, A, "a3"), Err(StoreError::Busy));
        q.push(Interactive, B, "b1").unwrap();
        q.push(Background, A, "bg").unwrap();
        q.push(Interactive, None, "n1").unwrap();
        assert_eq!(q.len(), 5);
        // A slot freed by service is usable again.
        assert_eq!(q.pop().map(|(_, v)| v), Some("a1"));
        q.push(Interactive, A, "a3").unwrap();
    }

    #[test]
    fn an_origin_passed_over_keeps_its_turn_and_is_served_once_eligible() {
        let mut q = queue(64, 8);
        for label in ["a1", "a2"] {
            q.push(Interactive, A, label).unwrap();
        }
        q.push(Interactive, B, "b1").unwrap();
        q.push(Interactive, C, "c1").unwrap();
        assert_eq!(
            q.pop_where(|origin| *origin != A).map(|(_, v)| v),
            Some("b1")
        );
        assert_eq!(q.pop_where(|_| false), None, "nothing eligible is served");
        assert_eq!(drain(&mut q), ["a1", "c1", "a2"]);
    }

    #[test]
    fn a_withdrawn_entry_is_never_served_frees_its_slot_and_drops_an_empty_origin() {
        let mut q = queue(1, 8);
        let a = q.push(Interactive, A, "a").unwrap();
        let b = q.push(Interactive, B, "b").unwrap();
        assert_eq!(q.remove(a), Some("a"));
        assert_eq!(q.remove(a), None, "withdrawn once");
        assert_eq!(q.origins(), 1);
        let (taken, value) = q.pop().unwrap();
        assert_eq!((taken, value), (b, "b"));
        assert_eq!(q.remove(b), None, "already taken");
        assert_eq!(q.pop(), None);
        q.push(Interactive, A, "a again").unwrap();
        assert_eq!(drain(&mut q), ["a again"]);
        assert_eq!(q.origins(), 0);
    }
}
