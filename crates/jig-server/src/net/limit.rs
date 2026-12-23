//! Rate limit of anonymous reads (P11): a token bucket per address and per address block, spent in
//! cost units so that a `diff` of everything weighs far more than reading one file.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::config::PublicLimits;
use crate::util::lock;
pub(crate) use jig_net::serve::ip_key;

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    at_ms: u64,
    cap: f64,
    /// Units a minute.
    rate: f64,
}

/// Buckets by key; refilled by the clock the caller passes, so tests do not sleep.
#[derive(Debug, Default)]
pub(crate) struct Limiter {
    buckets: Mutex<HashMap<String, Bucket>>,
    /// When the full buckets were last forgotten.
    swept_ms: AtomicU64,
}

/// The most buckets kept; past it the ones used longest ago go.
const MAX_BUCKETS: usize = 50_000;
/// How often the ones that are full again, which say nothing, are forgotten.
const SWEEP_MS: u64 = 60_000;

/// The keys an address spends from: itself and its block (IPv4 /24, IPv6 /48).
fn keys(ip: IpAddr) -> [String; 2] {
    let block = match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("b4:{}.{}.{}", o[0], o[1], o[2])
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("b6:{:x}:{:x}:{:x}", s[0], s[1], s[2])
        }
    };
    [ip_key(ip), block]
}

impl Limiter {
    /// Spends `cost` units for `ip`, or says in how many seconds there will be enough.
    pub(crate) fn take(
        &self,
        limits: &PublicLimits,
        ip: IpAddr,
        cost: u32,
        now_ms: u64,
    ) -> Result<(), u64> {
        let [one, block] = keys(ip);
        let plan = [
            (one, f64::from(limits.rate_per_min), f64::from(limits.burst)),
            (
                block,
                f64::from(limits.rate_per_min) * f64::from(limits.subnet_factor),
                f64::from(limits.burst) * f64::from(limits.subnet_factor),
            ),
        ];
        self.spend(&plan, cost, now_ms)
    }

    /// The budget of one person, which follows them whatever address they call from.
    pub(crate) fn take_person(
        &self,
        limits: &PublicLimits,
        person: &str,
        cost: u32,
        now_ms: u64,
    ) -> Result<(), u64> {
        self.take_outsider(limits, person, None, cost, now_ms)
    }

    /// Like [`Limiter::take_person`], for who reads a public project their token has no scope for: it
    /// also spends the budget of the `address` they call from (with its units per minute), shared by
    /// all the accounts behind it. Both or neither are spent.
    pub(crate) fn take_outsider(
        &self,
        limits: &PublicLimits,
        person: &str,
        address: Option<(IpAddr, u32)>,
        cost: u32,
        now_ms: u64,
    ) -> Result<(), u64> {
        let mut plan = vec![(
            format!("who:{person}"),
            f64::from(limits.rate_per_min),
            f64::from(limits.burst),
        )];
        if let Some((ip, units)) = address {
            let key = format!("out:{}", ip_key(ip));
            plan.push((key, f64::from(units), f64::from(units)));
        }
        self.spend(&plan, cost, now_ms)
    }

    /// Charges a person for what an answer turned out to weigh: it may leave them owing.
    pub(crate) fn charge_person(&self, person: &str, cost: u32) {
        if let Some(bucket) = lock(&self.buckets).get_mut(&format!("who:{person}")) {
            bucket.tokens = (bucket.tokens - f64::from(cost)).max(-bucket.cap);
        }
    }

