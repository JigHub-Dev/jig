//! Tests of the network transport. The keys here are throwaway fixtures made in memory for each run
//! (ring and rcgen): no private key is ever written into the repository.
//!
//! Token and proof rules run on a simulated clock and read the key set from a file, with no network
//! (criterion N16). The end-to-end ones start a real listener on 127.0.0.1 with a self-signed
//! certificate and talk to it with an HTTP/2 and HTTP/1.1 client over rustls.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};

use super::auth::{Authenticator, Credentials, Principal};
use super::config;
use super::jwt::{Jwk, b64, sha256};

mod bounds;
mod caps;
mod copies;
mod e2e;
mod jwks;
mod lo_ajeno;
mod public;
mod server_exec;
mod slow_reader;
mod stream;
mod token_revoke;

/// The simulated "now" of the unit tests, in seconds.
const T0: u64 = 1_800_000_000;
const ISS: &str = "https://issuer.test";
const AUD: &str = "https://jigd.test";

pub(super) trait Signer {
    fn alg(&self) -> &'static str;
    fn sign(&self, message: &[u8]) -> Vec<u8>;
    fn jwk(&self) -> Value;
}

pub(super) struct Ed(Ed25519KeyPair);

impl Ed {
    pub(super) fn new() -> Ed {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Ed(Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap())
    }

    pub(super) fn kid_jwk(&self, kid: &str) -> Value {
        let mut jwk = self.jwk();
        jwk["kid"] = json!(kid);
        jwk
    }

    pub(super) fn thumbprint(&self) -> String {
        Jwk::parse(&self.jwk()).unwrap().key.thumbprint
    }
}

impl Signer for Ed {
    fn alg(&self) -> &'static str {
        "Ed25519"
    }
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0.sign(message).as_ref().to_vec()
    }
    fn jwk(&self) -> Value {
        json!({"kty": "OKP", "crv": "Ed25519", "x": b64(self.0.public_key().as_ref())})
    }
}

struct Es(EcdsaKeyPair);

impl Es {
    fn new() -> Es {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        Es(
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                .unwrap(),
        )
    }
}

impl Signer for Es {
    fn alg(&self) -> &'static str {
        "ES256"
    }
    fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.0
            .sign(&SystemRandom::new(), message)
            .unwrap()
            .as_ref()
            .to_vec()
    }
    fn jwk(&self) -> Value {
        let point = self.0.public_key().as_ref();
        json!({"kty": "EC", "crv": "P-256", "x": b64(&point[1..33]), "y": b64(&point[33..])})
    }
}

/// A compact JWT with the given header fields, signed by `signer` (whatever `alg` the header says).
pub(super) fn jwt(signer: &dyn Signer, header: &Value, claims: &Value) -> String {
    let input = format!(
        "{}.{}",
        b64(header.to_string().as_bytes()),
        b64(claims.to_string().as_bytes())
    );
    format!("{input}.{}", b64(&signer.sign(input.as_bytes())))
}

pub(super) fn unique() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "id-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

pub(super) fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Claims of a valid token at `now`.
pub(super) fn claims(now: u64, aud: &str, scope: &str, jkt: Option<&str>) -> Value {
    let mut c = json!({
        "iss": ISS, "sub": "agent-x", "aud": aud, "exp": now + 300, "iat": now,
        "jti": unique(), "client_id": "client-1", "scope": scope,
    });
    if let Some(jkt) = jkt {
        c["cnf"] = json!({"jkt": jkt});
    }
    c
}

pub(super) fn header(alg: &str, kid: &str) -> Value {
    json!({"alg": alg, "typ": "at+jwt", "kid": kid})
}

/// A DPoP proof for a request.
pub(super) fn proof(
    client: &dyn Signer,
    method: &str,
    htu: &str,
    token: &str,
    iat: u64,
    jti: &str,
) -> String {
    let header = json!({"typ": "dpop+jwt", "alg": client.alg(), "jwk": client.jwk()});
    let claims = json!({
        "jti": jti, "htm": method, "htu": htu, "iat": iat,
        "ath": b64(&sha256(token.as_bytes())),
    });
    jwt(client, &header, &claims)
}

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).unwrap();
}

fn jwks(keys: &[Value]) -> String {
    json!({"keys": keys}).to_string()
}

struct Env {
    dir: tempfile::TempDir,
    auth: Authenticator,
    key: Ed,
    client: Ed,
}

