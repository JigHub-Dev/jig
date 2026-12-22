//! The door `gc` closes (contract F4 §9.1): operations on a project pass through it while they run,
//! and the collector waits for all of them before it looks at what is referenced.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use crate::util::lock;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// The gates this thread is inside, with how deep.
    static HELD: RefCell<Vec<(u64, usize)>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Default)]
struct GateState {
    active: usize,
    closed: bool,
    /// Collectors that are trying to close the gate, between their attempts too.
    pending: usize,
}

/// A project's gate.
#[derive(Debug)]
pub struct Gate {
    id: u64,
    state: Mutex<GateState>,
    changed: Condvar,
}

impl Default for Gate {
    fn default() -> Gate {
        Gate {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(GateState::default()),
            changed: Condvar::new(),
        }
    }
}

/// Proof that the thread is inside the gate; leaving is dropping it.
pub struct Inside<'a> {
    gate: &'a Gate,
    outermost: bool,
}

/// A collector that wants the gate; dropping it says it no longer does.
pub struct Pending<'a> {
    gate: &'a Gate,
}

/// Proof that the gate is closed and empty; dropping it opens the gate.
pub struct Closed<'a> {
    gate: &'a Gate,
}

impl Gate {
    fn depth(&self) -> usize {
        HELD.with(|h| {
            h.borrow()
                .iter()
                .find(|(id, _)| *id == self.id)
                .map_or(0, |(_, d)| *d)
        })
    }

    fn set_depth(&self, depth: usize) {
        HELD.with(|h| {
            let mut held = h.borrow_mut();
            held.retain(|(id, _)| *id != self.id);
            if depth > 0 {
                held.push((self.id, depth));
            }
        });
    }

    /// Enters the gate, waiting while it is closed. A thread that is already inside enters again at
    /// once (an operation that calls another one must not wait for a collector that waits for it).
    pub fn enter(&self) -> Inside<'_> {
        let depth = self.depth();
        if depth == 0 {
            let mut st = lock(&self.state);
            while st.closed {
                st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.active += 1;
        }
        self.set_depth(depth + 1);
        Inside {
            gate: self,
            outermost: depth == 0,
        }
    }

    /// Says that a collector wants the gate, until the answer is dropped. It holds back only those
    /// that enter with [`Gate::enter_after_collector`]: long readers, which would otherwise overlap
    /// for ever and leave no moment with the gate empty.
    pub fn collector_pending(&self) -> Pending<'_> {
        lock(&self.state).pending += 1;
        Pending { gate: self }
    }

    /// Waits until no collector wants the gate; `false` if `deadline` comes first.
    pub fn wait_for_collector(&self, deadline: Instant) -> bool {
        let left = deadline.saturating_duration_since(Instant::now());
        let st = self
            .changed
            .wait_timeout_while(lock(&self.state), left, |st| st.pending > 0)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        st.pending == 0
    }

    /// Like [`Gate::enter`], but lets a pending collector go first: `None` if it still wants the gate
    /// at `deadline`.
    pub fn enter_after_collector(&self, deadline: Instant) -> Option<Inside<'_>> {
        let depth = self.depth();
        if depth == 0 {
            let mut st = lock(&self.state);
            while st.pending > 0 || st.closed {
                st = if st.pending > 0 {
                    let left = deadline.checked_duration_since(Instant::now())?;
                    self.changed
                        .wait_timeout(st, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                } else {
                    self.changed.wait(st).unwrap_or_else(|e| e.into_inner())
                };
            }
            st.active += 1;
        }
        self.set_depth(depth + 1);
        Some(Inside {
            gate: self,
            outermost: depth == 0,
        })
    }

    /// Closes the gate (new entries wait) and waits until nobody is inside. One collector at a time.
    #[cfg(test)]
    pub fn close(&self) -> Closed<'_> {
        let mut st = lock(&self.state);
        while st.closed {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.closed = true;
        while st.active > 0 {
            st = self.changed.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        Closed { gate: self }
    }

    /// Like [`Gate::close`], but gives up after `wait` (the gate opens again and nothing was closed):
    /// a collector must not hold a whole project at the door for as long as an operation takes
    /// (review RB11).
    pub fn close_within(&self, wait: std::time::Duration) -> Option<Closed<'_>> {
        let deadline = std::time::Instant::now() + wait;
        let mut st = lock(&self.state);
        while st.closed {
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            st = self
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        st.closed = true;
        while st.active > 0 {
            let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) else {
                st.closed = false;
                self.changed.notify_all();
                return None;
            };
            st = self
                .changed
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        Some(Closed { gate: self })
    }

    /// Whether a collector has closed (or is closing) the gate.
    pub fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }
}

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        let depth = self.gate.depth();
        self.gate.set_depth(depth.saturating_sub(1));
        if self.outermost {
            let mut st = lock(&self.gate.state);
            st.active = st.active.saturating_sub(1);
            self.gate.changed.notify_all();
        }
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.gate.state);
        st.pending = st.pending.saturating_sub(1);
        self.gate.changed.notify_all();
    }
}

impl Drop for Closed<'_> {
    fn drop(&mut self) {
        let mut st = lock(&self.gate.state);
        st.closed = false;
        self.gate.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[test]
    fn closing_waits_for_the_ones_inside_and_holds_the_new_ones() {
        let gate = Arc::new(Gate::default());
        let inside = gate.enter();
        let closed_at = Arc::new(AtomicBool::new(false));
        let collector = {
            let (gate, flag) = (Arc::clone(&gate), Arc::clone(&closed_at));
            std::thread::spawn(move || {
                let _closed = gate.close();
                flag.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(100));
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !closed_at.load(Ordering::SeqCst),
            "the collector waits for the one inside"
        );
        // A nested entry by the thread already inside does not wait (it would deadlock otherwise).
        let nested = gate.enter();
        drop(nested);
        drop(inside);
        let newcomer = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let _g = gate.enter();
            })
        };
        collector.join().unwrap();
        newcomer.join().unwrap();
        assert!(closed_at.load(Ordering::SeqCst));
        assert!(!gate.is_closed());
    }

    #[test]
    fn a_pending_collector_holds_back_only_those_that_give_way() {
        let gate = Gate::default();
        let pending = gate.collector_pending();
        let soon = || Instant::now() + Duration::from_millis(20);
        std::thread::scope(|s| {
            assert!(!gate.wait_for_collector(soon()));
            assert!(
                s.spawn(|| gate.enter_after_collector(soon()).is_none())
                    .join()
                    .unwrap()
            );
            // Any other operation goes on as before.
            s.spawn(|| drop(gate.enter())).join().unwrap();
            let later = Instant::now() + Duration::from_secs(60);
            let gate = &gate;
            let waiter = s.spawn(move || gate.enter_after_collector(later).is_some());
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiter.is_finished());
            drop(pending);
            assert!(waiter.join().unwrap());
        });
    }

    #[test]
    fn closing_with_a_deadline_gives_up_and_reopens_the_gate() {
        let gate = Arc::new(Gate::default());
        let inside = gate.enter();
        let started = std::time::Instant::now();
        let other = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || gate.close_within(Duration::from_millis(150)).is_none())
        };
        assert!(
            other.join().unwrap(),
            "an operation still inside: no collection"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!gate.is_closed(), "the gate is open again");
        drop(inside);
        assert!(gate.close_within(Duration::from_millis(150)).is_some());
        assert!(!gate.is_closed());
    }
}
