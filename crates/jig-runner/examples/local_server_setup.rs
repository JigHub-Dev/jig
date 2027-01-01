//! TEST DOUBLE for a smoke run of the whole client on one machine, where there is no issuer to
//! `jig login` against. Not for production: whoever can read its folders can sign in to that server.
//!
//! `local_server_setup server <cfg dir> <server home> <https://127.0.0.1:port> <client home>` writes a
//! certificate, an issuer, the `jigd.toml` of the server and the session `jig login` would leave in
//! the client's home.
//!
//! `local_server_setup feed <dir> <jig> <jigd>` writes what `jig update` reads (a signed manifest and
//! the two programs it names) and prints the public key.

use std::error::Error;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_runner::client::Key;
use jig_runner::remote::session_dir;
use ring::digest::{SHA256, digest};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::json;

const ISS: &str = "https://issuer.test";

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["server", cfg, home, url, client] => server(cfg.as_ref(), home.as_ref(), url, client.as_ref()),
        ["feed", out, jig, jigd] => feed(out.as_ref(), jig.as_ref(), jigd.as_ref()),
        _ => Err("usage: local_server_setup server <cfg> <server home> <url> <client home> | feed <dir> <jig> <jigd>".into()),
    }
}

fn server(cfg: &Path, home: &Path, url: &str, client: &Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(cfg)?;
    std::fs::create_dir_all(home)?;
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()])?;
    let cert = cfg.join("cert.pem");
    std::fs::write(&cert, certified.cert.pem())?;
    std::fs::write(cfg.join("key.pem"), certified.signing_key.serialize_pem())?;
    let issuer = Key::load_or_create(&cfg.join("issuer.key"))?;
    let mut jwk = issuer.jwk();
    jwk["kid"] = json!("smoke");
    std::fs::write(cfg.join("jwks.json"), json!({"keys": [jwk]}).to_string())?;
    let listen = url.strip_prefix("https://").ok_or("the url is https://")?;
    // Forward slashes: a `\` in a TOML string is an escape, and Windows takes either.
    let dir = cfg.display().to_string().replace('\\', "/");
    std::fs::write(
        home.join("jigd.toml"),
        format!(
            "[net]\nlisten = \"{listen}\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n"
        ),
    )?;
    let session = session_dir(client, url);
    let key = Key::load_or_create(&session.join("dpop.key"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let scope: Vec<String> = ["demo", "reserved"]
        .iter()
        .flat_map(|p| [format!("project:{p}:read"), format!("project:{p}:land")])
        .collect();
    let token = issuer.jws(
        &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "smoke"}),
        &json!({
            "iss": ISS, "aud": url, "sub": "smoke", "human": "smoke", "client_id": "jig",
            "scope": scope.join(" "), "jti": format!("smoke-{now}"),
            "iat": now, "exp": now + 3600, "cnf": {"jkt": key.thumbprint()},
        }),
    );
    std::fs::write(session.join("token"), token)?;
    let saved = json!({
        "server": url, "issuer": ISS, "token_endpoint": format!("{ISS}/token"),
        "ca_file": cert, "client_id": "jig",
    });
    std::fs::write(session.join("session.json"), saved.to_string())?;
    Ok(())
}

fn feed(out: &Path, jig: &Path, jigd: &Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(out)?;
    let mut listed = Vec::new();
    for (name, from) in [("jig", jig), ("jigd", jigd)] {
        let file = format!("{name}-windows-x86_64.exe");
        // A byte past the end of a program changes its hash and not what it does.
        let mut bytes = std::fs::read(from)?;
        bytes.push(0);
        std::fs::write(out.join(&file), &bytes)?;
        let sha: String = digest(&SHA256, &bytes)
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        listed.push(json!({"name": name, "file": file, "sha256": sha}));
    }
    let manifest = json!({
        "version": "999.0.0", "built_from": 999_999, "platforms": {"windows-x86_64": listed},
    })
    .to_string();
    let pkcs8 =
        Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).map_err(|_| "no key")?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| "no key")?;
    std::fs::write(out.join("manifest.json"), &manifest)?;
    std::fs::write(
        out.join("manifest.json.sig"),
        STANDARD.encode(pair.sign(manifest.as_bytes())),
    )?;
    println!("{}", STANDARD.encode(pair.public_key()));
    Ok(())
}
