//! Token validation: issuers, key sets with rotation, revoked identifiers and the claims of an access
//! token (RFC 9068), with the DPoP binding of RFC 9449. The server only validates tokens another party
//! issued; it never issues one. Time is always passed in, so tests run on a simulated clock.

// lang:file

use jig_types::{msg, tr};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::Value;

use std::path::PathBuf;
use std::sync::MutexGuard;

use jig_types::{Responsible, ResponsibleKind};

use crate::dpop::{self, Holder, Replay};
use crate::jwks::{self, JwksUrl};
use crate::jwt::{self, Alg, Check, Denied, Jwk};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether DPoP proofs are demanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpopMode {
    /// Every token must be bound to a key and every request carry its proof.
    Required,
    /// A token with `cnf.jkt` needs its proof; one without is accepted as a bearer token.
    Optional,
    /// Proofs are not looked at (a token that carries `cnf.jkt` is still refused as a bearer token).
    Off,
}

/// Where an issuer's keys come from.
#[derive(Debug, Clone)]
pub enum KeySource {
    JwksFile(PathBuf),
    /// Downloaded over HTTPS, cached, renewed.
    JwksUrl(JwksUrl),
}

#[derive(Debug, Clone)]
/// One `[auth.issuers.<name>]`, already validated.
pub struct IssuerConfig {
    pub name: String,
    pub iss: String,
    pub audience: String,
    pub source: KeySource,
    pub algs: Vec<Alg>,
    pub dpop: DpopMode,
    pub dpop_algs: Vec<Alg>,
    pub dpop_window_s: u64,
    pub typ: Vec<String>,
    pub max_lifetime_s: u64,
    pub leeway_s: u64,
    pub scope_claim: String,
    pub require_client_id: bool,
    pub jwks_cache_s: u64,
    pub jwks_min_refresh_s: u64,
    pub revoked_file: Option<PathBuf>,
    pub max_token_bytes: usize,
    /// The claim that carries the group of an identity (`group_claim`); `None`: the issuer gives none. Its
    /// value counts only when it starts with this issuer's `iss` and a space, so that no issuer can give
    /// another's group.
    pub group_claim: Option<String>,
}

/// `typ` values compare without the optional `application/` prefix and without case (RFC 9068 §2.1).
pub fn normalize_typ(typ: &str) -> String {
    let lower = typ.to_ascii_lowercase();
    lower
        .strip_prefix("application/")
        .map_or(lower.clone(), str::to_string)
}

/// Whom the places and the DPoP memory are counted for: the person behind the token, so that all their
/// agents hold one share, or the identity itself when the token names nobody.
pub fn person_of(who: &Principal) -> String {
    match who.human.as_deref().or(who.responsible.as_deref()) {
        Some(person) => format!("{}\np\n{person}", who.iss),
        None => format!("{}\ns\n{}", who.iss, who.sub),
    }
}