    /// Takes `cost` from every bucket of `plan` (key, units per minute, capacity), or from none.
    fn spend(&self, plan: &[(String, f64, f64)], cost: u32, now_ms: u64) -> Result<(), u64> {
        let mut map = lock(&self.buckets);
        let due = now_ms.saturating_sub(self.swept_ms.load(Ordering::Relaxed)) >= SWEEP_MS;
        if due || map.len() >= MAX_BUCKETS {
            self.swept_ms.store(now_ms, Ordering::Relaxed);
            map.retain(|_, b| {
                let minutes = now_ms.saturating_sub(b.at_ms) as f64 / 60_000.0;
                b.tokens + minutes * b.rate < b.cap
            });
        }
        if map.len() >= MAX_BUCKETS {
            let mut used: Vec<u64> = map.values().map(|b| b.at_ms).collect();
            used.sort_unstable();
            let old = used[used.len() / 2];
            map.retain(|_, b| b.at_ms > old);
        }
        let mut wait_s: f64 = 0.0;
        for (key, rate, cap) in plan {
            let bucket = map.entry(key.clone()).or_insert(Bucket {
                tokens: *cap,
                at_ms: now_ms,
                cap: *cap,
                rate: *rate,
            });
            let elapsed_min = now_ms.saturating_sub(bucket.at_ms) as f64 / 60_000.0;
            bucket.tokens = (bucket.tokens + elapsed_min * rate).min(*cap);
            bucket.at_ms = now_ms;
            // One request dearer than the whole capacity could never pass: it takes a full bucket.
            let need = f64::from(cost).min(*cap);
            if bucket.tokens < need {
                wait_s = wait_s.max((need - bucket.tokens) / rate * 60.0);
            }
        }
        if wait_s > 0.0 {
            return Err(wait_s.ceil().max(1.0) as u64);
        }
        for (key, _, cap) in plan {
            if let Some(bucket) = map.get_mut(key) {
                bucket.tokens -= f64::from(cost).min(*cap);
            }
        }
        Ok(())
    }
}

/// How often each key may do something: a bucket of a minute's worth, refilled as the clock the
/// caller passes goes by.
#[derive(Debug, Default)]
pub(crate) struct Rate {
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl Rate {
    /// One of the `per_min` of `key`, or in how many seconds there will be one.
    pub(crate) fn take(&self, key: String, per_min: u32, now_ms: u64) -> Result<(), u64> {
        let cap = f64::from(per_min.max(1));
        let mut map = lock(&self.buckets);
        if map.len() >= MAX_BUCKETS {
            map.retain(|_, b| now_ms.saturating_sub(b.at_ms) < 60_000);
        }
        let bucket = map.entry(key).or_insert(Bucket {
            tokens: cap,
            at_ms: now_ms,
            cap,
            rate: cap,
        });
        let elapsed_min = now_ms.saturating_sub(bucket.at_ms) as f64 / 60_000.0;
        bucket.tokens = (bucket.tokens + elapsed_min * cap).min(cap);
        bucket.at_ms = now_ms;
        if bucket.tokens < 1.0 {
            return Err(((1.0 - bucket.tokens) / cap * 60.0).ceil().max(1.0) as u64);
        }
        bucket.tokens -= 1.0;
        Ok(())
    }
}

/// How many places of something each identity holds, so that one token cannot take them all.
#[derive(Debug, Default)]
pub(crate) struct PerIdentity {
    held: Arc<Mutex<HashMap<String, usize>>>,
}

/// One place of one identity, given back when dropped.
#[derive(Debug)]
pub(crate) struct Held {
    held: Arc<Mutex<HashMap<String, usize>>>,
    identity: String,
}

impl PerIdentity {
    /// A place for `identity`, unless it holds `most` already.
    pub(crate) fn take(&self, identity: String, most: usize) -> Option<Held> {
        let mut map = lock(&self.held);
        // Looked at before it is written down: a refusal leaves nothing behind.
        if map.get(&identity).copied().unwrap_or(0) >= most {
            return None;
        }
        *map.entry(identity.clone()).or_insert(0) += 1;
        Some(Held {
            held: Arc::clone(&self.held),
            identity,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut map = lock(&self.held);
        if let Some(count) = map.get_mut(&self.identity) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.identity);
            }
        }
    }
}

/// Why a [`Gate`] did not let someone in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// There is no place at all.
    Full,
    /// This person holds enough of them.
    Person,
    /// This address holds enough of them.
    Address,
}

/// Places that the people without an exception share. A person holds at most `per_person` of them and
/// never more than are still free, so the fuller it is the less each one may take, and whoever holds
/// none gets in while there is a place: a few accounts cannot keep the next one out.
#[derive(Debug)]
pub(crate) struct Gate {
    places: Arc<Semaphore>,
    per_person: usize,
    per_address: usize,
    persons: PerIdentity,
    addresses: PerIdentity,
}

