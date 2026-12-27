//! DPoP proofs (RFC 9449 §4.3) and the cache that stops one from being used twice.

// lang:begin

use jig_types::{msg, tr};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use serde_json::Value;

use crate::jwt::{Alg, Check, Denied, Jwk, b64, sha256, split, verify};

/// The longest proof the server reads.
const MAX_PROOF_BYTES: usize = 4096;
/// Most live proofs of one person: some 400 requests a second with a window of 60 s.
const MAX_PER_PERSON: usize = 25_000;
/// Live proofs in all that are ever remembered, `[net] max_dpop_proofs` (memory: see `PROTOCOLO.md`).
/// A third of it is where the share of each person starts to count.
pub const MAX_REMEMBERED: usize = 1_500_000;
/// What a person may always have, however full the memory is.
const MIN_PER_PERSON: usize = 500;
/// Most live proofs from one address (an IPv4 address or an IPv6 /64), whoever sends them.
const MAX_PER_ADDRESS: usize = 50_000;
/// How much further than the monotonic clock one request may move the latest time.
const CLOCK_SLACK_S: u64 = 2;
/// How long `health` goes on saying that the clock went back, once proofs are taken again.
const CLOCK_NOTE_S: u64 = 600;
/// The most expired proofs forgotten by one request, so that none waits for all of them.
const FORGET_PER_CALL: usize = 1_000;

/// What a proof must say about the request that carries it.
pub struct Expected<'a> {
    /// HTTP method of the request.
    pub method: &'a str,
    /// Public URL of the request without query or fragment.
    pub htu: &'a str,
    /// The access token the proof accompanies (`ath` is its SHA-256).
    pub token: &'a str,
    pub now_s: u64,
    pub window_s: u64,
    pub algs: &'a [Alg],
}

/// A proof that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    /// Thumbprint of the key that signed it (compared with the token's `cnf.jkt`).
    pub jkt: String,
    pub jti: String,
    pub iat: u64,
}

fn text<'a>(claims: &'a Value, name: &str) -> Check<&'a str> {
    claims
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Denied::new(
                tr!(es: "la prueba DPoP no trae '{name}'", en: "the DPoP proof has no '{name}'"),
            )
        })
}

/// Checks a proof's shape, signature and claims against the request. It does not remember the `jti`:
/// the caller does that with [`Replay::register`] once the whole request is accepted.
pub fn verify_proof(proof: &str, want: &Expected<'_>) -> Check<Proof> {
    let parts = split(proof, MAX_PROOF_BYTES)?;
    if parts.header.get("typ").and_then(Value::as_str) != Some("dpop+jwt") {
        return Err(Denied::new(
            msg!(
                es: "la prueba DPoP no tiene typ dpop+jwt",
                en: "the DPoP proof does not have typ dpop+jwt"
            )
            .get(),
        ));
    }
    let alg = parts
        .header
        .get("alg")
        .and_then(Value::as_str)
        .and_then(Alg::from_name)
        .filter(|a| want.algs.contains(a))
        .ok_or_else(|| {
            Denied::new(
                msg!(
                    es: "algoritmo de la prueba DPoP no admitido",
                    en: "unsupported algorithm in the DPoP proof"
                )
                .get(),
            )
        })?;
    let jwk = parts
        .header
        .get("jwk")
        .filter(|j| j.is_object())
        .ok_or_else(|| {
            Denied::new(
                msg!(es: "la prueba DPoP no trae jwk", en: "the DPoP proof has no jwk").get(),
            )
        })?;
    let jwk = Jwk::parse(jwk)?;
    verify(alg, &jwk.key, parts.signing_input, &parts.signature)?;

    let claims = &parts.payload;
    let jti = text(claims, "jti")?.to_string();
    if text(claims, "htm")? != want.method {
        return Err(Denied::new(
            msg!(
                es: "htm de la prueba DPoP no coincide",
                en: "the DPoP proof's htm does not match"
            )
            .get(),
        ));
    }
    let htu = text(claims, "htu")?;
    let htu = htu.split(['?', '#']).next().unwrap_or(htu);
    if htu != want.htu {
        return Err(Denied::new(
            msg!(
                es: "htu de la prueba DPoP no coincide",
                en: "the DPoP proof's htu does not match"
            )
            .get(),
        ));
    }
    let iat = claims.get("iat").and_then(Value::as_u64).ok_or_else(|| {
        Denied::new(msg!(es: "la prueba DPoP no trae iat", en: "the DPoP proof has no iat").get())
    })?;
    if iat.abs_diff(want.now_s) > want.window_s {
        return Err(Denied::new(
            msg!(
                es: "iat de la prueba DPoP fuera de la ventana",
                en: "the DPoP proof's iat is outside the window"
            )
            .get(),
        ));
    }
    if text(claims, "ath")? != b64(&sha256(want.token.as_bytes())) {
        return Err(Denied::new(
            msg!(
                es: "ath de la prueba DPoP no corresponde al token",
                en: "the DPoP proof's ath does not match the token"
            )
            .get(),
        ));
    }
    Ok(Proof {
        jkt: jwk.key.thumbprint,
        jti,
        iat,
    })
}