fn env_with(issuer_extra: &str, more_issuers: &str) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let key = Ed::new();
    write(dir.path(), "jwks.json", &jwks(&[key.kid_jwk("k1")]));
    let text = format!(
        r#"
[net]
listen = "127.0.0.1:0"
public_url = "{AUD}"

[auth.issuers.main]
iss = "{ISS}"
audience = "{AUD}"
jwks = "file://jwks.json"
{issuer_extra}
{more_issuers}
"#
    );
    let cfg = config::parse(&text, dir.path()).unwrap().unwrap();
    Env {
        auth: Authenticator::new(&cfg.issuers),
        dir,
        key,
        client: Ed::new(),
    }
}

fn env() -> Env {
    env_with("", "")
}

const HTU: &str = "https://jigd.test/v1/log";

impl Env {
    fn token(&self, claims: &Value) -> String {
        jwt(&self.key, &header("Ed25519", "k1"), claims)
    }

    fn check(&self, token: &str, proofs: &[&str], now_s: u64) -> Result<Principal, String> {
        let authorization = format!("DPoP {token}");
        self.check_as(&authorization, proofs, now_s, "POST", HTU)
    }

    fn check_as(
        &self,
        authorization: &str,
        proofs: &[&str],
        now_s: u64,
        method: &str,
        htu: &str,
    ) -> Result<Principal, String> {
        self.auth
            .authenticate(
                &Credentials {
                    authorization: Some(authorization),
                    dpop: proofs,
                    method,
                    htu,
                },
                now_s * 1000,
            )
            .map_err(|d| d.0)
    }
}

#[test]
fn a_valid_bound_token_is_accepted_and_names_its_holder() {
    let env = env();
    let mut c = claims(T0, AUD, "all:read all:land", Some(&env.client.thumbprint()));
    c["human"] = json!("ana");
    c["act"] = json!({"sub": "agent-y"});
    let token = env.token(&c);
    let p = proof(&env.client, "POST", HTU, &token, T0 + 2, &unique());
    let who = env.check(&token, &[&p], T0 + 2).unwrap();
    assert_eq!(who.sub, "agent-x");
    assert_eq!(who.human.as_deref(), Some("ana"));
    assert_eq!(who.scopes, ["all:land", "all:read"]);
    assert_eq!(who.act, Some(json!({"sub": "agent-y"})));
}