/// One place, given back when dropped.
#[derive(Debug)]
pub(crate) struct Pass {
    _person: Held,
    _address: Option<Held>,
    _place: OwnedSemaphorePermit,
}

impl Gate {
    pub(crate) fn new(places: usize, per_person: usize, per_address: usize) -> Gate {
        Gate {
            places: Arc::new(Semaphore::new(places)),
            per_person,
            per_address,
            persons: PerIdentity::default(),
            addresses: PerIdentity::default(),
        }
    }

    /// A place for `person`, who calls from `address` (`None`: not counted by address).
    pub(crate) fn enter(&self, person: String, address: Option<String>) -> Result<Pass, Refused> {
        let free = self.places.available_permits();
        if free == 0 {
            return Err(Refused::Full);
        }
        let person = self
            .persons
            .take(person, self.per_person.min(free))
            .ok_or(Refused::Person)?;
        let address = match address {
            Some(a) => Some(
                self.addresses
                    .take(a, self.per_address)
                    .ok_or(Refused::Address)?,
            ),
            None => None,
        };
        let place = Arc::clone(&self.places)
            .try_acquire_owned()
            .map_err(|_| Refused::Full)?;
        Ok(Pass {
            _person: person,
            _address: address,
            _place: place,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> PublicLimits {
        PublicLimits {
            rate_per_min: 1000,
            burst: 1000,
            subnet_factor: 4,
            max_response_bytes: 1 << 20,
        }
    }

    fn ip(last: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, last])
    }

    #[test]
    fn a_thousand_small_reads_pass_and_twenty_heavy_ones_do_not() {
        let l = Limiter::default();
        for _ in 0..1000 {
            assert!(l.take(&limits(), ip(1), 1, 0).is_ok());
        }
        assert!(
            l.take(&limits(), ip(1), 1, 0).is_err(),
            "the bucket is empty"
        );

        let heavy = Limiter::default();
        let passed = (0..20)
            .filter(|_| heavy.take(&limits(), ip(2), 60, 0).is_ok())
            .count();
        assert_eq!(passed, 16, "1000 units buy 16 reads of 60");
        let wait = heavy.take(&limits(), ip(2), 60, 0).unwrap_err();
        assert!((1..=60).contains(&wait), "{wait}");
    }

    #[test]
    fn the_bucket_refills_with_time_and_neighbours_share_a_block() {
        let l = Limiter::default();
        for _ in 0..1000 {
            l.take(&limits(), ip(1), 1, 0).unwrap();
        }
        assert!(l.take(&limits(), ip(1), 1, 0).is_err());
        // Half a minute later, 500 units are back.
        assert!(l.take(&limits(), ip(1), 500, 30_000).is_ok());
        assert!(l.take(&limits(), ip(1), 1, 30_000).is_err());
        // Another address of the same /24 has its own bucket but the block's is 4000 in all.
        let l = Limiter::default();
        let mut passed = 0;
        for last in 1..=10u8 {
            for _ in 0..1000 {
                if l.take(&limits(), ip(last), 1, 0).is_ok() {
                    passed += 1;
                }
            }
        }
        assert_eq!(passed, 4000);
        // A different block is not affected.
        assert!(l.take(&limits(), IpAddr::from([10, 0, 1, 1]), 1, 0).is_ok());
    }

    #[test]
    fn one_identity_holds_no_more_than_its_share() {
        let places = PerIdentity::default();
        let first = places.take("a".into(), 2).unwrap();
        let _second = places.take("a".into(), 2).unwrap();
        assert!(places.take("a".into(), 2).is_none());
        assert!(places.take("b".into(), 2).is_some(), "another has its own");
        drop(first);
        assert!(places.take("a".into(), 2).is_some());
    }

    #[test]
    fn a_request_dearer_than_the_bucket_takes_a_full_one() {
        let l = Limiter::default();
        let tiny = PublicLimits {
            rate_per_min: 10,
            burst: 10,
            subnet_factor: 1,
            max_response_bytes: 1 << 20,
        };
        assert!(l.take(&tiny, ip(1), 60, 0).is_ok());
        assert!(l.take(&tiny, ip(1), 60, 0).is_err());
    }
}