/// Proof identifiers seen recently, so a stolen proof cannot be replayed inside its window.
///
/// Each person has a part of their own, and a live proof is never forgotten. While there is room, a
/// person may hold `per_person`. Once `most` are remembered, one is refused only past their share
/// (`most` over the persons that hold any), and past twice `most` only past `floor`. Over the last
/// stretch that least shrinks, so whoever holds most is refused first. One address holds at most
/// `per_address` among all its persons. The clients of `[[net.limits.identity]]` are listed: they
/// carry the proofs of many, so neither shares nor addresses apply to them, and the last `reserve`
/// places below `ceiling` are theirs. At `ceiling` nobody is taken. Persons and addresses are kept as
/// keyed hashes of a fixed size, whatever their length.
pub struct Replay {
    per_person: usize,
    most: usize,
    floor: usize,
    ceiling: usize,
    per_address: usize,
    reserve: usize,
    salt: [u8; 16],
    seen: Mutex<Seen>,
}

/// The last time the clock went back far enough to refuse proofs, for `health`.
pub type ClockNotice = Arc<Mutex<Option<SetBack>>>;

pub struct SetBack {
    back_s: u64,
    refusing_until: Instant,
    said_until: Instant,
}

/// What `health` has to say at `now` about the clock having gone back.
pub fn clock_warning(notice: &ClockNotice, now: Instant) -> Option<String> {
    let notice = lock(notice);
    let set = notice.as_ref().filter(|set| now < set.said_until)?;
    let left = set.refusing_until.saturating_duration_since(now).as_secs();
    let state = if left > 0 {
        tr!(
            es: "rechaza con 401 las pruebas DPoP durante {left} s más",
            en: "rejects DPoP proofs with 401 for {left} s more")
    } else {
        msg!(
            es: "rechazó con 401 las pruebas DPoP durante cerca de un minuto",
            en: "rejected DPoP proofs with 401 for about a minute"
        )
        .get()
        .to_string()
    };
    Some(tr!(
            es: "el reloj del servidor retrocedió {} s: para que no se repita una prueba ya olvidada, \
         jigd {state}",
            en: "the server clock went back {} s: so that a forgotten proof cannot be replayed, jigd {state}",
        set.back_s
    ))
}

/// Who a proof is charged to.
pub struct Holder<'a> {
    pub person: &'a str,
    /// `None`: not counted by address.
    pub address: Option<&'a str>,
    /// The client is one of `[[net.limits.identity]]`.
    pub listed: bool,
    /// A cap of its own for `person`, in place of the common one.
    pub most: Option<usize>,
}

/// The first 16 bytes of a SHA-256: of a fixed size, whatever the client wrote.
type Id = [u8; 16];

/// When a proof may be forgotten, its identifier, whose it is and from where; the soonest on top of
/// the heap.
type Due = Reverse<(u64, Id, Id, Option<NonZeroU64>)>;