#[test]
fn n11_a_token_that_breaks_the_issuer_profile_is_refused() {
    let env = env();
    let jkt = env.client.thumbprint();
    let good = |c: &Value| env.token(c);
    let try_claims = |c: Value| {
        let token = good(&c);
        let p = proof(&env.client, "POST", HTU, &token, T0, &unique());
        env.check(&token, &[&p], T0)
    };
    assert!(try_claims(claims(T0, AUD, "all:read", Some(&jkt))).is_ok());
    // A `sub` that could be read as an issuer and a name.
    let mut odd = claims(T0, AUD, "all:read", Some(&jkt));
    odd["sub"] = json!("z\u{1f}runner:mini");
    assert!(try_claims(odd).is_err());
    // Another server's audience.
    let e = try_claims(claims(T0, "https://other.test", "all:read", Some(&jkt))).unwrap_err();
    assert!(e.contains("aud"), "{e}");
    // Lives 301 seconds.
    let mut long = claims(T0, AUD, "all:read", Some(&jkt));
    long["exp"] = json!(T0 + 301);
    assert!(try_claims(long).unwrap_err().contains("vive más"));
    // Expired (past the leeway), and not yet valid.
    let mut old = claims(T0 - 400, AUD, "all:read", Some(&jkt));
    old["exp"] = json!(T0 - 100);
    assert!(try_claims(old).unwrap_err().contains("caducado"));
    let mut later = claims(T0, AUD, "all:read", Some(&jkt));
    later["nbf"] = json!(T0 + 60);
    assert!(try_claims(later).unwrap_err().contains("nbf"));
    // Missing required claims.
    for name in ["jti", "sub", "iat", "client_id", "exp"] {
        let mut c = claims(T0, AUD, "all:read", Some(&jkt));
        c.as_object_mut().unwrap().remove(name);
        assert!(try_claims(c).is_err(), "sin {name} debía fallar");
    }
    // Another issuer.
    let mut c = claims(T0, AUD, "all:read", Some(&jkt));
    c["iss"] = json!("https://evil.test");
    assert!(try_claims(c).unwrap_err().contains("emisor"));

    let c = claims(T0, AUD, "all:read", Some(&jkt));
    let sign_with = |header: Value| {
        let token = jwt(&env.key, &header, &c);
        let p = proof(&env.client, "POST", HTU, &token, T0, &unique());
        env.check(&token, &[&p], T0)
    };
    // `typ` other than at+jwt; `alg` outside the list (EdDSA, none, RS256, a lowercase variant).
    assert!(
        sign_with(json!({"alg": "Ed25519", "typ": "JWT", "kid": "k1"}))
            .unwrap_err()
            .contains("typ")
    );
    assert!(
        sign_with(json!({"alg": "Ed25519", "kid": "k1"}))
            .unwrap_err()
            .contains("typ")
    );
    for alg in ["EdDSA", "none", "RS256", "ed25519", "HS256", "ML-DSA-65"] {
        let e = sign_with(json!({"alg": alg, "typ": "at+jwt", "kid": "k1"})).unwrap_err();
        assert!(e.contains("fuera de la lista"), "{alg}: {e}");
    }
    // `application/at+jwt` is the same type.
    assert!(sign_with(json!({"alg": "Ed25519", "typ": "application/at+jwt", "kid": "k1"})).is_ok());
    // An unknown kid, even after the renewal.
    assert!(
        sign_with(json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "nope"}))
            .unwrap_err()
            .contains("kid")
    );
    // A good header with a signature from another key.
    let token = jwt(&Ed::new(), &header("Ed25519", "k1"), &c);
    assert!(env.check(&token, &[], T0).unwrap_err().contains("firma"));
    // A tampered payload.
    let token = env.token(&c);
    let mut pieces: Vec<&str> = token.split('.').collect();
    let forged = b64(claims(T0, AUD, "all:admin", Some(&jkt))
        .to_string()
        .as_bytes());
    pieces[1] = &forged;
    assert!(
        env.check(&pieces.join("."), &[], T0)
            .unwrap_err()
            .contains("firma")
    );
    // Garbage.
    for junk in ["", "a.b", "a.b.c.d", "....", "x"] {
        assert!(env.check(junk, &[], T0).is_err());
    }
}

#[test]
fn n12_two_keys_during_a_rotation_and_the_retired_one_stops_working() {
    let new_key = Ed::new();
    let mut off = env_with("dpop = \"off\"", "");
    // Use the dpop-off issuer for the plain-bearer checks.
    let tok = |_env: &Env, key: &Ed, kid: &str| {
        jwt(
            key,
            &header("Ed25519", kid),
            &claims(T0, AUD, "all:read", None),
        )
    };
    off.key = Ed::new();
    write(off.dir.path(), "jwks.json", &jwks(&[off.key.kid_jwk("k1")]));
    let bearer = |env: &Env, token: &str, now: u64| {
        env.check_as(&format!("Bearer {token}"), &[], now, "POST", HTU)
    };
    assert!(bearer(&off, &tok(&off, &off.key, "k1"), T0).is_ok());
    // The issuer publishes both keys: the new `kid` is unknown to the cache until the renewal.
    write(
        off.dir.path(),
        "jwks.json",
        &jwks(&[off.key.kid_jwk("k1"), new_key.kid_jwk("k2")]),
    );
    assert!(bearer(&off, &tok(&off, &new_key, "k2"), T0 + 20).is_ok());
    assert!(bearer(&off, &tok(&off, &off.key, "k1"), T0 + 21).is_ok());
    // The old one is retired: it still passes from the cache, and stops once the cache expires.
    write(off.dir.path(), "jwks.json", &jwks(&[new_key.kid_jwk("k2")]));
    assert!(bearer(&off, &tok(&off, &off.key, "k1"), T0 + 40).is_ok());
    let fresh = |key: &Ed, kid: &str, at: u64| {
        jwt(
            key,
            &header("Ed25519", kid),
            &claims(at, AUD, "all:read", None),
        )
    };
    assert!(
        bearer(&off, &fresh(&off.key, "k1", T0 + 400), T0 + 400)
            .unwrap_err()
            .contains("kid")
    );
    assert!(bearer(&off, &fresh(&new_key, "k2", T0 + 401), T0 + 401).is_ok());
    // A key set that cannot be read at all fails closed once the cache is old.
    std::fs::remove_file(off.dir.path().join("jwks.json")).unwrap();
    assert!(bearer(&off, &fresh(&new_key, "k2", T0 + 800), T0 + 800).is_err());
}

