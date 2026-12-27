//! How many `project_copy` run at once: a cap for the server and, over the network, one for each
//! identity, so that a huge copy does not keep everyone else out. Who finds no place waits a bounded
//! time and is then answered `Busy`; those waiting are served in the order they came, skipping those
//! that have no place yet. A copy that has started has no deadline, and goes on if its client leaves.
//!
//! Nothing here is per source project. A copy reads records that are only appended and contents that
//! never change, and it enters the source's gate (shared, which keeps `gc` out), so any number may
//! read one source. Two copies under one new name are settled when they publish: one is `Conflict`.

// lang:file

use jig_types::msg;
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use jig_types::{ErrorCode, JigError};
use serde_json::json;

use crate::util::Result;

/// The caps of `[net.limits]`. The local socket has only the total one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyCaps {
    pub total: usize,
    pub per_identity: usize,
    pub wait: Duration,
}

impl Default for CopyCaps {
    fn default() -> Self {
        CopyCaps {
            total: 4,
            per_identity: 1,
            wait: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct State {
    caps: CopyCaps,
    total: usize,
    by_identity: HashMap<String, usize>,
    /// Those waiting, oldest first: `(ticket, identity, its cap)`.
    queue: VecDeque<(u64, String, usize)>,
    tickets: u64,
}

impl State {
    fn fits(&self, who: &str, cap: usize) -> bool {
        self.total < self.caps.total && self.by_identity.get(who).copied().unwrap_or(0) < cap
    }

    /// Whether `ticket` is the oldest of those that fit.
    fn is_next(&self, ticket: u64) -> bool {
        let next = self.queue.iter().find(|(_, who, cap)| self.fits(who, *cap));
        next.is_some_and(|(t, _, _)| *t == ticket)
    }
}

#[derive(Default)]
pub(crate) struct CopySlots {
    state: Mutex<State>,
    freed: Condvar,
}

/// A place for one copy, given back when dropped.
pub(crate) struct CopySlot<'a> {
    slots: &'a CopySlots,
    who: String,
}

impl CopySlots {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn configure(&self, caps: CopyCaps) {
        self.lock().caps = caps;
        self.freed.notify_all();
    }

    /// How long one waits for a place.
    pub(crate) fn wait(&self) -> Duration {
        self.lock().caps.wait
    }

    #[cfg(test)]
    pub(crate) fn take(&self, who: &str, own_cap: Option<usize>) -> Result<CopySlot<'_>> {
        self.take_by(who, own_cap, Instant::now() + self.wait())
    }

    /// A place for `who`; `own_cap` replaces the cap per identity (a service that is many people, or
    /// the local socket, which has none). Waits until `deadline`.
    pub(crate) fn take_by(
        &self,
        who: &str,
        own_cap: Option<usize>,
        deadline: Instant,
    ) -> Result<CopySlot<'_>> {
        let mut st = self.lock();
        let cap = own_cap.unwrap_or(st.caps.per_identity);
        st.tickets += 1;
        let ticket = st.tickets;
        st.queue.push_back((ticket, who.to_string(), cap));
        let left = deadline.saturating_duration_since(Instant::now());
        let (mut st, _) = self
            .freed
            .wait_timeout_while(st, left, |s| !s.is_next(ticket))
            .unwrap_or_else(|e| e.into_inner());
        let next = st.is_next(ticket);
        st.queue.retain(|(t, _, _)| *t != ticket);
        // Another may be the next one now.
        self.freed.notify_all();
        if !next {
            let (reason, why) =
                if st.by_identity.get(who).copied().unwrap_or(0) >= cap {
                    (
                    "identity_copies",
                    msg!(
                        es: "ya tienes una copia de proyecto en curso; reintenta cuando termine",
                        en: "you already have a project copy in progress; retry when it finishes"
                    ).get(),
                )
                } else {
                    (
                    "copies",
                    msg!(
                        es: "hay demasiadas copias de proyecto en curso; reintenta en un momento",
                        en: "too many project copies in progress; retry in a moment"
                    ).get(),
                )
                };
            return Err(JigError::new(ErrorCode::Busy, why)
                .with_details(json!({"reason": reason, "waited_s": st.caps.wait.as_secs()})));
        }
        st.total += 1;
        *st.by_identity.entry(who.to_string()).or_insert(0) += 1;
        Ok(CopySlot {
            slots: self,
            who: who.to_string(),
        })
    }

    #[cfg(test)]
    pub(crate) fn running(&self) -> usize {
        self.lock().total
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock().queue.len()
    }
}

impl Drop for CopySlot<'_> {
    fn drop(&mut self) {
        let mut st = self.slots.lock();
        st.total = st.total.saturating_sub(1);
        if let Some(n) = st.by_identity.get_mut(&self.who) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                st.by_identity.remove(&self.who);
            }
        }
        self.slots.freed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slots(total: usize, wait_ms: u64) -> CopySlots {
        let slots = CopySlots::default();
        slots.configure(CopyCaps {
            total,
            per_identity: 1,
            wait: Duration::from_millis(wait_ms),
        });
        slots
    }

    fn reason(r: Result<CopySlot<'_>>) -> String {
        let e = r.map(|_| ()).unwrap_err();
        assert_eq!(e.code, ErrorCode::Busy);
        e.details["reason"].as_str().unwrap().to_string()
    }

    #[test]
    fn the_caps_hold_and_a_release_makes_room() {
        let slots = slots(2, 20);
        let ana = slots.take("ana", None).unwrap();
        assert_eq!(reason(slots.take("ana", None)), "identity_copies");
        let _bob = slots.take("bob", None).unwrap();
        assert_eq!(reason(slots.take("eva", None)), "copies");
        drop(ana);
        let _eva = slots.take("eva", None).unwrap();
        assert_eq!(slots.running(), 2);
    }

    #[test]
    fn those_waiting_are_served_in_the_order_they_came() {
        let slots = slots(1, 60_000);
        let held = slots.take("eva", None).unwrap();
        let order = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for (i, who) in ["ana", "bob", "carl", "dora"].into_iter().enumerate() {
                let (slots, order) = (&slots, &order);
                s.spawn(move || {
                    let _slot = slots.take(who, None).unwrap();
                    order.lock().unwrap().push(who);
                });
                while slots.waiting() != i + 1 {
                    std::thread::yield_now();
                }
            }
            drop(held);
        });
        assert_eq!(*order.lock().unwrap(), ["ana", "bob", "carl", "dora"]);
    }

    #[test]
    fn who_waits_gets_the_place_when_it_is_freed() {
        let slots = slots(1, 60_000);
        let held = slots.take("ana", None).unwrap();
        std::thread::scope(|s| {
            let waiter = s.spawn(|| slots.take("ana", None).map(|_| ()));
            std::thread::sleep(Duration::from_millis(50));
            assert!(!waiter.is_finished());
            drop(held);
            waiter.join().unwrap().unwrap();
        });
        assert_eq!(slots.running(), 0);
    }
}
