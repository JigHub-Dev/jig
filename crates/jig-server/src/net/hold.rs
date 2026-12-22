//! For the tests of the caps: keeps the operations of one server in flight until they are let go, so
//! that what runs at once is counted and does not depend on timing.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;

use crate::server::Server;
use crate::util::lock;

#[derive(Default)]
struct Gate {
    /// Operations that have arrived, and whether they may go on.
    state: Mutex<(usize, bool)>,
    changed: Condvar,
}

static HELD: LazyLock<Mutex<HashMap<usize, Arc<Gate>>>> = LazyLock::new(Default::default);

fn key(server: &Server) -> usize {
    std::ptr::from_ref(server) as usize
}

/// Holds the operations of one server until it is released or dropped.
pub(crate) struct Hold {
    server: usize,
    gate: Arc<Gate>,
}

impl Hold {
    pub(crate) fn of(server: &Server) -> Hold {
        let gate = Arc::new(Gate::default());
        lock(&HELD).insert(key(server), Arc::clone(&gate));
        Hold {
            server: key(server),
            gate,
        }
    }

    /// Waits until `n` operations have arrived; the limit only keeps a broken test from hanging.
    pub(crate) fn arrived(&self, n: usize) {
        let (state, late) = self
            .gate
            .changed
            .wait_timeout_while(lock(&self.gate.state), Duration::from_secs(60), |s| s.0 < n)
            .unwrap_or_else(|e| e.into_inner());
        assert!(!late.timed_out(), "only {} of {n} arrived", state.0);
    }

    pub(crate) fn count(&self) -> usize {
        lock(&self.gate.state).0
    }

    /// Lets the held operations go, and the ones that come later.
    pub(crate) fn release(&self) {
        lock(&HELD).remove(&self.server);
        lock(&self.gate.state).1 = true;
        self.gate.changed.notify_all();
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.release();
    }
}

pub(crate) fn wait(server: &Server) {
    let Some(gate) = lock(&HELD).get(&key(server)).cloned() else {
        return;
    };
    let mut state = lock(&gate.state);
    state.0 += 1;
    gate.changed.notify_all();
    let _released = gate
        .changed
        .wait_while(state, |s| !s.1)
        .unwrap_or_else(|e| e.into_inner());
}