#[test]
fn a_revoked_jti_is_refused_without_restarting() {
    let env = env_with("dpop = \"off\"\nrevoked_file = \"revoked.txt\"", "");
    let c = claims(T0, AUD, "all:read", None);
    let token = env.token(&c);
    let ask = |now: u64| env.check_as(&format!("Bearer {token}"), &[], now, "POST", HTU);
    assert!(ask(T0).is_ok());
    write(
        env.dir.path(),
        "revoked.txt",
        &format!("# revoked\n{}\n", c["jti"].as_str().unwrap()),
    );
    assert!(ask(T0 + 2).unwrap_err().contains("revocado"));
}

#[test]
fn the_caps_of_a_token_are_read_and_an_unreadable_one_refuses_it() {
    let env = env_with("dpop = \"off\"", "");
    let ask = |claims: &Value| {
        let bearer = format!("Bearer {}", env.token(claims));
        env.check_as(&bearer, &[], T0, "POST", HTU)
    };
    let mut c = claims(T0, AUD, "all:read", None);
    c["max_changes_per_hour"] = json!(2);
    c["max_of_something_else"] = json!(9);
    let who = ask(&c).unwrap();
    assert_eq!(
        (who.max_changes_per_hour, who.max_files_per_change),
        (Some(2), None)
    );
    c["jti"] = json!(unique());
    c["max_files_per_change"] = json!("5");
    assert!(ask(&c).unwrap_err().contains("max_files_per_change"));
}

#[test]
fn n13_dpop_proofs_are_checked_like_rfc_9449() {
    let env = env();
    let jkt = env.client.thumbprint();
    let token = env.token(&claims(T0, AUD, "all:read", Some(&jkt)));
    let make = |client: &dyn Signer, method: &str, htu: &str, tok: &str, iat: u64| {
        proof(client, method, htu, tok, iat, &unique())
    };
    // The good one, once; the same proof again is a replay.
    let good = make(&env.client, "POST", HTU, &token, T0);
    assert!(env.check(&token, &[&good], T0).is_ok());
    assert!(
        env.check(&token, &[&good], T0 + 1)
            .unwrap_err()
            .contains("repetida")
    );
    // No proof, two proofs.
    assert!(env.check(&token, &[], T0).unwrap_err().contains("falta"));
    let (a, b) = (
        make(&env.client, "POST", HTU, &token, T0),
        make(&env.client, "POST", HTU, &token, T0),
    );
    assert!(
        env.check(&token, &[&a, &b], T0)
            .unwrap_err()
            .contains("más de una")
    );
    // A proof from another key (a stolen token without the private key).
    let thief = Ed::new();
    let p = make(&thief, "POST", HTU, &token, T0);
    assert!(
        env.check(&token, &[&p], T0)
            .unwrap_err()
            .contains("otra clave")
    );
    // Wrong method, wrong URL, another token's hash, a time outside the window.
    let p = make(&env.client, "GET", HTU, &token, T0);
    assert!(env.check(&token, &[&p], T0).unwrap_err().contains("htm"));
    let p = make(&env.client, "POST", "https://jigd.test/v1/show", &token, T0);
    assert!(env.check(&token, &[&p], T0).unwrap_err().contains("htu"));
    let other = env.token(&claims(T0, AUD, "all:read", Some(&jkt)));
    let p = make(&env.client, "POST", HTU, &other, T0);
    assert!(env.check(&token, &[&p], T0).unwrap_err().contains("ath"));
    let p = make(&env.client, "POST", HTU, &token, T0 - 120);
    assert!(
        env.check(&token, &[&p], T0)
            .unwrap_err()
            .contains("ventana")
    );
    let p = make(&env.client, "POST", HTU, &token, T0 + 120);
    assert!(
        env.check(&token, &[&p], T0)
            .unwrap_err()
            .contains("ventana")
    );
    // A query string on the URL of the proof is ignored, a different host is not.
    let p = make(
        &env.client,
        "POST",
        "https://jigd.test/v1/log?x=1",
        &token,
        T0,
    );
    assert!(env.check(&token, &[&p], T0).is_ok());
    let p = make(
        &env.client,
        "POST",
        "https://elsewhere.test/v1/log",
        &token,
        T0,
    );
    assert!(env.check(&token, &[&p], T0).unwrap_err().contains("htu"));
    // A bound token as a bearer token; a token without `cnf.jkt` where the issuer demands DPoP.
    let p = make(&env.client, "POST", HTU, &token, T0);
    assert!(
        env.check_as(&format!("Bearer {token}"), &[&p], T0, "POST", HTU)
            .unwrap_err()
            .contains("Bearer")
    );
    let unbound = env.token(&claims(T0, AUD, "all:read", None));
    assert!(
        env.check(&unbound, &[], T0)
            .unwrap_err()
            .contains("cnf.jkt")
    );
    // A proof whose header carries a private key, a proof of the wrong type or algorithm.
    let mut jwk = env.client.jwk();
    jwk["d"] = json!("AAAA");
    let claims_p = json!({"jti": unique(), "htm": "POST", "htu": HTU, "iat": T0, "ath": b64(&sha256(token.as_bytes()))});
    let p = jwt(
        &env.client,
        &json!({"typ": "dpop+jwt", "alg": "Ed25519", "jwk": jwk}),
        &claims_p,
    );
    assert!(env.check(&token, &[&p], T0).is_err());
    let p = jwt(
        &env.client,
        &json!({"typ": "JWT", "alg": "Ed25519", "jwk": env.client.jwk()}),
        &claims_p,
    );
    assert!(env.check(&token, &[&p], T0).unwrap_err().contains("typ"));
    let p = jwt(
        &env.client,
        &json!({"typ": "dpop+jwt", "alg": "none", "jwk": env.client.jwk()}),
        &claims_p,
    );
    assert!(
        env.check(&token, &[&p], T0)
            .unwrap_err()
            .contains("algoritmo")
    );
}

