//! End to end: a real listener on 127.0.0.1 with a throwaway self-signed certificate, a project, and a
//! client that speaks HTTP/2 or HTTP/1.1 over rustls, with DPoP-bound tokens minted for the test.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::{Ed, claims, header, jwt, now_s, proof, unique};
use crate::net::{self, NetHandle};
use crate::server::Server;

pub(super) const PUBLIC: &str = "https://jigd.test";

pub(super) struct Fixture {
    pub server: Arc<Server>,
    pub net: NetHandle,
    /// Stops the network when the fixture goes, so that its descriptors do not outlive the test.
    stop: Option<jig_net::serve::NetHandle>,
    pub home: tempfile::TempDir,
    _work: tempfile::TempDir,
    _config: tempfile::TempDir,
    src: tempfile::TempDir,
    pub(super) issuer: Ed,
    cert: CertificateDer<'static>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(serving) = self.stop.take() {
            serving.shutdown(std::time::Duration::ZERO);
        }
    }
}

/// Who a test client is: a DPoP key, the scopes of its token and the person behind it.
pub(super) struct Client {
    /// The `paths` claim.
    pub(super) paths: Option<serde_json::Value>,
    pub key: Ed,
    pub sub: &'static str,
    pub scope: &'static str,
    pub human: Option<&'static str>,
    /// The `act_as` claim: the author this identity may declare on someone else's behalf.
    pub act_as: Option<&'static str>,
    /// The `responsible` claim, and its kind.
    pub responsible: Option<(&'static str, &'static str)>,
    /// The `group` claim.
    pub group: Option<&'static str>,
    /// Instead of the `client_id` of [`claims`].
    pub client_id: Option<&'static str>,
}

impl Client {
    pub(super) fn new(scope: &'static str) -> Client {
        Client {
            key: Ed::new(),
            sub: "agent-x",
            scope,
            human: None,
            act_as: None,
            responsible: None,
            group: None,
            client_id: None,
            paths: None,
        }
    }

    pub(super) fn token(&self, fx: &Fixture, ttl: u64) -> String {
        self.token_at(fx, now_s(), ttl)
    }

    /// A token issued at `now` that lives `ttl` seconds from then.
    pub(super) fn token_at(&self, fx: &Fixture, now: u64, ttl: u64) -> String {
        let mut c = claims(now, PUBLIC, self.scope, Some(&self.key.thumbprint()));
        c["sub"] = json!(self.sub);
        c["exp"] = json!(now + ttl);
        if let Some(h) = self.human {
            c["human"] = json!(h);
        }
        if let Some((id, kind)) = self.responsible {
            c["responsible"] = json!(id);
            c["responsible_kind"] = json!(kind);
        }
        if let Some(g) = self.group {
            c["group"] = json!(g);
        }
        if let Some(a) = self.act_as {
            c["act_as"] = json!(a);
        }
        if let Some(id) = self.client_id {
            c["client_id"] = json!(id);
        }
        if let Some(paths) = &self.paths {
            c["paths"] = paths.clone();
        }
        jwt(&fx.issuer, &header("Ed25519", "k1"), &c)
    }
}

pub(super) struct Reply {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
    pub version: hyper::Version,
}

impl Reply {
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|e| panic!("cuerpo no JSON ({e}): {:?}", self.body))
    }
}

impl Fixture {
    pub(super) fn start(net_extra: &str, issuer_extra: &str) -> Fixture {
        Fixture::start_with(net_extra, issuer_extra, "")
    }

    /// `auth_extra` goes into the `[auth]` table (`approvers = "any"`).
    pub(super) fn start_with(net_extra: &str, issuer_extra: &str, auth_extra: &str) -> Fixture {
        let home = tempfile::Builder::new().prefix("h").tempdir().unwrap();
        let work = tempfile::Builder::new().prefix("w").tempdir().unwrap();
        let cfgdir = tempfile::tempdir().unwrap();
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        std::fs::write(cfgdir.path().join("cert.pem"), certified.cert.pem()).unwrap();
        std::fs::write(
            cfgdir.path().join("key.pem"),
            certified.signing_key.serialize_pem(),
        )
        .unwrap();
        let issuer = Ed::new();
        std::fs::write(
            cfgdir.path().join("jwks.json"),
            json!({"keys": [issuer.kid_jwk("k1")]}).to_string(),
        )
        .unwrap();
        let keepalive = if net_extra.contains("sse_keepalive_s") {
            ""
        } else {
            "sse_keepalive_s = 1"
        };
        let text = format!(
            r#"
[net]
listen = "127.0.0.1:0"
tls_cert = "{dir}/cert.pem"
tls_key = "{dir}/key.pem"
public_url = "{PUBLIC}"
{keepalive}
{net_extra}

[auth]
{auth_extra}

[auth.issuers.main]
group_claim = "group"
iss = "{iss}"
audience = "{PUBLIC}"
jwks = "file://{dir}/jwks.json"
{issuer_extra}
"#,
            dir = cfgdir.path().display(),
            iss = super::ISS,
        );
        std::fs::write(home.path().join("jigd.toml"), text).unwrap();
        let cfg = net::load_net_config(home.path(), None).unwrap().unwrap();
        // The `public_url` of this fixture would turn `host_only` on by itself: only what is written
        // counts here.
        let host_only =
            net::load_host_only(home.path(), None).unwrap().why() == "on: set in jigd.toml";
        let mut policy = crate::ServerPolicy {
            host_only,
            intake: crate::usage::load_intake(home.path(), None).unwrap(),
            ..Default::default()
        };
        IMPORT_ROOT.with(|r| policy.intake.import_roots.extend(r.borrow().clone()));
        // The servers of every test live in this one process: 256 open files, what macOS gives, are few.
        jig_fs::raise_nofile_limit();
        let server = Arc::new(Server::open_with(home.path(), work.path(), policy).unwrap());
        let (net, serving) = server.start_net_stoppable(cfg).unwrap();
        let src = tempfile::Builder::new().prefix("s").tempdir().unwrap();
        for (path, text) in [
            ("README.md", "# Demo\n"),
            ("src/a.rs", "fn a() {}\n"),
            ("src/b.rs", "fn b() {}\n"),
        ] {
            let p = src.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        let fx = Fixture {
            server,
            net,
            stop: Some(serving),
            home,
            _work: work,
            _config: cfgdir,
            src,
            issuer,
            cert: certified.cert.der().clone(),
        };
        fx.local(
            "import",
            json!({"project": "demo", "dir": fx.src.path(), "template": true}),
        );
        fx
    }

    /// An operation straight into the server, as the socket would deliver it.
    pub(super) fn local_raw(&self, op: &str, args: Value) -> Value {
        self.server
            .handle_value(json!({"id": unique(), "op": op, "args": args}))
    }

    pub(super) fn local(&self, op: &str, args: Value) -> Value {
        let r = self.local_raw(op, args);
        assert_eq!(r["ok"], true, "{op}: {r}");
        r["result"].clone()
    }

    /// Where the working folders of the server would be.
    pub(super) fn work_dir(&self) -> PathBuf {
        self._work.path().to_path_buf()
    }

    pub(super) fn addr(&self) -> SocketAddr {
        self.net.listen.unwrap()
    }

    /// Both records: the requests and the refused credentials.
    pub(super) fn access_log(&self) -> String {
        [crate::net::ACCESS_LOG, "access-denied.log"]
            .iter()
            .filter_map(|name| std::fs::read_to_string(self.home.path().join(name)).ok())
            .collect()
    }

    /// Opens the event stream; it stays open while the answer is kept.
    pub(super) async fn sse(&self, who: &Client, query: &str) -> Response<Incoming> {
        self.sse_from(who, query, None).await
    }

    /// [`Fixture::sse`], saying `X-Forwarded-For` as a proxy would.
    pub(super) async fn sse_from(
        &self,
        who: &Client,
        query: &str,
        forwarded: Option<&str>,
    ) -> Response<Incoming> {
        let token = who.token(self, 300);
        let p = proof(
            &who.key,
            "GET",
            &format!("{PUBLIC}/v1/events"),
            &token,
            now_s(),
            &unique(),
        );
        let path = format!("/v1/events?{query}");
        let mut req = Fixture::request("GET", &path, Some(&token), Some(&p), Vec::new());
        if let Some(ip) = forwarded {
            req.headers_mut()
                .insert("x-forwarded-for", ip.parse().unwrap());
        }
        self.send(true, req).await
    }

    pub(super) fn tls(&self, h2: bool) -> TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.cert.clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![if h2 {
            b"h2".to_vec()
        } else {
            b"http/1.1".to_vec()
        }];
        TlsConnector::from(Arc::new(config))
    }