#[derive(Default)]
struct Seen {
    proofs: HashSet<Id>,
    /// The same, soonest to expire first.
    due: BinaryHeap<Due>,
    held: HashMap<Id, u32>,
    addresses: HashMap<NonZeroU64, u32>,
    /// The latest time seen, and when by the monotonic clock: what is forgotten is forgotten against
    /// it, and a proof too old for it is refused. The wall clock only moves it as far as the
    /// monotonic one has gone.
    mark: Option<(u64, Instant)>,
    /// The longest a proof has had to be remembered; the two clocks further apart than this are a
    /// jump.
    span_s: u64,
    /// A proof made before this is refused, as it may have been forgotten in a jump of the clock.
    barred_s: u64,
    notice: ClockNotice,
    #[cfg(test)]
    jumps: u32,
    /// When a refusal below the ceiling, and one at it, were last put on record.
    noted_share_s: Option<u64>,
    noted_full_s: Option<u64>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How often the refusals for room are put on record.
const NOTE_EVERY_S: u64 = 60;

fn less<K: std::hash::Hash + Eq>(counts: &mut HashMap<K, u32>, key: &K) {
    if let Some(count) = counts.get_mut(key) {
        *count -= 1;
        if *count == 0 {
            counts.remove(key);
        }
    }
}

impl Seen {
    fn latest_s(&self) -> u64 {
        self.mark.map_or(0, |(latest, _)| latest)
    }

    /// Moves the latest time on by both clocks. A wall clock that jumped (set wrong, set right, or
    /// ahead after a sleep the monotonic one did not count) starts the memory over from where it is.
    fn tick(&mut self, wall_s: u64, mono: Instant) {
        let Some((latest, at)) = self.mark else {
            self.mark = Some((wall_s, mono));
            return;
        };
        let expected = latest + mono.saturating_duration_since(at).as_secs();
        if wall_s.abs_diff(expected) > self.span_s {
            self.start_over(wall_s, expected, mono);
            self.mark = Some((wall_s, mono));
        } else if wall_s.min(expected + CLOCK_SLACK_S) > latest {
            self.mark = Some((wall_s.min(expected + CLOCK_SLACK_S), mono));
        }
    }

    /// Forgets what a proof made before `now_s` needs no memory to be refused; what may have been
    /// made after it stays. A clock that went back may have forgotten proofs made after `now_s`, so
    /// those of the next window are refused too.
    fn start_over(&mut self, now_s: u64, expected_s: u64, mono: Instant) {
        let back_s = expected_s.saturating_sub(now_s);
        let wait_s = if back_s > 0 {
            self.span_s.saturating_sub(1)
        } else {
            0
        };
        self.barred_s = now_s + wait_s;
        // lang:end
        eprintln!(
            "jigd: aviso: el reloj saltó ({expected_s} esperado, {now_s} leído); \
             se rechazan las pruebas DPoP con iat anterior a {}",
            self.barred_s
        );
        // lang:begin
        if back_s > 0 {
            let refusing_until = mono + Duration::from_secs(wait_s);
            *lock(&self.notice) = Some(SetBack {
                back_s,
                refusing_until,
                said_until: refusing_until + Duration::from_secs(CLOCK_NOTE_S),
            });
        }
        self.noted_share_s = None;
        self.noted_full_s = None;
        #[cfg(test)]
        {
            self.jumps += 1;
        }
        for Reverse(entry) in std::mem::take(&mut self.due) {
            if entry.0 > now_s {
                self.due.push(Reverse(entry));
            } else {
                self.forget(entry);
            }
        }
    }

    fn forget(&mut self, (_, proof, person, address): (u64, Id, Id, Option<NonZeroU64>)) {
        self.proofs.remove(&proof);
        less(&mut self.held, &person);
        if let Some(address) = address {
            less(&mut self.addresses, &address);
        }
    }