#[test]
fn n14_an_external_issuer_with_es256_does_not_loosen_the_other() {
    let es = Es::new();
    let dir = tempfile::tempdir().unwrap();
    let ed = Ed::new();
    write(dir.path(), "jwks.json", &jwks(&[ed.kid_jwk("k1")]));
    let mut es_jwk = es.jwk();
    es_jwk["kid"] = json!("e1");
    write(dir.path(), "corp.json", &jwks(&[es_jwk]));
    let text = format!(
        r#"
[net]
listen = "127.0.0.1:0"
[auth.issuers.main]
iss = "{ISS}"
audience = "{AUD}"
jwks = "file://jwks.json"
[auth.issuers.corp]
iss = "https://corp.test"
audience = "{AUD}"
jwks = "file://corp.json"
algs = ["ES256"]
dpop = "optional"
typ = ["at+jwt", "jwt"]
require_client_id = false
scope_claim = "scp"
"#
    );
    let cfg = config::parse(&text, dir.path()).unwrap().unwrap();
    let auth = Authenticator::new(&cfg.issuers);
    let ask = |token: &str| {
        auth.authenticate(
            &Credentials {
                authorization: Some(&format!("Bearer {token}")),
                dpop: &[],
                method: "POST",
                htu: HTU,
            },
            T0 * 1000,
        )
        .map_err(|d| d.0)
    };
    // The corporate issuer: ES256, plain bearer token, its own `typ` and scope claim.
    let corp = json!({"iss": "https://corp.test", "sub": "ana", "aud": [AUD, "x"], "exp": T0 + 300, "iat": T0, "jti": "c1", "scp": ["all:read"]});
    let token = jwt(
        &es,
        &json!({"alg": "ES256", "typ": "JWT", "kid": "e1"}),
        &corp,
    );
    assert_eq!(ask(&token).unwrap().scopes, ["all:read"]);
    // The other issuer still demands DPoP and Ed25519, and the algorithm lists are not shared.
    let foreign = claims(T0, AUD, "all:read", None);
    assert!(ask(&jwt(&ed, &header("Ed25519", "k1"), &foreign)).is_err());
    let e = ask(&jwt(&es, &header("ES256", "k1"), &foreign)).unwrap_err();
    assert!(e.contains("fuera de la lista"), "{e}");
    let mut forged = corp.clone();
    forged["jti"] = json!("c2");
    let e = ask(&jwt(
        &ed,
        &json!({"alg": "Ed25519", "typ": "JWT", "kid": "e1"}),
        &forged,
    ))
    .unwrap_err();
    assert!(e.contains("fuera de la lista"), "{e}");
    // A key of the wrong kind for the algorithm is never used: ES256 with the Ed25519 key's kid.
    let e = ask(&jwt(
        &es,
        &json!({"alg": "ES256", "typ": "JWT", "kid": "k1"}),
        &forged,
    ))
    .unwrap_err();
    assert!(e.contains("kid") || e.contains("tipo de clave"), "{e}");
}