    /// Opens a connection and sends `req`; the response body is still streaming.
    pub(super) async fn send(&self, h2: bool, req: Request<Full<Bytes>>) -> Response<Incoming> {
        let tcp = TcpStream::connect(self.addr()).await.unwrap();
        let tls = self
            .tls(h2)
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let io = TokioIo::new(tls);
        if h2 {
            let (mut sender, conn) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), io)
                    .await
                    .unwrap();
            tokio::spawn(conn);
            sender.send_request(req).await.unwrap()
        } else {
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
            tokio::spawn(conn);
            sender.send_request(req).await.unwrap()
        }
    }

    pub(super) async fn exec(&self, h2: bool, req: Request<Full<Bytes>>) -> Reply {
        let response = self.send(h2, req).await;
        let (parts, body) = response.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
            version: parts.version,
        }
    }

    pub(super) fn request(
        method: &str,
        path: &str,
        token: Option<&str>,
        proof: Option<&str>,
        body: Vec<u8>,
    ) -> Request<Full<Bytes>> {
        let mut b = Request::builder()
            .method(method)
            .uri(format!("{PUBLIC}{path}"));
        if let Some(t) = token {
            b = b.header("authorization", format!("DPoP {t}"));
        }
        if let Some(p) = proof {
            b = b.header("dpop", p);
        }
        b.body(Full::new(Bytes::from(body))).unwrap()
    }

    /// A well-formed authenticated call.
    pub(super) async fn call(&self, who: &Client, h2: bool, op: &str, args: Value) -> Reply {
        self.call_id(who, h2, op, args, "net-1", &[]).await
    }

    pub(super) async fn call_id(
        &self,
        who: &Client,
        h2: bool,
        op: &str,
        args: Value,
        id: &str,
        headers: &[(&str, &str)],
    ) -> Reply {
        let token = who.token(self, 300);
        let path = format!("/v1/{op}");
        let p = proof(
            &who.key,
            "POST",
            &format!("{PUBLIC}{path}"),
            &token,
            now_s(),
            &unique(),
        );
        let body = json!({"id": id, "op": op, "args": args})
            .to_string()
            .into_bytes();
        let mut req = Fixture::request("POST", &path, Some(&token), Some(&p), body);
        for (k, v) in headers {
            req.headers_mut().insert(
                hyper::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        self.exec(h2, req).await
    }
}

thread_local! {
    /// An extra `[intake] import_roots` for the fixture this test starts.
    pub(super) static IMPORT_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn a_refusal_before_the_body_follows_the_header_and_after_it_the_lang_of_the_body() {
    let fx = Fixture::start("", "");
    let other = Client::new("project:other:read");
    runtime().block_on(async {
        let nobody = |language: Option<&'static str>| {
            let body = json!({"id": "r", "op": "log", "args": {"project": "demo"}, "lang": "es"});
            let body = body.to_string().into_bytes();
            let mut req = Fixture::request("POST", "/v1/log", Some("nonsense"), None, body);
            if let Some(language) = language {
                let value: hyper::header::HeaderValue = language.parse().unwrap();
                req.headers_mut().insert("accept-language", value);
            }
            req
        };
        for (language, said) in [
            (None, "not authenticated"),
            (Some("fr"), "not authenticated"),
            (Some("es"), "no autenticado"),
        ] {
            let r = fx.exec(true, nobody(language)).await.json();
            assert_eq!(r["error"]["message"], said, "{language:?}");
            assert_eq!(r["error"]["details"]["reason"], "unauthenticated");
        }
        // Once the body is read, its `lang` rules whatever the header says.
        let args = json!({"project": "demo"});
        let headers = [("accept-language", "en")];
        let r = fx
            .call_id(&other, true, "log", args, "net-es", &headers)
            .await
            .json();
        assert_eq!(r["error"]["details"]["reason"], "scope", "{r}");
        let said = r["error"]["message"].as_str().unwrap();
        assert!(said.starts_with("el token"), "{r}");
    });
}

#[test]
fn the_git_mirror_says_where_it_is_only_on_the_local_socket() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read");
    let args = json!({"project": "demo", "sync": true});
    let local = fx.local("git_mirror", args.clone());
    assert!(local["path"].is_string(), "{local}");

    runtime().block_on(async {
        let said = fx.call(&me, true, "git_mirror", args).await.json();
        assert_eq!(
            said["result"]["head_commit"], local["head_commit"],
            "{said}"
        );
        assert!(said["result"].get("path").is_none(), "{said}");
    });
}

#[test]
fn an_error_says_the_paths_of_the_server_only_on_the_local_socket() {
    let fx = Fixture::start("", "");
    let out = tempfile::Builder::new().prefix("x").tempdir().unwrap();
    let dest = out.path().join("taken");
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(dest.join("other"), "x").unwrap();
    let line = json!({"id": "e", "op": "export", "args": {"project": "demo", "dest": dest}});

    let local = fx.server.handle_line(line.to_string().as_bytes());
    let said = local["error"]["message"].as_str().unwrap();
    assert!(said.contains(&dest.display().to_string()), "{local}");
    assert!(local["error"].get("server_paths").is_none(), "{local}");

    let mut leaving = fx.server.handle_value(line)["error"].clone();
    fx.server.scrub(&mut leaving);
    let name = out.path().file_name().unwrap().to_str().unwrap();
    assert_eq!(
        leaving["message"],
        format!("<tmp>/{name}/taken no está vacío"),
        "{leaving}"
    );
    assert!(leaving.get("server_paths").is_none(), "{leaving}");
}

#[test]
fn content_that_names_paths_of_the_server_crosses_the_network_byte_for_byte() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read");
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "rutas", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    let named = format!(
        "{} {} {} /Users/ana/x /home/bo/y /tmp/z",
        fx.home.path().display(),
        fx.work_dir().display(),
        std::env::temp_dir().display(),
    );
    let file = format!("zanahoria {named}\n");
    let reason = format!("motivo {named}");
    let notes = format!("nota del land {named}");
    let note = format!("nota suelta {named}");
    std::fs::write(path.join("rutas.txt"), &file).unwrap();
    let tx = fx.local(
        "land",
        json!({"folder": folder, "motive": reason, "notes": notes, "agent": "agent-x"}),
    )["tx"]
        .as_u64()
        .unwrap();
    fx.local("note", json!({"project": "demo", "tx": tx, "text": note}));

    let cat = json!({"project": "demo", "tx": tx, "path": "rutas.txt", "inline": true});
    let show = json!({"project": "demo", "tx": tx, "diff": true});
    let log = json!({"project": "demo"});
    let search = json!({"project": "demo", "query": "zanahoria"});
    // The first search builds the index; both sides are asked once it is there.
    fx.local("search", search.clone());

    runtime().block_on(async {
        let said = fx.call(&me, true, "cat", cat.clone()).await.json();
        assert_eq!(said["result"]["content"], file.as_str(), "{said}");

        let said = fx.call(&me, true, "show", show).await.json();
        let text = said.to_string();
        for wanted in [file.trim_end(), &reason, &notes, &note] {
            assert!(text.contains(wanted), "{wanted}: {text}");
        }

        let said = fx.call(&me, true, "log", log).await.json();
        assert!(said.to_string().contains(&reason), "{said}");

        let local = fx.local("search", search.clone());
        let said = fx.call(&me, true, "search", search).await.json();
        assert_eq!(said["result"]["code"], local["code"], "{said}");
        assert_eq!(said["result"]["changes"], local["changes"], "{said}");
        assert!(said.to_string().contains(&named), "{said}");
    });
}

#[test]
fn n17_log_cat_diff_and_land_over_https() {
    let fx = Fixture::start("", "");
    let mut me = Client::new("all:read all:land");
    me.human = Some("ana");
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "red", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let path = PathBuf::from(started["path"].as_str().unwrap());
    std::fs::write(path.join("README.md"), "# Demo\nmás\n").unwrap();
    std::fs::write(path.join("src/new.rs"), "pub fn new() {}\n").unwrap();

    runtime().block_on(async {
        let log = fx.call(&me, true, "log", json!({"project": "demo"})).await;
        assert_eq!((log.status, log.version), (200, hyper::Version::HTTP_2));
        assert_eq!(log.json()["result"]["tip"], 1);

        let cat = fx
            .call(&me, true, "cat", json!({"project": "demo", "tx": 1, "path": "README.md", "inline": true}))
            .await;
        assert_eq!(cat.json()["result"]["content"], "# Demo\n");
        assert_eq!(cat.headers["cache-control"], "private, immutable");
        let etag = cat.headers["etag"].to_str().unwrap().to_string();
        let again = fx
            .call_id(&me, true, "cat", json!({"project": "demo", "tx": 1, "path": "README.md", "inline": true}), "net-2", &[("if-none-match", &etag)])
            .await;
        assert_eq!(again.status, 304);
        let moving = fx.call(&me, true, "log", json!({"project": "demo"})).await;
        assert_eq!(moving.headers["cache-control"], "no-store");

        let diff = fx.call(&me, true, "diff", json!({"folder": folder})).await.json();
        let files: Vec<&str> = diff["result"]["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert!(files.contains(&"src/new.rs") && files.contains(&"README.md"), "{files:?}");

        let landed = fx.call(&me, true, "land", json!({"folder": folder, "motive": "por la red", "agent": "someone-else", "human": "boss"})).await;
        assert_eq!(landed.status, 200, "{:?}", landed.json());
        assert_eq!(landed.json()["result"]["tx"], 2);

        let log = fx.call(&me, false, "log", json!({"project": "demo", "limit": 1})).await;
        assert_eq!(log.version, hyper::Version::HTTP_11);
        let record = &log.json()["result"]["records"][0];
        assert_eq!(record["motive"], "por la red");
        assert_eq!(record["agent"], "agent-x", "the identity is the token's, not the argument's");
        assert_eq!(record["human"], "ana");
    });

    // Each network call left an `access` event in the diary and a line in the record; no secret in either.
    let events = fx.local(
        "events",
        json!({"project": "demo", "after": 0, "limit": 1000}),
    );
    let access: Vec<&Value> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["type"] == "access")
        .collect();
    assert!(access.iter().any(|e| e["op"] == "land"
        && e["sub"] == "agent-x"
        && e["human"] == "ana"
        && e["result"] == "ok"));
    let record = fx.access_log();
    assert!(record.lines().count() >= 6, "{record}");
    assert!(!record.contains("eyJ"), "a token reached the access record");
    let diary = events.to_string();
    assert!(!diary.contains("eyJ"));
}