/// Who a valid token says is calling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    /// The label of its `[auth.issuers.<name>]`, for limits and logs. Nothing kept names it by this: a
    /// label can be renamed or pointed at another issuer.
    pub issuer: String,
    /// The `iss` the token was verified against: what permissions and records name the issuer by.
    pub iss: String,
    /// `sub`: the identity (the `agent` of everything this connection does).
    pub sub: String,
    /// The person behind the identity, from the `human` claim.
    pub human: Option<String>,
    pub model: Option<String>,
    /// The party responsible for the agent, from the `responsible` claim.
    pub responsible: Option<String>,
    /// `responsible_kind`: `person` (default) or `org`.
    pub responsible_kind: Option<String>,
    /// `responsible_display`: informational name of the responsible.
    pub responsible_display: Option<String>,
    /// `group`: the opaque group of the identity, compared with the group of a project and never read.
    pub group: Option<String>,
    /// `max_changes_per_hour`: the most changes per hour and project the holder may put in.
    pub max_changes_per_hour: Option<u64>,
    /// `max_files_per_change`: the most files one of those changes may have.
    pub max_files_per_change: Option<u64>,
    /// `human_id`: the person's id at the issuer, which a change of `human` keeps.
    pub human_id: Option<String>,
    /// `runner_name`: what the issuer calls a runner.
    pub runner_name: Option<String>,
    /// `act_as`: the author the holder may declare on someone else's behalf.
    pub act_as: Option<String>,
    /// `paths`: patterns of the only paths the holder may change; `None`: any, empty: none.
    pub paths: Option<Vec<String>>,
    /// `act` (RFC 8693 delegation chain), recorded as is.
    pub act: Option<Value>,
    pub jti: String,
    pub client_id: Option<String>,
    /// `cnf.jkt`: the thumbprint of the key the token is bound to.
    pub jkt: Option<String>,
    /// The scopes of the token as it brought them, sorted and without repeats. One that is not in the
    /// grammar of [`crate::scope`] grants nothing.
    pub scopes: Vec<String>,
    /// Expiry, seconds since the epoch.
    pub exp: u64,
    /// When it was issued, seconds since the epoch.
    pub iat: u64,
}

/// The pieces of a request the token check needs.
pub struct Credentials<'a> {
    pub authorization: Option<&'a str>,
    /// Every `DPoP` header the request carried (exactly one is valid).
    pub dpop: &'a [&'a str],
    pub method: &'a str,
    pub htu: &'a str,
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

struct KeyState {
    keys: Vec<Jwk>,
    loaded_ms: Option<u64>,
    attempt_ms: Option<u64>,
}

/// An issuer's keys, cached and renewed: when the cache is old, and when a token names a `kid` that
/// is not there (rate-limited). Two keys may be live at once during a rotation.
pub struct KeyStore {
    source: KeySource,
    ttl_ms: u64,
    min_refresh_ms: u64,
    state: Mutex<KeyState>,
}

impl KeyStore {
    pub fn new(source: KeySource, ttl_s: u64, min_refresh_s: u64) -> KeyStore {
        KeyStore {
            source,
            ttl_ms: ttl_s * 1000,
            min_refresh_ms: min_refresh_s * 1000,
            state: Mutex::new(KeyState {
                keys: Vec::new(),
                loaded_ms: None,
                attempt_ms: None,
            }),
        }
    }

