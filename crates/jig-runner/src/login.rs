//! `jig runner login` (P16 §6.1): the OAuth device flow (RFC 8628) with a DPoP key (RFC 9449), against the
//! issuer the `jigd` names in `GET /v1/auth-info`. The machine keeps, readable only by its owner,
//! `session.json` (where to renew), `refresh` and `token` (the access token the runner sends). Each refresh
//! token is used once, so renewing is serialized with a file lock and the new one is saved first.

// lang:file

use jig_fs::os::OpenOptionsExt;
use jig_types::{msg, tr};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::Full;
use hyper::{Request, header};
use jig_types::{ErrorCode, JigError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::client::{Key, Route, exchange, now_s};

/// The `client_id` of `jig runner login`: a machine that verifies.
pub const RUNNER_CLIENT_ID: &str = "jig-runner";
/// The `client_id` of `jig login`: a person, or one of their agents, working from this machine.
pub const AGENT_CLIENT_ID: &str = "jig";
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// A token is renewed when it has this many seconds left or fewer.
const RENEW_BEFORE_S: u64 = 90;
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most polls of a login that may get no answer in a row.
const LOST_POLLS: u32 = 10;

fn fail(message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::Io, message)
}

/// The issuer no longer accepts this machine: logging in again is the only way.
fn closed(message: impl Into<String>) -> JigError {
    JigError::new(ErrorCode::Forbidden, message).with_details(json!({"reason": "login_revoked"}))
}

/// The requests of the flow, so that the flow is tested without a network.
pub trait Http: Send + Sync {
    /// `GET`, or `POST` of a form with its DPoP proof. Returns the status and the body.
    fn send(&self, url: &str, form: Option<(&str, &str)>) -> Result<(u16, Vec<u8>)>;
}

/// [`Http`] over HTTPS, trusting `ca_file` or the system's roots.
pub struct Https {
    pub ca_file: Option<PathBuf>,
}

impl Http for Https {
    fn send(&self, url: &str, form: Option<(&str, &str)>) -> Result<(u16, Vec<u8>)> {
        let rest = url.strip_prefix("https://").ok_or_else(|| {
            JigError::invalid(tr!(es: "{url} no es https", en: "{url} is not https"))
        })?;
        let split = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(split);
        let path = if path.is_empty() { "/" } else { path };
        let (host, address) = match authority.rsplit_once(':') {
            Some((host, port)) if port.parse::<u16>().is_ok() => (host, authority.to_string()),
            _ => (authority, format!("{authority}:443")),
        };
        let request = match form {
            None => Request::get(path),
            Some((_, proof)) => Request::post(path)
                .header("dpop", proof)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
        }
        .header(header::HOST, authority)
        .header(header::USER_AGENT, "jig-runner")
        .header(header::ACCEPT_LANGUAGE, jig_types::lang::current().code())
        .header(header::ACCEPT, "application/json")
        .body(Full::new(Bytes::from(
            form.map_or_else(String::new, |(body, _)| body.to_string()),
        )))
        .map_err(|e| fail(tr!(es: "petición inválida: {e}", en: "invalid request: {e}")))?;
        let tls = jig_net::tls_connector(self.ca_file.as_deref()).map_err(JigError::invalid)?;
        let route = Route {
            host: host.trim_matches(['[', ']']).to_string(),
            address,
            ca_file: self.ca_file.clone(),
        };
        exchange(&tls, &route, request, TIMEOUT)
    }
}