#[test]
fn p3_only_a_token_with_act_as_lands_in_the_name_of_an_author() {
    let fx = Fixture::start("", "");
    let mut lender = Client::new("all:land all:read");
    lender.act_as = Some("*");
    let mut one = Client::new("all:land all:read");
    one.act_as = Some("Ana <ana@e.com>");
    let plain = Client::new("all:land all:read");
    let mut results = Vec::new();
    for (client, author) in [
        (&plain, "Ana <ana@e.com>"),
        (&one, "Eva <eva@e.com>"),
        (&one, "Ana <ana@e.com>"),
        (&lender, "Eva <eva@e.com>"),
    ] {
        let started = fx.local(
            "start",
            json!({"project": "demo", "task": "t", "agent": "agent-x"}),
        );
        let folder = started["folder"].as_str().unwrap().to_string();
        let path = PathBuf::from(started["path"].as_str().unwrap());
        std::fs::write(path.join("README.md"), format!("# {author}\n")).unwrap();
        let reply = runtime().block_on(async {
            fx.call_id(
                client,
                true,
                "land",
                json!({"folder": folder, "motive": "m", "author": author, "caller": {"id": "root", "act_as": ["*"]}}),
                &format!("p3-{}", results.len()),
                &[],
            )
            .await
        });
        results.push((reply.status, reply.json()));
        // A refused land leaves its work in the folder.
        fx.local(
            "release",
            json!({"folder": folder, "agent": "agent-x", "discard": true}),
        );
    }
    // No claim, or a claim for another author: 403 with the next step, and nothing entered.
    assert_eq!(results[0].0, 403, "{:?}", results[0]);
    assert_eq!(results[0].1["error"]["code"], "Forbidden");
    assert_eq!(results[0].1["error"]["details"]["needed"], "act_as");
    assert_eq!(results[1].0, 403, "{:?}", results[1]);
    // The right author, and any author with `*`: the record has both apart.
    assert_eq!(results[2].0, 200, "{:?}", results[2]);
    assert_eq!(results[3].0, 200, "{:?}", results[3]);
    let log = fx.local("log", json!({"project": "demo", "limit": 2}));
    assert_eq!(log["records"][1]["human"], "Ana <ana@e.com>", "{log}");
    assert_eq!(log["records"][1]["merged_by"], "agent-x");
    assert_eq!(log["records"][0]["human"], "Eva <eva@e.com>");
    assert_eq!(log["records"][0]["merged_by"], "agent-x");
}

#[test]
fn p13_the_responsible_of_a_token_is_verified_and_replaces_the_declared_one() {
    let fx = Fixture::start("", "");
    let mut me = Client::new("all:land all:read");
    me.responsible = Some(("r-token", "org"));
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "t", "agent": "agent-x", "responsible": "r-falso"}),
    );
    assert_eq!(started["responsible"]["verified"], false);
    let folder = started["folder"].as_str().unwrap().to_string();
    std::fs::write(
        PathBuf::from(started["path"].as_str().unwrap()).join("README.md"),
        "x\n",
    )
    .unwrap();
    let reply = runtime().block_on(async {
        fx.call(
            &me,
            true,
            "land",
            json!({"folder": folder, "motive": "m", "responsible": "r-otro", "responsible_kind": "person"}),
        )
        .await
    });
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let shown = fx.local("show", json!({"project": "demo", "tx": 2}));
    assert_eq!(shown["responsible"]["id"], "r-token", "{shown}");
    assert_eq!(shown["responsible"]["kind"], "org");
    assert_eq!(shown["responsible"]["verified"], true);

    // A token with a malformed claim is not a token.
    let mut bad = Client::new("all:read");
    bad.responsible = Some(("no es un id", "person"));
    let reply =
        runtime().block_on(async { fx.call(&bad, true, "log", json!({"project": "demo"})).await });
    assert_eq!(reply.status, 401, "{:?}", reply.json());
}

#[test]
fn p13_where_any_identity_may_decide_the_decider_is_never_the_authors_responsible() {
    let fx = Fixture::start_with("", "", "approvers = \"any\"");
    // Make `src/` a protected zone, then change it.
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "zona", "agent": "setup"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    std::fs::write(
        PathBuf::from(started["path"].as_str().unwrap()).join("jig.toml"),
        "[commands]\ntest = \"true\"\n\n[approval]\ncommands = [\"check\", \"test\"]\n\n[[approval.zones]]\nname = \"src\"\npaths = [\"src/**\"]\n",
    )
    .unwrap();
    let landed = fx.local(
        "land",
        json!({"folder": folder, "agent": "setup", "motive": "zona"}),
    );
    assert_eq!(landed["landed"], true, "{landed}");
    fx.local("release", json!({"folder": folder, "agent": "setup"}));
    let mut author = Client::new("all:land all:read");
    author.responsible = Some(("r1", "person"));
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "cambia", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    std::fs::write(
        PathBuf::from(started["path"].as_str().unwrap()).join("src/a.rs"),
        "fn a2() {}\n",
    )
    .unwrap();
    let held = runtime().block_on(async {
        fx.call(
            &author,
            true,
            "land",
            json!({"folder": folder, "motive": "m"}),
        )
        .await
    });
    let id = held.json()["result"]["approval"]
        .as_str()
        .unwrap_or_else(|| panic!("{:?}", held.json()))
        .to_string();

    let mut same = Client::new("all:approve all:read");
    same.sub = "agent-y";
    same.responsible = Some(("r1", "person"));
    let reply = runtime().block_on(async {
        fx.call(
            &same,
            true,
            "approve",
            json!({"project": "demo", "id": id, "by": "x"}),
        )
        .await
    });
    let body = reply.json();
    assert_eq!(
        body["error"]["details"]["reason"], "same_responsible",
        "{body}"
    );

    let mut other = Client::new("all:approve all:read");
    other.sub = "agent-z";
    other.responsible = Some(("r2", "person"));
    let reply = runtime().block_on(async {
        fx.call(
            &other,
            true,
            "approve",
            json!({"project": "demo", "id": id, "by": "x"}),
        )
        .await
    });
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json()["result"]["state"], "landed");
}

#[test]
fn n17_the_answers_match_the_socket_for_every_read_operation() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read");
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "x", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap();
    let cases: Vec<(&str, Value)> = vec![
        ("projects", json!({})),
        ("log", json!({"project": "demo"})),
        (
            "log",
            json!({"project": "demo", "order": "asc", "count": true}),
        ),
        ("show", json!({"project": "demo", "tx": 1})),
        ("tree", json!({"project": "demo", "path": "src"})),
        (
            "cat",
            json!({"project": "demo", "tx": 1, "path": "src/a.rs", "inline": true}),
        ),
        ("diff", json!({"project": "demo", "tx": "@0..@1"})),
        ("why", json!({"project": "demo", "path": "src/a.rs"})),
        ("blame", json!({"project": "demo", "path": "src/a.rs"})),
        ("folders", json!({"project": "demo"})),
        ("status", json!({"folder": folder})),
        ("concerns", json!({"project": "demo"})),
        ("approvals", json!({"project": "demo"})),
        ("resolver_status", json!({"project": "demo"})),
        ("cat", json!({"project": "demo", "tx": 99, "path": "x"})),
        ("log", json!({"project": "nope"})),
    ];
    runtime().block_on(async {
        for (n, (op, args)) in cases.into_iter().enumerate() {
            let id = format!("eq-{n}");
            let net = fx
                .call_id(&me, n % 2 == 0, op, args.clone(), &id, &[])
                .await;
            let mut local = fx
                .server
                .handle_value(json!({"id": id, "op": op, "args": args}));
            // By the network the fields that say where something is on this disk do not leave.
            if let Some(result) = local.get_mut("result") {
                fx.server.scrub_result(op, result);
            }
            assert_eq!(net.json(), local, "{op} {args}");
            if local["ok"] == false {
                let code = local["error"]["code"].as_str().unwrap();
                assert_eq!(
                    net.status,
                    if code == "NotFound" { 404 } else { 500 },
                    "{op}"
                );
            }
        }
    });
}

#[test]
fn a7_a_scope_of_one_project_reaches_only_that_project() {
    let fx = Fixture::start("", "");
    for name in ["jig", "all"] {
        fx.local(
            "import",
            json!({"project": name, "dir": fx.src.path(), "template": true}),
        );
    }
    let log = |who: &Client, project: &str| {
        runtime().block_on(fx.call(who, false, "log", json!({"project": project})))
    };
    // The project called `jig` and the project called `all` are ordinary projects.
    let jig_only = Client::new("project:jig:read");
    assert_eq!(log(&jig_only, "jig").status, 200);
    for other in ["all", "demo"] {
        let r = log(&jig_only, other);
        assert_eq!(r.status, 403, "{other}");
        assert_eq!(
            r.json()["error"]["details"]["needed"],
            format!("project:{other}:read")
        );
    }
    let all_only = Client::new("project:all:read");
    assert_eq!(log(&all_only, "all").status, 200);
    for other in ["jig", "demo"] {
        assert_eq!(log(&all_only, other).status, 403, "{other}");
    }
    // `all:read` is the wildcard.
    let everything = Client::new("all:read");
    for p in ["jig", "all", "demo"] {
        assert_eq!(log(&everything, p).status, 200, "{p}");
    }
    // The listing of projects shows only what the scope reads.
    let listed = |who: &Client| {
        let r = runtime()
            .block_on(fx.call(who, false, "projects", json!({})))
            .json();
        let mut names: Vec<String> = r["result"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| p.as_str().map(String::from))
                    .collect()
            })
            .or_else(|| {
                r["result"]["projects"].as_array().map(|a| {
                    a.iter()
                        .filter_map(|p| p.as_str().map(String::from))
                        .collect()
                })
            })
            .unwrap_or_default();
        names.sort();
        names
    };
    assert_eq!(listed(&jig_only), ["jig"]);
    assert_eq!(listed(&all_only), ["all"]);
}