    fn read(&self) -> Check<Vec<Jwk>> {
        match &self.source {
            KeySource::JwksFile(path) => {
                let text = std::fs::read_to_string(path).map_err(|e| {
                    Denied::new(
                        tr!(es: "no se pudo leer el JWKS: {e}", en: "could not read the JWKS: {e}"),
                    )
                })?;
                Jwk::parse_set(&text)
            }
            KeySource::JwksUrl(src) => {
                // Inside the server's runtime the wait must not hold one of its few workers.
                let text = match tokio::runtime::Handle::try_current() {
                    Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                        tokio::task::block_in_place(|| jwks::fetch(src))
                    }
                    _ => jwks::fetch(src),
                }?;
                Jwk::parse_set(&text)
            }
        }
    }

    /// Reads the keys now and keeps them as the cache.
    fn prime(&self, now_ms: u64) -> Check<()> {
        let keys = self.read()?;
        let mut state = lock(&self.state);
        state.keys = keys;
        state.loaded_ms = Some(now_ms);
        state.attempt_ms = Some(now_ms);
        Ok(())
    }

    /// A source on the network keeps its last good copy when a download fails (an issuer that is
    /// down for a minute must not lock everybody out) and is asked again no more often than
    /// `min_refresh`; a file is cheap to read and fails closed once the cache is old.
    fn remote(&self) -> bool {
        matches!(self.source, KeySource::JwksUrl(_))
    }

    /// Reads the file now. A failure keeps the old keys until the cache would have expired, then the
    /// store has no keys at all: fail closed.
    fn refresh(&self, state: &mut KeyState, now_ms: u64) {
        state.attempt_ms = Some(now_ms);
        match self.read() {
            Ok(keys) => {
                state.keys = keys;
                state.loaded_ms = Some(now_ms);
            }
            Err(_) => {
                if !self.remote()
                    && state
                        .loaded_ms
                        .is_none_or(|at| now_ms.saturating_sub(at) >= self.ttl_ms)
                {
                    state.keys.clear();
                }
            }
        }
    }

    fn find(state: &KeyState, kid: Option<&str>) -> Check<Option<Jwk>> {
        match kid {
            Some(kid) => Ok(state
                .keys
                .iter()
                .find(|k| k.kid.as_deref() == Some(kid))
                .cloned()),
            None if state.keys.len() == 1 => Ok(state.keys.first().cloned()),
            None => Err(Denied::new(
                msg!(
                    es: "el token no trae kid y hay varias claves",
                    en: "the token has no kid and there are several keys"
                )
                .get(),
            )),
        }
    }

    /// The key a token names by `kid`.
    pub fn lookup(&self, kid: Option<&str>, now_ms: u64) -> Check<Jwk> {
        let mut state = lock(&self.state);
        let may_renew = state
            .attempt_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= self.min_refresh_ms);
        let old = state
            .loaded_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= self.ttl_ms);
        if old && (may_renew || !self.remote()) {
            self.refresh(&mut state, now_ms);
        }
        if let Some(key) = Self::find(&state, kid)? {
            return Ok(key);
        }
        let may_renew = state
            .attempt_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= self.min_refresh_ms);
        if may_renew {
            self.refresh(&mut state, now_ms);
            if let Some(key) = Self::find(&state, kid)? {
                return Ok(key);
            }
        }
        Err(Denied::new(
            msg!(es: "kid desconocido", en: "unknown kid").get(),
        ))
    }
}

/// Token identifiers that were revoked: a file with one `jti` per line, read again when it changes.
pub struct Revoked {
    path: Option<std::path::PathBuf>,
    state: Mutex<RevokedState>,
}

#[derive(Default)]
struct RevokedState {
    /// Modification time and size of the file when it was last read.
    stamp: Option<(SystemTime, u64)>,
    ids: HashSet<String>,
    /// When the file was last looked at (0: never).
    checked_ms: u64,
}

impl Revoked {
    pub fn new(path: Option<std::path::PathBuf>) -> Revoked {
        Revoked {
            path,
            state: Mutex::new(RevokedState::default()),
        }
    }

    pub fn contains(&self, jti: &str, now_ms: u64) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let mut state = lock(&self.state);
        if now_ms.saturating_sub(state.checked_ms) >= 1000 || state.checked_ms == 0 {
            state.checked_ms = now_ms.max(1);
            Self::reload(path, &mut state);
        }
        state.ids.contains(jti)
    }

    /// Like [`Revoked::contains`], looking at the file now: for what stays open.
    fn contains_now(&self, jti: &str) -> bool {
        let Some(path) = &self.path else {
            return false;
        };
        let mut state = lock(&self.state);
        Self::reload(path, &mut state);
        state.ids.contains(jti)
    }

    fn reload(path: &Path, state: &mut RevokedState) {
        let current = stamp(path);
        if current != state.stamp || current.is_none() {
            state.ids = std::fs::read_to_string(path)
                .map(|t| {
                    t.lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty() && !l.starts_with('#'))
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            state.stamp = current;
        }
    }
}

/// The revocations of a `sub` (`token_revoke`): its tokens issued before a time are no longer good.
/// Whoever runs the server keeps them on disk; this is what every check asks.
#[derive(Default)]
pub struct Cutoffs {
    before: Mutex<HashMap<String, u64>>,
    /// The longest a token of some issuer can be good for, leeway included. 0: not known.
    longest_s: AtomicU64,
}