    fn forget_expired(&mut self) {
        for _ in 0..FORGET_PER_CALL {
            let latest = self.latest_s();
            if !self.due.peek().is_some_and(|d| (d.0).0 <= latest) {
                break;
            }
            let Some(Reverse(entry)) = self.due.pop() else {
                break;
            };
            self.forget(entry);
        }
    }
}

impl Default for Replay {
    fn default() -> Replay {
        Replay::new(MAX_REMEMBERED)
    }
}

impl Replay {
    /// The cache of a server that remembers at most `ceiling` proofs.
    pub fn new(ceiling: usize) -> Replay {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some((per_person, most, floor, per_address)) = TEST_CAPS.get() {
            return Replay::with_caps(per_person, most, floor, ceiling).per_address(per_address);
        }
        let most = (ceiling / 3).max(1);
        let mut replay = Replay::with_caps(MAX_PER_PERSON, most, MIN_PER_PERSON, ceiling);
        replay.reserve = (ceiling / 15).min(100_000);
        replay.per_address = MAX_PER_ADDRESS;
        replay
    }

    /// Caps as given, with no cap by address and nothing reserved.
    pub fn with_caps(per_person: usize, most: usize, floor: usize, ceiling: usize) -> Replay {
        let mut salt = [0; 16];
        // Without randomness the hashes are only unkeyed; nothing else changes.
        let _ = SystemRandom::new().fill(&mut salt);
        Replay {
            per_person,
            most,
            floor,
            ceiling,
            per_address: usize::MAX,
            reserve: 0,
            salt,
            seen: Mutex::default(),
        }
    }

    /// Shared with `health`.
    pub fn clock_notice(&self) -> ClockNotice {
        Arc::clone(&lock(&self.seen).notice)
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_back_for_test(&self, notice: &ClockNotice, back_s: u64) {
        let until = Instant::now() + Duration::from_secs(60);
        *lock(notice) = Some(SetBack {
            back_s,
            refusing_until: until,
            said_until: until,
        });
    }

    #[cfg(any(test, feature = "test-hooks"))]
    fn per_address(mut self, most: usize) -> Replay {
        self.per_address = most;
        self
    }

    fn hash(&self, text: &str) -> Id {
        let mut input = self.salt.to_vec();
        input.extend_from_slice(text.as_bytes());
        let mut id = Id::default();
        id.copy_from_slice(&sha256(&input)[..16]);
        id
    }

    #[cfg(test)]
    fn register(&self, person: &str, proof: &Proof, now_s: u64, window_s: u64) -> Check<()> {
        let holder = Holder {
            person,
            address: None,
            listed: false,
            most: None,
        };
        self.register_for(&holder, proof, window_s, || at(now_s, now_s))
    }

    /// Remembers `(jkt, jti)` for `holder` while the proof's `iat` is inside the window. An error if it
    /// was already remembered (a replay), if it is too old by now or older than a jump of the clock,
    /// or if there is no room for `holder` (with when to come back). `clock` gives the wall time in
    /// seconds and the monotonic one; it is read under the lock, so no reading is older than the last.
    pub fn register_for(
        &self,
        holder: &Holder<'_>,
        proof: &Proof,
        window_s: u64,
        clock: impl FnOnce() -> (u64, Instant),
    ) -> Check<()> {
        let key = self.hash(&format!("{}|{}", proof.jkt, proof.jti));
        let person = self.hash(holder.person);
        let address = holder.address.filter(|_| !holder.listed).and_then(|a| {
            let id = self.hash(a);
            NonZeroU64::new(u64::from_le_bytes([
                id[0], id[1], id[2], id[3], id[4], id[5], id[6], id[7],
            ]))
        });
        // The last second `iat` passes is `iat + window`, plus one of slack.
        let until = proof.iat + window_s + 2;
        let mut seen = lock(&self.seen);
        let (now_s, mono) = clock();
        seen.span_s = seen.span_s.max(window_s + 2);
        seen.tick(now_s, mono);
        seen.forget_expired();
        if seen.proofs.contains(&key) {
            return Err(Denied::new(
                msg!(
                    es: "prueba DPoP repetida (jti ya usado)",
                    en: "repeated DPoP proof (jti already used)"
                )
                .get(),
            ));
        }
        if until <= seen.latest_s() || proof.iat < seen.barred_s {
            return Err(Denied::new(
                msg!(
                    es: "iat de la prueba DPoP fuera de la ventana",
                    en: "the DPoP proof's iat is outside the window"
                )
                .get(),
            ));
        }
        let holds = seen.held.get(&person).map_or(0, |n| *n as usize);
        let total = seen.proofs.len();
        let share_until = self.most.saturating_mul(2);
        let end = if holder.listed {
            self.ceiling
        } else {
            self.ceiling - self.reserve.min(self.ceiling)
        };
        let per_person = holder.most.unwrap_or(self.per_person);
        let least = self.floor.min(per_person);
        let room = if total >= end {
            0
        } else if holder.listed || total < self.most {
            per_person
        } else if total < share_until {
            let persons = seen.held.len() + usize::from(holds == 0);
            (self.most / persons).max(self.floor).min(per_person)
        } else {
            let left = (end - total) as u128;
            let stretch = (end - share_until) as u128;
            (least as u128 * left).div_ceil(stretch) as usize
        };
        let from = address.and_then(|a| seen.addresses.get(&a));
        let crowded = from.is_some_and(|n| *n as usize >= self.per_address);
        if holds >= room || crowded {
            let full = total >= end;
            let why = if full {
                msg!(
                    es: "la memoria de pruebas DPoP está en su máximo (max_dpop_proofs)",
                    en: "the DPoP proof memory is full (max_dpop_proofs)"
                )
                .get()
            } else if holds >= room {
                msg!(
                    es: "no queda sitio para más pruebas DPoP de esta persona",
                    en: "no room for more DPoP proofs from this person"
                )
                .get()
            } else {
                msg!(
                    es: "no queda sitio para más pruebas DPoP desde esta dirección",
                    en: "no room for more DPoP proofs from this address"
                )
                .get()
            };
            // Every request past a cap would be one more line: one now and then says it.
            let noted = if full {
                &mut seen.noted_full_s
            } else {
                &mut seen.noted_share_s
            };
            let record = noted.is_none_or(|at| now_s >= at + NOTE_EVERY_S);
            if record {
                *noted = Some(now_s);
            }
            return Err(Denied::busy(why, window_s, record));
        }
        *seen.held.entry(person).or_insert(0) += 1;
        if let Some(address) = address {
            *seen.addresses.entry(address).or_insert(0) += 1;
        }
        seen.proofs.insert(key);
        seen.due.push(Reverse((until, key, person, address)));
        Ok(())
    }
}

/// The two clocks a test sets: the wall one, and the monotonic one in seconds from a start.
#[cfg(test)]
fn at(wall_s: u64, mono_s: u64) -> (u64, Instant) {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(Instant::now);
    (wall_s, start + std::time::Duration::from_secs(mono_s))
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    /// Caps for the caches made on this thread, so that a test can fill a running server's.
    pub static TEST_CAPS: std::cell::Cell<Option<(usize, usize, usize, usize)>> =
        const { std::cell::Cell::new(None) };
}

// lang:end
#[cfg(test)]
mod tests {
    use super::*;

