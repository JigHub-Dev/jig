//! TEST DOUBLE of the issuer, for tests that have no runner registry at hand: it signs run tokens for
//! one runner key and keeps rewriting the token file. Not for production: whoever can read its folder can
//! issue tokens the `jigd` that trusts its `jwks.json` accepts.
//!
//! `emisor_de_prueba <carpeta> <iss> <audience> <jkt del runner> <nombre> <scope>`
//! writes `<carpeta>/jwks.json` (for `[auth.issuers.*] jwks = "file://…"`) and `<carpeta>/token`.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jig_runner::client::Key;
use serde_json::json;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, iss, audience, jkt, name, scope] = args.as_slice() else {
        return Err(
            "uso: emisor_de_prueba <carpeta> <iss> <audience> <jkt> <nombre> <scope>".into(),
        );
    };
    let dir = Path::new(dir);
    let key = Key::load_or_create(&dir.join("issuer.key"))?;
    let mut jwk = key.jwk();
    jwk["kid"] = json!("doble");
    std::fs::write(dir.join("jwks.json"), json!({"keys": [jwk]}).to_string())?;
    for n in 0u64.. {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let token = key.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "doble"}),
            &json!({
                "iss": iss, "aud": audience, "sub": format!("runner:{name}"), "scope": scope,
                "client_id": "emisor-de-prueba", "jti": format!("doble-{now}-{n}"),
                "iat": now, "exp": now + 300, "cnf": {"jkt": jkt},
            }),
        );
        let tmp = dir.join("token.tmp");
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(token.as_bytes())?;
        std::fs::rename(&tmp, dir.join("token"))?;
        std::thread::sleep(Duration::from_secs(120));
    }
    Ok(())
}