#[test]
fn n2_n3_n13_requests_that_must_be_refused() {
    let fx = Fixture::start("", "");
    let reader = Client::new("all:read");
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "x", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap().to_string();
    let body = |op: &str, args: Value| {
        json!({"id": "r", "op": op, "args": args})
            .to_string()
            .into_bytes()
    };
    runtime().block_on(async {
        // No credentials at all, and the minimal health that needs none.
        let r = fx
            .exec(
                true,
                Fixture::request(
                    "POST",
                    "/v1/log",
                    None,
                    None,
                    body("log", json!({"project": "demo"})),
                ),
            )
            .await;
        assert_eq!(r.status, 401);
        assert!(
            r.headers
                .get_all("www-authenticate")
                .iter()
                .any(|v| v.to_str().unwrap().starts_with("DPoP"))
        );
        assert_eq!(
            r.json()["error"],
            json!({"code": "Unauthenticated", "message": "not authenticated",
                   "details": {"reason": "unauthenticated"}})
        );
        let health = fx
            .exec(
                true,
                Fixture::request("GET", "/v1/health", None, None, vec![]),
            )
            .await;
        assert_eq!(health.status, 200);
        assert_eq!(health.json()["result"], json!({"status": "ok"}));

        // Each way a token can be wrong gets the same bare 401; the reason is in the server's record.
        let now = now_s();
        let thumb = reader.key.thumbprint();
        let mint = |mutate: &dyn Fn(&mut Value), signer: &Ed| {
            let mut c = claims(now, PUBLIC, "all:read", Some(&thumb));
            mutate(&mut c);
            jwt(signer, &header("Ed25519", "k1"), &c)
        };
        let outsider = Ed::new();
        let bad: Vec<(&str, String)> = vec![
            (
                "caducado",
                mint(
                    &|c| {
                        c["iat"] = json!(now - 900);
                        c["exp"] = json!(now - 600);
                    },
                    &fx.issuer,
                ),
            ),
            (
                "aud",
                mint(&|c| c["aud"] = json!("https://other.test"), &fx.issuer),
            ),
            ("firma", mint(&|_| {}, &outsider)),
            (
                "vive más",
                mint(&|c| c["exp"] = json!(now + 900), &fx.issuer),
            ),
        ];
        for (why, token) in &bad {
            let p = proof(
                &reader.key,
                "POST",
                &format!("{PUBLIC}/v1/log"),
                token,
                now,
                &unique(),
            );
            let r = fx
                .exec(
                    true,
                    Fixture::request(
                        "POST",
                        "/v1/log",
                        Some(token),
                        Some(&p),
                        body("log", json!({"project": "demo"})),
                    ),
                )
                .await;
            assert_eq!(r.status, 401, "{why}");
            assert_eq!(r.json()["error"]["message"], "not authenticated", "{why}");
        }
        // A valid token without its proof; with a proof of another key; with a proof used twice.
        let token = reader.token(&fx, 300);
        let url = format!("{PUBLIC}/v1/log");
        let r = fx
            .exec(
                true,
                Fixture::request(
                    "POST",
                    "/v1/log",
                    Some(&token),
                    None,
                    body("log", json!({"project": "demo"})),
                ),
            )
            .await;
        assert_eq!(r.status, 401);
        let thief = Ed::new();
        let p = proof(&thief, "POST", &url, &token, now, &unique());
        let r = fx
            .exec(
                true,
                Fixture::request(
                    "POST",
                    "/v1/log",
                    Some(&token),
                    Some(&p),
                    body("log", json!({"project": "demo"})),
                ),
            )
            .await;
        assert_eq!(r.status, 401);
        let p = proof(&reader.key, "POST", &url, &token, now, &unique());
        let first = fx
            .exec(
                true,
                Fixture::request(
                    "POST",
                    "/v1/log",
                    Some(&token),
                    Some(&p),
                    body("log", json!({"project": "demo"})),
                ),
            )
            .await;
        assert_eq!(first.status, 200);
        let replay = fx
            .exec(
                false,
                Fixture::request(
                    "POST",
                    "/v1/log",
                    Some(&token),
                    Some(&p),
                    body("log", json!({"project": "demo"})),
                ),
            )
            .await;
        assert_eq!(replay.status, 401, "a proof used twice");
        // The bound token as a plain bearer token, even with a valid proof beside it.
        let p = proof(&reader.key, "POST", &url, &token, now, &unique());
        let mut req = Fixture::request(
            "POST",
            "/v1/log",
            None,
            Some(&p),
            body("log", json!({"project": "demo"})),
        );
        req.headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
        assert_eq!(fx.exec(true, req).await.status, 401);

        // Scope: a read token cannot land, approve, or add a note; nothing changed.
        let tip = fx.local("log", json!({"project": "demo"}))["tip"].clone();
        for (op, args) in [
            ("land", json!({"folder": folder, "motive": "m"})),
            ("approve", json!({"project": "demo", "id": "A1"})),
            ("note", json!({"project": "demo", "tx": 1, "text": "x"})),
            ("export", json!({"project": "demo", "dest": "/tmp/jig-no"})),
        ] {
            let r = fx.call(&reader, true, op, args).await;
            assert_eq!(r.status, 403, "{op}: {:?}", r.json());
            assert_eq!(r.json()["error"]["code"], "Forbidden");
        }
        assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], tip);
        let narrow = Client::new("project:other:read");
        let r = fx.call(&narrow, true, "projects", json!({})).await;
        assert_eq!(r.json()["result"]["projects"], json!([]));
        let r = fx
            .call(&narrow, true, "log", json!({"project": "demo"}))
            .await;
        assert_eq!(r.status, 403);
        // Approving needs a person's token even with the scope; `dash` never goes over the network.
        let agent_approver = Client::new("all:approve");
        let r = fx
            .call(
                &agent_approver,
                true,
                "approve",
                json!({"project": "demo", "id": "A1"}),
            )
            .await;
        assert_eq!(r.json()["error"]["details"]["reason"], "human_required");
        let admin = Client::new("all:admin");
        let r = fx.call(&admin, true, "dash", json!({})).await;
        assert_eq!(r.json()["error"]["details"]["reason"], "local_only");
        let ping = fx.call(&reader, true, "ping", json!({})).await.json();
        assert!(ping["result"].get("home").is_none() && ping["result"].get("pid").is_none());

        // Malformed requests.
        let r = fx
            .call_id(&reader, true, "log", json!({"project": "demo"}), "m", &[])
            .await;
        assert_eq!(r.status, 200);
        let token = reader.token(&fx, 300);
        let mismatch = |op: &str, route: &str| {
            let path = format!("/v1/{route}");
            let p = proof(
                &reader.key,
                "POST",
                &format!("{PUBLIC}{path}"),
                &token,
                now,
                &unique(),
            );
            Fixture::request(
                "POST",
                &path,
                Some(&token),
                Some(&p),
                body(op, json!({"project": "demo"})),
            )
        };
        assert_eq!(fx.exec(true, mismatch("show", "log")).await.status, 400);
        assert_eq!(
            fx.exec(true, mismatch("frobnicate", "frobnicate"))
                .await
                .status,
            400
        );
        let p = proof(&reader.key, "POST", &url, &token, now, &unique());
        let junk = Fixture::request(
            "POST",
            "/v1/log",
            Some(&token),
            Some(&p),
            b"{not json".to_vec(),
        );
        assert_eq!(fx.exec(true, junk).await.status, 400);
        let r = fx
            .exec(true, Fixture::request("PUT", "/v1/log", None, None, vec![]))
            .await;
        assert_eq!(r.status, 405);
        let r = fx
            .exec(true, Fixture::request("GET", "/nada", None, None, vec![]))
            .await;
        assert_eq!(r.status, 404);
        // The limit of the socket: 4 MiB.
        let p = proof(&reader.key, "POST", &url, &token, now, &unique());
        let huge = Fixture::request(
            "POST",
            "/v1/log",
            Some(&token),
            Some(&p),
            vec![b' '; 4 * 1024 * 1024 + 1],
        );
        assert_eq!(fx.exec(true, huge).await.status, 413);
    });
    let record = fx.access_log();
    assert!(record.contains("\"result\":\"Unauthenticated\""));
    for reason in [
        "firma inválida",
        "aud no es este servidor",
        "token caducado",
        "repetida",
        "falta la cabecera DPoP",
        "otra clave",
    ] {
        assert!(record.contains(reason), "falta {reason} en el registro");
    }
    assert!(!record.contains("eyJ"));
    let activity = std::fs::read_to_string(fx.home.path().join("activity.log")).unwrap_or_default();
    assert!(!activity.contains("eyJ"));
}

