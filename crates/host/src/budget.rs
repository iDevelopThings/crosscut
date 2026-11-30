//! The machine-wide memory budget ([`MemoryBudget`]): helper processes claim what they
//! expect to commit before they start, and hold their grant until they end.
//!
//! A claim that fits while nobody waits is granted at once. Otherwise it waits in the one
//! fair queue ([`FairQueue`]): interactive first, origins in turn. When room frees, the
//! queue's next entry is granted if it fits; one that does not fit stays next, so a large
//! claim is not passed over for ever by smaller ones behind it. A claim larger than the whole
//! budget fails at once with [`DomainError::OverBudget`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crosscut_contracts::BoxFuture;
use crosscut_contracts::error::DomainError;
use crosscut_contracts::fair::{FairPolicy, FairQueue, Origin, Ticket};
use crosscut_contracts::resource::{
    BudgetReport, GrantReport, MemoryBudget, MemoryGrant, RequestContext,
};
use tokio::sync::Notify;

/// Claims one origin may have waiting at once in each class.
const WAITING_PER_ORIGIN: usize = 64;

/// The budget of one daemon.
pub struct MachineBudget {
    inner: Arc<Inner>,
}

struct Inner {
    total: u64,
    state: Mutex<State>,
}

struct State {
    claimed: u64,
    next_grant: u64,
    grants: HashMap<u64, GrantReport>,
    queue: FairQueue<Arc<Waiter>>,
    /// The entry chosen next that did not fit: it is granted before any other.
    blocked: Option<(Ticket, Arc<Waiter>)>,
}

struct Waiter {
    label: String,
    origin: Origin,
    bytes: u64,
    /// Set when granted, to the grant's ID.
    granted: Mutex<Option<u64>>,
    notify: Notify,
}

impl MachineBudget {
    pub fn new(total_bytes: u64) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(Inner {
                total: total_bytes,
                state: Mutex::new(State {
                    claimed: 0,
                    next_grant: 1,
                    grants: HashMap::new(),
                    queue: FairQueue::new(FairPolicy {
                        capacity: WAITING_PER_ORIGIN,
                        background_turn_after: 4,
                    }),
                    blocked: None,
                }),
            }),
        })
    }

    /// Half the machine's physical memory: what the daemon's helpers may claim together by
    /// default. `None` when the operating system does not say.
    pub fn default_total() -> Option<u64> {
        let mut system = sysinfo::System::new().ok()?;
        system.refresh_memory();
        Some(system.total_memory() / 2).filter(|total| *total > 0)
    }

    /// Claims `bytes` as [`MemoryBudget::claim`] does, returning the concrete grant, whose
    /// holder can name its process.
    pub async fn claim_grant(
        &self,
        cx: &RequestContext,
        label: &str,
        bytes: u64,
    ) -> Result<Arc<Grant>, DomainError> {
        let inner = &self.inner;
        if bytes > inner.total {
            return Err(DomainError::OverBudget {
                requested_bytes: bytes,
                total_bytes: inner.total,
            });
        }
        cx.check()?;
        let waiter = Arc::new(Waiter {
            label: label.to_owned(),
            origin: cx.origin,
            bytes,
            granted: Mutex::new(None),
            notify: Notify::new(),
        });
        let ticket = {
            let mut state = lock(&inner.state);
            if state.blocked.is_none()
                && state.queue.is_empty()
                && state.claimed + bytes <= inner.total
            {
                let id = state.grant(&waiter);
                return Ok(inner.grant_of(id, bytes));
            }
            let ticket = state
                .queue
                .push(cx.class, cx.origin, waiter.clone())
                .map_err(|_| {
                    DomainError::Busy(format!(
                        "{WAITING_PER_ORIGIN} memory claims of this repository are already waiting"
                    ))
                })?;
            inner.dispatch(&mut state);
            ticket
        };
        loop {
            if let Some(id) = *lock(&waiter.granted) {
                return Ok(inner.grant_of(id, bytes));
            }
            if let Err(why) = cx.check() {
                let mut state = lock(&inner.state);
                // Granted meanwhile: give it back.
                if let Some(id) = *lock(&waiter.granted) {
                    state.release(id);
                } else if state
                    .blocked
                    .as_ref()
                    .is_some_and(|(blocked, _)| *blocked == ticket)
                {
                    state.blocked = None;
                } else {
                    state.queue.remove(ticket);
                }
                inner.dispatch(&mut state);
                return Err(why.into());
            }
            tokio::select! {
                () = waiter.notify.notified() => {}
                () = tokio::time::sleep(RequestContext::POLL) => {}
            }
        }
    }
}

impl State {
    fn grant(&mut self, waiter: &Waiter) -> u64 {
        let id = self.next_grant;
        self.next_grant += 1;
        self.claimed += waiter.bytes;
        self.grants.insert(
            id,
            GrantReport {
                label: waiter.label.clone(),
                bytes: waiter.bytes,
                origin: waiter.origin,
                pid: None,
            },
        );
        id
    }