    fn proof(jti: &str, iat: u64) -> Proof {
        Proof {
            jkt: "k".into(),
            jti: jti.into(),
            iat,
        }
    }

    #[test]
    fn one_person_fills_only_their_own_part_and_it_empties_with_the_window() {
        let replay = Replay::with_caps(2, 100, 1, 1000);
        replay.register("a", &proof("1", 1000), 1000, 60).unwrap();
        replay.register("a", &proof("2", 1000), 1000, 60).unwrap();
        let full = replay
            .register("a", &proof("3", 1000), 1000, 60)
            .unwrap_err();
        assert!(
            full.1.is_some_and(|b| b.after_s == 60),
            "a cap, not a bad proof"
        );
        replay.register("b", &proof("4", 1000), 1000, 60).unwrap();
        // Still a replay while `iat` passes, full or not, and for whoever sends it.
        for person in ["a", "b"] {
            let again = replay
                .register(person, &proof("1", 1000), 1060, 60)
                .unwrap_err();
            assert_eq!(again.1, None, "{again}");
        }
        assert!(replay.register("a", &proof("3", 1060), 1060, 60).is_err());
        replay.register("a", &proof("3", 1062), 1062, 60).unwrap();
        let seen = lock(&replay.seen);
        assert_eq!(
            (seen.proofs.len(), seen.due.len(), seen.held.len()),
            (1, 1, 1)
        );
    }