#[test]
fn n15_a_listed_algorithm_without_a_verifier_stops_the_start() {
    let dir = Path::new(".");
    let with = |extra: &str| {
        let text = format!(
            "[net]\nlisten = \"127.0.0.1:0\"\n[auth.issuers.a]\niss = \"i\"\naudience = \"a\"\njwks = \"file://k.json\"\n{extra}\n"
        );
        config::parse(&text, dir).map(|_| ()).map_err(|e| e.message)
    };
    assert!(with("").is_ok());
    assert!(with("algs = [\"Ed25519\", \"ES256\"]").is_ok());
    for bad in ["ML-DSA-65", "none", "HS256", "ed25519"] {
        let e = with(&format!("algs = [\"{bad}\"]")).unwrap_err();
        assert!(e.contains("no tiene verificador"), "{bad}: {e}");
    }
    assert!(with("algs = []").is_err());
    assert!(with("dpop_algs = [\"none\"]").is_err());
    assert!(with("dpop = \"sometimes\"").is_err());
    // The retired keys of the issuer are unknown settings.
    for old in [
        "jwks_url = \"https://x.test/jwks\"",
        "jwks_file = \"k.json\"",
        "public_key_file = \"k.pem\"",
    ] {
        assert!(with(old).is_err(), "{old}");
    }
    assert!(with("unknown_setting = 1").is_err());
}

#[test]
fn n1_the_network_does_not_start_where_it_would_be_exposed() {
    let issuer = "[auth.issuers.a]\niss = \"i\"\naudience = \"a\"\njwks = \"file://k.json\"\n";
    let load = |net: &str| {
        config::parse(&format!("[net]\n{net}\n{issuer}"), Path::new("."))
            .map(|c| c.is_some())
            .map_err(|e| e.message)
    };
    assert!(load("listen = \"127.0.0.1:7443\"").unwrap());
    let e = load("listen = \"0.0.0.0:7443\"").unwrap_err();
    assert!(e.contains("sin TLS") && e.contains("127.0.0.1"), "{e}");
    assert!(load("listen = \"0.0.0.0:7443\"\ntls_cert = \"c.pem\"\ntls_key = \"k.pem\"").unwrap());
    assert!(load("listen = \"0.0.0.0:7443\"\ntls_cert = \"c.pem\"").is_err());
    assert!(load("listen_http = \"127.0.0.1:8080\"").unwrap());
    assert!(
        load("listen_http = \"10.0.0.5:8080\"")
            .unwrap_err()
            .contains("behind_proxy")
    );
    assert!(
        load("listen_http = \"10.0.0.5:8080\"\nbehind_proxy = true")
            .unwrap_err()
            .contains("trusted_proxies")
    );
    assert!(
        load("listen_http = \"10.0.0.5:8080\"\nbehind_proxy = true\ntrusted_proxies = [\"10.0.0.2/32\"]")
            .unwrap()
    );
    assert!(load("max_connections = 4").unwrap_err().contains("listen"));
    // No [net] table: off. No issuer: refused.
    assert!(config::parse("", Path::new(".")).unwrap().is_none());
    assert!(config::parse("[net]\nlisten = \"127.0.0.1:1\"\n", Path::new(".")).is_err());
}

/// `[net]` with `extra` and one issuer whose `iss` is `https://jigd.ejemplo.com`.
fn limits_config(extra: &str) -> Result<config::NetConfig, String> {
    let text = format!(
        "[net]\nlisten_http = \"127.0.0.1:0\"\n{extra}\n[auth.issuers.a]\niss = \"https://jigd.ejemplo.com\"\naudience = \"a\"\njwks = \"file://k.json\"\n"
    );
    config::parse(&text, Path::new("."))
        .map(Option::unwrap)
        .map_err(|e| e.message)
}

const HOST_EXCEPTION: &str = "[[net.limits.identity]]\nissuer = \"https://jigd.ejemplo.com\"\nclient_id = \"mi-servicio\"\nsub = \"servicio\"\nrequests = 96\nstreams = 1024\n";

