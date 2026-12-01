//! Priority scheduler for engine time.
//!
//! The engine is assumed to serve one request at a time and is shared by every
//! user and every background job, so who goes next matters. Slots are handed
//! out strictly by class: interactive chat first, then scheduled runs, then
//! subagents, then learning (background review and curator). Within a class,
//! first come first served.
//!
//! Interactive runs also hold an [`InteractiveGuard`] for the whole run,
//! including tool and approval waits. While a guard is alive no background
//! model call starts, even if the configured capacity is greater than one.
//! Background calls always serialize, and an interactive permit is never
//! overlapped by scheduled or subagent work.
//!
//! Learning is held back further: it only starts while the engine is idle, and
//! its permits are *preemptible*. When any other class arrives while a learning
//! job holds a slot, the job's [`Permit::preempted`] token fires; the job drops
//! its engine call and queues again, so a background review never makes a person
//! wait for more than the time it takes to abort an HTTP call. Creating a guard
//! or requesting Interactive preempts scheduled, subagent and learning work the
//! same way. A scheduled request does not preempt another scheduled call.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Interactive = 0,
    Scheduled = 1,
    Subagent = 2,
    Learning = 3,
}

struct Waiter {
    tx: oneshot::Sender<Permit>,
}

struct Running {
    priority: Priority,
    token: CancellationToken,
}

struct Inner {
    capacity: usize,
    running: BTreeMap<u64, Running>,
    guards: usize,
    waiters: BTreeMap<(Priority, u64), Waiter>,
    seq: u64,
}

#[derive(Clone)]
pub struct Scheduler {
    inner: Arc<Mutex<Inner>>,
}

/// Held for the life of an interactive run, including tool and approval waits.
pub struct InteractiveGuard {
    sched: Scheduler,
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        let mut g = self.sched.inner.lock().unwrap();
        g.guards = g.guards.saturating_sub(1);
        self.sched.dispatch(&mut g);
    }
}

/// One engine slot. Dropping it frees the slot for the next waiter.
pub struct Permit {
    sched: Scheduler,
    id: u64,
    pub priority: Priority,
    preempt: CancellationToken,
    released: bool,
}

impl Permit {
    /// Fires when higher-priority work preempts this background call.
    pub fn preempted(&self) -> CancellationToken {
        self.preempt.clone()
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            self.sched.release(self.id);
        }
    }
}

impl Scheduler {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                capacity: capacity.max(1),
                running: BTreeMap::new(),
                guards: 0,
                waiters: BTreeMap::new(),
                seq: 0,
            })),
        }
    }

    /// Free slots right now (for the `run.queued` hint).
    pub fn available_permits(&self) -> usize {
        let g = self.inner.lock().unwrap();
        g.capacity.saturating_sub(g.running.len())
    }

    /// Number of requests waiting at `p` or a more urgent class.
    pub fn waiting_at_or_above(&self, p: Priority) -> usize {
        self.inner.lock().unwrap().waiters.keys().filter(|(q, _)| *q <= p).count()
    }

    /// Mark an interactive run as alive. Preempts running background work and
    /// keeps background calls from starting until the guard is dropped.
    pub fn interactive(&self) -> InteractiveGuard {
        let mut g = self.inner.lock().unwrap();
        g.guards += 1;
        Self::preempt_for(&mut g, Priority::Interactive);
        self.dispatch(&mut g);
        InteractiveGuard { sched: self.clone() }
    }

    /// Cancel the running permits that class `p` must get out of the way of.
    fn preempt_for(g: &mut Inner, p: Priority) {
        let ids: Vec<u64> = g
            .running
            .iter()
            .filter(|(_, r)| match p {
                Priority::Interactive => r.priority != Priority::Interactive,
                Priority::Scheduled | Priority::Subagent => r.priority == Priority::Learning,
                Priority::Learning => false,
            })
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(r) = g.running.get(&id) {
                r.token.cancel();
            }
        }
    }

    fn make_permit(&self, g: &mut Inner, priority: Priority) -> Permit {
        g.seq += 1;
        let id = g.seq;
        let preempt = CancellationToken::new();
        g.running.insert(id, Running { priority, token: preempt.clone() });
        Self::preempt_for(g, priority);
        Permit { sched: self.clone(), id, priority, preempt, released: false }
    }

    /// May a request of class `p` start now, given the current state?
    fn admissible(g: &Inner, p: Priority) -> bool {
        match p {
            Priority::Interactive => g.running.len() < g.capacity,
            // Background work serializes, never overlaps an interactive
            // permit, and never starts while a guard is alive. Learning only
            // starts on an otherwise idle engine.
            Priority::Scheduled | Priority::Subagent | Priority::Learning => {
                g.guards == 0
                    && g.running.is_empty()
                    && !g.waiters.keys().any(|(q, _)| *q < p)
            }
        }
    }

    /// Wait for a slot of class `p`.
    pub async fn acquire(&self, p: Priority) -> Permit {
        let (key, rx) = {
            let mut g = self.inner.lock().unwrap();
            let fifo_clear = !g.waiters.keys().any(|(q, _)| *q == p);
            if fifo_clear && Self::admissible(&g, p) {
                return self.make_permit(&mut g, p);
            }
            // An urgent request preempts running background work. A scheduled
            // request only preempts learning, never another scheduled call.
            Self::preempt_for(&mut g, p);
            g.seq += 1;
            let key = (p, g.seq);
            let (tx, rx) = oneshot::channel();
            g.waiters.insert(key, Waiter { tx });
            (key, rx)
        };
        let mut leave = Leave { sched: self.clone(), key, active: true };
        match rx.await {
            Ok(permit) => {
                leave.active = false;
                permit
            }
            // The scheduler never drops a waiter without sending; treat as a fresh try.
            Err(_) => {
                drop(leave);
                Box::pin(self.acquire(p)).await
            }
        }
    }

    fn release(&self, id: u64) {
        let mut g = self.inner.lock().unwrap();
        g.running.remove(&id);
        self.dispatch(&mut g);
    }

    /// Hand free slots to the most urgent waiters.
    fn dispatch(&self, g: &mut Inner) {
        loop {
            let Some((&key, _)) = g.waiters.iter().next() else { return };
            let p = key.0;
            let w = g.waiters.remove(&key).unwrap();
            // A closed waiter must not hold up the lane.
            if w.tx.is_closed() {
                continue;
            }
            // Check admission ignoring this waiter itself.
            if !Self::admissible(g, p) {
                g.waiters.insert(key, w);
                return;
            }
            let permit = self.make_permit(g, p);
            if let Err(err) = w.tx.send(permit) {
                // Waiter went away (cancelled): give the slot back without
                // dropping a live Permit while the scheduler mutex is held.
                let mut permit = err;
                permit.released = true;
                g.running.remove(&permit.id);
            }
        }
    }
}