#[test]
fn n19_the_event_stream_resumes_without_losing_or_repeating() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read");
    let frames = |text: &str| -> Vec<(u64, String)> {
        let mut out = Vec::new();
        let mut id = None;
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("id: ") {
                id = v.split('.').next().and_then(|seq| seq.parse().ok());
            } else if let Some(t) = line.strip_prefix("event: ")
                && let Some(id) = id.take()
            {
                out.push((id, t.to_string()));
            }
        }
        out
    };
    // The whole `id` of a `seq`, which is what a client sends back.
    let whole = |text: &str, seq: u64| -> String {
        let prefix = format!("{seq}.");
        text.lines()
            .filter_map(|line| line.strip_prefix("id: "))
            .find(|id| id.starts_with(&prefix))
            .unwrap()
            .to_string()
    };
    runtime().block_on(async {
        let open = |last: Option<String>, ttl: u64| {
            let token = me.token(&fx, ttl);
            let path = "/v1/events";
            let p = proof(
                &me.key,
                "GET",
                &format!("{PUBLIC}{path}"),
                &token,
                now_s(),
                &unique(),
            );
            let mut req = Fixture::request(
                "GET",
                "/v1/events?project=demo&types=folder_started",
                Some(&token),
                Some(&p),
                vec![],
            );
            if let Some(last) = last {
                req.headers_mut()
                    .insert("last-event-id", last.parse().unwrap());
            }
            req
        };
        async fn read_until(body: &mut Incoming, seen: &mut String, done: impl Fn(&str) -> bool) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !done(seen) {
                let next = tokio::time::timeout_at(deadline, body.frame())
                    .await
                    .expect("stream stalled");
                match next {
                    Some(Ok(frame)) => {
                        if let Ok(data) = frame.into_data() {
                            seen.push_str(&String::from_utf8_lossy(&data));
                        }
                    }
                    _ => return,
                }
            }
        }
        // Live: after the first keepalive the stream is positioned at the head.
        let response = fx.send(true, open(None, 300)).await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        let mut body = response.into_body();
        let mut seen = String::new();
        read_until(&mut body, &mut seen, |s| s.contains(": keepalive")).await;
        let local = |n: u32| {
            fx.local(
                "start",
                json!({"project": "demo", "task": format!("t{n}"), "agent": format!("a{n}")}),
            )
        };
        local(1);
        local(2);
        read_until(&mut body, &mut seen, |s| {
            s.matches("event: folder_started").count() >= 2
        })
        .await;
        let first = frames(&seen);
        assert_eq!(first.len(), 2, "{seen}");
        assert!(first[0].0 < first[1].0);
        drop(body);
        // While disconnected two more happen; reconnecting with Last-Event-ID brings exactly those.
        local(3);
        local(4);
        let response = fx
            .send(false, open(Some(whole(&seen, first[1].0)), 300))
            .await;
        assert_eq!(response.status(), 200);
        let mut body = response.into_body();
        let mut again = String::new();
        read_until(&mut body, &mut again, |s| {
            s.matches("event: folder_started").count() >= 2
        })
        .await;
        let second = frames(&again);
        assert_eq!(second.len(), 2, "{again}");
        assert!(second[0].0 > first[1].0 && second[0].0 < second[1].0);
        // Nothing else follows: the next thing is a keepalive, not a repeat.
        read_until(&mut body, &mut again, |s| s.contains(": keepalive")).await;
        assert_eq!(frames(&again).len(), 2);
        drop(body);
        // The stream ends with `reauth` when the token expires, and a new token continues from the cursor.
        let response = fx
            .send(true, open(Some(whole(&again, second[1].0)), 2))
            .await;
        let mut body = response.into_body();
        let mut last = String::new();
        read_until(&mut body, &mut last, |s| s.contains("event: reauth")).await;
        assert!(last.contains("event: reauth"), "{last}");
        local(5);
        let response = fx
            .send(true, open(Some(whole(&again, second[1].0)), 300))
            .await;
        let mut body = response.into_body();
        let mut resumed = String::new();
        read_until(&mut body, &mut resumed, |s| {
            s.matches("event: folder_started").count() >= 1
        })
        .await;
        assert!(frames(&resumed).iter().all(|(id, _)| *id > second[1].0));

        // Refused streams: no credentials, no scope, no project.
        let r = fx
            .exec(
                true,
                Fixture::request("GET", "/v1/events?project=demo", None, None, vec![]),
            )
            .await;
        assert_eq!(r.status, 401);
        let other = Client::new("project:other:read");
        let token = other.token(&fx, 300);
        let p = proof(
            &other.key,
            "GET",
            &format!("{PUBLIC}/v1/events"),
            &token,
            now_s(),
            &unique(),
        );
        let r = fx
            .exec(
                true,
                Fixture::request(
                    "GET",
                    "/v1/events?project=demo",
                    Some(&token),
                    Some(&p),
                    vec![],
                ),
            )
            .await;
        assert_eq!(r.status, 403);
        let token = me.token(&fx, 300);
        let p = proof(
            &me.key,
            "GET",
            &format!("{PUBLIC}/v1/events"),
            &token,
            now_s(),
            &unique(),
        );
        let r = fx
            .exec(
                true,
                Fixture::request("GET", "/v1/events", Some(&token), Some(&p), vec![]),
            )
            .await;
        assert_eq!(r.status, 400);
    });
}

#[test]
fn n20_the_public_url_governs_and_the_plain_listener_is_for_proxies() {
    let fx = Fixture::start("listen_http = \"127.0.0.1:0\"", "dpop = \"optional\"");
    let addr = fx.net.listen_http.unwrap();
    let now = now_s();
    let bearer = |aud: &str| {
        let c = claims(now, aud, "all:read", None);
        jwt(&fx.issuer, &header("Ed25519", "k1"), &c)
    };
    let raw = |token: &str, host: &str| {
        let body = json!({"id": "p", "op": "log", "args": {"project": "demo"}}).to_string();
        let request = format!(
            "POST /v1/log HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        runtime().block_on(async {
            let mut tcp = TcpStream::connect(addr).await.unwrap();
            tcp.write_all(request.as_bytes()).await.unwrap();
            let mut out = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut out)).await;
            String::from_utf8_lossy(&out).into_owned()
        })
    };
    // Behind a proxy that rewrote Host: the token for the public URL passes, one for another URL does not.
    let ok = raw(&bearer(PUBLIC), "10.0.0.7:8080");
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("\"tip\":1"));
    let wrong = raw(&bearer("https://other.test"), "jigd.test");
    assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");
    // A header block far past the limit is refused or cut; the server keeps answering.
    let giant = raw(&"a".repeat(64 * 1024), "x");
    assert!(!giant.starts_with("HTTP/1.1 200"));
    assert!(raw(&bearer(PUBLIC), "x").starts_with("HTTP/1.1 200"));
}

#[test]
fn n10_junk_and_idle_connections_do_not_hurt() {
    let fx = Fixture::start("idle_timeout_s = 1", "");
    let me = Client::new("all:read");
    runtime().block_on(async {
        // Bytes that are not TLS; a client that connects and says nothing; a truncated hello.
        for junk in [
            &b"GET / HTTP/1.1\r\n\r\n"[..],
            &[0x16, 0x03, 0x01, 0xff, 0xff, 1, 2, 3][..],
            &[0u8; 64][..],
        ] {
            let mut tcp = TcpStream::connect(fx.addr()).await.unwrap();
            let _ = tcp.write_all(junk).await;
            let mut out = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), tcp.read_to_end(&mut out)).await;
        }
        let r = fx.call(&me, true, "log", json!({"project": "demo"})).await;
        assert_eq!(r.status, 200);
        // An idle TLS connection is closed by the server within a few seconds.
        let tcp = TcpStream::connect(fx.addr()).await.unwrap();
        let mut tls = fx
            .tls(true)
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let mut out = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(6), tls.read_to_end(&mut out)).await;
        assert!(closed.is_ok(), "the idle connection stayed open");
    });
}

#[test]
fn n18_curl_speaks_http2_to_the_listener() {
    use std::process::Command;
    let version = Command::new("curl").arg("-V").output();
    let Ok(version) = version else { return };
    if !String::from_utf8_lossy(&version.stdout).contains("HTTP2") {
        return;
    }
    // An issuer that allows plain bearer tokens: curl cannot sign proofs.
    let fx = Fixture::start("", "dpop = \"optional\"");
    let c = claims(now_s(), PUBLIC, "all:read", None);
    let token = jwt(&fx.issuer, &header("Ed25519", "k1"), &c);
    let cert = fx._config.path().join("cert.pem");
    let url = format!("https://localhost:{}/v1/log", fx.addr().port());
    let curl = |extra: &[&str]| {
        let out = Command::new("curl")
            .args(["-s", "--http2", "--cacert"])
            .arg(&cert)
            .args([
                "-w",
                "\n%{http_version} %{http_code}",
                "-d",
                r#"{"id":"c","op":"log","args":{"project":"demo"}}"#,
            ])
            .args(extra)
            .arg(&url)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let ok = curl(&["-H", &format!("Authorization: Bearer {token}")]);
    assert!(ok.ends_with("\n2 200"), "{ok}");
    assert!(ok.contains("\"tip\":1"));
    let no = curl(&[]);
    assert!(no.ends_with("\n2 401"), "{no}");
}

/// `land` with a base and `graft` without a folder, on a server that runs nothing (`host_only`), with
/// network tokens of the classes they ask for.
const HOSTED: &str = "[server]\nhost_only = true";

#[test]
fn hosted_a_land_with_a_base_joins_or_says_what_clashed() {
    let fx = Fixture::start(HOSTED, "");
    let me = Client::new("project:demo:land");
    let file = |path: &str, text: &str| json!([{"path": path, "content": text}]);
    let land = |files: Value, base: &str, dry: bool| json!({"project": "demo", "motive": "web", "files": files, "base": base, "dry_run": dry});
    runtime().block_on(async {
        let first = fx
            .call_id(
                &me,
                true,
                "land",
                land(file("README.md", "# Uno\n"), "@1", false),
                "a",
                &[],
            )
            .await;
        assert_eq!(first.json()["result"]["tx"], 2, "{:?}", first.json());
        // The same request again does not enter twice.
        let again = fx
            .call_id(
                &me,
                true,
                "land",
                land(file("README.md", "# Uno\n"), "@1", false),
                "a",
                &[],
            )
            .await;
        assert_eq!(again.json()["result"]["tx"], 2);
        // Edited from @1: another file joins; the same line clashes and nothing enters.
        let other = fx
            .call_id(
                &me,
                true,
                "land",
                land(file("src/a.rs", "fn a2() {}\n"), "@1", false),
                "b",
                &[],
            )
            .await;
        assert_eq!(other.json()["result"]["tx"], 3, "{:?}", other.json());
        let preview = fx
            .call_id(
                &me,
                true,
                "land",
                land(file("README.md", "# Dos\n"), "@1", true),
                "c",
                &[],
            )
            .await
            .json();
        assert_eq!(preview["result"]["clean"], false, "{preview}");
        assert_eq!(preview["result"]["tip"], 3);
        let clash = fx
            .call_id(
                &me,
                true,
                "land",
                land(file("README.md", "# Dos\n"), "@1", false),
                "c",
                &[],
            )
            .await
            .json();
        assert_eq!(clash["error"]["code"], "Conflict", "{clash}");
        assert_eq!(clash["error"]["details"]["reason"], "merge", "{clash}");
        assert_eq!(
            clash["error"]["details"]["conflicts"][0]["path"],
            "README.md"
        );
        assert_eq!(clash["error"]["details"]["conflicts"][0]["txs"], json!([2]));
        let empty = fx
            .call_id(&me, true, "land", land(json!([]), "@3", true), "d", &[])
            .await
            .json();
        assert_eq!(empty["result"]["clean"], true, "{empty}");
        let ping = fx
            .call(&Client::new("all:read"), true, "ping", json!({}))
            .await
            .json();
        assert_eq!(
            ping["result"]["capabilities"],
            json!(crate::server::CAPABILITIES),
            "{ping}"
        );
    });
    assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], 3);
}