#[test]
fn an_exception_has_its_own_places_and_leaves_the_reserve_to_the_rest() {
    let plain = limits_config("").unwrap();
    assert_eq!((plain.limits.requests, plain.limits.streams), (128, 64));
    assert_eq!(plain.limits.per_identity_requests, 32);
    assert_eq!(plain.limits.per_identity_streams, 16);
    assert_eq!(plain.limits.per_ip_public, 16);
    assert_eq!(plain.limits.per_ip_outsider_reads, 16);
    assert_eq!(plain.limits.per_ip_outsider_units, 8000);
    let own =
        limits_config("[net.limits]\nper_ip_outsider_reads = 3\nper_ip_outsider_units = 50\n")
            .unwrap();
    assert_eq!(own.limits.per_ip_outsider_reads, 3);
    assert_eq!(own.limits.per_ip_outsider_units, 50);
    // The exception raises the totals: the rest keep at least the reserve.
    let cfg = limits_config(&format!("max_connections = 2560\n{HOST_EXCEPTION}")).unwrap();
    assert_eq!((cfg.limits.requests, cfg.limits.streams), (32, 16));
    assert_eq!(cfg.limits.totals(), (128, 1040));
    let l = &cfg.limits;
    assert!(l.exempt_of("a", Some("mi-servicio"), "servicio").is_some());
    // All three must match: what a client picks alone is not enough.
    assert!(l.exempt_of("a", Some("otro"), "servicio").is_none());
    assert!(l.exempt_of("a", None, "servicio").is_none());
    assert!(l.exempt_of("a", Some("mi-servicio"), "otro").is_none());
    assert!(l.exempt_of("b", Some("mi-servicio"), "servicio").is_none());
    // Streams that do not fit in half of the connections stop the server from starting.
    let e = limits_config(HOST_EXCEPTION).unwrap_err();
    assert!(e.contains("max_connections"), "{e}");
    let unknown = HOST_EXCEPTION.replace("https://jigd.ejemplo.com", "https://otro.test");
    assert!(limits_config(&format!("max_connections = 2560\n{unknown}")).is_err());
}

#[test]
fn x_forwarded_for_is_believed_only_from_a_trusted_proxy_and_only_its_last_value() {
    use std::net::IpAddr;
    let ip = |t: &str| t.parse::<IpAddr>().unwrap();
    let cfg =
        limits_config("behind_proxy = true\ntrusted_proxies = [\"127.0.0.1/32\", \"::1/128\"]")
            .unwrap();
    let mut headers = hyper::HeaderMap::new();
    headers.append("x-forwarded-for", "6.6.6.6".parse().unwrap());
    headers.append("x-forwarded-for", "7.7.7.7, 8.8.8.8".parse().unwrap());
    let from = |peer: &str| super::http::client_ip(Some(ip(peer)), &headers, &cfg.trusted_proxies);
    assert_eq!(from("127.0.0.1"), ip("8.8.8.8"));
    assert_eq!(from("::1"), ip("8.8.8.8"));
    assert_eq!(from("::ffff:127.0.0.1"), ip("8.8.8.8"));
    // Anyone else is charged as the address it connects from, whatever it writes.
    assert_eq!(from("9.9.9.9"), ip("9.9.9.9"));
    // IPv6 counts by /64.
    assert_eq!(
        super::limit::ip_key(ip("2001:db8:1:2::1")),
        super::limit::ip_key(ip("2001:db8:1:2:ffff::9"))
    );
    assert_ne!(
        super::limit::ip_key(ip("2001:db8:1:2::1")),
        super::limit::ip_key(ip("2001:db8:1:3::1"))
    );
    assert!(limits_config("trusted_proxies = [\"127.0.0.1/32\"]").is_err());
    assert!(limits_config("behind_proxy = true\ntrusted_proxies = [\"0.0.0.0/0\"]").is_err());
}

/// A validated token of the identity `sub`, of the person `human`.
fn account(sub: &str, human: Option<&str>) -> Principal {
    Principal {
        issuer: "a".into(),
        iss: "https://a.test".into(),
        sub: sub.into(),
        human: human.map(str::to_string),
        model: None,
        responsible: None,
        responsible_kind: None,
        responsible_display: None,
        group: None,
        max_changes_per_hour: None,
        max_files_per_change: None,
        runner_name: None,
        human_id: None,
        act_as: None,
        act: None,
        paths: None,
        jti: "j".into(),
        client_id: None,
        jkt: None,
        scopes: Vec::new(),
        exp: 0,
        iat: 0,
    }
}