fn encode(pairs: &[(&str, &str)]) -> String {
    let escape = |text: &str| {
        text.bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    char::from(b).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect::<String>()
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", escape(k), escape(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Writes a secret through a temporary file of mode 0600 and a rename.
fn keep(path: &Path, content: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(content)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The `exp` of a JWT, without checking it: only to know when to renew.
fn expiry(token: &str) -> u64 {
    token
        .split('.')
        .nth(1)
        .and_then(|p| URL_SAFE_NO_PAD.decode(p).ok())
        .and_then(|p| serde_json::from_slice::<Value>(&p).ok())
        .and_then(|p| p["exp"].as_u64())
        .unwrap_or(0)
}

/// The first 16 characters of the key's thumbprint, as the approval page shows them.
pub fn fingerprint(key: &Key) -> String {
    let thumbprint = key.thumbprint();
    thumbprint
        .chars()
        .take(16)
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Where a logged-in machine renews its token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Login {
    /// The `jigd` the runner works for.
    pub server: String,
    pub issuer: String,
    pub token_endpoint: String,
    pub ca_file: Option<PathBuf>,
    /// Which of jig's clients this is; a session saved without it is a runner's.
    #[serde(default = "runner_client_id")]
    pub client_id: String,
}

fn runner_client_id() -> String {
    RUNNER_CLIENT_ID.into()
}

impl Login {
    /// The command that opens a session like this one.
    fn command(&self) -> &'static str {
        if self.client_id == RUNNER_CLIENT_ID {
            "jig runner login"
        } else {
            "jig login"
        }
    }
}

/// What the person has to do to approve the machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub user_code: String,
    pub verification_uri: String,
    pub fingerprint: String,
}

/// What `login` needs to know besides the key.
#[derive(Debug, Clone)]
pub struct LoginRequest {
    /// The `jigd`, `https://host[:port]`.
    pub server: String,
    /// Instead of asking the server.
    pub issuer: Option<String>,
    pub ca_file: Option<PathBuf>,
    pub machine_name: String,
    /// [`RUNNER_CLIENT_ID`] or [`AGENT_CLIENT_ID`].
    pub client_id: String,
}

fn json_of(url: &str, reply: (u16, Vec<u8>)) -> Result<(u16, Value)> {
    let value = serde_json::from_slice(&reply.1).map_err(|_| {
        fail(tr!(es: "{url} respondió {} sin JSON", en: "{url} answered {} without JSON", reply.0))
    })?;
    Ok((reply.0, value))
}

fn get(http: &dyn Http, url: &str) -> Result<Value> {
    let (status, value) = json_of(url, http.send(url, None)?)?;
    if status != 200 {
        return Err(fail(
            tr!(es: "{url} respondió {status}", en: "{url} answered {status}"),
        ));
    }
    Ok(value)
}

fn post(http: &dyn Http, key: &Key, url: &str, pairs: &[(&str, &str)]) -> Result<(u16, Value)> {
    let proof = key.dpop(url, None)?;
    json_of(url, http.send(url, Some((&encode(pairs), &proof)))?)
}

fn text<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            fail(tr!(
            es: "la respuesta del emisor no trae {name}",
            en: "the issuer's response has no {name}"))
        })
}

/// The files of the session of a runner's folder.
pub struct Session {
    dir: PathBuf,
    login: Login,
    http: Box<dyn Http>,
}

impl Session {
    pub fn token_file(dir: &Path) -> PathBuf {
        dir.join("token")
    }

    /// The session saved in `dir`, if this machine logged in.
    pub fn open(dir: &Path) -> Result<Option<Session>> {
        let Some(login) = Session::saved(dir)? else {
            return Ok(None);
        };
        let http = Box::new(Https {
            ca_file: login.ca_file.clone(),
        });
        Ok(Some(Session {
            dir: dir.to_path_buf(),
            login,
            http,
        }))
    }

    /// Like [`Session::open`] with another transport.
    pub fn with_http(dir: &Path, http: Box<dyn Http>) -> Result<Option<Session>> {
        Ok(Session::saved(dir)?.map(|login| Session {
            dir: dir.to_path_buf(),
            login,
            http,
        }))
    }