#[test]
fn a_network_request_with_folder_root_gets_no_server_path() {
    let fx = Fixture::start("", "");
    let started = fx.local(
        "start",
        json!({"project": "demo", "task": "red", "agent": "agent-x"}),
    );
    let folder = started["folder"].as_str().unwrap();
    let path = started["path"].as_str().unwrap();
    runtime().block_on(async {
        let me = Client::new("all:read");
        for key in ["folder", "from_folder"] {
            let mut args = json!({"project": "demo", "folder_root": "/elsewhere"});
            args[key] = json!(folder);
            let reply = fx.call(&me, true, "log", args).await.json().to_string();
            assert!(!reply.contains(path), "{reply}");
            assert!(!reply.contains("dice ser la carpeta"), "{reply}");
        }
    });
}

#[test]
fn hosted_a_graft_without_a_folder_enters_holds_and_says_nothing_to_enter() {
    let fx = Fixture::start(HOSTED, "");
    let lander = Client::new("project:demo:land project:demo:read");
    let me = Client::new("project:demo:trunk project:demo:read");
    fx.local(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "from": "principal@1", "purpose": "probar el injerto"}),
    );
    let graft = |source: &str, dry: bool| json!({"project": "demo", "source": source, "motive": "traer", "dry_run": dry});
    runtime().block_on(async {
        let edit = json!({"project": "demo", "trunk": "v1", "motive": "en v1", "files": [{"path": "src/a.rs", "content": "fn a2() {}\n"}]});
        let reply = fx.call_id(&lander, true, "land", edit, "l1", &[]).await.json();
        assert_eq!(reply["ok"], true, "{reply}");
        let preview = fx
            .call(&me, true, "graft", graft("v1@2", true))
            .await
            .json();
        assert_eq!(preview["result"]["clean"], true, "{preview}");
        assert_eq!(preview["result"]["zones"], json!([]));
        let entered = fx
            .call_id(&me, true, "graft", graft("v1@2", false), "g1", &[])
            .await
            .json();
        assert_eq!(entered["result"]["tx"], 2, "{entered}");
        let again = fx
            .call_id(&me, true, "graft", graft("v1@2", false), "g2", &[])
            .await
            .json();
        assert_eq!(
            again["error"]["details"]["reason"], "already_grafted",
            "{again}"
        );
        assert_eq!(again["error"]["details"]["tx"], 2);
        let mut twice = graft("v1@2", false);
        twice["again"] = json!(true);
        let nothing = fx
            .call_id(&me, true, "graft", twice, "g3", &[])
            .await
            .json();
        assert_eq!(nothing["result"]["nothing_to_land"], true, "{nothing}");
        assert_eq!(nothing["result"]["landed"], false);
    });
    let record = fx.local("show", json!({"project": "demo", "tx": 2}));
    assert_eq!(record["agent"], "agent-x", "the identity is the token's");
    // A zone of the destination holds the graft of the path it names.
    let zoned = "[[approval.zones]]\nname = \"base\"\npaths = [\"src/b.rs\"]\n";
    let landed = fx.local(
        "land",
        json!({"project": "demo", "motive": "zona", "agent": "dueno", "files": [{"path": "jig.toml", "content": zoned}]}),
    );
    assert!(
        landed["tx"].is_u64() || landed["pending"] == true,
        "{landed}"
    );
    runtime().block_on(async {
        let reply = fx
            .call_id(&lander, true, "land", json!({"project": "demo", "trunk": "v1", "motive": "b", "files": [{"path": "src/b.rs", "content": "fn b2() {}\n"}]}), "l3", &[])
            .await
            .json();
        assert_eq!(reply["ok"], true, "{reply}");
        let tx = reply["result"]["tx"].as_u64();
        let source = format!("v1@{}", tx.unwrap_or(3));
        let held = fx
            .call_id(&me, true, "graft", graft(&source, false), "g4", &[])
            .await
            .json();
        assert_eq!(held["result"]["pending"], true, "{held}");
        assert_eq!(held["result"]["landed"], false);
    });
}

#[test]
fn hosted_a_trunk_scope_writes_only_its_trunk() {
    let fx = Fixture::start(HOSTED, "");
    let one = Client::new(
        "project:demo:land:v1 project:demo:trunk project:demo:read project:demo:future:x:y",
    );
    let all = Client::new("project:demo:land project:demo:read");
    let unknown = Client::new("project:demo:land:v1:x project:demo:read");
    fx.local(
        "trunk_create",
        json!({"project": "demo", "name": "v1", "from": "principal@1", "purpose": "alcance"}),
    );
    let land = |trunk: &str, path: &str| json!({"project": "demo", "trunk": trunk, "motive": "m", "files": [{"path": path, "content": "x\n"}]});
    let graft = |trunk: &str, source: &str| json!({"project": "demo", "trunk": trunk, "source": source, "motive": "traer"});
    let refused = |reply: &serde_json::Value, trunk: &str| {
        assert_eq!(reply["error"]["code"], "Forbidden", "{reply}");
        let details = &reply["error"]["details"];
        assert_eq!(details["reason"], "trunk_scope", "{reply}");
        assert_eq!(details["trunk"], trunk, "{reply}");
        assert_eq!(details["needed"], format!("project:demo:land:{trunk}"));
    };
    runtime().block_on(async {
        // Who hands out the scope asks first: an older server would grant nothing by it.
        let ping = fx.call(&one, true, "ping", json!({})).await.json();
        let capabilities = ping["result"]["capabilities"].as_array();
        assert!(
            capabilities.is_some_and(|c| c.contains(&json!("land_trunk_scope"))),
            "{ping}"
        );
        let reply = fx
            .call_id(&one, true, "land", land("v1", "src/a.rs"), "a", &[])
            .await
            .json();
        assert_eq!(reply["ok"], true, "{reply}");
        let reply = fx
            .call_id(&one, true, "land", land("principal", "src/b.rs"), "b", &[])
            .await
            .json();
        refused(&reply, "principal");
        for (trunk, path, id) in [("principal", "src/c.rs", "c"), ("v1", "src/d.rs", "d")] {
            let reply = fx
                .call_id(&all, true, "land", land(trunk, path), id, &[])
                .await
                .json();
            assert_eq!(reply["ok"], true, "{reply}");
        }
        // A graft is checked on where it goes, not on where it comes from.
        let reply = fx
            .call_id(&one, true, "graft", graft("principal", "v1@2"), "e", &[])
            .await
            .json();
        refused(&reply, "principal");
        let reply = fx
            .call_id(&one, true, "graft", graft("v1", "principal@2"), "f", &[])
            .await
            .json();
        assert_eq!(reply["ok"], true, "{reply}");
        // A scope nobody knows stays in the token and grants nothing.
        let reply = fx
            .call_id(&unknown, true, "land", land("v1", "src/e.rs"), "g", &[])
            .await
            .json();
        assert_eq!(reply["error"]["details"]["reason"], "scope", "{reply}");
    });
}