/// Removes a queued waiter if its acquire future is cancelled.
struct Leave {
    sched: Scheduler,
    key: (Priority, u64),
    active: bool,
}

impl Drop for Leave {
    fn drop(&mut self) {
        if self.active {
            let mut g = self.sched.inner.lock().unwrap();
            if g.waiters.remove(&self.key).is_some() {
                self.sched.dispatch(&mut g);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn interactive_jumps_the_queue() {
        let s = Scheduler::new(1);
        let first = s.acquire(Priority::Interactive).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut hs = Vec::new();
        for (p, name) in [(Priority::Learning, "learn"), (Priority::Scheduled, "sched"), (Priority::Interactive, "chat")] {
            let (s, o) = (s.clone(), order.clone());
            hs.push(tokio::spawn(async move {
                let _p = s.acquire(p).await;
                o.lock().unwrap().push(name);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(first);
        for h in hs {
            h.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec!["chat", "sched", "learn"]);
    }

    #[tokio::test]
    async fn learning_waits_for_idle_and_is_preempted() {
        let s = Scheduler::new(2);
        let chat = s.acquire(Priority::Interactive).await;
        // A free slot exists, but learning must wait for an idle engine.
        let s2 = s.clone();
        let learn = tokio::spawn(async move { s2.acquire(Priority::Learning).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!learn.is_finished());
        drop(chat);
        let learn = tokio::time::timeout(Duration::from_secs(1), learn).await.unwrap().unwrap();
        let token = learn.preempted();
        assert!(!token.is_cancelled());
        // Interactive arrives: a slot is free (capacity 2) so it starts at once,
        // and the learning job is told to get out of the way.
        let c2 = s.acquire(Priority::Interactive).await;
        assert!(token.is_cancelled());
        drop(learn);
        drop(c2);
    }

    #[tokio::test]
    async fn cancelled_waiter_frees_its_slot() {
        let s = Scheduler::new(1);
        let a = s.acquire(Priority::Interactive).await;
        let s2 = s.clone();
        let w = tokio::spawn(async move { s2.acquire(Priority::Interactive).await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        w.abort();
        let _ = w.await;
        drop(a);
        let _b = tokio::time::timeout(Duration::from_secs(1), s.acquire(Priority::Interactive)).await.unwrap();
        assert_eq!(s.available_permits(), 0);
    }

    #[tokio::test]
    async fn guard_preempts_and_blocks_background_through_tool_gap() {
        let s = Scheduler::new(2);
        let job = s.acquire(Priority::Scheduled).await;
        let job_token = job.preempted();
        assert!(!job_token.is_cancelled());

        let guard = s.interactive();
        assert!(job_token.is_cancelled(), "a guard must preempt running background work");
        drop(job);
        assert_eq!(s.available_permits(), 2);

        let s2 = s.clone();
        let waiter = tokio::spawn(async move { s2.acquire(Priority::Scheduled).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "the guard must block background through the tool gap");

        let chat = s.acquire(Priority::Interactive).await;
        assert_eq!(s.available_permits(), 1);
        drop(chat);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "background must stay blocked while the guard is alive");

        drop(guard);
        let slot = tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
        assert!(!slot.preempted().is_cancelled());
        drop(slot);
    }

    #[tokio::test]
    async fn release_resumes_queued_work() {
        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive).await;
        let s2 = s.clone();
        let waiter = tokio::spawn(async move { s2.acquire(Priority::Scheduled).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        drop(held);
        let slot = tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
        assert_eq!(slot.priority, Priority::Scheduled);
    }

    #[tokio::test]
    async fn background_serial_and_priority_fifo() {
        let s = Scheduler::new(2);
        let first = s.acquire(Priority::Subagent).await;
        let first_token = first.preempted();
        let order = Arc::new(Mutex::new(Vec::new()));

        let (s1, o1) = (s.clone(), order.clone());
        let low = tokio::spawn(async move {
            let p = s1.acquire(Priority::Subagent).await;
            o1.lock().unwrap().push("subagent");
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(p);
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (s2, o2) = (s.clone(), order.clone());
        let high = tokio::spawn(async move {
            let p = s2.acquire(Priority::Scheduled).await;
            o2.lock().unwrap().push("scheduled");
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(p);
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let (s3, o3) = (s.clone(), order.clone());
        let same = tokio::spawn(async move {
            let p = s3.acquire(Priority::Scheduled).await;
            o3.lock().unwrap().push("scheduled2");
            tokio::time::sleep(Duration::from_millis(10)).await;
            drop(p);
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(!first_token.is_cancelled(), "scheduled must not preempt a running subagent");
        drop(first);
        low.await.unwrap();
        high.await.unwrap();
        same.await.unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["scheduled", "scheduled2", "subagent"]);
    }

    #[tokio::test]
    async fn learning_idle_and_preempted() {
        let s = Scheduler::new(2);
        let chat = s.acquire(Priority::Interactive).await;
        let s2 = s.clone();
        let learn = tokio::spawn(async move { s2.acquire(Priority::Learning).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!learn.is_finished(), "learning must wait for an idle engine");
        drop(chat);
        let learn = tokio::time::timeout(Duration::from_secs(1), learn).await.unwrap().unwrap();
        let token = learn.preempted();
        assert!(!token.is_cancelled());

        let s3 = s.clone();
        let sched = tokio::spawn(async move { s3.acquire(Priority::Scheduled).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(token.is_cancelled(), "a non-learning request must preempt learning");
        assert!(!sched.is_finished(), "scheduled waits for the learning permit to drop");
        drop(learn);
        let sched = tokio::time::timeout(Duration::from_secs(1), sched).await.unwrap().unwrap();
        assert_eq!(sched.priority, Priority::Scheduled);
        drop(sched);
    }

    #[tokio::test]
    async fn cancelled_higher_waiter_does_not_block_lower() {
        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive).await;
        let s1 = s.clone();
        let high = tokio::spawn(async move { s1.acquire(Priority::Scheduled).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let s2 = s.clone();
        let low = tokio::spawn(async move { s2.acquire(Priority::Subagent).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        high.abort();
        let _ = high.await;
        drop(held);
        let low = tokio::time::timeout(Duration::from_secs(1), low).await.unwrap().unwrap();
        assert_eq!(low.priority, Priority::Subagent);
    }

    #[tokio::test]
    async fn cancellation_after_delivery_releases_slot_once() {
        use std::future::Future;
        use std::task::{Context, Poll};

        let s = Scheduler::new(1);
        let held = s.acquire(Priority::Interactive).await;
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(s.acquire(Priority::Interactive));
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
        drop(held);
        // The permit is now delivered into the oneshot, but the future is
        // dropped before it polls again.
        drop(fut);
        assert_eq!(s.available_permits(), 1);
        let again = tokio::time::timeout(Duration::from_secs(1), s.acquire(Priority::Interactive)).await.unwrap();
        assert_eq!(s.available_permits(), 0);
        drop(again);
        assert_eq!(s.available_permits(), 1);
    }

    #[tokio::test]
    async fn zero_capacity_normalizes_to_one() {
        let s = Scheduler::new(0);
        assert_eq!(s.available_permits(), 1);
        let p = s.acquire(Priority::Interactive).await;
        assert_eq!(s.available_permits(), 0);
        drop(p);
        assert_eq!(s.available_permits(), 1);
    }
}