    #[test]
    fn a_full_memory_refuses_who_is_over_their_share_and_never_a_light_one() {
        let replay = Replay::with_caps(100, 1000, 5, 100_000);
        let mut n = 0;
        let mut take = |person: &str, most: usize| {
            (0..most)
                .take_while(|_| {
                    n += 1;
                    let p = proof(&n.to_string(), 1000);
                    replay.register(person, &p, 1000, 60).is_ok()
                })
                .count()
        };
        // Twenty persons fill it.
        for i in 0..20 {
            assert_eq!(take(&format!("heavy{i}"), 50), 50);
        }
        assert_eq!(take("heavy0", 1), 0, "already at its share, 1000 / 20");
        assert_eq!(take("light", 1), 1, "a new one gets in");
        assert_eq!(take("light", 100), 1000 / 21 - 1, "up to the share");
        // However many come, and past twice the total, the least is still there for a newcomer.
        for i in 0..400 {
            take(&format!("more{i}"), 100);
        }
        assert!(lock(&replay.seen).proofs.len() >= 2000);
        assert_eq!(take("late", 100), 5);
        assert_eq!(take("heavy1", 1), 0);
        let held = lock(&replay.seen).proofs.len();
        assert!(held <= 2 * 1000 + 422 * 5, "{held}");
    }

    #[test]
    fn at_the_ceiling_the_heaviest_are_refused_first_and_no_live_proof_is_forgotten() {
        // Share from 100 proofs, the least (10) from 200, nothing from 300.
        let replay = Replay::with_caps(100, 100, 10, 300);
        let mut n = 0;
        let mut ask = |person: &str, now_s: u64| {
            n += 1;
            replay.register(person, &proof(&n.to_string(), now_s), now_s, 60)
        };
        for _ in 0..100 {
            ask("heavy", 1000).unwrap();
        }
        for _ in 0..8 {
            ask("middle", 1000).unwrap();
        }
        // Newcomers fill it; from 270 on the least a person may hold is under 3, under 8 from 222.
        let mut i = 0;
        while lock(&replay.seen).proofs.len() < 250 {
            ask(&format!("new{i}"), 1000).unwrap();
            i += 1;
        }
        assert!(ask("heavy", 1000).is_err());
        assert!(ask("middle", 1000).is_err(), "8 held, the least is now 5");
        ask("light", 1000).unwrap();
        while lock(&replay.seen).proofs.len() < 300 {
            ask(&format!("new{i}"), 1000).unwrap();
            i += 1;
        }
        let refused = |r: Check<()>| r.unwrap_err().1.expect("a cap");
        assert!(refused(ask("newest", 1000)).record, "said once");
        assert!(
            !refused(ask("newer", 1000)).record,
            "and not at every request"
        );
        assert!(!refused(ask("heavy", 1059)).record);
        assert!(refused(ask("heavy", 1060)).record, "again a minute later");
        assert_eq!(
            lock(&replay.seen).proofs.len(),
            300,
            "nothing was forgotten"
        );
        let again = replay.register("heavy", &proof("1", 1000), 1060, 60);
        assert_eq!(again.unwrap_err().1, None, "a replay is still one");
        ask("newest", 1062).unwrap();
    }

    #[test]
    fn a_request_with_an_old_clock_cannot_bring_back_a_forgotten_proof() {
        let replay = Replay::with_caps(10, 10, 1, 100);
        replay.register("a", &proof("1", 1000), 1000, 60).unwrap();
        replay.register("b", &proof("2", 1062), 1062, 60).unwrap();
        assert_eq!(lock(&replay.seen).proofs.len(), 1, "forgotten");
        let late = replay.register("a", &proof("1", 1000), 1060, 60);
        assert_eq!(late.unwrap_err().1, None);
    }

    #[test]
    fn one_request_forgets_only_so_many_expired_proofs() {
        let replay = Replay::with_caps(10_000, 10_000, 1, 10_000);
        for i in 0..2500 {
            replay
                .register("a", &proof(&i.to_string(), 1000), 1000, 60)
                .unwrap();
        }
        for (n, left) in [(1, 1501), (2, 502), (3, 3)] {
            let p = proof(&format!("later{n}"), 2000);
            replay.register("b", &p, 2000, 60).unwrap();
            assert_eq!(lock(&replay.seen).proofs.len(), left);
        }
    }