#[test]
fn hosted_a_paths_claim_lands_only_the_paths_it_names() {
    let fx = Fixture::start(HOSTED, "");
    let scope = "project:demo:land project:demo:read";
    let mut limited = Client::new(scope);
    limited.paths = Some(json!(["src/**", "!src/secret/**"]));
    limited.human = Some("ana");
    let mut none = Client::new(scope);
    none.paths = Some(json!([]));
    let mut broken = Client::new(scope);
    broken.paths = Some(json!("src/**"));
    let mut unreadable = Client::new(scope);
    unreadable.paths = Some(json!(["src/[a]"]));
    let all = Client::new(scope);
    let land = |paths: &[&str]| {
        let files: Vec<_> = paths
            .iter()
            .map(|p| json!({"path": p, "content": "x\n"}))
            .collect();
        json!({"project": "demo", "motive": "m", "files": files})
    };
    let refused = |reply: &serde_json::Value, path: &str| {
        assert_eq!(reply["error"]["code"], "Forbidden", "{reply}");
        assert_eq!(reply["error"]["details"]["reason"], "path_scope", "{reply}");
        assert_eq!(reply["error"]["details"]["paths"], json!([path]), "{reply}");
    };
    runtime().block_on(async {
        let ping = fx.call(&limited, true, "ping", json!({})).await.json();
        let capabilities = ping["result"]["capabilities"].as_array();
        assert!(
            capabilities.is_some_and(|c| c.contains(&json!("token_paths"))),
            "{ping}"
        );
        let reply = fx
            .call_id(&limited, true, "land", land(&["src/a.rs"]), "a", &[])
            .await
            .json();
        assert_eq!(reply["ok"], true, "{reply}");
        for (outside, id) in [("docs/x.md", "b"), ("src/secret/key.rs", "c")] {
            let reply = fx
                .call_id(
                    &limited,
                    true,
                    "land",
                    land(&["src/b.rs", outside]),
                    id,
                    &[],
                )
                .await
                .json();
            refused(&reply, outside);
        }
        let reply = fx
            .call_id(&none, true, "land", land(&["src/c.rs"]), "d", &[])
            .await
            .json();
        refused(&reply, "src/c.rs");
        let reply = fx
            .call_id(&broken, true, "land", land(&["src/c.rs"]), "e", &[])
            .await;
        assert_eq!(reply.status, 401, "{}", reply.json());
        let reply = fx
            .call_id(&unreadable, true, "land", land(&["src/c.rs"]), "h", &[])
            .await;
        assert_eq!(reply.status, 401, "{}", reply.json());
        let reply = fx
            .call_id(&all, true, "land", land(&["docs/x.md"]), "f", &[])
            .await
            .json();
        assert_eq!(reply["ok"], true, "{reply}");
        // Undoing a change writes its paths too.
        let tx = reply["result"]["tx"].clone();
        let undo = json!({"project": "demo", "tx": tx, "motive": "no"});
        let reply = fx
            .call_id(&limited, true, "revert", undo, "g", &[])
            .await
            .json();
        refused(&reply, "docs/x.md");
        let log = fx
            .call(&all, true, "log", json!({"project": "demo"}))
            .await
            .json();
        assert_eq!(log["result"]["tip"], tx, "{log}");
    });
}

/// Sends `op` with a token that lives `ttl` seconds, under the request id `id`.
async fn call_living(
    fx: &Fixture,
    who: &Client,
    ttl: u64,
    op: &str,
    args: Value,
    id: &str,
) -> Reply {
    let token = who.token(fx, ttl);
    let path = format!("/v1/{op}");
    let proof = proof(
        &who.key,
        "POST",
        &format!("{PUBLIC}{path}"),
        &token,
        now_s(),
        &unique(),
    );
    let body = json!({"id": id, "op": op, "args": args}).to_string();
    let request = Fixture::request("POST", &path, Some(&token), Some(&proof), body.into_bytes());
    fx.exec(true, request).await
}

#[test]
fn hosted_a_token_that_expires_before_the_append_enters_nothing_and_the_retry_enters_once() {
    let fx = Fixture::start(HOSTED, "leeway_s = 0");
    let me = Client::new("project:demo:land project:demo:read");
    let land = json!({"project": "demo", "motive": "lento", "files": [{"path": "lento.txt", "content": "x\n"}]});
    runtime().block_on(async {
        // Held after the headers and the body were accepted, until the token is over.
        let hold = crate::net::hold::Hold::of(&fx.server);
        let (reply, ()) = tokio::join!(
            call_living(&fx, &me, 2, "land", land.clone(), "lento"),
            async {
                tokio::task::spawn_blocking(move || {
                    hold.arrived(1);
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    hold.release();
                })
                .await
                .unwrap();
            }
        );
        let reply = reply.json();
        assert_eq!(reply["error"]["code"], "Unauthenticated", "{reply}");
        assert_eq!(reply["error"]["details"]["reason"], "token_expired");
        // The same id with a new token: it enters, and asking once more adds nothing.
        for _ in 0..2 {
            let again = call_living(&fx, &me, 300, "land", land.clone(), "lento")
                .await
                .json();
            assert_eq!(again["result"]["tx"], 2, "{again}");
        }
    });
    assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], 2);
}

#[test]
fn hosted_a_token_accepted_within_the_leeway_is_not_refused_later_for_it() {
    let fx = Fixture::start(HOSTED, "leeway_s = 60");
    let me = Client::new("project:demo:land project:demo:read");
    // Its `exp` passed 10 s ago.
    let token = me.token_at(&fx, now_s() - 100, 90);
    let land = json!({"project": "demo", "motive": "holgura", "files": [{"path": "h.txt", "content": "x\n"}]});
    let body = json!({"id": "holgura", "op": "land", "args": land}).to_string();
    let proof = proof(
        &me.key,
        "POST",
        &format!("{PUBLIC}/v1/land"),
        &token,
        now_s(),
        &unique(),
    );
    let request = Fixture::request(
        "POST",
        "/v1/land",
        Some(&token),
        Some(&proof),
        body.into_bytes(),
    );
    let reply = runtime().block_on(fx.exec(true, request)).json();
    assert_eq!(reply["result"]["tx"], 2, "{reply}");
}

#[test]
fn hosted_a_wait_for_events_ends_when_the_token_does() {
    let fx = Fixture::start(HOSTED, "leeway_s = 0");
    let me = Client::new("project:demo:read");
    runtime().block_on(async {
        let start = call_living(&fx, &me, 300, "events", json!({"project": "demo"}), "a")
            .await
            .json();
        let after = start["result"]["cursor"].clone();
        let asked = std::time::Instant::now();
        let wait = json!({"project": "demo", "after": after, "wait_ms": 30_000});
        let reply = call_living(&fx, &me, 2, "events", wait, "b").await.json();
        assert!(asked.elapsed().as_secs() < 10, "{reply}");
        assert_eq!(reply["result"]["reauth"], "token_expired", "{reply}");
        assert_eq!(reply["result"]["events"], json!([]));
        assert_eq!(reply["result"]["cursor"], after);
    });
}

#[test]
fn hosted_a_land_token_uploads_content_and_lands_it() {
    let fx = Fixture::start(HOSTED, "");
    let me = Client::new("project:demo:land");
    let hash = jig_types::Hash::of(b"hola").to_hex();
    runtime().block_on(async {
        let put = json!({"project": "demo", "hash": hash, "offset": 0, "data": "aG9sYQ==", "last": true});
        let stored = fx.call_id(&me, true, "blob_put", put, "p", &[]).await.json();
        assert_eq!(stored["result"]["stored"], true, "{stored}");
        let land = json!({"project": "demo", "motive": "web", "base": "@1", "files": [{"path": "h.txt", "blob": hash}]});
        let landed = fx.call_id(&me, true, "land", land, "l", &[]).await.json();
        assert_eq!(landed["result"]["tx"], 2, "{landed}");
    });
}

#[test]
fn hosted_a_revert_undoes_a_change_once_clashes_like_a_land_and_can_be_held() {
    let fx = Fixture::start(HOSTED, "");
    let mut me = Client::new("project:demo:land project:demo:read");
    me.human = Some("Ana");
    let land = |path: &str, text: &str| json!({"project": "demo", "motive": "web", "files": [{"path": path, "content": text}]});
    let revert = |tx: u64, dry: bool| json!({"project": "demo", "tx": tx, "motive": "sobra", "dry_run": dry});
    runtime().block_on(async {
        for (id, path, text) in [
            ("a", "README.md", "# Dos\n"),
            ("b", "src/a.rs", "fn a2() {}\n"),
        ] {
            let reply = fx
                .call_id(&me, true, "land", land(path, text), id, &[])
                .await
                .json();
            assert_eq!(reply["ok"], true, "{reply}");
        }
        let preview = fx.call(&me, true, "revert", revert(2, true)).await.json();
        assert_eq!(preview["result"]["clean"], true, "{preview}");
        assert_eq!(preview["result"]["tip"], 3);
        assert_eq!(preview["result"]["conflicts"], json!([]));
        for _ in 0..2 {
            let done = fx
                .call_id(&me, true, "revert", revert(2, false), "r", &[])
                .await
                .json();
            assert_eq!(done["result"]["tx"], 4, "{done}");
            assert_eq!(done["result"]["reverts"], 2);
        }
        // Already undone: nothing to enter.
        let nothing = fx
            .call_id(&me, true, "revert", revert(2, false), "r2", &[])
            .await
            .json();
        assert_eq!(nothing["result"]["nothing_to_land"], true, "{nothing}");
        // The same line changed afterwards: the revert of @3 clashes and nothing enters.
        let later = fx
            .call_id(
                &me,
                true,
                "land",
                land("src/a.rs", "fn a3() {}\n"),
                "c",
                &[],
            )
            .await
            .json();
        assert_eq!(later["result"]["tx"], 5, "{later}");
        let clash = fx
            .call_id(&me, true, "revert", revert(3, false), "r3", &[])
            .await
            .json();
        assert_eq!(clash["error"]["code"], "Conflict", "{clash}");
        assert_eq!(clash["error"]["details"]["reason"], "merge", "{clash}");
        assert_eq!(
            clash["error"]["details"]["conflicts"][0]["path"],
            "src/a.rs"
        );
        assert_eq!(clash["error"]["details"]["conflicts"][0]["txs"], json!([5]));
        let first = fx
            .call_id(&me, true, "revert", revert(1, false), "r4", &[])
            .await
            .json();
        assert_eq!(first["ok"], false, "{first}");
    });
    assert_eq!(fx.local("log", json!({"project": "demo"}))["tip"], 5);
    let record = fx.local("show", json!({"project": "demo", "tx": 4}));
    assert_eq!(record["agent"], "agent-x", "the identity is the token's");
    assert!(record.to_string().contains("reverts"), "{record}");
    // A held revert enters as a revert once a person approves it.
    let zoned = "[[approval.zones]]\nname = \"base\"\npaths = [\"src/a.rs\"]\n";
    fx.local(
        "land",
        json!({"project": "demo", "motive": "zona", "agent": "dueno", "files": [{"path": "jig.toml", "content": zoned}]}),
    );
    let held = runtime().block_on(async {
        fx.call_id(&me, true, "revert", revert(5, false), "r5", &[])
            .await
            .json()
    });
    assert_eq!(held["result"]["pending"], true, "{held}");
    let approved = fx.local(
        "approve",
        json!({"project": "demo", "id": held["result"]["approval"], "by": "ana"}),
    );
    let record = fx.local("show", json!({"project": "demo", "tx": approved["tx"]}));
    assert!(record.to_string().contains("reverts"), "{record}");
}