    fn release(&mut self, id: u64) {
        if let Some(grant) = self.grants.remove(&id) {
            self.claimed -= grant.bytes;
        }
    }
}

impl Inner {
    fn grant_of(self: &Arc<Self>, id: u64, bytes: u64) -> Arc<Grant> {
        Arc::new(Grant {
            inner: self.clone(),
            id,
            bytes: Mutex::new(bytes),
        })
    }

    /// Grants waiting claims, in the queue's order, while the next one fits.
    fn dispatch(&self, state: &mut State) {
        loop {
            let next = match state.blocked.take() {
                Some(next) => next,
                None => match state.queue.pop() {
                    Some(next) => next,
                    None => return,
                },
            };
            if state.claimed + next.1.bytes > self.total {
                state.blocked = Some(next);
                return;
            }
            let id = state.grant(&next.1);
            *lock(&next.1.granted) = Some(id);
            next.1.notify.notify_one();
        }
    }
}

/// A share of the budget; dropping it returns the share.
pub struct Grant {
    inner: Arc<Inner>,
    id: u64,
    bytes: Mutex<u64>,
}

impl Grant {
    /// Names the process holding the grant, for the report.
    pub fn held_by(&self, pid: u32) {
        if let Some(grant) = lock(&self.inner.state).grants.get_mut(&self.id) {
            grant.pid = Some(pid);
        }
    }
}

impl MemoryGrant for Grant {
    fn bytes(&self) -> u64 {
        *lock(&self.bytes)
    }

    fn resize(&self, bytes: u64) -> bool {
        let mut state = lock(&self.inner.state);
        let mut held = lock(&self.bytes);
        let after = state.claimed - *held + bytes;
        if bytes > *held && after > self.inner.total {
            return false;
        }
        state.claimed = after;
        *held = bytes;
        if let Some(grant) = state.grants.get_mut(&self.id) {
            grant.bytes = bytes;
        }
        drop(held);
        self.inner.dispatch(&mut state);
        true
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        let mut state = lock(&self.inner.state);
        state.release(self.id);
        self.inner.dispatch(&mut state);
    }
}

impl MemoryBudget for MachineBudget {
    fn claim<'a>(
        &'a self,
        cx: &'a RequestContext,
        label: &'a str,
        bytes: u64,
    ) -> BoxFuture<'a, Result<Arc<dyn MemoryGrant>, DomainError>> {
        Box::pin(async move {
            let grant = self.claim_grant(cx, label, bytes).await?;
            Ok(grant as Arc<dyn MemoryGrant>)
        })
    }

    fn total_bytes(&self) -> u64 {
        self.inner.total
    }

    fn claimed_bytes(&self) -> u64 {
        lock(&self.inner.state).claimed
    }

    fn report(&self) -> BudgetReport {
        let state = lock(&self.inner.state);
        let mut grants: Vec<GrantReport> = state.grants.values().cloned().collect();
        grants.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
        let waiting = state.queue.len() + usize::from(state.blocked.is_some());
        BudgetReport {
            total_bytes: self.inner.total,
            claimed_bytes: state.claimed,
            waiting: u32::try_from(waiting).unwrap_or(u32::MAX),
            grants,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::scope::RepositoryId;

    fn cx(origin: u128) -> RequestContext {
        RequestContext::interactive().for_repository(RepositoryId(origin))
    }

    #[tokio::test]
    async fn a_claim_waits_for_room_in_turn_and_a_dropped_grant_makes_it() {
        let budget = MachineBudget::new(100);
        let big = budget.claim_grant(&cx(1), "big", 80).await.unwrap();
        big.held_by(7);
        assert!(matches!(
            budget.claim_grant(&cx(1), "huge", 101).await,
            Err(DomainError::OverBudget {
                requested_bytes: 101,
                total_bytes: 100
            })
        ));
        // 30 does not fit beside 80, and 10 behind it waits its turn though it would fit.
        let first = tokio::spawn({
            let budget = budget.clone();
            async move { budget.claim_grant(&cx(2), "first", 30).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let second = tokio::spawn({
            let budget = budget.clone();
            async move { budget.claim_grant(&cx(3), "second", 10).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let report = budget.report();
        assert_eq!((report.claimed_bytes, report.waiting), (80, 2));
        assert_eq!(report.grants[0].pid, Some(7));
        assert_eq!(report.grants[0].origin, Some(RepositoryId(1)));
        drop(big);
        let first = first.await.unwrap().unwrap();
        let second = second.await.unwrap().unwrap();
        let report = budget.report();
        assert_eq!((report.claimed_bytes, report.waiting), (40, 0));
        assert_eq!(
            report
                .grants
                .iter()
                .map(|g| g.label.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(first.resize(20) && !first.resize(95));
        assert_eq!(budget.claimed_bytes(), 30);
        drop((first, second));
        assert_eq!(
            budget.report(),
            BudgetReport {
                total_bytes: 100,
                ..Default::default()
            }
        );
    }
}