impl Cutoffs {
    /// Refuses the tokens of `sub` issued before `before` (seconds since the epoch). A later time
    /// already set for it stays.
    pub fn revoke(&self, sub: &str, before: u64) {
        let mut all = lock(&self.before);
        let at = all.entry(sub.to_string()).or_insert(before);
        *at = (*at).max(before);
    }

    pub fn refuses(&self, sub: &str, iat: u64) -> bool {
        lock(&self.before)
            .get(sub)
            .is_some_and(|before| iat < *before)
    }

    /// Every `(sub, before)` in force.
    pub fn entries(&self) -> Vec<(String, u64)> {
        lock(&self.before)
            .iter()
            .map(|(sub, before)| (sub.clone(), *before))
            .collect()
    }

    /// Forgets the revocations every token they refuse has expired under. Nothing is forgotten while
    /// no issuer says how long its tokens live.
    pub fn prune(&self, now_s: u64) {
        let longest = self.longest_s.load(Ordering::Relaxed);
        if longest > 0 {
            lock(&self.before).retain(|_, before| before.saturating_add(longest) > now_s);
        }
    }
}

struct Issuer {
    cfg: IssuerConfig,
    keys: KeyStore,
    revoked: Revoked,
}

/// A verified DPoP proof still to be remembered.
#[must_use]
pub struct Unspent {
    person: String,
    proof: dpop::Proof,
    window_s: u64,
}

/// Validates the credentials of a request against every configured issuer.
pub struct Authenticator {
    issuers: Vec<Issuer>,
    replay: Replay,
    cutoffs: Arc<Cutoffs>,
}

fn claim_u64(claims: &Value, name: &str) -> Option<u64> {
    let v = claims.get(name)?;
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| *f >= 0.0 && f.is_finite())
            .map(|f| f as u64)
    })
}