/// A web client's contract with `revert`: the request it sends and the fields it reads keep their names,
/// types and meanings; anything new only goes alongside them.
#[test]
fn hosted_revert_keeps_the_contract_of_a_web_client() {
    let fx = Fixture::start(HOSTED, "");
    let mut me = Client::new("project:demo:land project:demo:read");
    me.human = Some("Ana");
    let request = |tx: u64| {
        json!({"project": "demo", "tx": tx, "motive": "sobra", "task": "deshacer desde la web",
            "notes": "pedido desde la web"})
    };
    let preview = |tx: u64| {
        let mut args = request(tx);
        args["dry_run"] = json!(true);
        args
    };
    let land = |path: &str, text: &str| json!({"project": "demo", "motive": "web", "files": [{"path": path, "content": text}]});
    fx.local("land", land("src/b.rs", "fn b2() {}\n"));
    runtime().block_on(async {
        let seen = fx.call(&me, true, "revert", preview(2)).await.json();
        assert_eq!(seen["result"]["landed"], false, "{seen}");
        assert_eq!(seen["result"]["zones"], json!([]), "{seen}");
        let done = fx
            .call_id(&me, true, "revert", request(2), "w1", &[])
            .await
            .json();
        assert_eq!(done["result"]["landed"], true, "{done}");
        assert_eq!(done["result"]["tx"], 3, "{done}");
        let again = fx
            .call_id(&me, true, "revert", request(2), "w2", &[])
            .await
            .json();
        assert_eq!(again["result"]["landed"], false, "{again}");
        assert_eq!(again["result"]["nothing_to_land"], true, "{again}");
    });
    fx.local("land", land("src/a.rs", "fn a2() {}\n"));
    let zoned = "[[approval.zones]]\nname = \"base\"\npaths = [\"src/a.rs\"]\n";
    fx.local("land", land("jig.toml", zoned));
    runtime().block_on(async {
        let seen = fx.call(&me, true, "revert", preview(4)).await.json();
        assert_eq!(seen["result"]["zones"], json!(["base"]), "{seen}");
        let held = fx
            .call_id(&me, true, "revert", request(4), "w3", &[])
            .await
            .json();
        assert_eq!(held["result"]["landed"], false, "{held}");
        assert_eq!(held["result"]["pending"], true, "{held}");
        assert!(held["result"]["approval"].is_string(), "{held}");
    });
}

// What leaves by jigd's network path is, byte for byte, what a server outside this crate gets with the
// public API (`handle_value`, `scrub`, `scrub_result`) from the same request. It runs in a process of
// its own: a value counts as a secret only if the environment names it one.

const PARITY_SECRET: &str = "seam-secret-7f3a9c2e5b";

/// What `raw`, an answer of `handle_value` to `op`, becomes for a server of its own.
fn outside(server: &Server, op: &str, mut raw: Value) -> Value {
    if let Some(error) = raw.get_mut("error") {
        server.scrub(error);
    }
    if let Some(result) = raw.get_mut("result") {
        server.scrub_result(op, result);
    }
    raw
}

fn same_bytes(network: &Value, public: &Value, key: &str) -> String {
    let (a, b) = (network[key].to_string(), public[key].to_string());
    assert_ne!(a, "null", "{network} / {public}");
    assert_eq!(a, b);
    a
}

#[test]
fn what_jigd_answers_is_what_the_public_api_gives() {
    if std::env::var_os("JIG_SEAM_TOKEN").is_none() {
        let me = concat!(
            module_path!(),
            "::what_jigd_answers_is_what_the_public_api_gives"
        );
        let me = me.split_once("::").unwrap().1;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", me, "--nocapture"])
            .env("JIG_SEAM_TOKEN", PARITY_SECRET)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && said.contains("1 passed"),
            "{said}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let entry = format!(
        "[[net.limits.identity]]\nissuer = \"{}\"\nclient_id = \"client-1\"\nsub = \"agent-x\"\n\
         requests = 8\nstreams = 8\n",
        super::ISS
    );
    let fx = Fixture::start(&entry, "leeway_s = 0");
    let admin = Client::new("all:admin");
    runtime().block_on(async {
        // A warning that carries a secret: `health` quotes the `client_id` that did not match.
        let mut stranger = Client::new("all:admin");
        stranger.client_id = Some(PARITY_SECRET);
        let network = fx.call(&stranger, true, "health", json!({})).await.json();
        let public = outside(&fx.server, "health", fx.local_raw("health", json!({})));
        let said = same_bytes(&network["result"], &public["result"], "problems");
        assert!(
            said.contains("[redacted]") && !said.contains(PARITY_SECRET),
            "{said}"
        );

        // A project that is not there.
        let args = json!({"project": "no-existe"});
        let network = fx
            .call(&admin, true, "project_info", args.clone())
            .await
            .json();
        let public = outside(
            &fx.server,
            "project_info",
            fx.local_raw("project_info", args),
        );
        same_bytes(&network, &public, "error");

        // An error that names a file of the server.
        let file = jig_store::revoked_file(fx.home.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, [0xff, 0xfe]).unwrap();
        let args = json!({"id": "nadie"});
        let network = fx
            .call(&admin, true, "runner_revoke", args.clone())
            .await
            .json();
        let public = outside(
            &fx.server,
            "runner_revoke",
            fx.local_raw("runner_revoke", args),
        );
        let said = same_bytes(&network, &public, "error");
        let home = fx.home.path().to_str().unwrap();
        assert!(said.contains("<home>") && !said.contains(home), "{said}");
        std::fs::remove_file(&file).unwrap();

        // A write whose token is over by the time it is applied.
        let land = json!({"project": "demo", "motive": "lento",
                          "files": [{"path": "lento.txt", "content": "x\n"}]});
        let hold = crate::net::hold::Hold::of(&fx.server);
        let (reply, ()) = tokio::join!(
            call_living(&fx, &admin, 2, "land", land.clone(), "lento"),
            async {
                tokio::task::spawn_blocking(move || {
                    hold.arrived(1);
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    hold.release();
                })
                .await
                .unwrap();
            }
        );
        let raw = crate::with_token(|| Some("token_expired"), || fx.local_raw("land", land));
        same_bytes(&reply.json(), &outside(&fx.server, "land", raw), "error");
    });
}

/// No string of `said` names a folder of this server.
fn assert_no_server_path(fx: &Fixture, said: &Value) {
    let text = said.to_string();
    let home = fx.local("ping", json!({}))["home"]
        .as_str()
        .unwrap()
        .to_string();
    for root in [home, fx.work_dir().display().to_string()] {
        assert!(!text.contains(&root), "{root}: {text}");
    }
}

#[test]
fn an_access_does_not_move_the_mark_of_a_diary() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read all:land");
    let mark = || {
        let view = fx.local("projects", json!({"diaries": true}));
        view["diaries"]["demo"]["principal"]["seq"].clone()
    };
    let head = || fx.local("events", json!({"project": "demo"}))["head"].clone();
    let (marked, reached) = (mark(), head());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let reply = runtime.block_on(fx.call(&me, false, "log", json!({"project": "demo"})));
    assert_eq!(reply.status, 200);
    assert_ne!(head(), reached, "the access is in the diary");
    assert_eq!(mark(), marked);
}

#[test]
fn what_leaves_by_the_network_says_no_path_of_the_server() {
    let fx = Fixture::start("", "");
    let me = Client::new("all:read all:admin");
    fx.local(
        "start",
        json!({"project": "demo", "task": "rutas", "agent": "agent-x"}),
    );
    let asked = [
        ("cat", json!({"project": "demo", "path": "README.md"})),
        (
            "cat",
            json!({"project": "demo", "path": "README.md", "inline": true}),
        ),
        ("folders", json!({"project": "demo"})),
        ("status", json!({"project": "demo"})),
        ("events", json!({"project": "demo", "after": 0})),
        ("health", json!({})),
    ];
    // The local socket still says where the content is.
    assert!(fx.local(asked[0].0, asked[0].1.clone())["blob"].is_string());
    runtime().block_on(async {
        for (op, args) in asked {
            let said = fx.call(&me, true, op, args.clone()).await.json();
            assert_no_server_path(&fx, &said);
            if op == "cat" {
                assert_eq!(said["ok"], true, "{said}");
                assert!(said["result"].get("blob").is_none(), "{said}");
            }
        }
    });
}

/// The folders of a server on the network are of many people: none is compared with another.
#[test]
fn a_server_on_the_network_compares_no_drafts() {
    let fx = Fixture::start("", "");
    let folders = [
        ("one", "fn a() {}\nfn shared() {}\n"),
        ("two", "fn shared() {}\nfn a() {}\n"),
    ]
    .map(|(task, text)| {
        let r = fx.local(
            "start",
            json!({"project": "demo", "task": task, "agent": task}),
        );
        let path = PathBuf::from(r["path"].as_str().unwrap());
        std::fs::write(path.join("src/a.rs"), text).unwrap();
        r["folder"].clone()
    });
    fx.local("status", json!({"folder": folders[1]}));
    let told = fx.local("status", json!({"folder": folders[0]}))["notices"].to_string();
    assert!(!told.contains("shared ("), "{told}");
}
