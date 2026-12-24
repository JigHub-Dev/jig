//! A least-recently-used cache with a ceiling in bytes, shared by every project of the process:
//! what a server keeps parsed in memory does not grow with the projects it hosts.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct ByteLru<K, V: ?Sized> {
    state: Mutex<State<K, V>>,
}

#[derive(Debug)]
struct State<K, V: ?Sized> {
    map: HashMap<K, Slot<V>>,
    held: u64,
    cap: u64,
    /// The most recently used that stay even when they are bigger than the ceiling.
    least: usize,
    clock: u64,
}

#[derive(Debug)]
struct Slot<V: ?Sized> {
    value: Arc<V>,
    bytes: u64,
    /// The clock at its last use, which orders them, and when that was.
    turn: u64,
    used: Instant,
}

impl<K: Hash + Eq + Clone, V: ?Sized> ByteLru<K, V> {
    pub fn new(cap: u64) -> ByteLru<K, V> {
        ByteLru {
            state: Mutex::new(State {
                map: HashMap::new(),
                held: 0,
                cap,
                least: 0,
                clock: 0,
            }),
        }
    }

    /// As [`ByteLru::new`], but the `least` most recently used are kept whatever they weigh: for
    /// values where reading one again for every request costs more than holding it.
    pub fn keeping(cap: u64, least: usize) -> ByteLru<K, V> {
        let lru = ByteLru::new(cap);
        lru.state().least = least;
        lru
    }

    fn state(&self) -> MutexGuard<'_, State<K, V>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_cap(&self, cap: u64) {
        let mut state = self.state();
        state.cap = cap;
        let least = state.least;
        state.trim(0, least);
    }

    /// Bytes held now, by the sizes the values were inserted with.
    pub fn held(&self) -> u64 {
        self.state().held
    }

    /// Drops the least recently used until `bytes` more would fit (all of them, if they never will):
    /// before something that takes that much for a while.
    pub fn make_room(&self, bytes: u64) {
        self.state().trim(bytes, 0);
    }

    pub fn get(&self, key: &K) -> Option<Arc<V>> {
        let mut state = self.state();
        state.clock += 1;
        let clock = state.clock;
        state.map.get_mut(key).map(|slot| {
            slot.turn = clock;
            slot.used = Instant::now();
            Arc::clone(&slot.value)
        })
    }

    /// Keeps `value`, dropping the least recently used until it fits. One that is bigger than the
    /// whole ceiling is not kept (its caller still has it), unless this one keeps some regardless.
    pub fn insert(&self, key: K, value: Arc<V>, bytes: u64) {
        let mut state = self.state();
        if let Some(old) = state.map.remove(&key) {
            state.held -= old.bytes;
        }
        if bytes > state.cap && state.least == 0 {
            return;
        }
        let others = state.least.saturating_sub(1);
        state.trim(bytes, others);
        state.clock += 1;
        let slot = Slot {
            value,
            bytes,
            turn: state.clock,
            used: Instant::now(),
        };
        state.held += bytes;
        state.map.insert(key, slot);
    }

    /// Drops every entry whose key `keep` does not accept.
    pub fn retain(&self, keep: impl Fn(&K) -> bool) {
        let mut state = self.state();
        state.map.retain(|k, _| keep(k));
        state.held = state.map.values().map(|slot| slot.bytes).sum();
    }

    /// Drops what nobody asked for in the last `after`, also what [`ByteLru::keeping`] keeps over the
    /// ceiling. Whether anything left.
    pub fn release_unused(&self, after: Duration) -> bool {
        let mut state = self.state();
        let before = state.map.len();
        state.map.retain(|_, slot| slot.used.elapsed() < after);
        state.held = state.map.values().map(|slot| slot.bytes).sum();
        state.map.len() < before
    }

    pub fn remove(&self, key: &K) {
        let mut state = self.state();
        if let Some(slot) = state.map.remove(key) {
            state.held -= slot.bytes;
        }
    }
}

impl<K: Hash + Eq + Clone, V: ?Sized> State<K, V> {
    fn trim(&mut self, incoming: u64, least: usize) {
        while self.map.len() > least && self.held.saturating_add(incoming) > self.cap {
            let Some(oldest) = (self.map.iter())
                .min_by_key(|(_, slot)| slot.turn)
                .map(|(k, _)| k.clone())
            else {
                return;
            };
            if let Some(slot) = self.map.remove(&oldest) {
                self.held -= slot.bytes;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ByteLru;
    use std::sync::Arc;

    #[test]
    fn the_least_recently_used_leaves_and_the_ceiling_holds() {
        let lru: ByteLru<u8, u8> = ByteLru::new(100);
        lru.insert(1, Arc::new(1), 40);
        lru.insert(2, Arc::new(2), 40);
        assert!(lru.get(&1).is_some());
        lru.insert(3, Arc::new(3), 40);
        assert!(lru.get(&2).is_none() && lru.get(&1).is_some() && lru.get(&3).is_some());
        assert_eq!(lru.held(), 80);
        lru.insert(4, Arc::new(4), 101);
        assert!(lru.get(&4).is_none());
        assert_eq!(lru.held(), 80);
        lru.set_cap(40);
        assert_eq!(lru.held(), 40);
        lru.make_room(1000);
        assert_eq!(lru.held(), 0);
    }

    #[test]
    fn the_last_ones_stay_even_over_the_ceiling() {
        let lru: ByteLru<u8, u8> = ByteLru::keeping(100, 2);
        for key in 1..=3 {
            lru.insert(key, Arc::new(key), 150);
        }
        assert!(lru.get(&1).is_none() && lru.get(&2).is_some() && lru.get(&3).is_some());
        assert_eq!(lru.held(), 300);
        lru.set_cap(10);
        assert_eq!(lru.held(), 300);
        lru.retain(|_| false);
        assert_eq!(lru.held(), 0);
    }
}