    #[test]
    fn one_address_holds_so_many_and_a_listed_client_is_not_counted() {
        let replay = Replay::with_caps(10, 100, 1, 1000).per_address(3);
        let mut n = 0;
        let mut ask = |person: &str, address: &str, listed: bool| {
            n += 1;
            let holder = Holder {
                person,
                address: Some(address),
                listed,
                most: None,
            };
            replay.register_for(&holder, &proof(&n.to_string(), 1000), 60, || at(1000, 1000))
        };
        for person in ["a", "b", "c"] {
            ask(person, "ip:1", false).unwrap();
        }
        assert!(ask("d", "ip:1", false).unwrap_err().1.is_some());
        ask("d", "ip:2", false).unwrap();
        for _ in 0..5 {
            ask("web", "ip:1", true).unwrap();
        }
    }

    #[test]
    fn the_last_places_are_the_listed_clients() {
        let mut replay = Replay::with_caps(100, 100, 100, 40);
        replay.reserve = 10;
        let mut n = 0;
        let mut ask = |person: &str, listed: bool| {
            n += 1;
            let holder = Holder {
                person,
                address: None,
                listed,
                most: None,
            };
            replay.register_for(&holder, &proof(&n.to_string(), 1000), 60, || at(1000, 1000))
        };
        for i in 0..30 {
            ask(&format!("sybil{i}"), false).unwrap();
        }
        assert!(ask("newcomer", false).is_err());
        for _ in 0..10 {
            ask("web", true).unwrap();
        }
        assert!(ask("web", true).is_err(), "the ceiling holds for them too");
    }

    #[test]
    fn refusals_below_the_ceiling_go_on_record_once_a_minute() {
        let replay = Replay::with_caps(1, 100, 1, 1000);
        replay.register("a", &proof("0", 1000), 1000, 60).unwrap();
        let ask = |jti: &str, at: u64| {
            let refused = replay.register("a", &proof(jti, 1000), at, 60);
            refused.unwrap_err().1.expect("a cap").record
        };
        assert!(ask("1", 1000));
        assert!(!ask("2", 1001));
        assert!(!ask("3", 1059));
        assert!(ask("4", 1060));
    }

    /// A new proof made at `iat`, seen with the two clocks as given.
    fn seen_at(replay: &Replay, jti: &str, iat: u64, wall_s: u64, mono_s: u64) -> bool {
        let holder = Holder {
            person: "a",
            address: None,
            listed: false,
            most: None,
        };
        replay
            .register_for(&holder, &proof(jti, iat), 60, || at(wall_s, mono_s))
            .is_ok()
    }

    fn jumps(replay: &Replay) -> u32 {
        lock(&replay.seen).jumps
    }

    #[test]
    fn a_clock_an_hour_ahead_and_then_right_again_neither_stops_nor_replays() {
        let replay = Replay::default();
        assert!(seen_at(&replay, "before", 10_000, 10_000, 0));
        assert!(seen_at(&replay, "ahead", 13_601, 13_601, 1));
        assert!(!seen_at(&replay, "before", 10_000, 13_601, 1));
        assert!(!seen_at(&replay, "made before the jump", 13_598, 13_602, 2));
        // Back again: a minute of refusals.
        assert!(!seen_at(&replay, "right", 10_003, 10_003, 3));
        assert_eq!(jumps(&replay), 2);
        assert!(seen_at(&replay, "after the minute", 10_064, 10_064, 64));
        assert!(!seen_at(&replay, "before", 10_000, 10_004, 64));
        assert!(seen_at(&replay, "later", 10_100, 10_100, 100));
        // When real time gets to where the wrong clock was, what was seen then is still known.
        assert!(!seen_at(&replay, "ahead", 13_601, 13_601, 3601));
        assert!(seen_at(&replay, "new", 13_601, 13_601, 3601));
    }