/// The shared requests of the jigd.ejemplo.com configuration.
fn host_gate() -> super::limit::Gate {
    super::limit::Gate::new(160, 32, 80)
}

/// Asks for places until refused; what was got stays held.
fn flood(
    gate: &super::limit::Gate,
    who: &[Principal],
    address: impl Fn(usize) -> &'static str,
) -> Vec<super::limit::Pass> {
    let mut held = Vec::new();
    loop {
        let before = held.len();
        for (n, w) in who.iter().enumerate() {
            let person = super::http::person_of(w);
            if let Ok(pass) = gate.enter(person, Some(address(n).to_string())) {
                held.push(pass);
            }
        }
        if held.len() == before {
            return held;
        }
    }
}

fn the_sixth_gets_in(gate: &super::limit::Gate) {
    let sixth = super::http::person_of(&account("sexta", Some("sexta")));
    let first = gate.enter(sixth.clone(), Some("ip:10.0.0.6".into()));
    assert!(first.is_ok(), "{:?}", first.err());
    assert!(gate.enter(sixth, Some("ip:10.0.0.6".into())).is_ok());
}

#[test]
fn five_accounts_from_one_address_do_not_keep_a_sixth_person_out() {
    let five: Vec<Principal> = (0..5).map(|n| account(&format!("c{n}"), None)).collect();
    let gate = host_gate();
    let held = flood(&gate, &five, |_| "ip:10.0.0.1");
    assert_eq!(held.len(), 80, "one address holds half");
    the_sixth_gets_in(&gate);
}

#[test]
fn five_accounts_from_five_addresses_do_not_keep_a_sixth_person_out() {
    let five: Vec<Principal> = (0..5).map(|n| account(&format!("c{n}"), None)).collect();
    let gate = host_gate();
    let addresses = [
        "ip:10.0.0.1",
        "ip:10.0.0.2",
        "ip:10.0.0.3",
        "ip:10.0.0.4",
        "ip:10.0.0.5",
    ];
    let held = flood(&gate, &five, |n| addresses[n]);
    assert!(
        held.len() < 160,
        "what is free shrinks what each may take: {}",
        held.len()
    );
    the_sixth_gets_in(&gate);
}

#[test]
fn twenty_agents_of_one_person_share_one_cap() {
    let twenty: Vec<Principal> = (0..20)
        .map(|n| account(&format!("agente-{n}"), Some("ana")))
        .collect();
    let gate = host_gate();
    let held = flood(&gate, &twenty, |_| "ip:10.0.0.1");
    assert_eq!(held.len(), 32);
    the_sixth_gets_in(&gate);
    // Without a person, the responsible; without either, each `sub` on its own.
    let mut agent = account("agente", None);
    agent.responsible = Some("ana".into());
    assert_eq!(
        super::http::person_of(&agent),
        super::http::person_of(&twenty[0])
    );
    assert_ne!(
        super::http::person_of(&account("ana", None)),
        super::http::person_of(&twenty[0])
    );
}

#[test]
fn however_many_accounts_the_last_place_goes_to_who_holds_none() {
    let many: Vec<Principal> = (0..40).map(|n| account(&format!("c{n}"), None)).collect();
    let gate = host_gate();
    let addresses = ["ip:10.0.0.1", "ip:10.0.0.2", "ip:10.0.0.3", "ip:10.0.0.4"];
    let held = flood(&gate, &many, |n| addresses[n % 4]);
    assert!(held.len() < 160, "{}", held.len());
    let new = super::http::person_of(&account("nueva", None));
    assert!(gate.enter(new, Some("ip:10.0.0.9".into())).is_ok());
}

#[test]
fn a_service_beside_jigd_is_not_one_address() {
    let cfg = limits_config("behind_proxy = true").unwrap();
    assert_eq!(
        (cfg.limits.per_ip_requests, cfg.limits.per_ip_streams),
        (64, 32)
    );
    let local = Some("127.0.0.1".parse().unwrap());
    let mut headers = hyper::HeaderMap::new();
    assert_eq!(
        super::http::origin(local, &headers, &cfg.trusted_proxies),
        None
    );
    headers.append("x-forwarded-for", "8.8.8.8".parse().unwrap());
    assert_eq!(
        super::http::origin(local, &headers, &cfg.trusted_proxies),
        Some("8.8.8.8".parse().unwrap())
    );
}