fn claim_text(claims: &Value, name: &str) -> Option<String> {
    claims
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn scopes_of(claims: &Value, name: &str) -> Vec<String> {
    match claims.get(name) {
        Some(Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

impl Authenticator {
    pub fn new(configs: &[IssuerConfig]) -> Authenticator {
        Authenticator {
            issuers: configs
                .iter()
                .map(|cfg| Issuer {
                    keys: KeyStore::new(
                        cfg.source.clone(),
                        cfg.jwks_cache_s,
                        cfg.jwks_min_refresh_s,
                    ),
                    revoked: Revoked::new(cfg.revoked_file.clone()),
                    cfg: cfg.clone(),
                })
                .collect(),
            replay: Replay::default(),
            cutoffs: Arc::default(),
        }
    }

    /// Asks `cutoffs` about every token from now on.
    pub fn follow(&mut self, cutoffs: Arc<Cutoffs>) {
        for issuer in &self.issuers {
            let longest = issuer
                .cfg
                .max_lifetime_s
                .saturating_add(issuer.cfg.leeway_s);
            cutoffs.longest_s.fetch_max(longest, Ordering::Relaxed);
        }
        self.cutoffs = cutoffs;
    }

    /// Whether the token of `who` has been revoked since it was let in. An issuer that is not there
    /// counts as revoked.
    pub fn is_revoked(&self, who: &Principal) -> bool {
        self.cutoffs.refuses(&who.sub, who.iat)
            || self
                .issuers
                .iter()
                .find(|i| i.cfg.name == who.issuer)
                .is_none_or(|i| i.revoked.contains_now(&who.jti))
    }

    /// The first second (since the epoch) at which the token of `who` is refused on arrival: its
    /// `exp` plus the `leeway_s` of its issuer.
    pub fn good_until(&self, who: &Principal) -> u64 {
        let leeway = self
            .issuers
            .iter()
            .find(|i| i.cfg.name == who.issuer)
            .map_or(0, |i| i.cfg.leeway_s);
        who.exp.saturating_add(leeway)
    }

    /// The most DPoP proofs remembered at once (`[net] max_dpop_proofs`).
    pub fn remember_at_most(&mut self, proofs: usize) {
        self.replay = Replay::new(proofs);
    }

    /// Fails at start when an issuer's keys cannot be read at all (a typo in a path should not wait for
    /// the first request), and leaves what it read in the cache, so a download is not made twice.
    pub fn check_keys(&self, now_ms: u64) -> std::result::Result<(), String> {
        for issuer in &self.issuers {
            issuer
                .keys
                .prime(now_ms)
                .map_err(|e| format!("emisor {}: {e}", issuer.cfg.name))?;
        }
        Ok(())
    }

    /// The algorithms some issuer takes proofs in, for the `WWW-Authenticate` of a 401.
    pub fn algs_hint(&self) -> String {
        let mut names: Vec<&str> = Vec::new();
        for issuer in &self.issuers {
            for alg in &issuer.cfg.dpop_algs {
                if !names.contains(&alg.name()) {
                    names.push(alg.name());
                }
            }
        }
        names.join(" ")
    }

    pub fn clock_notice(&self) -> dpop::ClockNotice {
        self.replay.clock_notice()
    }

    /// Both steps at once, for the tests of the credentials.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn authenticate(&self, creds: &Credentials<'_>, now_ms: u64) -> Check<Principal> {
        let (who, unspent) = self.verify(creds, now_ms)?;
        if let Some(unspent) = unspent {
            self.spend(&unspent, None, false, || now_ms)?;
        }
        Ok(who)
    }

    /// Remembers a proof that passed every check, so it cannot be used again, whatever becomes of
    /// its request. `now_ms` is read when it is remembered.
    pub fn spend(
        &self,
        unspent: &Unspent,
        address: Option<&str>,
        listed: bool,
        now_ms: impl FnOnce() -> u64,
    ) -> Check<()> {
        self.spend_up_to(unspent, address, listed, None, now_ms)
    }

    /// [`Auth::spend`] for a token whose person may hold `most` proofs instead of the common cap.
    pub fn spend_up_to(
        &self,
        unspent: &Unspent,
        address: Option<&str>,
        listed: bool,
        most: Option<usize>,
        now_ms: impl FnOnce() -> u64,
    ) -> Check<()> {
        let holder = Holder {
            person: &unspent.person,
            address,
            listed,
            most,
        };
        self.replay
            .register_for(&holder, &unspent.proof, unspent.window_s, || {
                (now_ms() / 1000, std::time::Instant::now())
            })
    }

    /// Validates the token and, if the issuer asks for it, the DPoP proof. `Err` carries the real
    /// reason, for the server's log; the client only learns that it is not authenticated.
    /// The proof is not yet remembered: the caller does it at once with [`Authenticator::spend`].
    pub fn verify(
        &self,
        creds: &Credentials<'_>,
        now_ms: u64,
    ) -> Check<(Principal, Option<Unspent>)> {
        let header = creds
            .authorization
            .ok_or_else(|| Denied::new(msg!(es: "falta la cabecera Authorization", en: "the Authorization header is missing").get()))?;
        let (scheme, token) = header
            .split_once(' ')
            .map(|(s, t)| (s, t.trim()))
            .ok_or_else(|| {
                Denied::new(
                    msg!(es: "Authorization mal formada", en: "malformed Authorization").get(),
                )
            })?;
        let dpop_scheme = if scheme.eq_ignore_ascii_case("dpop") {
            true
        } else if scheme.eq_ignore_ascii_case("bearer") {
            false
        } else {
            return Err(Denied::new(
                msg!(
                    es: "esquema de Authorization no admitido",
                    en: "unsupported Authorization scheme"
                )
                .get(),
            ));
        };
        if token.is_empty() || token.contains(char::is_whitespace) {
            return Err(Denied::new(
                msg!(es: "token vacío o mal formado", en: "empty or malformed token").get(),
            ));
        }
        let max_len = self
            .issuers
            .iter()
            .map(|i| i.cfg.max_token_bytes)
            .max()
            .unwrap_or(0);
        let parts = jwt::split(token, max_len)?;
        let iss = parts
            .payload
            .get("iss")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Denied::new(msg!(es: "el token no trae iss", en: "the token has no iss").get())
            })?;
        let mut last = Denied::new(msg!(es: "emisor desconocido", en: "unknown issuer").get());
        for issuer in self.issuers.iter().filter(|i| i.cfg.iss == iss) {
            match self.check(issuer, token, &parts, dpop_scheme, creds, now_ms) {
                Ok(verified) => return Ok(verified),
                Err(denied) => last = denied,
            }
        }
        Err(last)
    }

    fn check(
        &self,
        issuer: &Issuer,
        token: &str,
        parts: &jwt::Parts<'_>,
        dpop_scheme: bool,
        creds: &Credentials<'_>,
        now_ms: u64,
    ) -> Check<(Principal, Option<Unspent>)> {
        let cfg = &issuer.cfg;
        let now_s = now_ms / 1000;
        // The algorithm is checked against the issuer's own list before any key is looked at.
        let alg_name = parts
            .header
            .get("alg")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Denied::new(msg!(es: "el token no trae alg", en: "the token has no alg").get())
            })?;
        let alg = Alg::from_name(alg_name)
            .filter(|a| cfg.algs.contains(a))
            .ok_or_else(|| {
                Denied::new(tr!(
                es: "alg {alg_name} fuera de la lista del emisor",
                en: "alg {alg_name} is not in the issuer's list"))
            })?;
        let typ = parts
            .header
            .get("typ")
            .and_then(Value::as_str)
            .map(normalize_typ)
            .ok_or_else(|| {
                Denied::new(msg!(es: "el token no trae typ", en: "the token has no typ").get())
            })?;
        if !cfg.typ.contains(&typ) {
            return Err(Denied::new(
                tr!(es: "typ {typ} no admitido", en: "typ {typ} is not accepted"),
            ));
        }
        let kid = parts.header.get("kid").and_then(Value::as_str);
        let jwk = issuer.keys.lookup(kid, now_ms)?;
        if let Some(pinned) = jwk.alg.as_deref()
            && pinned != alg.name()
        {
            return Err(Denied::new(
                msg!(
                    es: "el alg del token no es el que fija la clave",
                    en: "the token's alg is not the one the key fixes"
                )
                .get(),
            ));
        }
        jwt::verify(alg, &jwk.key, parts.signing_input, &parts.signature)?;

        let claims = &parts.payload;
        let aud_ok = match claims.get("aud") {
            Some(Value::String(a)) => a == &cfg.audience,
            Some(Value::Array(list)) => list.iter().any(|a| a.as_str() == Some(&cfg.audience)),
            _ => false,
        };
        if !aud_ok {
            return Err(Denied::new(
                msg!(es: "aud no es este servidor", en: "aud is not this server").get(),
            ));
        }
        let exp = claim_u64(claims, "exp").ok_or_else(|| {
            Denied::new(msg!(es: "el token no trae exp", en: "the token has no exp").get())
        })?;
        if exp.saturating_add(cfg.leeway_s) <= now_s {
            return Err(Denied::new(
                msg!(es: "token caducado", en: "expired token").get(),
            ));
        }
        let iat = claim_u64(claims, "iat").ok_or_else(|| {
            Denied::new(msg!(es: "el token no trae iat", en: "the token has no iat").get())
        })?;
        if iat > now_s + cfg.leeway_s {
            return Err(Denied::new(
                msg!(es: "iat en el futuro", en: "iat is in the future").get(),
            ));
        }
        if let Some(nbf) = claim_u64(claims, "nbf")
            && nbf > now_s + cfg.leeway_s
        {
            return Err(Denied::new(
                msg!(
                    es: "el token todavía no es válido (nbf)",
                    en: "the token is not valid yet (nbf)"
                )
                .get(),
            ));
        }
        if exp.saturating_sub(iat) > cfg.max_lifetime_s {
            return Err(Denied::new(
                msg!(
                    es: "el token vive más de lo permitido",
                    en: "the token lives longer than allowed"
                )
                .get(),
            ));
        }
        let jti = claim_text(claims, "jti").ok_or_else(|| {
            Denied::new(msg!(es: "el token no trae jti", en: "the token has no jti").get())
        })?;
        if issuer.revoked.contains(&jti, now_ms) {
            return Err(Denied::new(
                tr!(es: "jti {jti} revocado", en: "jti {jti} revoked"),
            ));
        }
        let sub = claim_text(claims, "sub").ok_or_else(|| {
            Denied::new(msg!(es: "el token no trae sub", en: "the token has no sub").get())
        })?;
        // Both are parts of the names the queue and the records use, joined by a control character.
        let iss = claim_text(claims, "iss").unwrap_or_default();
        if sub.chars().chain(iss.chars()).any(char::is_control) {
            return Err(Denied::new(
                msg!(
                    es: "sub o iss con caracteres de control",
                    en: "sub or iss with control characters"
                )
                .get(),
            ));
        }
        if self.cutoffs.refuses(&sub, iat) {
            return Err(Denied::new(
                tr!(es: "tokens de {sub} revocados", en: "tokens of {sub} revoked"),
            ));
        }
        let client_id = claim_text(claims, "client_id");
        if cfg.require_client_id && client_id.is_none() {
            return Err(Denied::new(
                msg!(es: "el token no trae client_id", en: "the token has no client_id").get(),
            ));
        }

        let bound = claims
            .get("cnf")
            .and_then(|c| c.get("jkt"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let proof = self.check_binding(cfg, token, bound.as_deref(), dpop_scheme, creds, now_ms)?;

        let mut scopes = scopes_of(claims, &cfg.scope_claim);
        scopes.sort();
        scopes.dedup();
        // The responsible is an opaque identifier jig never interprets; a malformed one is a bad token,
        // not something to guess around.
        let responsible = claim_text(claims, "responsible");
        if let Some(id) = &responsible
            && !Responsible::valid_id(id)
        {
            return Err(Denied::new(
                msg!(
                    es: "la reclamación responsible no es un identificador válido",
                    en: "the responsible claim is not a valid identifier"
                )
                .get(),
            ));
        }
        let responsible_kind = claim_text(claims, "responsible_kind");
        if let Some(kind) = &responsible_kind
            && ResponsibleKind::parse(kind).is_none()
        {
            return Err(Denied::new(
                msg!(
                    es: "la reclamación responsible_kind debe ser person u org",
                    en: "the responsible_kind claim must be person or org"
                )
                .get(),
            ));
        }
        // A group that is not this issuer's own, or is not a group id, is no group.
        let group = cfg
            .group_claim
            .as_deref()
            .and_then(|name| claims.get(name))
            .and_then(Value::as_str)
            .filter(|g| crate::valid_group(g))
            .filter(|g| {
                g.strip_prefix(cfg.iss.as_str())
                    .is_some_and(|rest| rest.starts_with(' '))
            })
            .map(str::to_string);
        // A cap that cannot be read is a bad token: dropping it would lift the cap.
        let cap = |name: &str| match claims.get(name) {
            None => Ok(None),
            Some(_) => claim_u64(claims, name).map(Some).ok_or_else(|| {
                Denied::new(tr!(
                    es: "la reclamación {name} debe ser un entero",
                    en: "the {name} claim must be an integer"))
            }),
        };
        let max_changes_per_hour = cap("max_changes_per_hour")?;
        let max_files_per_change = cap("max_files_per_change")?;
        // Like a cap, a list of paths that cannot be read is a bad token, never no limit.
        let paths = match claims.get("paths") {
            None => None,
            Some(list) => Some(
                list.as_array()
                    .and_then(|l| l.iter().map(|p| p.as_str().map(str::to_string)).collect())
                    .ok_or_else(|| {
                        Denied::new(
                            msg!(
                                es: "la reclamación paths debe ser una lista de textos",
                                en: "the paths claim must be a list of strings"
                            )
                            .get(),
                        )
                    })?,
            ),
        };
        let principal = Principal {
            issuer: cfg.name.clone(),
            iss: cfg.iss.clone(),
            sub,
            human: claim_text(claims, "human"),
            model: claim_text(claims, "model"),
            responsible,
            responsible_kind,
            responsible_display: claim_text(claims, "responsible_display"),
            group,
            max_changes_per_hour,
            max_files_per_change,
            runner_name: claim_text(claims, "runner_name"),
            human_id: claim_text(claims, "human_id"),
            act_as: claim_text(claims, "act_as"),
            paths,
            act: claims.get("act").cloned(),
            jti,
            client_id,
            jkt: claims
                .get("cnf")
                .and_then(|c| c.get("jkt"))
                .and_then(Value::as_str)
                .map(str::to_string),
            scopes,
            exp,
            iat,
        };
        // Charged to the person: the key of the proof is the client's to choose, so it says nothing
        // about whose part it takes.
        let unspent = proof.map(|proof| Unspent {
            person: person_of(&principal),
            proof,
            window_s: cfg.dpop_window_s,
        });
        Ok((principal, unspent))
    }

    /// The proof of possession: a token bound to a key (`cnf.jkt`) is useless without a proof signed
    /// by that key for this very request.
    fn check_binding(
        &self,
        cfg: &IssuerConfig,
        token: &str,
        bound: Option<&str>,
        dpop_scheme: bool,
        creds: &Credentials<'_>,
        now_ms: u64,
    ) -> Check<Option<dpop::Proof>> {
        let now_s = now_ms / 1000;
        let must_prove = match cfg.dpop {
            DpopMode::Required => true,
            DpopMode::Optional => bound.is_some(),
            DpopMode::Off => {
                if bound.is_some() {
                    return Err(Denied::new(
                        msg!(
                            es: "token ligado a una clave presentado sin prueba (dpop = off)",
                            en: "key-bound token presented without a proof (dpop = off)"
                        )
                        .get(),
                    ));
                }
                false
            }
        };
        if !must_prove {
            return Ok(None);
        }
        let Some(jkt) = bound else {
            return Err(Denied::new(
                msg!(
                    es: "el token no trae cnf.jkt y el emisor exige DPoP",
                    en: "the token has no cnf.jkt and the issuer requires DPoP"
                )
                .get(),
            ));
        };
        if !dpop_scheme {
            return Err(Denied::new(
                msg!(
                    es: "token ligado a una clave presentado como Bearer",
                    en: "key-bound token presented as Bearer"
                )
                .get(),
            ));
        }
        let [proof] = creds.dpop else {
            return Err(Denied::new(if creds.dpop.is_empty() {
                msg!(es: "falta la cabecera DPoP", en: "the DPoP header is missing").get()
            } else {
                msg!(es: "hay más de una cabecera DPoP", en: "there is more than one DPoP header")
                    .get()
            }));
        };
        let proof = dpop::verify_proof(
            proof,
            &dpop::Expected {
                method: creds.method,
                htu: creds.htu,
                token,
                now_s,
                window_s: cfg.dpop_window_s,
                algs: &cfg.dpop_algs,
            },
        )?;
        if proof.jkt != jkt {
            return Err(Denied::new(
                msg!(
                    es: "la prueba DPoP es de otra clave que la del token",
                    en: "the DPoP proof is from a different key than the token's"
                )
                .get(),
            ));
        }
        Ok(Some(proof))
    }
}