    #[test]
    fn a_clock_an_hour_behind_neither_stops_nor_replays() {
        let replay = Replay::default();
        assert!(seen_at(&replay, "before", 10_000, 10_000, 0));
        assert!(!seen_at(&replay, "behind", 6_401, 6_401, 1));
        assert!(!seen_at(&replay, "before", 10_000, 6_401, 1));
        assert!(seen_at(&replay, "a minute on", 6_462, 6_462, 62));
        assert!(!seen_at(&replay, "before", 10_000, 6_462, 62));
        assert!(seen_at(&replay, "right", 10_002, 10_002, 63));
        assert!(!seen_at(&replay, "before", 10_000, 10_002, 63));
        assert!(!seen_at(&replay, "a minute on", 6_462, 10_002, 63));
        assert_eq!(jumps(&replay), 2);
    }

    #[test]
    fn a_clock_set_back_100_seconds_does_not_bring_back_a_forgotten_proof() {
        let replay = Replay::default();
        let notice = replay.clock_notice();
        assert!(seen_at(&replay, "old", 10_000, 10_000, 0));
        assert!(seen_at(&replay, "next", 10_070, 10_070, 70));
        assert_eq!(lock(&replay.seen).proofs.len(), 1, "forgotten");
        assert!(!seen_at(&replay, "old", 10_000, 9_971, 71));
        assert!(!seen_at(&replay, "new", 9_971, 9_971, 71));
        let said = |mono| clock_warning(&notice, at(0, mono).1);
        assert!(said(71).unwrap().contains("61 s más"));
        assert!(seen_at(&replay, "later", 10_032, 10_032, 132));
        assert!(!seen_at(&replay, "old", 10_000, 10_032, 132));
        assert!(said(132).unwrap().contains("retrocedió 100 s"));
        assert_eq!(said(132 + CLOCK_NOTE_S), None);
    }

    #[test]
    fn a_step_back_of_a_second_or_two_refuses_nothing() {
        let replay = Replay::default();
        assert!(seen_at(&replay, "0", 10_000, 10_000, 0));
        for (n, wall) in [9_999, 9_998, 10_000, 9_999].into_iter().enumerate() {
            assert!(seen_at(&replay, &(n + 1).to_string(), wall, wall, 1));
        }
        assert_eq!(jumps(&replay), 0);
        assert_eq!(clock_warning(&replay.clock_notice(), at(0, 1).1), None);
    }

    #[test]
    fn waking_up_two_hours_later_is_one_jump_and_work_goes_on() {
        let replay = Replay::default();
        assert!(seen_at(&replay, "before", 10_000, 10_000, 0));
        for (n, wall) in [17_200, 17_200, 17_201, 17_230].into_iter().enumerate() {
            assert!(seen_at(&replay, &n.to_string(), wall, wall, wall - 17_200));
        }
        assert!(!seen_at(&replay, "before", 10_000, 17_230, 30));
        assert_eq!(jumps(&replay), 1);
        assert_eq!(lock(&replay.seen).proofs.len(), 4, "the old one is gone");
    }

    #[test]
    fn a_clock_that_wobbles_less_than_a_proof_lasts_is_no_jump() {
        let replay = Replay::default();
        for (n, wall) in [10_000, 10_040, 9_990, 10_000].into_iter().enumerate() {
            assert!(seen_at(&replay, &n.to_string(), wall, wall, 0));
            assert!(!seen_at(&replay, &n.to_string(), wall, wall, 0));
        }
        assert_eq!(jumps(&replay), 0);
    }

    #[test]
    fn a_holder_with_a_cap_of_its_own_passes_the_common_one() {
        let replay = Replay::default();
        let fill = |person: &str, most: Option<usize>| {
            let holder = Holder {
                person,
                address: None,
                listed: true,
                most,
            };
            (0..MAX_PER_PERSON + 100)
                .take_while(|n| {
                    let p = proof(&format!("{person}-{n}"), 1000);
                    replay
                        .register_for(&holder, &p, 60, || at(1000, 1000))
                        .is_ok()
                })
                .count()
        };
        assert_eq!(
            fill("service", Some(MAX_PER_PERSON + 50)),
            MAX_PER_PERSON + 50
        );
        assert_eq!(fill("other", None), MAX_PER_PERSON);
    }
}