    fn saved(dir: &Path) -> Result<Option<Login>> {
        match std::fs::read(dir.join("session.json")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn login(&self) -> &Login {
        &self.login
    }

    fn fresh(&self) -> bool {
        std::fs::read_to_string(Session::token_file(&self.dir))
            .is_ok_and(|t| expiry(t.trim()) > now_s() + RENEW_BEFORE_S)
    }

    /// Rewrites the token file when its token is about to expire.
    pub fn renew(&self, key: &Key) -> Result<()> {
        if self.fresh() {
            return Ok(());
        }
        self.refresh_unless(key, &|| self.fresh()).map(drop)
    }

    /// Replaces the token `refused` even though it has not expired, unless another process already did.
    /// `true`: the new one was asked for here.
    pub(crate) fn renew_rejected(&self, key: &Key, refused: &str) -> Result<bool> {
        self.refresh_unless(key, &|| {
            std::fs::read_to_string(Session::token_file(&self.dir))
                .is_ok_and(|t| t.trim() != refused)
        })
    }

    /// Asks the issuer for new tokens unless `done`; `true` when it asked.
    fn refresh_unless(&self, key: &Key, done: &dyn Fn() -> bool) -> Result<bool> {
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join("session.lock"))?;
        if !jig_fs::lock_exclusive_within(&lock, TIMEOUT)? {
            return Err(fail(
                msg!(
                    es: "otro proceso está renovando el token",
                    en: "another process is renewing the token"
                )
                .get(),
            ));
        }
        // Whoever held the lock may have renewed it.
        if done() {
            return Ok(false);
        }
        let refresh = std::fs::read_to_string(self.dir.join("refresh"))
            .map_err(|_| closed(tr!(es: "no hay sesión guardada: {}", en: "no saved session: {}", self.login.command())))?;
        let (status, reply) = post(
            self.http.as_ref(),
            key,
            &self.login.token_endpoint,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &self.login.client_id),
                ("refresh_token", refresh.trim()),
            ],
        )?;
        if status != 200 {
            return Err(match reply["error"].as_str() {
                Some("invalid_grant") => closed(tr!(
                        es: "el emisor ya no acepta esta máquina (revocada o sesión cerrada): {}",
                        en: "the issuer no longer accepts this machine (revoked or signed out): {}",
                    self.login.command()
                )),
                other => fail(tr!(
                        es: "el emisor no renovó el token: {status} {}",
                        en: "the issuer did not renew the token: {status} {}",
                    other.unwrap_or_default()
                )),
            });
        }
        save_tokens(&self.dir, &reply)?;
        Ok(true)
    }
}

fn save_tokens(dir: &Path, reply: &Value) -> Result<()> {
    keep(
        &dir.join("refresh"),
        text(reply, "refresh_token")?.as_bytes(),
    )?;
    keep(
        &Session::token_file(dir),
        text(reply, "access_token")?.as_bytes(),
    )
}

/// Scheme, host and port of an `https` address written in plain printable ASCII, without user info.
fn origin(url: &str) -> Option<String> {
    if url.len() > 2048 || !url.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let authority = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
    if authority.is_empty() || authority.contains(['@', '\\']) {
        return None;
    }
    let lower = authority.to_ascii_lowercase();
    Some(lower.strip_suffix(":443").unwrap_or(&lower).to_string())
}

/// The code and the address the person is told: nothing that acts on a terminal, and nowhere but the
/// issuer's own origin.
fn to_show(device: &Value, issuer: &str) -> Result<(String, String)> {
    let user_code = text(device, "user_code")?;
    if user_code.len() > 64 || !user_code.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
        return Err(fail(
            msg!(
                es: "el emisor dio un código que no se puede mostrar",
                en: "the issuer gave a code that cannot be shown"
            )
            .get(),
        ));
    }
    let own = origin(issuer);
    let same = |url: &str| own.is_some() && origin(url) == own;
    let uri = text(device, "verification_uri")?;
    let complete = &device["verification_uri_complete"];
    if !same(uri) || !(complete.is_null() || complete.as_str().is_some_and(same)) {
        return Err(fail(
            msg!(
                es: "el emisor manda a aprobar en una dirección que no es la suya (otro origen): no se sigue",
                en: "the issuer sends you to approve at an address that is not its own (another origin): not followed"
            ).get(),
        ));
    }
    Ok((user_code.to_string(), uri.to_string()))
}

/// Runs the device flow and saves the session in `dir`. `show` tells the person what to approve and
/// `pause` waits between polls.
pub fn login(
    http: &dyn Http,
    key: &Key,
    dir: &Path,
    request: &LoginRequest,
    show: &mut dyn FnMut(&Prompt),
    pause: &mut dyn FnMut(Duration),
) -> Result<Login> {
    let server = request.server.trim_end_matches('/').to_string();
    let issuer = match &request.issuer {
        Some(issuer) => issuer.clone(),
        None => {
            let info = get(http, &format!("{server}/v1/auth-info")).map_err(|e| {
                fail(tr!(
                        es: "no se pudo entrar en {server}: {}. Comprueba que sea la dirección de un servidor de jig",
                        en: "could not sign in to {server}: {}. Check that it is the address of a jig server",
                    e.message
                ))
            })?;
            text(&info, "issuer")?.to_string()
        }
    };
    let issuer = issuer.trim_end_matches('/').to_string();
    let rest = issuer.strip_prefix("https://").ok_or_else(|| {
        JigError::invalid(msg!(es: "el emisor no es https", en: "the issuer is not https").get())
    })?;
    // RFC 8414 §3.1: the well-known part goes between the host and the issuer's path.
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let metadata = get(
        http,
        &format!("https://{host}/.well-known/oauth-authorization-server{path}"),
    )?;
    if text(&metadata, "issuer")?.trim_end_matches('/') != issuer {
        return Err(fail(
            msg!(
                es: "los metadatos son de otro emisor",
                en: "the metadata belongs to another issuer"
            )
            .get(),
        ));
    }
    let device_endpoint = text(&metadata, "device_authorization_endpoint")?;
    let token_endpoint = text(&metadata, "token_endpoint")?.to_string();
    let (status, device) = post(
        http,
        key,
        device_endpoint,
        &[
            ("client_id", &request.client_id),
            ("machine_name", &request.machine_name),
            ("machine_os", std::env::consts::OS),
            ("resource", &server),
        ],
    )?;
    if status != 200 {
        return Err(fail(tr!(
                es: "el emisor no dio un código: {status} {}",
                en: "the issuer did not give a code: {status} {}",
            device["error"].as_str().unwrap_or_default()
        )));
    }
    let device_code = text(&device, "device_code")?;
    let (user_code, verification_uri) = to_show(&device, &issuer)?;
    show(&Prompt {
        user_code,
        verification_uri,
        fingerprint: fingerprint(key),
    });
    let mut interval = device["interval"].as_u64().unwrap_or(5).max(1);
    let deadline = now_s() + device["expires_in"].as_u64().unwrap_or(600);
    let mut lost = 0;
    let reply = loop {
        if now_s() > deadline {
            return Err(fail(
                msg!(
                    es: "el código caducó sin que nadie lo aprobara: repite el comando",
                    en: "the code expired before anyone approved it: run the command again"
                )
                .get(),
            ));
        }
        pause(Duration::from_secs(interval));
        let answer = post(
            http,
            key,
            &token_endpoint,
            &[
                ("grant_type", DEVICE_GRANT),
                ("client_id", &request.client_id),
                ("device_code", device_code),
            ],
        );
        // A blink of the network while the person approves does not end the wait.
        let (status, reply) = match answer {
            Ok(answer) => answer,
            Err(_) if lost < LOST_POLLS => {
                lost += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        lost = 0;
        if status == 200 {
            break reply;
        }
        match reply["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            Some("access_denied") => {
                return Err(fail(
                    msg!(
                        es: "se rechazó la aprobación de esta máquina: no se guardó nada",
                        en: "the approval of this machine was rejected: nothing was saved"
                    )
                    .get(),
                ));
            }
            Some("expired_token") => {
                return Err(fail(
                    msg!(
                        es: "el código caducó sin que nadie lo aprobara: repite el comando",
                        en: "the code expired before anyone approved it: run the command again"
                    )
                    .get(),
                ));
            }
            other => {
                return Err(fail(
                    tr!(es: "no se aprobó la máquina: {}", en: "the machine was not approved: {}",
                        other.unwrap_or(msg!(es: "respuesta sin error", en: "response without an error").get())
                    ),
                ));
            }
        }
    };
    let saved = Login {
        server,
        issuer,
        token_endpoint,
        ca_file: request.ca_file.clone(),
        client_id: request.client_id.clone(),
    };
    save_tokens(dir, &reply)?;
    keep(
        &dir.join("session.json"),
        &serde_json::to_vec_pretty(&saved)?,
    )?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// An issuer that answers from a script and records what it was asked.
    struct Fake {
        answers: Mutex<Vec<(u16, Value)>>,
        asked: std::sync::Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn new(answers: Vec<(u16, Value)>) -> Fake {
            Fake {
                answers: Mutex::new(answers),
                asked: Default::default(),
            }
        }
    }

    impl Http for Fake {
        fn send(&self, url: &str, form: Option<(&str, &str)>) -> Result<(u16, Vec<u8>)> {
            let body = form.map_or("", |f| f.0);
            self.asked.lock().unwrap().push(format!("{url} {body}"));
            let (status, value) = self.answers.lock().unwrap().remove(0);
            Ok((status, value.to_string().into_bytes()))
        }
    }

    fn jwt(exp: u64) -> String {
        format!(
            "h.{}.s",
            URL_SAFE_NO_PAD.encode(json!({"exp": exp}).to_string())
        )
    }

    #[test]
    fn the_device_flow_saves_private_files_and_renewing_rotates_them() {
        let dir = tempfile::tempdir().unwrap();
        let key = Key::load_or_create(&dir.path().join("key")).unwrap();
        let issuer = "https://id.test";
        let fake = Fake::new(vec![
            (200, json!({"issuer": issuer})),
            (
                200,
                json!({"issuer": issuer, "device_authorization_endpoint": "https://id.test/d",
                       "token_endpoint": "https://id.test/t"}),
            ),
            (
                200,
                json!({"device_code": "dc", "user_code": "BCDF-GHJK",
                       "verification_uri": "https://id.test/dispositivo", "interval": 5}),
            ),
            (400, json!({"error": "authorization_pending"})),
            (400, json!({"error": "slow_down"})),
            (200, json!({"access_token": jwt(1), "refresh_token": "r1"})),
        ]);
        let request = LoginRequest {
            server: "https://jigd.test".into(),
            issuer: None,
            ca_file: None,
            machine_name: "mini uno".into(),
            client_id: RUNNER_CLIENT_ID.into(),
        };
        let mut shown = None;
        let mut waits = Vec::new();
        login(
            &fake,
            &key,
            dir.path(),
            &request,
            &mut |p| shown = Some(p.clone()),
            &mut |d| waits.push(d.as_secs()),
        )
        .unwrap();
        assert_eq!(shown.unwrap().user_code, "BCDF-GHJK");
        assert_eq!(waits, [5, 5, 10]);
        for name in ["key", "token", "refresh", "session.json"] {
            let meta = std::fs::metadata(dir.path().join(name)).unwrap();
            assert!(jig_fs::os::has_mode(&meta, 0o600), "{name}");
        }
        assert!(fake.asked.lock().unwrap()[2].contains("machine_name=mini%20uno"));
        // The token is about to expire: renewing spends `r1` and keeps `r2`; then nothing is asked.
        let next = Fake::new(vec![(
            200,
            json!({"access_token": jwt(now_s() + 300), "refresh_token": "r2"}),
        )]);
        let asked = next.asked.clone();
        let session = Session::with_http(dir.path(), Box::new(next))
            .unwrap()
            .unwrap();
        session.renew(&key).unwrap();
        session.renew(&key).unwrap();
        assert_eq!(asked.lock().unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("refresh")).unwrap(),
            "r2"
        );
        // A revoked machine is told so.
        std::fs::write(Session::token_file(dir.path()), jwt(1)).unwrap();
        let gone = Fake::new(vec![(400, json!({"error": "invalid_grant"}))]);
        let session = Session::with_http(dir.path(), Box::new(gone))
            .unwrap()
            .unwrap();
        let e = session.renew(&key).unwrap_err();
        assert_eq!(e.details["reason"], "login_revoked");
    }
}
