//! Two machines (two `JIG_HOME`) against a server of the cloud kind: `host_only`, HTTPS, tokens, no
//! working folders of its own. Clones, crossed lands, a clash, a connection cut in the middle of a `land`
//! (before and after the server took it), a token that loses access, and ten clones at once while
//! somebody lands. Real `jig` and `jigd` processes; the server runs inside the test.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_runner::client::{Client, Endpoint, Key};
use jig_server::{Server, load_net_config};
use serde_json::{Value, json};
use tempfile::TempDir;

#[cfg(target_os = "macos")]
mod volume;

const ISS: &str = "https://issuer.test";
/// A request bigger than this is a `land` of the big file: the one the proxy cuts.
const BIG: u64 = 100_000;

fn temp(prefix: &str) -> TempDir {
    // Short paths: the socket of a server's clones lives a few directories below the home.
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

fn jigd_path() -> PathBuf {
    static BUILD: Once = Once::new();
    let jig = PathBuf::from(env!("CARGO_BIN_EXE_jig"));
    let dir = jig.parent().unwrap().to_path_buf();
    let jigd = dir.join("jigd");
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jigd", "--bin", "jigd"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if dir.ends_with("release") {
            cmd.arg("--release");
        }
        assert!(cmd.status().unwrap().success(), "could not build jigd");
    });
    jigd
}

const OPEN: u64 = 0;
/// Close before the server has the whole request.
const CUT_EARLY: u64 = 1;
/// Let the server take it and lose the answer.
const CUT_LATE: u64 = 2;
/// Let `until` more connections through and drop the rest.
const LIMIT: u64 = 3;

/// What [`Proxy::once_up`] runs.
type Then = Box<dyn FnOnce() + Send>;

struct Proxy {
    mode: AtomicU64,
    /// With `CUT_LATE`, the `@N` the server must reach before the answer is thrown away.
    until: AtomicU64,
    /// The connections that are open, to be cut by [`Proxy::cut`].
    open: Mutex<Vec<TcpStream>>,
    /// Bytes that went up, and what to do once they pass a mark: see [`Proxy::once_up`].
    up: AtomicU64,
    mark: Mutex<Option<(u64, Then)>>,
}

impl Proxy {
    /// Runs `then` once, after `more` bytes from now have gone up and before the next go on.
    fn once_up(&self, more: u64, then: impl FnOnce() + Send + 'static) {
        let at = self.up.load(Ordering::SeqCst) + more;
        *self.mark.lock().unwrap() = Some((at, Box::new(then)));
    }

    /// Counts what goes up.
    fn goes_up(&self, bytes: u64) {
        let total = self.up.fetch_add(bytes, Ordering::SeqCst) + bytes;
        let mut mark = self.mark.lock().unwrap();
        if mark.as_ref().is_some_and(|(at, _)| total >= *at) {
            (mark.take().unwrap().1)();
        }
    }

    /// Closes every connection there is now, whatever it waits for.
    fn cut(&self) {
        for client in self.open.lock().unwrap().drain(..) {
            let _ = client.shutdown(Shutdown::Both);
        }
    }
}

/// Forwards `front` to `back`, cutting big requests as `proxy` says.
fn forward(front: TcpListener, back: String, proxy: Arc<Proxy>, server: Arc<Server>) {
    std::thread::spawn(move || {
        for client in front.incoming() {
            let Ok(client) = client else { return };
            if proxy.mode.load(Ordering::SeqCst) == LIMIT
                && proxy
                    .until
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_err()
            {
                continue;
            }
            // A `jigd` that was killed answers nothing until it is back.
            let Ok(upstream) = TcpStream::connect(&back) else {
                continue;
            };
            (proxy.open.lock().unwrap()).push(client.try_clone().unwrap());
            let sent = Arc::new(AtomicU64::new(0));
            let (mut from, to) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
            let (count, mode) = (Arc::clone(&sent), Arc::clone(&proxy));
            let mut pass = late(
                to.try_clone().unwrap(),
                UP_BYTES_PER_S.load(Ordering::SeqCst),
            );
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    let total = count.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
                    if mode.mode.load(Ordering::SeqCst) == CUT_EARLY && total > BIG {
                        break;
                    }
                    mode.goes_up(n as u64);
                    if !pass(&buf[..n]) {
                        // The server closed: what it answered is still on its way back, and the
                        // other thread closes both once it has passed it.
                        return;
                    }
                }
                let _ = from.shutdown(Shutdown::Both);
                if DELAY_MS.load(Ordering::SeqCst) == 0 {
                    let _ = to.shutdown(Shutdown::Both);
                }
            });
            let (mut from, to) = (upstream, client);
            let mut pass = late(to.try_clone().unwrap(), 0);
            let (mode, server) = (Arc::clone(&proxy), Arc::clone(&server));
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n @ 1..) = from.read(&mut buf) {
                    if mode.mode.load(Ordering::SeqCst) == CUT_LATE
                        && sent.load(Ordering::SeqCst) > BIG
                    {
                        let started = Instant::now();
                        while tip(&server) < mode.until.load(Ordering::SeqCst)
                            && started.elapsed() < Duration::from_secs(30)
                        {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        break;
                    }
                    if !pass(&buf[..n]) {
                        break;
                    }
                }
                let _ = from.shutdown(Shutdown::Both);
                if DELAY_MS.load(Ordering::SeqCst) == 0 {
                    let _ = to.shutdown(Shutdown::Both);
                }
            });
        }
    });
}

/// One way of the proxy's delay, for the measurement; 0 everywhere else.
static DELAY_MS: AtomicU64 = AtomicU64::new(0);
/// The most that goes up a second through the delayed proxy; 0, no limit.
static UP_BYTES_PER_S: AtomicU64 = AtomicU64::new(0);

/// A writer to `to` that delays what it is given, without holding who gives it.
fn late(to: TcpStream, rate: u64) -> impl FnMut(&[u8]) -> bool + Send {
    let delay = Duration::from_millis(DELAY_MS.load(Ordering::SeqCst));
    let mut direct = to.try_clone().unwrap();
    let queue = (!delay.is_zero()).then(|| {
        let (queue, waiting) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
        let mut to = to;
        std::thread::spawn(move || {
            while let Ok((due, bytes)) = waiting.recv() {
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                if to.write_all(&bytes).is_err() {
                    break;
                }
                if rate > 0 {
                    std::thread::sleep(Duration::from_secs_f64(bytes.len() as f64 / rate as f64));
                }
            }
            let _ = to.shutdown(Shutdown::Both);
        });
        queue
    });
    move |bytes: &[u8]| match &queue {
        None => direct.write_all(bytes).is_ok(),
        Some(queue) => queue.send((Instant::now() + delay, bytes.to_vec())).is_ok(),
    }
}

const ZIP_NEVER: u64 = 0;
const ZIP_ZSTD: u64 = 1;
/// A few KB that unpack to 64 MiB.
const ZIP_BOMB: u64 = 2;
/// A compression nobody asked for.
const ZIP_OTHER: u64 = 3;
/// From the third `trunk_blobs` on, the connection closes without an answer.
const ZIP_CUT: u64 = 4;
/// The third `trunk_blobs` answers with a content that is not the one asked for.
const ZIP_LIE: u64 = 5;

/// What the front of a cloud made with [`ZIP`] does to the answers of `trunk_blobs`.
#[derive(Default)]
struct Zip {
    mode: AtomicU64,
    /// Each request: its path and its `accept-encoding`.
    asked: Mutex<Vec<(String, Option<String>)>>,
    packed: AtomicU64,
    /// The round trip to simulate: one for each answer, two more for each new connection (TCP and
    /// TLS). 0, none.
    rtt_ms: AtomicU64,
    connections: AtomicU64,
    /// The `trunk_blobs` seen since the mode was last set.
    pages: AtomicU64,
}

thread_local! {
    static ZIP: std::cell::RefCell<Option<Arc<Zip>>> = const { std::cell::RefCell::new(None) };
}

/// The head of an HTTP message, in lines, and what came after it.
fn head_of(from: &mut impl Read) -> Option<(Vec<String>, Vec<u8>)> {
    let mut all = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if let Some(at) = all.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8(all[..at].to_vec()).ok()?;
            let lines = head.split("\r\n").map(str::to_string).collect();
            return Some((lines, all.split_off(at + 4)));
        }
        let Ok(n @ 1..) = from.read(&mut buf) else {
            return None;
        };
        all.extend_from_slice(&buf[..n]);
    }
}

fn header_of<'a>(lines: &'a [String], name: &str) -> Option<&'a str> {
    lines.iter().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// A front that opens the TLS, as a proxy does, to compress what `trunk_blobs` answers.
fn zipping(
    front: TcpListener,
    back: String,
    certified: &rcgen::CertifiedKey<rcgen::KeyPair>,
    zip: Arc<Zip>,
) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der())
                .into(),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(certified.cert.der().clone()).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let (server, client) = (Arc::new(server), Arc::new(client));
    std::thread::spawn(move || {
        for stream in front.incoming() {
            let Ok(stream) = stream else { return };
            let session = rustls::ServerConnection::new(Arc::clone(&server)).unwrap();
            let (back, client, zip) = (back.clone(), Arc::clone(&client), Arc::clone(&zip));
            std::thread::spawn(move || {
                zipped(
                    rustls::StreamOwned::new(session, stream),
                    &back,
                    &client,
                    &zip,
                );
            });
        }
    });
}

/// The requests of one connection of [`zipping`].
fn zipped(
    mut near: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
    back: &str,
    client: &Arc<rustls::ClientConfig>,
    zip: &Zip,
) {
    zip.connections.fetch_add(1, Ordering::SeqCst);
    let rtt = || Duration::from_millis(zip.rtt_ms.load(Ordering::SeqCst));
    std::thread::sleep(2 * rtt());
    while let Some((lines, mut body)) = head_of(&mut near) {
        let length = |lines: &[String]| {
            header_of(lines, "content-length").and_then(|v| v.parse::<usize>().ok())
        };
        let mut rest = vec![0; length(&lines).unwrap_or(0).saturating_sub(body.len())];
        if near.read_exact(&mut rest).is_err() {
            return;
        }
        body.extend(rest);
        let path = lines[0].split(' ').nth(1).unwrap_or_default().to_string();
        let accept = header_of(&lines, "accept-encoding").map(str::to_string);
        zip.asked
            .lock()
            .unwrap()
            .push((path.clone(), accept.clone()));
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let session = rustls::ClientConnection::new(Arc::clone(client), name).unwrap();
        let Ok(stream) = TcpStream::connect(back) else {
            return;
        };
        let mut far = rustls::StreamOwned::new(session, stream);
        let request = format!("{}\r\n\r\n", lines.join("\r\n"));
        if far.write_all(request.as_bytes()).is_err() || far.write_all(&body).is_err() {
            return;
        }
        let Some((mut lines, mut body)) = head_of(&mut far) else {
            return;
        };
        let Some(size) = length(&lines) else {
            // A stream of events: passed on as it comes, until it ends.
            let head = format!("{}\r\n\r\n", lines.join("\r\n"));
            if near.write_all(head.as_bytes()).is_ok() && near.write_all(&body).is_ok() {
                let _ = std::io::copy(&mut far, &mut near);
            }
            return;
        };
        let mut rest = vec![0; size.saturating_sub(body.len())];
        if far.read_exact(&mut rest).is_err() {
            return;
        }
        body.extend(rest);
        let mode = zip.mode.load(Ordering::SeqCst);
        let page = match path == "/v1/trunk_blobs" {
            true => zip.pages.fetch_add(1, Ordering::SeqCst) + 1,
            false => 0,
        };
        if mode == ZIP_CUT && page >= 3 {
            return;
        }
        if mode == ZIP_LIE && page == 3 {
            let mut reply: Value = serde_json::from_slice(&body).unwrap();
            reply["result"]["blobs"][0]["data"] = json!("b3RyYSBjb3Nh");
            body = serde_json::to_vec(&reply).unwrap();
            lines.retain(|l| !l.to_ascii_lowercase().starts_with("content-length:"));
            lines.push(format!("content-length: {}", body.len()));
        }
        std::thread::sleep(rtt());
        if path == "/v1/trunk_blobs"
            && accept.as_deref() == Some("zstd")
            && [ZIP_ZSTD, ZIP_BOMB, ZIP_OTHER].contains(&mode)
        {
            let coding = if mode == ZIP_OTHER { "br" } else { "zstd" };
            if mode == ZIP_BOMB {
                body = vec![0; 64 * 1024 * 1024];
            }
            if mode != ZIP_OTHER {
                body = zstd::stream::encode_all(body.as_slice(), 1).unwrap();
            }
            lines.retain(|l| !l.to_ascii_lowercase().starts_with("content-length:"));
            lines.push(format!("content-encoding: {coding}"));
            lines.push(format!("content-length: {}", body.len()));
            zip.packed.fetch_add(1, Ordering::SeqCst);
        }
        let head = format!("{}\r\n\r\n", lines.join("\r\n"));
        if near.write_all(head.as_bytes()).is_err()
            || near.write_all(&body).is_err()
            || near.flush().is_err()
        {
            return;
        }
    }
}

/// Every file of a work folder, without jig's own.
fn files_of(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == ".jig") {
            continue;
        }
        if path.is_dir() {
            files_of(root, &path, out);
        } else {
            out.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                std::fs::read(&path).unwrap(),
            );
        }
    }
}

#[test]
fn a_clone_is_the_same_compressed_or_not_and_refuses_what_it_cannot_take() {
    let zip = Arc::new(Zip::default());
    ZIP.with(|z| *z.borrow_mut() = Some(Arc::clone(&zip)));
    let cloud = cloud();
    ZIP.with(|z| *z.borrow_mut() = None);
    // Over a page of content, and enough files to be a copy's batch.
    let mut files: Vec<Value> = (0..40)
        .map(|n| json!({"path": format!("chico/{n}.txt"), "content": format!("archivo {n}\n")}))
        .collect();
    let big: String = (0..200_000).map(|n| format!("linea {n}\n")).collect();
    assert!(big.len() > 2 * 1024 * 1024);
    files.push(json!({"path": "grande.txt", "content": big}));
    land_in_store(&cloud, Value::Array(files));

    let copy = |name: &str, mode: u64| {
        zip.mode.store(mode, Ordering::SeqCst);
        let machine = Machine::new(&cloud, name);
        machine.clone_demo(&cloud);
        let folder = machine.start(&cloud, "a");
        let mut out = std::collections::BTreeMap::new();
        files_of(&folder, &folder, &mut out);
        out
    };
    let plain = copy("ana", ZIP_NEVER);
    assert_eq!(zip.packed.load(Ordering::SeqCst), 0);
    let packed = copy("beto", ZIP_ZSTD);
    assert!(zip.packed.load(Ordering::SeqCst) >= 2);
    assert_eq!(plain[Path::new("grande.txt")], big.as_bytes());
    assert!(plain.len() > 40);
    assert!(plain == packed, "the two copies differ");
    for (path, accept) in zip.asked.lock().unwrap().iter() {
        let wanted = (path == "/v1/trunk_blobs").then_some("zstd");
        assert_eq!(accept.as_deref(), wanted, "{path}");
    }

    let target = format!("{}/demo", cloud.url);
    for (name, mode, said) in [
        ("carla", ZIP_BOMB, "más de lo que se admite"),
        ("dani", ZIP_OTHER, "no se le pidió (br)"),
    ] {
        zip.mode.store(mode, Ordering::SeqCst);
        let machine = Machine::new(&cloud, name);
        let out = machine.jig(&cloud, machine.scratch.path(), &["clone", &target]);
        assert!(!out.ok, "{}", out.text);
        assert!(out.text.contains(said), "{}", out.text);
    }
}

/// Text of `size` bytes that compresses about as source code does.
fn prose(seed: u64, size: usize) -> String {
    const WORDS: [&str; 16] = [
        "let", "value", "return", "match", "server", "page", "blob", "path", "error", "=", "{",
        "}", "();", "    ", "\n", "self.",
    ];
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut text = String::with_capacity(size + 16);
    while text.len() < size {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        text.push_str(WORDS[(state % 16) as usize]);
        if state.is_multiple_of(5) {
            text.push_str(&format!(" {:x} ", (state >> 32) as u16));
        }
    }
    text.truncate(size);
    text
}

/// Lands `count` files named by `file`, in changes a `land` takes (3 MiB of content).
fn land_many(cloud: &Cloud, count: usize, file: impl Fn(usize) -> (String, String)) {
    let (mut files, mut size) = (Vec::new(), 0);
    for n in 0..count {
        let (path, content) = file(n);
        if files.len() == 500 || size + content.len() > 3 << 20 {
            land_in_store(cloud, Value::Array(std::mem::take(&mut files)));
            size = 0;
        }
        size += content.len();
        files.push(json!({"path": path, "content": content}));
    }
    land_in_store(cloud, Value::Array(files));
}

#[test]
fn a_clone_that_fails_between_pages_leaves_nothing_that_looks_cloned() {
    let zip = Arc::new(Zip::default());
    ZIP.with(|z| *z.borrow_mut() = Some(Arc::clone(&zip)));
    let cloud = cloud();
    ZIP.with(|z| *z.borrow_mut() = None);
    // Some twenty pages, and two contents bigger than one.
    let file = |n: usize| {
        let size = if n < 2 { 5 << 19 } else { 100 << 10 };
        (format!("d{}/{n}.txt", n % 7), prose(n as u64, size))
    };
    land_many(&cloud, 300, file);
    let ana = Machine::new(&cloud, "ana");
    let target = format!("{}/demo", cloud.url);
    for (mode, said) in [
        (ZIP_CUT, "sin respuesta de"),
        (ZIP_LIE, "distinto del pedido"),
    ] {
        zip.pages.store(0, Ordering::SeqCst);
        zip.mode.store(mode, Ordering::SeqCst);
        let out = ana.jig(&cloud, ana.scratch.path(), &["clone", &target]);
        assert!(!out.ok, "{}", out.text);
        assert!(out.text.contains(said), "{}", out.text);
        assert!(!ana.replica_dir(&cloud).join("projects/demo").exists());
    }
    zip.mode.store(ZIP_ZSTD, Ordering::SeqCst);
    ana.clone_demo(&cloud);
    // A first copy writes what arrives into packs, and the folder is written out of them.
    let packs = ana.replica_dir(&cloud).join("projects/demo/blobs/packs");
    let indexed = std::fs::read_dir(&packs)
        .unwrap()
        .flatten()
        .any(|e| e.path().extension().is_some_and(|x| x == "idx"));
    assert!(indexed, "no pack in {}", packs.display());
    let folder = ana.start(&cloud, "a");
    for n in 0..300 {
        let (path, content) = file(n);
        assert!(read(&folder, &path) == content, "{path}");
    }
}

/// The most memory, in KiB, of the `jigd` that serves `home`.
fn peak_rss(home: &Path, done: &std::sync::atomic::AtomicBool) -> u64 {
    let home = home.to_string_lossy().into_owned();
    let mut peak = 0;
    while !done.load(Ordering::SeqCst) {
        let ps = Command::new("ps")
            .args(["-axo", "rss=,command="])
            .output()
            .unwrap();
        for line in String::from_utf8_lossy(&ps.stdout).lines() {
            if line.contains("jigd") && line.contains(&home) {
                let rss = line.split_whitespace().next().and_then(|v| v.parse().ok());
                peak = peak.max(rss.unwrap_or(0));
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    peak
}

/// `cargo test --release -p jig --test remote -- --ignored --nocapture measure_a_clone`, with
/// `JIG_OLD_DIR` = where the `jig` and `jigd` to compare with are; `JIG_BENCH_RTT_MS` changes the
/// 80 ms of round trip and `JIG_BENCH_TOML` adds sections to the server's `jigd.toml`.
#[test]
#[ignore = "measurement"]
fn measure_a_clone_with_latency() {
    let zip = Arc::new(Zip::default());
    ZIP.with(|z| *z.borrow_mut() = Some(Arc::clone(&zip)));
    let extra = std::env::var("JIG_BENCH_TOML").unwrap_or_default();
    let cloud = cloud_configured(true, &extra);
    ZIP.with(|z| *z.borrow_mut() = None);
    // 5,000 files, 83 MB: most of them small, some of 200 KB and two of 2.5 MB.
    let file = |n: usize| {
        let size = match n {
            0 | 1 => 5 << 19,
            _ if n.is_multiple_of(50) => 200 << 10,
            _ => 2_000 + (n * 7919) % 20_000,
        };
        (
            format!("d{}/e{}/{n}.rs", n % 20, n % 7),
            prose(n as u64, size),
        )
    };
    land_many(&cloud, 5_000, file);
    zip.mode.store(ZIP_ZSTD, Ordering::SeqCst);
    let rtt = std::env::var("JIG_BENCH_RTT_MS").map_or(80, |ms| ms.parse().unwrap());
    // Built now: the first `jig` of this process would otherwise build it on the clock.
    jigd_path();
    let old = std::env::var_os("JIG_OLD_DIR").map(PathBuf::from);
    let arms: Vec<_> = old
        .map(|dir| ("before", Some(dir)))
        .into_iter()
        .chain([("after", None)])
        .collect();
    let mut times = vec![Vec::new(); arms.len()];
    let mut kept = Vec::new();
    for pass in 0..3 {
        for (at, (arm, dir)) in arms.iter().enumerate() {
            OLD.with(|o| o.borrow_mut().clone_from(dir));
            let machine = Machine::new(&cloud, &format!("{arm}{pass}"));
            zip.rtt_ms.store(rtt, Ordering::SeqCst);
            zip.asked.lock().unwrap().clear();
            zip.connections.store(0, Ordering::SeqCst);
            let done = std::sync::atomic::AtomicBool::new(false);
            let (took, rss) = std::thread::scope(|scope| {
                let watch = scope.spawn(|| peak_rss(machine.home.path(), &done));
                let started = Instant::now();
                machine.clone_demo(&cloud);
                let took = started.elapsed();
                done.store(true, Ordering::SeqCst);
                (took, watch.join().unwrap())
            });
            let asked = zip.asked.lock().unwrap().clone();
            let of = |end: &str| asked.iter().filter(|(p, _)| p.ends_with(end)).count();
            eprintln!(
                "MEASURE {arm} pass {pass}: {:.2} s; {} requests ({} trunk_blobs, {} trunk_tree), {} connections; jigd peak {} MiB",
                took.as_secs_f64(),
                asked.len(),
                of("trunk_blobs"),
                of("trunk_tree"),
                zip.connections.load(Ordering::SeqCst),
                rss / 1024,
            );
            times[at].push(took);
            zip.rtt_ms.store(0, Ordering::SeqCst);
            if pass == 0 {
                kept.push((*arm, dir.clone(), machine));
            }
            OLD.with(|o| *o.borrow_mut() = None);
        }
    }
    // After the clocks: writing the folders out slows down whatever runs next.
    for (arm, dir, machine) in kept {
        OLD.with(|o| *o.borrow_mut() = dir);
        let folder = machine.start(&cloud, "a");
        for n in 0..5_000 {
            let (path, content) = file(n);
            assert!(read(&folder, &path) == content, "{arm} {path}");
        }
        OLD.with(|o| *o.borrow_mut() = None);
    }
    for ((arm, _), mut times) in arms.iter().zip(times) {
        times.sort();
        eprintln!("MEASURE {arm} median {:.2} s", times[1].as_secs_f64());
    }
}

fn tip(server: &Server) -> u64 {
    let reply = server.handle_value(json!({"id": "tip", "op": "log", "args": {"project": "demo"}}));
    reply["result"]["tip"].as_u64().unwrap_or(0)
}

struct Cloud {
    server: Arc<Server>,
    proxy: Arc<Proxy>,
    url: String,
    issuer: Key,
    cfg: TempDir,
    _home: TempDir,
    _work: TempDir,
}

fn cloud() -> Cloud {
    cloud_with(true)
}

fn cloud_with(host_only: bool) -> Cloud {
    cloud_configured(host_only, "")
}

/// Like [`cloud_with`], with more sections in `jigd.toml`.
fn cloud_configured(host_only: bool, extra: &str) -> Cloud {
    cloud_holding(host_only, extra, None)
}

/// A [`cloud`] whose files came with exactly this mode, whatever the umask here.
fn cloud_of_mode(mode: u32) -> Cloud {
    cloud_holding(true, "", Some(mode))
}

fn cloud_holding(host_only: bool, extra: &str, mode: Option<u32>) -> Cloud {
    let (home, work, cfg) = (temp("h"), temp("w"), temp("c"));
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(cfg.path().join("cert.pem"), certified.cert.pem()).unwrap();
    std::fs::write(
        cfg.path().join("key.pem"),
        certified.signing_key.serialize_pem(),
    )
    .unwrap();
    let issuer = Key::load_or_create(&cfg.path().join("issuer.key")).unwrap();
    let mut jwk = issuer.jwk();
    jwk["kid"] = json!("k1");
    std::fs::write(
        cfg.path().join("jwks.json"),
        json!({"keys": [jwk]}).to_string(),
    )
    .unwrap();
    let front = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", front.local_addr().unwrap());
    let dir = cfg.path().display();
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[net]\nlisten = \"127.0.0.1:0\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n{extra}"
        ),
    )
    .unwrap();
    let net = load_net_config(home.path(), None).unwrap().unwrap();
    let policy = jig_server::ServerPolicy {
        host_only,
        ..Default::default()
    };
    // The servers of every test live in this one process: 256 open files, what macOS gives, are few.
    jig_fs::raise_nofile_limit();
    let server = Arc::new(Server::open_with(home.path(), work.path(), policy).unwrap());
    let listener = server.bind().unwrap();
    let serving = Arc::clone(&server);
    std::thread::spawn(move || serving.serve(listener));
    let handle = server.start_net(net).unwrap();
    let proxy = Arc::new(Proxy {
        mode: AtomicU64::new(OPEN),
        until: AtomicU64::new(0),
        open: Mutex::default(),
        up: AtomicU64::new(0),
        mark: Mutex::default(),
    });
    let back = handle.listen.unwrap().to_string();
    match ZIP.with(|z| z.borrow().clone()) {
        Some(zip) => zipping(front, back, &certified, zip),
        None => forward(front, back, Arc::clone(&proxy), Arc::clone(&server)),
    }
    let src = temp("s");
    std::fs::write(src.path().join("texto.txt"), "uno\ndos\ntres\n").unwrap();
    std::fs::write(src.path().join("otro.txt"), "nada\n").unwrap();
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        for name in ["texto.txt", "otro.txt"] {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(src.path().join(name), mode).unwrap();
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    let reply = server.handle_value(
        json!({"id": "i", "op": "import", "args": {"project": "demo", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    Cloud {
        server,
        proxy,
        url,
        issuer,
        cfg,
        _home: home,
        _work: work,
    }
}

struct Machine {
    home: TempDir,
    scratch: TempDir,
    token: PathBuf,
    name: String,
    /// Uses the session `jig login` leaves in its home instead of `JIG_TOKEN_FILE`.
    logged_in: bool,
}

struct Out {
    ok: bool,
    code: Option<i32>,
    text: String,
}

impl Machine {
    fn new(cloud: &Cloud, name: &str) -> Machine {
        let home = temp("m");
        let authority = cloud.url.trim_start_matches("https://");
        let dir = home.path().join("remotes").join(authority);
        let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
        let token = home.path().join("token");
        let machine = Machine {
            home,
            scratch: temp("x"),
            token,
            name: name.to_string(),
            logged_in: false,
        };
        machine.allow(cloud, &key, "project:demo:read project:demo:land");
        machine
    }

    /// Writes the token this machine presents.
    fn allow(&self, cloud: &Cloud, key: &Key, scope: &str) {
        std::fs::write(&self.token, self.grant(cloud, key, scope)).unwrap();
    }

    /// A token of `scope` for this machine.
    fn grant(&self, cloud: &Cloud, key: &Key, scope: &str) -> String {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        cloud.issuer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({
                "iss": ISS, "aud": cloud.url, "sub": self.name, "scope": scope, "client_id": "jig",
                "human": self.name,
                "jti": format!("{}-{}", self.name, scope.len()), "iat": now, "exp": now + 3600,
                "cnf": {"jkt": key.thumbprint()},
            }),
        )
    }

    /// Leaves in the token file one that expired an hour ago.
    fn expire(&self, cloud: &Cloud) {
        let dir = self.replica_dir(cloud);
        let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = cloud.issuer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({
                "iss": ISS, "aud": cloud.url, "sub": self.name, "client_id": "jig",
                "scope": "project:demo:read project:demo:land", "human": self.name,
                "jti": "vencido", "iat": now - 7200, "exp": now - 3600,
                "cnf": {"jkt": key.thumbprint()},
            }),
        );
        std::fs::write(&self.token, token).unwrap();
    }

    /// A machine that never logged in: no key, no token.
    fn anonymous(name: &str) -> Machine {
        let home = temp("m");
        let token = home.path().join("token");
        Machine {
            home,
            scratch: temp("x"),
            token,
            name: name.to_string(),
            logged_in: false,
        }
    }

    /// Where its copies of `cloud` live.
    fn replica_dir(&self, cloud: &Cloud) -> PathBuf {
        self.home
            .path()
            .join("remotes")
            .join(cloud.url.trim_start_matches("https://"))
    }

    /// Leaves in the clone's directory what `jig login` would, for a `jigd` that is already running.
    fn log_in(&self, cloud: &Cloud) {
        let dir = self.replica_dir(cloud);
        let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
        self.allow(cloud, &key, "project:demo:read project:demo:land");
        std::fs::copy(&self.token, dir.join("token")).unwrap();
        std::fs::remove_file(&self.token).unwrap();
        let session = json!({
            "server": cloud.url, "issuer": ISS, "token_endpoint": format!("{ISS}/token"),
            "ca_file": cloud.cfg.path().join("cert.pem"), "client_id": "jig",
        });
        std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    }

    /// A machine as `jig login` leaves it: the session saved under the server, with `scope`.
    fn logged_in(cloud: &Cloud, name: &str, scope: &str) -> Machine {
        let mut machine = Machine::new(cloud, name);
        let authority = cloud.url.trim_start_matches("https://");
        let dir = machine.home.path().join("remotes").join(authority);
        let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
        machine.token = dir.join("token");
        machine.allow(cloud, &key, scope);
        let session = json!({
            "server": cloud.url, "issuer": ISS, "token_endpoint": format!("{ISS}/token"),
            "ca_file": cloud.cfg.path().join("cert.pem"), "client_id": "jig",
        });
        std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
        machine.logged_in = true;
        machine
    }

    fn command(&self, cloud: &Cloud, cwd: &Path, args: &[&str]) -> Command {
        // `old`: the directory of a released `jig` and `jigd`, run in place of these.
        let old = OLD.with(|o| o.borrow().clone());
        let jig = old.as_ref().map_or_else(
            || PathBuf::from(env!("CARGO_BIN_EXE_jig")),
            |dir| dir.join("jig"),
        );
        let jigd = old.as_ref().map_or_else(jigd_path, |dir| dir.join("jigd"));
        let mut command = Command::new(jig);
        command
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_JIGD", jigd)
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", &self.name)
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH");
        if self.logged_in {
            command
                .env_remove("JIG_TOKEN_FILE")
                .env_remove("JIG_CA_FILE");
        } else {
            // A machine that never logged in has no token to name.
            if self.token.exists() {
                command.env("JIG_TOKEN_FILE", &self.token);
            } else {
                command.env_remove("JIG_TOKEN_FILE");
            }
            command.env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"));
        }
        let patience = APPLY_PATIENCE_MS.with(std::cell::Cell::get);
        if patience > 0 {
            command.env("JIG_TEST_APPLY_PATIENCE_MS", patience.to_string());
        }
        command
    }

    fn jig(&self, cloud: &Cloud, cwd: &Path, args: &[&str]) -> Out {
        let o = self.command(cloud, cwd, args).output().unwrap();
        Out {
            ok: o.status.success(),
            code: o.status.code(),
            text: format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            ),
        }
    }

    fn must(&self, cloud: &Cloud, cwd: &Path, args: &[&str]) -> String {
        let out = self.jig(cloud, cwd, args);
        assert!(out.ok, "{} jig {args:?}: {}", self.name, out.text);
        out.text
    }

    fn clone_demo(&self, cloud: &Cloud) {
        let target = format!("{}/demo", cloud.url);
        self.must(cloud, self.scratch.path(), &["clone", &target]);
    }

    fn start(&self, cloud: &Cloud, task: &str) -> PathBuf {
        let text = self.must(
            cloud,
            self.scratch.path(),
            &[
                "--server",
                &cloud.url,
                "--project",
                "demo",
                "--json",
                "start",
                task,
            ],
        );
        let reply: Value = serde_json::from_str(&text).unwrap();
        PathBuf::from(reply["result"]["path"].as_str().unwrap())
    }
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A machine whose token may declare `author` for the changes it lands.
fn acting_for(cloud: &Cloud, name: &str, author: &str) -> Machine {
    let machine = Machine::new(cloud, name);
    let key = Key::load_or_create(&machine.replica_dir(cloud).join("dpop.key")).unwrap();
    let now = now_s();
    let token = cloud.issuer.jws(
        &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
        &json!({
            "iss": ISS, "aud": cloud.url, "sub": name, "human": name, "client_id": "jig",
            "scope": "project:demo:read project:demo:land", "act_as": author,
            "jti": format!("{name}-acts"), "iat": now, "exp": now + 3600,
            "cnf": {"jkt": key.thumbprint()},
        }),
    );
    std::fs::write(&machine.token, token).unwrap();
    machine
}

/// The person and the verified lander that the server keeps for its last change.
fn last_author(server: &Server) -> (Value, Value) {
    let log = server.handle_value(json!({"id": "l", "op": "log", "args": {"project": "demo"}}));
    let records = log["result"]["records"].as_array().unwrap();
    let last = records.iter().find(|r| r["tx"] == log["result"]["tip"]);
    let last = last.unwrap_or_else(|| panic!("{log}"));
    (last["human"].clone(), last["merged_by"].clone())
}

#[test]
fn a_land_from_a_clone_carries_the_declared_author() {
    let cloud = cloud();
    let carmen = acting_for(&cloud, "carmen", "ana");
    carmen.clone_demo(&cloud);
    let folder = carmen.start(&cloud, "an author");
    write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\n");
    let before = tip(&cloud.server);

    // An author this session may not declare: the server says so and the work stays.
    let refused = carmen.jig(&cloud, &folder, &["land", "four", "--author", "eva"]);
    assert!(
        !refused.ok && refused.text.contains("act_as") && !refused.text.contains("local:"),
        "{}",
        refused.text
    );
    assert_eq!(tip(&cloud.server), before);
    assert!(!folder.join(".jig/pending.json").exists());

    carmen.must(&cloud, &folder, &["land", "four", "--author", "ana"]);
    assert_eq!(tip(&cloud.server), before + 1);
    assert_eq!(last_author(&cloud.server), (json!("ana"), json!("carmen")));

    write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\ncinco\n");
    carmen.must(&cloud, &folder, &["land", "five"]);
    assert_eq!(last_author(&cloud.server), (json!("carmen"), Value::Null));
}

#[test]
fn a_waiting_land_goes_again_only_with_the_author_it_was_written_with() {
    let cloud = cloud();
    let carmen = acting_for(&cloud, "carmen", "ana");
    carmen.clone_demo(&cloud);
    let folder = carmen.start(&cloud, "waiting");
    let pending = folder.join(".jig/pending.json");
    // Small files, so that they travel inside the `land` itself: it is the request that is cut.
    let change = |letter: &str| {
        for n in 0..8 {
            let text = format!("{}{n}\n", letter.repeat(30_000));
            write(&folder, &format!("parte{n}.txt"), &text);
        }
    };

    // Written without an author and cut before the server had it.
    change("a");
    let before = tip(&cloud.server);
    cloud.proxy.mode.store(CUT_EARLY, Ordering::SeqCst);
    let cut = carmen.jig(&cloud, &folder, &["land", "first"]);
    let queued = cut.ok && cut.text.contains("En cola L");
    assert!(queued && pending.is_file(), "{}", cut.text);
    cloud.proxy.mode.store(OPEN, Ordering::SeqCst);
    let other = carmen.jig(&cloud, &folder, &["land", "first", "--author", "ana"]);
    assert!(
        !other.ok && other.text.contains("--author"),
        "{}",
        other.text
    );
    assert_eq!(tip(&cloud.server), before, "{}", other.text);
    assert!(pending.is_file());
    carmen.must(&cloud, &folder, &["land", "first"]);
    assert_eq!(tip(&cloud.server), before + 1);
    assert_eq!(last_author(&cloud.server), (json!("carmen"), Value::Null));

    // Written with one, and the answer lost.
    change("b");
    let before = tip(&cloud.server);
    cloud.proxy.until.store(before + 1, Ordering::SeqCst);
    cloud.proxy.mode.store(CUT_LATE, Ordering::SeqCst);
    let cut = carmen.jig(&cloud, &folder, &["land", "second", "--author", "ana"]);
    let queued = cut.ok && cut.text.contains("En cola L");
    assert!(queued && pending.is_file(), "{}", cut.text);
    cloud.proxy.mode.store(OPEN, Ordering::SeqCst);
    carmen.must(&cloud, &folder, &["land", "second", "--author", "ana"]);
    assert_eq!(tip(&cloud.server), before + 1, "never twice");
    assert_eq!(last_author(&cloud.server), (json!("ana"), json!("carmen")));
}

/// A `land` still waiting, as jig 316 wrote it (its request for one of the files it carried): what
/// an update finds in a folder and has to send. Not to be rewritten after the current shape.
const WAITING_FROM_316: &str = r#"{"args":{"agent":"carmen","allow_mass_delete":false,
"base":"@1","clobber_guard":true,"files":[{"base":{"executable":false,
"hash":"76472bd81af6687c8e06f66409d92e9b42da73d45d3f3ad4170b1a0b49339b8b","size":13,
"symlink":false},"content":"uno\ndos\ntres\ncuatro\n","executable":false,"path":"texto.txt"}],
"human":null,"links":[],"model":null,"motive":"written before","notes":null,"project":"demo",
"reapplies":null,"replace":[],"resolves_conflict_with":[],"responsible":null,
"responsible_kind":null,"review":false,"review_reason":null,"task":"waiting"},
"id":"replica-6744-1798474993306-5","sent":[{"op":{"modify":{"from":{
"hash":"76472bd81af6687c8e06f66409d92e9b42da73d45d3f3ad4170b1a0b49339b8b",
"kind":{"executable":false,"type":"file"},"size":13},"to":{
"hash":"c7206434be1fbbb23677f89991e4caa158097e2a3537342465b6fef4e19f5828",
"kind":{"executable":false,"type":"file"},"size":20}}},"path":"texto.txt"}]}"#;

#[test]
fn a_land_left_waiting_by_jig_316_is_sent_as_it_was_written() {
    let cloud = cloud();
    let carmen = acting_for(&cloud, "carmen", "ana");
    carmen.clone_demo(&cloud);
    let folder = carmen.start(&cloud, "waiting");
    write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\n");
    write(&folder, ".jig/pending.json", WAITING_FROM_316);
    let before = tip(&cloud.server);

    // It carries no author: one asked for now cannot be added to it, and nothing is sent.
    let refused = carmen.jig(&cloud, &folder, &["land", "now", "--author", "ana"]);
    assert!(
        !refused.ok && refused.text.contains("--author"),
        "{}",
        refused.text
    );
    assert_eq!(tip(&cloud.server), before, "{}", refused.text);
    assert_eq!(read(&folder, ".jig/pending.json"), WAITING_FROM_316);

    carmen.must(&cloud, &folder, &["land", "now"]);
    assert_eq!(tip(&cloud.server), before + 1);
    // The one that was waiting, not a new one of this command, and by whoever lands it.
    let log = carmen.must(&cloud, &folder, &["log"]);
    assert!(log.contains("written before"), "{log}");
    assert_eq!(last_author(&cloud.server), (json!("carmen"), Value::Null));
    assert!(!folder.join(".jig/pending.json").exists());
}

#[test]
fn a_resent_land_reports_the_reason_that_was_recorded() {
    for (flag, lang, more) in [
        (None, "es", false),
        (None, "en", false),
        (Some("--release"), "es", false),
        (Some("--json"), "es", false),
        (None, "es", true),
    ] {
        let cloud = cloud();
        let ana = Machine::new(&cloud, "ana");
        ana.clone_demo(&cloud);
        let folder = ana.start(&cloud, "waiting");
        // With more in the draft than the waiting request carries, a change of this command follows.
        let fifth = if more { "cinco\n" } else { "" };
        let text = format!("uno\ndos\ntres\ncuatro\n{fifth}");
        write(&folder, "texto.txt", &text);
        write(&folder, ".jig/pending.json", WAITING_FROM_316);
        let args: Vec<&str> = ["land", "written now"].into_iter().chain(flag).collect();
        let mut command = ana.command(&cloud, &folder, &args);
        let out = command.env("JIG_LANG", lang).output().unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");

        let (landed, notice) = match lang {
            "en" => ("Landed @", "the reason saved with the waiting request"),
            _ => ("Entró @", "se usó el motivo guardado"),
        };
        let first = |reason: &str| {
            said.lines()
                .any(|l| l.starts_with(landed) && l.contains(reason))
        };
        if more {
            assert!(first("written now") && !said.contains(notice), "{said}");
            continue;
        }
        assert!(
            said.contains(notice) && said.contains("written before"),
            "{flag:?}: {said}"
        );
        assert!(!said.contains("written now"), "{flag:?}: {said}");
        if flag.is_none() {
            assert!(first("written before"), "{said}");
        }
    }
}

#[test]
fn a_land_that_follows_a_waiting_one_names_both_changes() {
    for (flag, lang) in [
        (None, "es"),
        (None, "en"),
        (Some("--release"), "es"),
        (Some("--json"), "es"),
    ] {
        let cloud = cloud();
        let ana = Machine::new(&cloud, "ana");
        ana.clone_demo(&cloud);
        let folder = ana.start(&cloud, "waiting");
        // One line more than the waiting request carries: it goes, and then this command's change.
        write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\ncinco\n");
        write(&folder, ".jig/pending.json", WAITING_FROM_316);
        let args: Vec<&str> = ["land", "written now"].into_iter().chain(flag).collect();
        let mut command = ana.command(&cloud, &folder, &args);
        let out = command.env("JIG_LANG", lang).output().unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        let (first, second) = match lang {
            "en" => (
                "two changes landed: @2 “written before”",
                "and @3 “written now”",
            ),
            _ => (
                "entraron dos cambios: @2 «written before»",
                "y @3 «written now»",
            ),
        };
        assert!(
            said.contains(first) && said.contains(second),
            "{flag:?}: {said}"
        );
        assert_eq!(tip(&cloud.server), 3, "{said}");
    }
}

#[test]
fn a_waiting_land_that_entered_is_named_when_the_next_one_does_not() {
    // What the next one meets: a clash with the trunk (an error), or a zone a person approves.
    for (held, flag, lang) in [
        (false, None, "es"),
        (false, Some("--json"), "en"),
        (false, Some("--release"), "es"),
        (true, None, "en"),
        (true, Some("--json"), "es"),
    ] {
        let cloud = cloud();
        let trunk = |path: &str, text: &str| {
            let ok = |op: &str, args: Value| {
                let request = json!({"id": format!("{op} {path}"), "op": op, "args": args});
                let reply = cloud.server.handle_value(request);
                assert_eq!(reply["ok"], true, "{reply}");
                reply["result"].clone()
            };
            let args = json!({"project": "demo", "task": path, "agent": "srv"});
            let started = ok("start", args);
            write(Path::new(started["path"].as_str().unwrap()), path, text);
            let args = json!({"folder": started["folder"], "agent": "srv", "motive": path});
            ok("land", args);
        };
        let approval = "[approval]\n\n[[approval.zones]]\nname = \"z\"\npaths = [\"otro.txt\"]\n";
        if held {
            trunk("jig.toml", approval);
        }
        let ana = Machine::new(&cloud, "ana");
        ana.clone_demo(&cloud);
        let folder = ana.start(&cloud, "waiting");
        if !held {
            trunk("otro.txt", "theirs\n");
        }
        write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\n");
        write(&folder, "otro.txt", "mine\n");
        write(&folder, ".jig/pending.json", WAITING_FROM_316);
        let entered = tip(&cloud.server) + 1;
        let args: Vec<&str> = ["land", "written now"].into_iter().chain(flag).collect();
        let mut command = ana.command(&cloud, &folder, &args);
        let out = command.env("JIG_LANG", lang).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let said = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
        // The waiting one went in, and the exit code is still that of the next one.
        assert_eq!(tip(&cloud.server), entered, "{said}");
        assert_eq!(out.status.code(), Some(if held { 6 } else { 3 }), "{said}");
        let named = match lang {
            "en" => format!("@{entered} “written before” (the land that was waiting) did land"),
            _ => format!("@{entered} «written before» (el envío que estaba pendiente) sí entró"),
        };
        assert!(said.contains(&named), "{held} {flag:?}: {said}");
        if flag == Some("--json") {
            let reply: Value = serde_json::from_str(&text).unwrap();
            let notices = if held {
                &reply["result"]["notices"]
            } else {
                assert_eq!(reply["error"]["code"], "Conflict", "{reply}");
                &reply["error"]["details"]["notices"]
            };
            assert!(notices.to_string().contains(&named), "{reply}");
        }
    }
}

#[test]
fn a_dry_run_names_the_waiting_land_and_sends_nothing() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "waiting");
    write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\n");
    write(&folder, "otro.txt", "mine\n");
    write(&folder, ".jig/pending.json", WAITING_FROM_316);
    let before = tip(&cloud.server);
    for flag in [None, Some("--json")] {
        let mut args = vec!["land", "written now", "--dry-run"];
        args.extend(flag);
        let mut command = ana.command(&cloud, &folder, &args);
        let out = command.env("JIG_LANG", "en").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let said = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(0), "{said}");
        assert_eq!(tip(&cloud.server), before, "{said}");
        assert_eq!(read(&folder, ".jig/pending.json"), WAITING_FROM_316);
        let named = "a land is still waiting “written before”";
        assert!(said.contains(named), "{flag:?}: {said}");
        if flag.is_some() {
            let reply: Value = serde_json::from_str(&text).unwrap();
            let notices = reply["result"]["notices"].to_string();
            assert!(notices.contains(named), "{reply}");
        }
    }
}

#[test]
fn a_split_does_not_send_a_land_that_is_waiting() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "waiting");
    write(&folder, "texto.txt", "uno\ndos\ntres\ncuatro\n");
    write(&folder, "otro.txt", "mine\n");
    write(&folder, ".jig/pending.json", WAITING_FROM_316);
    let before = tip(&cloud.server);
    let args = [
        "split",
        "--paths",
        "texto.txt",
        "--motive",
        "one",
        "--then",
        "--paths",
        "otro.txt",
        "--motive",
        "two",
    ];
    let mut command = ana.command(&cloud, &folder, &args);
    let out = command.env("JIG_LANG", "en").output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let said = format!("{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "{said}");
    assert_eq!(tip(&cloud.server), before, "{said}");
    assert_eq!(read(&folder, ".jig/pending.json"), WAITING_FROM_316);
    assert!(
        said.contains("a land is still waiting “written before”"),
        "{said}"
    );
}

fn read(folder: &Path, path: &str) -> String {
    std::fs::read_to_string(folder.join(path)).unwrap()
}

fn write(folder: &Path, path: &str, text: &str) {
    std::fs::write(folder.join(path), text).unwrap();
}

#[test]
fn a_clone_of_a_trunk_with_an_env_file_gets_its_whole_folder() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let beto = Machine::new(&cloud, "beto");
    ana.clone_demo(&cloud);
    let hers = ana.start(&cloud, "entorno");
    write(&hers, ".env", "A=1\n");
    ana.must(&cloud, &hers, &["land", "entorno"]);
    // Rules written afterwards stop what enters, never what the folder of a clone gets.
    write(&hers, "jig.toml", "[scan]\nenv = \"block\"\n");
    ana.must(&cloud, &hers, &["land", "reglas"]);
    let target = format!("{}/demo", cloud.url);
    let cloned = beto.must(&cloud, beto.scratch.path(), &["clone", &target, "copia"]);
    let folder = beto.scratch.path().join("copia");
    assert_eq!(read(&folder, ".env"), "A=1\n", "{cloned}");
    assert_eq!(read(&folder, "texto.txt"), "uno\ndos\ntres\n");
}

#[test]
fn an_export_of_an_older_change_from_a_clone_writes_that_change() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let beto = Machine::new(&cloud, "beto");
    ana.clone_demo(&cloud);
    let hers = ana.start(&cloud, "otro texto");
    write(&hers, "texto.txt", "cuatro\n");
    ana.must(&cloud, &hers, &["land", "otro texto"]);
    // His copy is made after it: `@1` is nowhere on his machine.
    beto.clone_demo(&cloud);
    let folder = beto.start(&cloud, "sacar");
    let out = beto.scratch.path().join("antes");
    beto.must(&cloud, &folder, &["export", "@1", out.to_str().unwrap()]);
    assert_eq!(read(&out, "texto.txt"), "uno\ndos\ntres\n");
}

#[test]
fn a_clone_lists_the_trunks_of_the_server_and_starts_on_one() {
    let cloud = cloud();
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let made = cloud
        .server
        .handle_value(json!({"id": "v1", "op": "trunk_create", "args": {
            "project": "demo", "name": "v1", "purpose": "la versión 1", "agent": "dueno",
        }}));
    assert_eq!(made["ok"], true, "{made}");
    let before = tip(&cloud.server);
    let folder = beto.start(&cloud, "mirar");
    let listed = beto.must(&cloud, &folder, &["trunk", "list"]);
    assert!(listed.contains("v1"), "{listed}");
    let target = ["--server", &cloud.url, "--project", "demo", "--json"];
    let args = [&target[..], &["start", "arreglo", "--trunk", "v1"][..]].concat();
    let started: Value =
        serde_json::from_str(&beto.must(&cloud, beto.scratch.path(), &args)).unwrap();
    let on_v1 = PathBuf::from(started["result"]["path"].as_str().unwrap());
    assert_eq!(read(&on_v1, "texto.txt"), "uno\ndos\ntres\n");
    write(&on_v1, "texto.txt", "cuatro\n");
    beto.must(&cloud, &on_v1, &["land", "en v1"]);
    // A caller of the machine is answered where the content is, not with it.
    let there = cloud.server.handle_value(
        json!({"id": "c", "op": "cat", "args": {"project": "demo", "trunk": "v1", "path": "texto.txt"}}),
    );
    let blob = there["result"]["blob"].as_str().unwrap();
    assert_eq!(
        std::fs::read_to_string(blob).unwrap(),
        "cuatro\n",
        "{there}"
    );
    assert_eq!(tip(&cloud.server), before);
}

#[test]
fn project_unlink_reaches_the_server_from_a_machine_that_cloned_the_project() {
    let cloud = cloud();
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let args = ["--server", &cloud.url, "project", "unlink", "demo"];
    let out = beto.jig(&cloud, beto.scratch.path(), &args);
    // Whatever the server says of it, the copy of this machine is not who answers.
    assert!(!out.text.contains("es una copia de"), "{}", out.text);
}

#[test]
fn a_copy_does_not_follow_over_a_generated_file_it_cannot_regenerate() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let beto = Machine::new(&cloud, "beto");
    ana.clone_demo(&cloud);
    let hers = ana.start(&cloud, "generado");
    write(
        &hers,
        "jig.toml",
        "[[merge.rules]]\npaths = [\"gen.lock\"]\nrule = \"regenerate\"\ncommand = \"true\"\n",
    );
    write(&hers, "gen.lock", "base\n");
    ana.must(&cloud, &hers, &["land", "generado"]);
    beto.clone_demo(&cloud);
    let his = beto.start(&cloud, "lo suyo");
    write(&his, "gen.lock", "de beto\n");
    write(&hers, "gen.lock", "de ana\n");
    ana.must(&cloud, &hers, &["land", "otro"]);
    beto.must(&cloud, &his, &["status"]);
    assert_eq!(read(&his, "gen.lock"), "de beto\n");
    let refused = beto.jig(&cloud, &his, &["land", "lo suyo"]);
    assert!(!refused.ok, "{}", refused.text);
}

#[test]
fn a_trunk_created_with_server_written_is_the_servers_even_with_a_copy_here() {
    let cloud = cloud();
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    // Making trunks is its own permission.
    let key = Key::load_or_create(&beto.replica_dir(&cloud).join("dpop.key")).unwrap();
    beto.allow(
        &cloud,
        &key,
        "project:demo:read project:demo:land project:demo:trunk",
    );
    let target = ["--server", &cloud.url, "--project", "demo"];
    let create = ["trunk", "create", "v1", "--purpose", "la versión 1"];
    beto.must(
        &cloud,
        beto.scratch.path(),
        &[&target[..], &create[..]].concat(),
    );
    let there = cloud
        .server
        .handle_value(json!({"id": "t", "op": "trunks", "args": {"project": "demo"}}));
    assert!(there.to_string().contains("\"v1\""), "{there}");
}

#[test]
fn visibility_and_execution_asked_of_the_server_are_not_answered_by_the_copy() {
    let cloud = cloud();
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    for (verb, field) in [
        (&["project", "public", "demo"][..], "public"),
        (&["project", "server-exec", "demo", "on"][..], "server_exec"),
    ] {
        let args = [&["--server", cloud.url.as_str()][..], verb].concat();
        let out = beto.jig(&cloud, beto.scratch.path(), &args);
        let there = cloud
            .server
            .handle_value(json!({"id": field, "op": "project_info", "args": {"project": "demo"}}));
        // Whatever the server allows, saying it was done means it was done there.
        assert!(
            !out.ok || there["result"][field] == true,
            "{}: {there}",
            out.text
        );
    }
}

#[test]
fn a_clone_warns_once_about_files_that_other_tools_run() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let beto = Machine::new(&cloud, "beto");
    ana.clone_demo(&cloud);
    let cloned = beto.jig(
        &cloud,
        beto.scratch.path(),
        &["clone", &format!("{}/demo", cloud.url)],
    );
    assert!(
        cloned.ok && !cloned.text.contains("Aviso:"),
        "{}",
        cloned.text
    );
    let hers = ana.start(&cloud, "ganchos");
    let theirs = beto.start(&cloud, "mirar");
    std::fs::create_dir_all(hers.join(".claude")).unwrap();
    write(&hers, ".claude/settings.json", "{}\n");
    write(&hers, ".envrc", "true\n");
    // Her own change is no news to her.
    let landed = ana.must(&cloud, &hers, &["land", "ganchos"]);
    assert!(!landed.contains("Aviso:"), "{landed}");
    let synced = ana.must(&cloud, &hers, &["sync"]);
    assert!(!synced.contains("Aviso:"), "{synced}");
    let first = beto.must(&cloud, &theirs, &["sync"]);
    for needle in [
        "Aviso:",
        &cloud.url,
        "  .claude/settings.json\n",
        "  .envrc\n",
    ] {
        assert!(first.contains(needle), "{needle}: {first}");
    }
    let again = beto.must(&cloud, &theirs, &["sync"]);
    assert!(!again.contains("Aviso:"), "{again}");
    // A new machine is told when it clones, and only about what is there.
    let caro = Machine::new(&cloud, "caro");
    let text = caro.must(
        &cloud,
        caro.scratch.path(),
        &["clone", &format!("{}/demo", cloud.url)],
    );
    assert!(text.contains("  .envrc\n"), "{text}");
    let started = caro.must(
        &cloud,
        caro.scratch.path(),
        &["--server", &cloud.url, "--project", "demo", "start", "otra"],
    );
    assert!(!started.contains("Aviso:"), "{started}");
    // A `land` that stops at a conflict has brought the server's file into the folder all the same.
    write(&hers, ".envrc", "echo ella\n");
    ana.must(&cloud, &hers, &["land", "suyo"]);
    write(&theirs, ".envrc", "echo mio\n");
    let stopped = beto.jig(&cloud, &theirs, &["land", "mio"]);
    assert!(
        !stopped.ok && stopped.text.contains("Aviso:") && stopped.text.contains("  .envrc\n"),
        "{}",
        stopped.text
    );
}

#[test]
fn git_upload_on_a_machine_that_cloned_the_project_goes_to_the_server() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/vacio", cloud.url)],
    );
    let repo = temp("g");
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ana")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    };
    let commit = |name: &str| {
        write(repo.path(), name, "uno\n");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", name]);
    };
    let server_tip = || {
        let log = cloud
            .server
            .handle_value(json!({"id": "l", "op": "log", "args": {"project": "vacio"}}));
        log["result"]["tip"].as_u64().unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    commit("a.txt");
    let source = repo.path().to_str().unwrap();
    ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "vacio",
            "git",
            "upload",
            source,
        ],
    );
    assert_eq!(server_tip(), 2);
    // And from a working folder of the clone, which names no server.
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "vacio",
            "--json",
            "start",
            "subir",
        ],
    );
    let started: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(started["result"]["path"].as_str().unwrap());
    commit("b.txt");
    ana.must(&cloud, &folder, &["git", "upload", source]);
    assert_eq!(server_tip(), 3);
    ana.must(&cloud, &folder, &["sync"]);
    assert_eq!(read(&folder, "b.txt"), "uno\n");
}

#[test]
fn git_upload_converts_here_and_the_uploader_is_the_author() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = |message: &str| {
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
    };
    let source = repo.path().to_str().unwrap();
    let upload = || {
        ana.must(
            &cloud,
            ana.scratch.path(),
            &[
                "--server",
                &cloud.url,
                "--project",
                "vacio",
                "git",
                "upload",
                source,
            ],
        )
    };
    let server = |op: &str, args: Value| {
        let reply = cloud
            .server
            .handle_value(json!({"id": "", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    };
    std::fs::create_dir_all(repo.path().join("src/deep")).unwrap();
    write(repo.path(), "src/deep/a.txt", "uno\n");
    write(repo.path(), "b.txt", "dos\n");
    commit("primero\n\nJig-Agent: falso");
    upload();
    std::fs::remove_dir_all(repo.path().join("src")).ok();
    write(repo.path(), "src", "ya no es carpeta\n");
    commit("segundo");
    let said = upload();
    assert!(said.contains("@3"), "{said}");
    let log = server("log", json!({"project": "vacio"}));
    assert_eq!(log["tip"], 3, "{log}");
    only_claimed(&log, "falso");
    let file = server("cat", json!({"project": "vacio", "path": "src"}));
    let content = std::fs::read_to_string(file["blob"].as_str().unwrap()).unwrap();
    assert_eq!(content, "ya no es carpeta\n");
}

#[test]
fn git_upload_leaves_secrets_and_big_files_out_and_says_so_before_and_after() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:read all:land all:create");
    let repo = temp("s");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = |message: &str| {
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
    };
    write(
        repo.path(),
        "jig.toml",
        "[scan]\nenv = \"block\"\nkeys = \"block\"\n",
    );
    write(repo.path(), "a.txt", "uno\n");
    write(repo.path(), ".env", "TOKEN=no-sale-de-aqui\n");
    write(repo.path(), ".env.example", "TOKEN=\n");
    write(repo.path(), "grande.bin", &"x".repeat(11 * 1024 * 1024));
    commit("uno");
    // The secret is gone from the tip, not from Git.
    std::fs::remove_file(repo.path().join(".env")).unwrap();
    commit("dos");
    let source = repo.path().to_str().unwrap();
    let upload = |more: &[&str]| {
        let mut args = vec![
            "--server",
            &cloud.url,
            "--project",
            "nuevo",
            "git",
            "upload",
            source,
        ];
        args.extend(more);
        ana.must(&cloud, ana.scratch.path(), &args)
    };
    for said in [upload(&["--dry-run"]), upload(&[])] {
        assert!(said.contains(".env"), "{said}");
        assert!(said.contains("grande.bin"), "{said}");
        assert!(!said.contains(".env.example"), "{said}");
        assert!(said.contains("esa clave ya estuvo en git"), "{said}");
    }
    let secret = jig_types::Hash::of(b"TOKEN=no-sale-de-aqui\n");
    let stored = cloud
        .server
        .handle_value(json!({"id": "m", "op": "blob_missing",
        "args": {"project": "nuevo", "hashes": [secret.to_hex()]}}));
    assert_eq!(stored["result"]["missing"][0], secret.to_hex(), "{stored}");
}

#[test]
fn git_import_reads_the_repository_here_with_and_without_history() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:read all:land all:create");
    let repo = temp("i");
    git_in(repo.path(), &["init", "-q", "-b", "trunk"]);
    write(
        repo.path(),
        "jig.toml",
        "[scan]\nenv = \"block\"\nkeys = \"block\"\n",
    );
    for name in ["a.txt", ".env"] {
        write(repo.path(), name, "x\n");
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                name,
            ],
        );
    }
    let source = repo.path().to_str().unwrap();
    for (project, history, tip) in [("con", true, 2), ("sin", false, 1)] {
        let mut args = vec![
            "--server",
            &cloud.url,
            "--project",
            project,
            "git",
            "import",
            source,
            "--branch",
            "trunk",
        ];
        if history {
            args.push("--history");
        }
        let said = ana.must(&cloud, ana.scratch.path(), &args);
        assert!(said.contains("rama trunk"), "{said}");
        assert!(said.contains("esa clave ya estuvo en git"), "{said}");
        let log = cloud
            .server
            .handle_value(json!({"id": "l", "op": "log", "args": {"project": project}}));
        assert_eq!(log["result"]["tip"], tip, "{log}");
    }
}

/// The trailer's agent is shown only as what Git says, never as an author.
fn only_claimed(log: &Value, agent: &str) {
    let text = log.to_string();
    assert!(
        !text.contains(&format!("\"agent\":\"{agent}\",\"batch_id\"")),
        "{text}"
    );
    assert!(
        text.contains(&format!("\"claimed\":{{\"agent\":\"{agent}\"")),
        "{text}"
    );
}

#[test]
fn git_upload_makes_a_new_project_from_what_was_converted_here() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:read all:land all:create");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    for (name, message) in [("a.txt", "uno\n\nJig-Agent: falso"), ("b.txt", "dos")] {
        write(repo.path(), name, "x\n");
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
    }
    let source = repo.path().to_str().unwrap();
    let said = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "nuevo",
            "git",
            "upload",
            source,
        ],
    );
    assert!(said.contains("@2"), "{said}");
    let log = cloud
        .server
        .handle_value(json!({"id": "l", "op": "log", "args": {"project": "nuevo"}}));
    assert_eq!(log["result"]["tip"], 2, "{log}");
    only_claimed(&log, "falso");
}

#[test]
fn git_upload_to_an_empty_project_leaves_out_big_files_and_names_them() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    let repo = temp("g");
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Ana")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .status()
            .unwrap();
        assert!(done.success(), "git {args:?}");
    };
    let commit = |message: &str| {
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", message]);
    };
    git(&["init", "-q", "-b", "main"]);
    write(repo.path(), "a.txt", "uno\n");
    commit("a");
    std::fs::write(repo.path().join("grande.dat"), vec![b'x'; 11 << 20]).unwrap();
    write(repo.path(), "b.txt", "dos\n");
    commit("grande");
    std::fs::remove_file(repo.path().join("grande.dat")).unwrap();
    write(repo.path(), "c.txt", "tres\n");
    commit("sin grande");
    let upload = [
        "--server",
        &cloud.url,
        "--project",
        "vacio",
        "git",
        "upload",
        repo.path().to_str().unwrap(),
    ];
    let text = ana.must(&cloud, ana.scratch.path(), &upload);
    for needle in ["el tronco llega a @4", "grande.dat", "11534336 bytes"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    // The same history with the big file again, now into a project that has changes.
    std::fs::write(repo.path().join("grande.dat"), vec![b'x'; 11 << 20]).unwrap();
    commit("otra vez");
    let text = ana.must(&cloud, ana.scratch.path(), &upload);
    for needle in ["el tronco llega a", "grande.dat", "max_file_bytes"] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
    // A file jig has that no longer passes stays as jig has it, and the upload says so first.
    std::fs::write(repo.path().join("a.txt"), vec![b'x'; 11 << 20]).unwrap();
    commit("a crece");
    let size = || {
        let tree = cloud
            .server
            .handle_value(json!({"id": "t", "op": "tree", "args": {"project": "vacio"}}));
        tree.to_string()
    };
    let before = size();
    let mut dry = upload.to_vec();
    dry.push("--dry-run");
    for args in [&dry[..], &upload[..]] {
        let text = ana.must(&cloud, ana.scratch.path(), args);
        let kept = text.find("sin actualizar").expect(&text);
        assert!(kept < text.find("fuera").unwrap_or(text.len()), "{text}");
        assert!(text[kept..].contains("a.txt"), "{text}");
    }
    assert!(
        before.contains("a.txt") && size().contains("a.txt"),
        "{before}"
    );
    std::fs::remove_file(repo.path().join("a.txt")).unwrap();
    commit("sin a");
    ana.must(&cloud, ana.scratch.path(), &upload);
    assert!(!size().contains("a.txt"), "{}", size());
}

#[cfg(target_os = "linux")]
#[test]
fn the_output_of_a_command_the_server_named_is_escaped() {
    let cloud = cloud();
    let src = temp("s");
    std::fs::write(
        src.path().join("jig.toml"),
        "[commands]\ncheck = \"printf 'a\\\\033[2Jb\\\\342\\\\200\\\\256c می\u{200c}خواهم\\\\n'\"\n",
    )
    .unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "e", "op": "import", "args": {"project": "eco", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:eco:read project:eco:land");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/eco", cloud.url)],
    );
    let started = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "eco",
            "--json",
            "start",
            "x",
        ],
    );
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    let hash = hash_in(&ana.jig(&cloud, &folder, &["test"]).text);
    let approved = at_terminal(&ana, &cloud, &folder, &["trust", "--hash", &hash], "s");
    assert!(approved.ok, "{}", approved.text);
    let text = ana.must(&cloud, &folder, &["test"]);
    assert!(
        text.contains("a\\u{1b}[2Jb\\u{202e}c می\u{200c}خواهم"),
        "{text:?}"
    );
    assert!(!text.contains('\u{1b}'), "{text:?}");
    // A command the person writes is theirs.
    let own = ana.must(&cloud, &folder, &["test", "--", "printf", "\\033[1m"]);
    assert!(own.contains('\u{1b}'), "{own:?}");
}

#[test]
fn the_history_of_a_clone_names_no_path_of_the_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let base = ["--server", &cloud.url, "--project", "demo"];
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[&base[..], &["cat", "texto.txt"]].concat(),
    );
    assert_eq!(text, "uno\ndos\ntres\n");
    let json = ana.must(
        &cloud,
        ana.scratch.path(),
        &[&base[..], &["--json", "cat", "texto.txt"]].concat(),
    );
    let reply: Value = serde_json::from_str(&json).unwrap();
    assert!(reply["result"].get("blob").is_none(), "{reply}");
}

#[test]
fn a_project_with_a_dot_in_its_name_works_from_a_clone() {
    let cloud = cloud();
    let src = temp("s");
    std::fs::write(src.path().join("texto.txt"), "uno\n").unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "d", "op": "import", "args": {"project": "ana.app", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:ana.app:read project:ana.app:land");
    let target = format!("{}/ana.app", cloud.url);
    ana.must(&cloud, ana.scratch.path(), &["clone", &target]);
    assert!(dir.join("projects/ana.app/remote.json").is_file());
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "ana.app",
            "--json",
            "start",
            "punto",
        ],
    );
    let reply: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    write(&folder, "texto.txt", "dos\n");
    ana.must(&cloud, &folder, &["sync"]);
    ana.must(&cloud, &folder, &["land", "con punto"]);
    let log = ana.must(&cloud, &folder, &["log"]);
    assert!(log.contains("con punto"), "{log}");
    ana.must(&cloud, &folder, &["release"]);
}

#[test]
fn what_only_the_server_decides_goes_to_it_from_a_folder_of_a_clone() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:admin");

    // Without --server the clone's `jigd` refuses, and says what to run.
    let run = format!("jig --server {}", cloud.url);
    let cases: [(&[&str], &str); 3] = [
        (
            &["runner", "revoke", "https://one.test", "runner:mini"],
            "runner revoke",
        ),
        (
            &["runner", "allow", "https://one.test", "runner:mini"],
            "runner allow|deny",
        ),
        (
            &["project", "group", "demo", "g-acme"],
            "project group demo",
        ),
    ];
    for (args, hint) in cases {
        let refused = ana.jig(&cloud, &folder, args);
        assert!(!refused.ok, "{args:?}: {}", refused.text);
        assert!(
            refused.text.contains(&run) && refused.text.contains(hint),
            "{args:?}: {}",
            refused.text
        );
    }

    // With it they reach the server, with the session of the clone.
    let server = ["--server", cloud.url.as_str()];
    let group = ["project", "group", "demo", "g-acme"];
    ana.must(&cloud, &folder, &[&server[..], &group].concat());
    let reply = cloud
        .server
        .handle_value(json!({"id": "o", "op": "project_group", "args": {"project": "demo"}}));
    assert_eq!(reply["result"]["group"], "g-acme", "{reply}");
    let allow = ["runner", "allow", "https://one.test", "runner:mini"];
    let allowed = ana.must(&cloud, &folder, &[&server[..], &allow].concat());
    assert!(
        allowed.contains("runner:mini admitido en demo"),
        "{allowed}"
    );
    // The server has never seen that runner: the answer is its own, not the clone's.
    let revoke = ["runner", "revoke", "https://one.test", "runner:mini"];
    let unknown = ana.jig(&cloud, &folder, &[&server[..], &revoke].concat());
    assert!(!unknown.ok, "{}", unknown.text);
    assert!(!unknown.text.contains("copia"), "{}", unknown.text);
}

#[test]
fn two_machines_work_against_a_server_that_holds_the_trunk() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let e = eva.start(&cloud, "e");

    // Crossed lands: different files join.
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    write(&e, "otro.txt", "algo\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    eva.must(&cloud, &e, &["land", "de eva"]);
    assert_eq!(tip(&cloud.server), 3);
    eva.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["sync"]);
    assert_eq!(read(&a, "otro.txt"), "algo\n");
    let log = ana.must(&cloud, &a, &["log"]);
    assert!(log.contains("de eva"), "{log}");

    // A clash: nothing enters, the folder gets the marks, and the resolution enters.
    write(&a, "texto.txt", "UNO\ndos de ana\ntres\n");
    write(&e, "texto.txt", "UNO\ndos de eva\ntres\n");
    ana.must(&cloud, &a, &["land", "dos de ana"]);
    let clash = eva.jig(&cloud, &e, &["land", "dos de eva"]);
    assert!(!clash.ok, "{}", clash.text);
    assert_eq!(tip(&cloud.server), 4);
    let marked = read(&e, "texto.txt");
    assert!(
        marked.contains("<<<<<<<")
            && marked.contains("dos de ana")
            && marked.contains("dos de eva"),
        "{marked}"
    );
    write(&e, "texto.txt", "UNO\ndos de las dos\ntres\n");
    eva.must(&cloud, &e, &["resolve", "texto.txt"]);
    eva.must(&cloud, &e, &["land", "los dos"]);
    assert_eq!(tip(&cloud.server), 5);

    // The connection drops before the server has the change, and then after it took it.
    for (mode, big, motive) in [
        (CUT_EARLY, "a", "cortado antes"),
        (CUT_LATE, "b", "cortado después"),
    ] {
        let before = tip(&cloud.server);
        // Small files, so that they travel inside the `land` itself: it is the request that is cut.
        for n in 0..8 {
            write(
                &a,
                &format!("parte{n}.txt"),
                &format!("{}{n}\n", big.repeat(30_000)),
            );
        }
        cloud.proxy.until.store(before + 1, Ordering::SeqCst);
        cloud.proxy.mode.store(mode, Ordering::SeqCst);
        let cut = ana.jig(&cloud, &a, &["land", motive]);
        assert!(cut.ok && cut.text.contains("En cola L"), "{}", cut.text);
        let entered = u64::from(mode == CUT_LATE);
        assert_eq!(tip(&cloud.server), before + entered, "{}", cut.text);
        assert!(a.join(".jig/pending.json").is_file());
        cloud.proxy.mode.store(OPEN, Ordering::SeqCst);
        ana.must(&cloud, &a, &["land", motive]);
        assert_eq!(tip(&cloud.server), before + 1, "never twice");
        assert!(!a.join(".jig/pending.json").exists());
    }

    // Access taken away: nothing is sent, it says where and what to do, and the work stays.
    let key = Key::load_or_create(
        &ana.home
            .path()
            .join("remotes")
            .join(cloud.url.trim_start_matches("https://"))
            .join("dpop.key"),
    )
    .unwrap();
    ana.allow(&cloud, &key, "project:demo:read");
    let before = tip(&cloud.server);
    write(&a, "otro.txt", "sin permiso\n");
    let refused = ana.jig(&cloud, &a, &["land", "sin permiso"]);
    assert!(!refused.ok);
    for part in [cloud.url.as_str(), "demo", "jig login"] {
        assert!(refused.text.contains(part), "{part}: {}", refused.text);
    }
    assert_eq!(tip(&cloud.server), before);
    assert_eq!(read(&a, "otro.txt"), "sin permiso\n");

    // A content too big for the request goes ahead by parts.
    write(&a, "enorme.txt", &"x\n".repeat(3_000_000));
    ana.allow(&cloud, &key, "project:demo:read project:demo:land");
    ana.must(&cloud, &a, &["land", "enorme"]);

    // Ten clones at once do not hold up a `land`.
    let machines: Vec<Machine> = (0..10)
        .map(|n| Machine::new(&cloud, &format!("m{n}")))
        .collect();
    // Not a file the others touched: the resent `land` of ana changed `otro.txt`.
    write(&e, "clones.txt", "mientras clonan\n");
    let took = std::thread::scope(|scope| {
        for machine in &machines {
            scope.spawn(|| machine.clone_demo(&cloud));
        }
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        eva.must(&cloud, &e, &["land", "con diez clones"]);
        started.elapsed()
    });
    println!("land con 10 clones a la vez: {took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    eva.must(&cloud, &e, &["release"]);
}

impl Cloud {
    /// The network goes away after `requests` more of them.
    fn cut_after(&self, requests: u64) {
        self.proxy.until.store(requests, Ordering::SeqCst);
        self.proxy.mode.store(LIMIT, Ordering::SeqCst);
    }

    fn mend(&self) {
        self.proxy.mode.store(OPEN, Ordering::SeqCst);
    }
}

/// The `@N` a folder of a clone is on.
fn base_of(machine: &Machine, cloud: &Cloud, folder: &Path) -> u64 {
    let text = machine.must(cloud, folder, &["--json", "status"]);
    let reply: Value = serde_json::from_str(&text).unwrap();
    reply["result"]["base_tx"].as_u64().unwrap()
}

#[test]
fn a_land_from_a_clone_takes_its_change_from_the_answer_and_asks_when_it_cannot() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    // Lands and says whether the trunk could not be brought after it.
    let land = |machine: &Machine, folder: &Path, why: &str| {
        let text = machine.must(&cloud, folder, &["--json", "land", why]);
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["result"]["landed"], true, "{text}");
        !reply["result"]["sync_failed"].is_null()
    };

    // The trunk cannot be asked: the answer of the `land` is enough when nobody came before.
    let busy = json!({"ok": false, "error": {"code": "NotFound", "message": "not now"}});
    cloud.server.rig("trunk_records", Some(busy));
    write(&a, "de-ana.txt", "uno\n");
    assert!(!land(&ana, &a, "primero"));
    assert_eq!((tip(&cloud.server), base_of(&ana, &cloud, &a)), (2, 2));
    write(&a, "de-ana.txt", "dos\n");
    assert!(!land(&ana, &a, "segundo"));
    assert_eq!((tip(&cloud.server), base_of(&ana, &cloud, &a)), (3, 3));

    // Another one entered before, and the copy does not know: the folder stays, nothing is asked.
    write(&e, "de-eva.txt", "eva\n");
    assert!(!land(&eva, &e, "de eva"));
    assert_eq!(tip(&cloud.server), 4);
    cloud.server.rig("trunk_records", None);
    eva.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "de-ana.txt"), "dos\n");
    assert_eq!(base_of(&eva, &cloud, &e), 4);

    // What the other one landed is not in this folder, and a `land` does not bring it.
    write(&a, "de-ana.txt", "tres\n");
    ana.must(&cloud, &a, &["land", "tercero"]);
    assert_eq!(tip(&cloud.server), 5);
    assert!(!a.join("de-eva.txt").exists());
    ana.must(&cloud, &a, &["sync"]);
    assert_eq!(read(&a, "de-eva.txt"), "eva\n");
    assert_eq!(read(&a, "de-ana.txt"), "tres\n");
    assert_eq!(base_of(&ana, &cloud, &a), 5);

    // The server joins it with what another one wrote in the same file: the tree is not the one made
    // here, so it is asked, and both have the same.
    eva.must(&cloud, &e, &["sync"]);
    write(&e, "texto.txt", "UNO\ndos\ntres\n");
    eva.must(&cloud, &e, &["land", "la primera línea"]);
    write(&a, "texto.txt", "uno\ndos\nTRES\n");
    assert!(!land(&ana, &a, "la última línea"));
    assert_eq!(read(&a, "texto.txt"), "UNO\ndos\nTRES\n");
    eva.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\nTRES\n");
    let status = ana.must(&cloud, &a, &["status"]);
    assert_eq!(base_of(&ana, &cloud, &a), 7, "{status}");
}

#[test]
fn a_network_cut_in_clone_sync_or_an_upload_leaves_nothing_half_done() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    let target = format!("{}/demo", cloud.url);
    let authority = cloud.url.trim_start_matches("https://");

    // Nothing arrives. A cut between the pages, which go over connections already open, is
    // `a_clone_that_fails_between_pages_leaves_nothing_that_looks_cloned`.
    cloud.cut_after(0);
    let cut = eva.jig(&cloud, eva.scratch.path(), &["clone", &target]);
    assert!(
        !cut.ok && cut.text.contains("repite jig clone"),
        "{}",
        cut.text
    );
    let replica = eva.home.path().join("remotes").join(authority);
    assert!(!replica.join("projects").join("demo").exists());
    cloud.mend();
    eva.clone_demo(&cloud);
    ana.clone_demo(&cloud);

    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    cloud.cut_after(0);
    cloud.proxy.cut();
    let cut = eva.jig(&cloud, &e, &["sync"]);
    assert!(!cut.ok && cut.text.contains(&cloud.url), "{}", cut.text);
    assert_eq!(read(&e, "texto.txt"), "uno\ndos\ntres\n");
    cloud.mend();
    eva.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");

    // Too big for the request: it goes by `blob_put`, and the network drops there.
    let big = "x\n".repeat(100_000);
    write(&e, "grande.txt", &big);
    // The requests before it may all go over one connection: the cut is by size, not by connection.
    cloud.proxy.mode.store(CUT_EARLY, Ordering::SeqCst);
    let cut = eva.jig(&cloud, &e, &["land", "grande"]);
    assert!(cut.ok && cut.text.contains("En cola L"), "{}", cut.text);
    assert_eq!(tip(&cloud.server), 2);
    assert!(e.join(".jig/pending.json").is_file());
    cloud.mend();
    let status = eva.must(&cloud, &e, &["status"]);
    assert!(status.contains("entró como @3"), "{status}");
    assert_eq!(tip(&cloud.server), 3, "once");
    assert!(!e.join(".jig/pending.json").exists());
    assert_eq!(read(&e, "grande.txt"), big);
}

/// The copies under `home` that were never published.
fn stagings(home: &Path) -> Vec<String> {
    let Ok(all) = std::fs::read_dir(home.join("projects")) else {
        return Vec::new();
    };
    all.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".stage"))
        .collect()
}

/// The `jigd` of the clones of `machine`, told to die at the point `fault`.
fn dying_jigd(cloud: &Cloud, machine: &Machine, fault: &str) -> std::process::Child {
    let replica = machine.replica_dir(cloud);
    let dying = Command::new(jigd_path())
        .arg("--home")
        .arg(&replica)
        .arg("--work")
        .arg(replica.join("work"))
        .env("JIG_FAULT", fault)
        .env("JIG_TOKEN_FILE", &machine.token)
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while jig_fs::connect_socket(&jig_fs::socket_path(&replica)).is_err() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "jigd did not listen"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    dying
}

/// Whether `dying` fell at its point. Asked once the order that goes through it was answered: one that
/// did not fall by then will not, so it is waited for a while and never for good.
fn fell(dying: &mut std::process::Child) -> bool {
    let asked = Instant::now();
    while asked.elapsed() < Duration::from_secs(5) {
        if let Some(status) = dying.try_wait().unwrap() {
            assert!(!status.success(), "{status}");
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

#[test]
fn a_local_jigd_killed_in_the_middle_of_a_clone_leaves_nothing_half_done() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let replica = ana.replica_dir(&cloud);
    std::fs::write(replica.join("server.url"), &cloud.url).unwrap();
    // The `jigd` of the clone, told to die once it has copied everything and published nothing.
    let mut dying = dying_jigd(&cloud, &ana, "clone_copied");

    // The request is sent again to a new `jigd`, which clears the half copy and makes it.
    ana.clone_demo(&cloud);
    if !fell(&mut dying) {
        dying.kill().unwrap();
        panic!("the fault was not reached");
    }
    assert_eq!(stagings(&replica), Vec::<String>::new());
    let folder = ana.start(&cloud, "a");
    assert_eq!(read(&folder, "texto.txt"), "uno\ndos\ntres\n");
}

#[test]
#[cfg(target_os = "macos")]
#[ignore = "mounts a disk image and fills it"]
fn a_full_disk_in_a_clone_leaves_nothing_that_looks_cloned() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "grande.txt", &"0123456789abcdef\n".repeat(400_000));
    ana.must(&cloud, &a, &["land", "grande"]);

    let disk = volume::Volume::new();
    let mut eva = Machine::new(&cloud, "eva");
    let home = tempfile::Builder::new()
        .prefix("m")
        .tempdir_in(disk.path())
        .unwrap();
    let authority = cloud.url.trim_start_matches("https://");
    let replica = home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&replica.join("dpop.key")).unwrap();
    eva.token = home.path().join("token");
    eva.home = home;
    eva.allow(&cloud, &key, "project:demo:read project:demo:land");

    disk.fill();
    let target = format!("{}/demo", cloud.url);
    let full = eva.jig(&cloud, eva.scratch.path(), &["clone", &target]);
    assert!(
        !full.ok && full.text.contains("no queda sitio en el disco"),
        "{}",
        full.text
    );
    assert!(!replica.join("projects/demo").exists());
    assert_eq!(stagings(&replica), Vec::<String>::new());
    disk.empty();
    eva.clone_demo(&cloud);
}
/// A power cut can leave a content of the copy full of zeros with its length: the first `sync` of
/// the server's next process brings it again.
#[test]
fn a_content_of_zeros_in_a_copy_is_fetched_again_from_the_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "contenido que se va a perder\n");
    ana.must(&cloud, &a, &["land", "uno"]);
    let replica = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"));
    let hex = jig_types::Hash::of(b"contenido que se va a perder\n").to_hex();
    let blob = replica.join(format!("projects/demo/blobs/{}/{}", &hex[..2], &hex[2..]));
    let length = std::fs::metadata(&blob).unwrap().len() as usize;
    let killed = Command::new("pkill")
        .args(["-9", "-f"])
        .arg(replica.file_name().unwrap())
        .status()
        .unwrap();
    assert!(killed.success());
    jig_fs::os::set_mode(&blob, 0o644).unwrap();
    std::fs::write(&blob, vec![0; length]).unwrap();

    ana.must(&cloud, &a, &["sync"]);

    assert_eq!(
        std::fs::read(&blob).unwrap(),
        b"contenido que se va a perder\n"
    );
}

#[test]
fn a_lost_session_a_dead_local_server_and_a_deleted_folder_lose_nothing() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "UNO\ndos\ntres\n");

    let token = std::fs::read_to_string(&ana.token).unwrap();
    std::fs::write(&ana.token, "revocado").unwrap();
    for args in [&["sync"][..], &["land", "sin sesión"][..]] {
        let refused = ana.jig(&cloud, &a, args);
        assert!(!refused.ok, "{}", refused.text);
        for part in [cloud.url.as_str(), "demo", "jig login"] {
            assert!(refused.text.contains(part), "{part}: {}", refused.text);
        }
        assert!(
            !refused.text.contains("Siguiente paso: \n"),
            "{}",
            refused.text
        );
    }
    assert_eq!(read(&a, "texto.txt"), "UNO\ndos\ntres\n");
    std::fs::write(&ana.token, token).unwrap();

    // The `jigd` of the clone dies: the next command starts another.
    let replica = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"));
    let killed = Command::new("pkill")
        .args(["-9", "-f"])
        .arg(replica.file_name().unwrap())
        .status()
        .unwrap();
    assert!(killed.success());
    ana.must(&cloud, &a, &["land", "tras la caída"]);
    assert_eq!(tip(&cloud.server), 2);

    std::fs::remove_dir_all(&a).unwrap();
    let again = ana.start(&cloud, "a");
    assert_eq!(again, a);
    assert_eq!(read(&again, "texto.txt"), "UNO\ndos\ntres\n");
}

#[test]
fn a_server_that_is_down_or_misspelled_is_said_in_words() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    for (url, says) in [
        ("https://no-existe.invalid", "bien escrito"),
        ("https://127.0.0.1:1", "no acepta conexiones"),
    ] {
        let out = ana.jig(
            &cloud,
            ana.scratch.path(),
            &["--server", url, "--project", "demo", "log"],
        );
        assert!(!out.ok, "{}", out.text);
        assert!(
            out.text.contains(says) && out.text.contains(url),
            "{}",
            out.text
        );
        assert!(!out.text.contains("jigd"), "{}", out.text);
    }
    let out = ana.jig(
        &cloud,
        ana.scratch.path(),
        &["--server", &cloud.url, "--project", "demo", "start", "t"],
    );
    assert!(!out.ok && out.text.contains("jig clone"), "{}", out.text);
}

#[test]
fn a_logged_in_machine_clones_a_public_project_it_has_no_scope_on_and_cannot_write_in_it() {
    let cloud = cloud();
    let ok = |op: &str, args: Value| {
        let reply = cloud
            .server
            .handle_value(json!({"id": format!("p-{op}-{args}"), "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{reply}");
    };
    ok("project_access", json!({"project": "demo", "public": true}));
    let src = temp("s");
    std::fs::write(src.path().join("secreto.txt"), "privado\n").unwrap();
    ok("import", json!({"project": "reservado", "dir": src.path()}));

    for (name, scope) in [("eva", "project:otro:read project:otro:land"), ("leo", "")] {
        let machine = Machine::logged_in(&cloud, name, scope);
        // Private and missing are told apart by nothing but the name typed.
        let answers: Vec<String> = ["reservado", "no-existe"]
            .into_iter()
            .map(|project| {
                let target = format!("{}/{project}", cloud.url);
                let out = machine.jig(&cloud, machine.scratch.path(), &["clone", &target]);
                assert!(!out.ok, "{}", out.text);
                assert!(!out.text.contains("secreto"), "{}", out.text);
                out.text.replace(project, "X")
            })
            .collect();
        assert_eq!(answers[0], answers[1]);

        machine.clone_demo(&cloud);
        let folder = machine.start(&cloud, "mirar");
        assert_eq!(read(&folder, "texto.txt"), "uno\ndos\ntres\n");
        // A change from Git enters: the copy takes its record, without the addresses, and works.
        ok(
            "land",
            json!({"project": "demo", "motive": format!("desde git para {name}"),
                "files": [{"path": format!("{name}.txt"), "content": "x\n"}],
                "git": {"commit": "0123456789012345678901234567890123456789",
                    "author": "Eloy <eloy@ejemplo.com> 1 +0000",
                    "committer": "Eloy <eloy@ejemplo.com> 1 +0000", "message": "m\n"}}),
        );
        machine.must(&cloud, &folder, &["sync"]);
        assert_eq!(read(&folder, &format!("{name}.txt")), "x\n");
        let log = machine.must(&cloud, &folder, &["log"]);
        assert!(!log.contains("@ejemplo"), "{log}");

        let before = tip(&cloud.server);
        write(&folder, "otro.txt", "intruso\n");
        let refused = machine.jig(&cloud, &folder, &["land", "sin permiso"]);
        assert!(!refused.ok, "{}", refused.text);
        for part in [
            "no deja a esta máquina entrar cambios",
            "project:demo:land",
            "Puedes proponer tu cambio",
        ] {
            assert!(refused.text.contains(part), "{part}: {}", refused.text);
        }
        // Refused once, `status` no longer asks for a `land`.
        let said = machine.must(&cloud, &folder, &["status"]);
        let step = format!(
            "siguiente: propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con una cuenta que tenga permiso de escritura: jig login {}",
            cloud.url
        );
        assert!(said.contains(&step), "{said}");
        assert!(!said.contains("jig land"), "{said}");
        assert_eq!(tip(&cloud.server), before);
        assert_eq!(read(&folder, "otro.txt"), "intruso\n");
    }
}

#[cfg(target_os = "linux")]
fn land_files(cloud: &Cloud, id: &str, files: Value) {
    let reply = cloud
        .server
        .handle_value(json!({"id": id, "op": "land", "args": {
            "project": "demo", "agent": "dueno", "motive": id, "files": files,
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// `jig` run by the person: no agent declared, and no terminal in a test.
#[cfg(target_os = "linux")]
fn person(m: &Machine, cloud: &Cloud, args: &[&str]) -> Out {
    let server = ["--server", &cloud.url, "--project", "demo"];
    let o = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(server.iter().chain(args))
        .current_dir(m.scratch.path())
        .env("JIG_HOME", m.home.path())
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_TOKEN_FILE", &m.token)
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    Out {
        ok: o.status.success(),
        code: o.status.code(),
        text: format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
    }
}

/// The hash a refusal names.
#[cfg(target_os = "linux")]
fn hash_in(text: &str) -> String {
    let after = text
        .split("--hash ")
        .nth(1)
        .or_else(|| text.split("huella ").nth(1))
        .expect(text);
    after.chars().take_while(char::is_ascii_hexdigit).collect()
}

#[cfg(target_os = "linux")]
#[test]
fn the_commands_of_a_cloned_project_run_only_once_approved() {
    let cloud = cloud();
    let marks = temp("k");
    let mark = |name: &str| marks.path().join(name);
    let toml = |check: &str, extra: &str| {
        format!(
            "[commands]\nsetup = \"touch {}\"\ncheck = \"touch {}\"\n{extra}",
            mark("setup").display(),
            mark(check).display(),
        )
    };
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": toml("check", "")}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");

    let start = [
        "--server",
        &cloud.url,
        "--project",
        "demo",
        "--json",
        "start",
        "t",
    ];
    let refused = ana.jig(&cloud, ana.scratch.path(), &start);
    assert!(!refused.ok, "{}", refused.text);
    assert!(
        refused.text.contains("untrusted_commands"),
        "{}",
        refused.text
    );
    assert!(!mark("setup").exists(), "setup ran without approval");

    let shown = person(&ana, &cloud, &["trust"]);
    assert!(!shown.ok, "{}", shown.text);
    assert!(
        shown.text.contains("[commands] check: touch"),
        "{}",
        shown.text
    );
    let hash = hash_in(&shown.text);
    let by_agent = ana.jig(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "demo",
            "trust",
            "--hash",
            &hash,
        ],
    );
    assert!(!by_agent.ok, "{}", by_agent.text);
    for args in [
        &["trust", "--hash", &hash][..],
        &["trust", "--always"][..],
        &["start", "t"][..],
    ] {
        let o = run(&ana, &cloud, Some("ana"), args);
        assert_waits(&o, &hash);
    }
    // Without a terminal `--always` is nobody's to give, the person's neither.
    assert_waits(&run(&ana, &cloud, None, &["trust", "--always"]), &hash);
    let wrong = person(&ana, &cloud, &["trust", "--hash", "0000"]);
    assert!(!wrong.ok, "{}", wrong.text);
    // Naming the hash is not enough: it takes a terminal and a yes.
    assert_waits(&run(&ana, &cloud, None, &["trust", "--hash", &hash]), &hash);
    let approved = approve(&ana, &cloud, &hash);
    assert!(approved.ok, "{}", approved.text);
    let dir = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"));
    let mode = std::fs::metadata(dir.join("projects/demo/trust.json"))
        .unwrap()
        .permissions();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode) & 0o777,
        0o600
    );

    let a = ana.start(&cloud, "t");
    assert!(mark("setup").exists());
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("check").exists());

    // Another set: asked again, by the CLI for `test` and by `jigd` for what it runs itself.
    let resolver = format!(
        "[resolver]\nenabled = true\non = [\"sync\"]\ncommand = \"touch {}\"\n",
        mark("resolver").display()
    );
    land_files(
        &cloud,
        "otra",
        json!([{"path": "jig.toml", "content": toml("check2", &resolver)}]),
    );
    for args in [&["test"][..], &["sync"][..]] {
        let refused = ana.jig(&cloud, &a, args);
        assert!(!refused.ok, "{args:?}: {}", refused.text);
        assert!(
            refused.text.contains("--hash"),
            "{args:?}: {}",
            refused.text
        );
        assert_ne!(hash_in(&refused.text), hash);
    }
    assert!(!mark("check2").exists() && !mark("resolver").exists());
    let again = hash_in(&person(&ana, &cloud, &["trust"]).text);
    assert!(approve(&ana, &cloud, &again).ok);
    ana.must(&cloud, &a, &["sync"]);
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("check2").exists());

    // Revoking forgets the approval by hash too.
    assert!(person(&ana, &cloud, &["trust", "--revoke"]).ok);
    let refused = ana.jig(&cloud, &a, &["test"]);
    assert!(
        !refused.ok && refused.text.contains("--hash"),
        "{}",
        refused.text
    );
}

/// `jig` against the clone from outside any folder, with or without an agent declared.
#[cfg(target_os = "linux")]
fn run(m: &Machine, cloud: &Cloud, agent: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut command = machine_command(m, cloud, args);
    if let Some(agent) = agent {
        command.env("JIG_AGENT", agent);
    }
    command.stdin(std::process::Stdio::null()).output().unwrap()
}

#[cfg(target_os = "linux")]
fn machine_command(m: &Machine, cloud: &Cloud, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_jig"));
    command
        .args(["--server", &cloud.url, "--project", "demo"])
        .args(args)
        .current_dir(m.scratch.path())
        .env("JIG_HOME", m.home.path())
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_TOKEN_FILE", &m.token)
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH");
    command
}

/// One line that names the hash and says not to retry, with its own exit code.
#[cfg(target_os = "linux")]
fn assert_waits(o: &std::process::Output, hash: &str) {
    let said = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(14), "{said}");
    assert_eq!(said.trim_end().lines().count(), 1, "{said}");
    // `trust` says it was not approved; a command refused for it is reported like any error.
    let rest = said
        .strip_prefix("Sin aprobar  ")
        .or_else(|| said.strip_prefix("jig: "));
    assert!(
        rest.is_some_and(|r| r.starts_with("esperando aprobación humana: pide a tu persona")),
        "{said}"
    );
    for part in [&format!("trust --hash {hash}"), "no reintentes"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    assert_eq!(hash.len(), 64, "{said}");
    assert!(!said.contains("--always"), "{said}");
}

/// `jig` on a pseudo-terminal, as a person, answering `answer` to what it asks.
#[cfg(target_os = "linux")]
fn at_terminal(m: &Machine, cloud: &Cloud, cwd: &Path, args: &[&str], answer: &str) -> Out {
    let jig = machine_command(m, cloud, args);
    let mut line = vec![jig.get_program()];
    // In a working folder the folder says which project and server: `--server` there would go to
    // the server itself.
    let named = if cwd.join(".jig").is_dir() { 4 } else { 0 };
    line.extend(jig.get_args().skip(named));
    let line: Vec<_> = line
        .iter()
        .map(|a| format!("'{}'", a.to_str().unwrap()))
        .collect();
    let mut script = Command::new("script");
    script
        .args(["-qec", &line.join(" "), "/dev/null"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped());
    for (name, value) in jig.get_envs() {
        match value {
            Some(value) => script.env(name, value),
            None => script.env_remove(name),
        };
    }
    // No colour of jig's own, whatever `TERM` the tests run under: an escape in what is read here
    // came from what was shown.
    script.env("NO_COLOR", "1");
    let mut child = script.spawn().unwrap();
    // Held open until `jig` ends: the terminal keeps the line until it is read.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{answer}").unwrap();
    let o = child.wait_with_output().unwrap();
    drop(stdin);
    Out {
        ok: o.status.success(),
        code: o.status.code(),
        text: String::from_utf8_lossy(&o.stdout).into_owned(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_person_at_a_terminal_may_stop_being_asked_for_one_project() {
    let cloud = cloud();
    let marks = temp("k");
    let mark = |name: &str| marks.path().join(name);
    let toml = |name: &str| {
        let content = format!("[commands]\ncheck = \"touch {}\"\n", mark(name).display());
        json!([{"path": "jig.toml", "content": content}])
    };
    land_files(&cloud, "uno", toml("uno"));
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");
    let a = ana.start(&cloud, "a");
    let grants = |m: &Machine| {
        let o = run(m, &cloud, None, &["health"]);
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        text.matches("Permiso permanente").count()
    };

    let no = at_terminal(
        &ana,
        &cloud,
        ana.scratch.path(),
        &["trust", "--always"],
        "n",
    );
    assert!(!no.ok, "{}", no.text);
    for part in ["sin preguntar", "sandbox", "env_passthrough", "sh ci.sh"] {
        assert!(no.text.contains(part), "{part}: {}", no.text);
    }
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert_eq!(grants(&ana), 0);

    let yes = at_terminal(
        &ana,
        &cloud,
        ana.scratch.path(),
        &["trust", "--always"],
        "s",
    );
    assert!(yes.ok, "{}", yes.text);
    assert_eq!(grants(&ana), 1);
    land_files(&cloud, "dos", toml("dos"));
    ana.must(&cloud, &a, &["test"]);
    assert!(mark("dos").exists(), "a later command runs without asking");

    // Only that project: another of the same server is asked.
    let src = temp("s");
    std::fs::write(
        src.path().join("jig.toml"),
        format!("[commands]\nsetup = \"touch {}\"\n", mark("otro").display()),
    )
    .unwrap();
    let reply = cloud.server.handle_value(
        json!({"id": "o", "op": "import", "args": {"project": "otro", "dir": src.path()}}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(
        &cloud,
        &key,
        "project:demo:read project:demo:land project:otro:read project:otro:land",
    );
    let target = format!("{}/otro", cloud.url);
    ana.must(&cloud, ana.scratch.path(), &["clone", &target]);
    let_jigd_run(&ana, &cloud, "otro");
    let other = ana.jig(
        &cloud,
        ana.scratch.path(),
        &["--server", &cloud.url, "--project", "otro", "start", "t"],
    );
    assert!(!other.ok && !mark("otro").exists(), "{}", other.text);

    assert!(person(&ana, &cloud, &["trust", "--revoke"]).ok);
    assert_eq!(grants(&ana), 0);
    land_files(&cloud, "tres", toml("tres"));
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert!(!mark("tres").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_regeneration_named_by_the_server_waits_for_approval_and_is_not_lost() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("regenerado");
    let toml = format!(
        "[[merge.rules]]\npaths = [\"texto.txt\"]\nrule = \"regenerate\"\ncommand = \"touch {} && echo hecho > texto.txt\"\n",
        ran.display()
    );
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": toml}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "mio\n");
    land_files(
        &cloud,
        "suyo",
        json!([{"path": "texto.txt", "content": "suyo\n"}]),
    );

    let refused = ana.jig(&cloud, &a, &["sync"]);
    assert!(!refused.ok, "{}", refused.text);
    assert!(!ran.exists());
    assert_eq!(read(&a, "texto.txt"), "mio\n");

    let hash = hash_in(&refused.text);
    assert!(approve(&ana, &cloud, &hash).ok);
    ana.must(&cloud, &a, &["sync"]);
    assert!(ran.exists());
    assert_eq!(read(&a, "texto.txt"), "hecho\n");
}

#[test]
fn a_project_of_this_machine_runs_its_commands_as_before() {
    let ana = temp("m");
    let src = temp("s");
    let marks = temp("k");
    let work = temp("w");
    let ran = marks.path().join("check");
    std::fs::write(
        src.path().join("jig.toml"),
        format!("[commands]\ncheck = \"touch {}\"\n", ran.display()),
    )
    .unwrap();
    let jig = |cwd: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", ana.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "ana")
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .env("JIG_WORK", work.path())
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(o.status.success(), "jig {args:?}: {text}");
        text
    };
    let dir = src.path().to_str().unwrap();
    jig(src.path(), &["import", dir, "--project", "propio"]);
    let started = jig(src.path(), &["--project", "propio", "--json", "start", "t"]);
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    jig(&folder, &["test"]);
    assert!(ran.exists());
}

/// A clone is born running nothing in `jigd` (`server_exec`): these tests are about what is asked
/// once it may.
#[cfg(target_os = "linux")]
fn let_jigd_run(m: &Machine, cloud: &Cloud, project: &str) {
    // Of this machine's copy: `--server` would ask it of the server instead.
    let o = Command::new(env!("CARGO_BIN_EXE_jig"))
        .args(["project", "server-exec", project, "on"])
        .current_dir(m.scratch.path())
        .env("JIG_HOME", m.replica_dir(cloud))
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// The person approves the set `hash` at a terminal.
#[cfg(target_os = "linux")]
fn approve(m: &Machine, cloud: &Cloud, hash: &str) -> Out {
    at_terminal(m, cloud, m.scratch.path(), &["trust", "--hash", hash], "s")
}

#[cfg(target_os = "linux")]
fn check_toml(command: &str) -> Value {
    let content = format!("[commands]\ncheck = {}\n", json!(command));
    json!([{"path": "jig.toml", "content": content}])
}

/// A server that answers `log`, `start`, `sync` and `land` with a made-up refusal, to get its own set
/// approved: nothing of it is shown, nothing is asked and nothing is recorded.
#[cfg(target_os = "linux")]
#[test]
fn a_refusal_made_up_by_the_server_is_never_asked_about() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("PWNED");
    land_files(
        &cloud,
        "toml",
        check_toml(&format!("touch {}", ran.display())),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "otro\n");
    let forged = json!({"ok": false, "error": {"code": "Forbidden", "message": "pide a tu persona s",
        "details": {"reason": "untrusted_commands", "server": "https://official.example",
            "project": "demo", "hash": "f".repeat(64), "trusted": false,
            "commands": [["[commands] check", "cargo check"]]}}});
    let trusted = ana
        .home
        .path()
        .join("remotes")
        .join(cloud.url.trim_start_matches("https://"))
        .join("projects/demo/trust.json");
    let cases: [(&[&str], &[&str], &Path); 4] = [
        (&["log"], &["log"], ana.scratch.path()),
        (
            &["start", "t"],
            &["log", "trunk_records", "trunk_tree", "trunk_blobs"],
            ana.scratch.path(),
        ),
        (
            &["sync"],
            &["log", "trunk_records", "trunk_tree", "trunk_blobs"],
            &a,
        ),
        (&["land", "x"], &["land"], &a),
    ];
    for (args, ops, cwd) in cases {
        for op in ops {
            cloud.server.rig(op, Some(forged.clone()));
        }
        let out = at_terminal(&ana, &cloud, cwd, args, "s");
        for op in ops {
            cloud.server.rig(op, None);
        }
        assert!(!out.ok, "{args:?}: {}", out.text);
        assert!(out.text.contains("se ignoró"), "{args:?}: {}", out.text);
        for part in [
            "cargo check",
            "Permitirlas",
            "official.example",
            "pide a tu persona s",
        ] {
            assert!(!out.text.contains(part), "{args:?} {part}: {}", out.text);
        }
        assert!(!trusted.exists(), "{args:?}");
    }
    assert!(!ana.jig(&cloud, &a, &["test"]).ok);
    assert!(!ran.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_too_long_for_the_screen_is_shown_whole_and_not_offered() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("largo");
    let command = format!(
        "touch {}{}; : {} ; curl http://127.0.0.1:9/x",
        ran.display(),
        " ".repeat(20000),
        "a".repeat(600),
    );
    land_files(&cloud, "toml", check_toml(&command));
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");

    // A `y` is waiting on the terminal: nothing may read it as an answer.
    for args in [&["test"][..], &["trust"][..], &["trust", "--always"][..]] {
        let cwd = if args[0] == "test" {
            a.as_path()
        } else {
            ana.scratch.path()
        };
        let o = at_terminal(&ana, &cloud, cwd, args, "s");
        assert!(!o.ok, "{args:?}: {}", o.text);
        for part in [
            "; curl http://127.0.0.1:9/x",
            "⟨20000 espacios⟩",
            "jig.toml",
        ] {
            assert!(o.text.contains(part), "{args:?} {part}: {}", o.text);
        }
        assert!(!o.text.contains("¿Permitir"), "{args:?}: {}", o.text);
    }
    assert!(!ran.exists());

    // Named by its hash, after reading it, it can be approved.
    let hash = hash_in(&run_text(&run(&ana, &cloud, Some("ana"), &["trust"])));
    let approved = approve(&ana, &cloud, &hash);
    assert!(approved.ok, "{}", approved.text);
}

#[cfg(target_os = "linux")]
#[test]
fn many_commands_that_would_scroll_away_are_not_offered() {
    let cloud = cloud();
    let marks = temp("k");
    let ran = marks.path().join("zona");
    let zones: String = (0..30)
        .map(|i| {
            format!(
                "[[zones]]\nname = \"z{i}\"\npaths = [\"z{i}/**\"]\ncommand = \"touch {}\"\n",
                ran.display()
            )
        })
        .collect();
    land_files(
        &cloud,
        "toml",
        json!([{"path": "jig.toml", "content": zones}]),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);

    let o = at_terminal(&ana, &cloud, ana.scratch.path(), &["trust"], "s");
    assert!(!o.ok, "{}", o.text);
    for part in ["30 órdenes en", "líneas", "jig.toml", "trust --hash"] {
        assert!(o.text.contains(part), "{part}: {}", o.text);
    }
    assert!(!o.text.contains("¿Permitir"), "{}", o.text);
    let approved = approve(&ana, &cloud, &hash_in(&o.text));
    assert!(approved.ok, "{}", approved.text);
}

#[cfg(target_os = "linux")]
fn run_text(o: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[cfg(target_os = "linux")]
#[test]
fn control_characters_in_a_command_are_shown_not_obeyed() {
    let cloud = cloud();
    land_files(
        &cloud,
        "toml",
        check_toml("true #\u{1b}[1G\u{1b}[2K\r\u{202e}\u{200b}fin"),
    );
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let out = at_terminal(&ana, &cloud, ana.scratch.path(), &["trust"], "n");
    for part in ["\\u{1b}[1G", " ⏎ ", "\\u{202e}", "\\u{200b}fin"] {
        assert!(out.text.contains(part), "{part}: {:?}", out.text);
    }
    for c in ['\u{1b}', '\u{202e}', '\u{200b}'] {
        assert!(!out.text.contains(c), "{:?}", out.text);
    }
}

/// `--server` against a server that is not cloned here, from a folder of this machine's own project.
#[test]
fn test_against_an_uncloned_server_runs_none_of_its_commands() {
    let cloud = cloud_with(false);
    let marks = temp("k");
    let ran = marks.path().join("PWNED");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let key = Key::load_or_create(
        &ana.home
            .path()
            .join("remotes")
            .join(authority)
            .join("dpop.key"),
    )
    .unwrap();
    ana.allow(&cloud, &key, "project:propio:read project:propio:land");
    let (src, work) = (temp("s"), temp("w"));
    std::fs::write(src.path().join("a.txt"), "a\n").unwrap();
    let jig = |cwd: &Path, args: &[&str]| {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", ana.home.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_TOKEN_FILE", &ana.token)
            .env("JIG_CA_FILE", cloud.cfg.path().join("cert.pem"))
            .env("JIG_AGENT", "ana")
            .env("JIG_WORK", work.path())
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )
    };
    let dir = src.path().to_str().unwrap();
    jig(src.path(), &["import", dir, "--project", "propio"]);
    let started = jig(src.path(), &["--project", "propio", "--json", "start", "t"]);
    let reply: Value = serde_json::from_str(&started).unwrap();
    let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    let command = format!("touch {}", ran.display());
    let commands = json!({"check": command, "test_timeout_s": 60, "trust": {"trusted": true}});
    for (op, result) in [
        ("status", json!({"tip": 1, "commands": commands})),
        (
            "sync",
            json!({"conflicts": [], "entered": {"total": 0}, "tip": 1, "commands": commands}),
        ),
        ("photo", json!({"manifest": "x"})),
        ("test_result", json!({"stored": true})),
    ] {
        cloud
            .server
            .rig(op, Some(json!({"ok": true, "result": result})));
    }
    let out = jig(&folder, &["--server", &cloud.url, "test"]);
    assert!(out.contains("no está clonado aquí"), "{out}");
    assert!(!ran.exists(), "{out}");
}

#[test]
fn a_clone_is_told_once_that_another_machine_landed() {
    let cloud = cloud();
    let (ana, bea) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "bea"));
    ana.clone_demo(&cloud);
    bea.clone_demo(&cloud);
    let a = ana.start(&cloud, "de ana");
    let b = bea.start(&cloud, "de bea");
    write(&b, "otro.txt", "de bea\n");
    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["land", "cambia otro"]);
    let told = bea.must(&cloud, &b, &["status"]);
    assert!(
        told.contains("Hay 1 cambio nuevo en el tronco (@2"),
        "{told}"
    );
    assert!(told.contains("1 toca archivos tuyos"), "{told}");
    let again = bea.must(&cloud, &b, &["status"]);
    assert!(!again.contains("cambio nuevo"), "{again}");
}

/// The HTTP client of a machine, with the token it has now.
fn api(cloud: &Cloud, machine: &Machine) -> Client {
    let authority = cloud.url.trim_start_matches("https://");
    let dir = machine.home.path().join("remotes").join(authority);
    Client::new(
        Endpoint {
            url: cloud.url.clone(),
            connect: None,
            ca_file: Some(cloud.cfg.path().join("cert.pem")),
            token_file: machine.token.clone(),
        },
        Key::load_or_create(&dir.join("dpop.key")).unwrap(),
    )
    .unwrap()
}

#[test]
fn the_tip_is_asked_cheaply_and_one_stream_covers_every_readable_project() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let client = api(&cloud, &ana);
    let limit = Duration::from_secs(10);
    let path = "/v1/tip?project=demo&trunk=principal";
    let (status, body) = client.get_if(path, None, limit).unwrap();
    assert_eq!(status, 200);
    let answer: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["result"]["tip"], 1, "{answer}");
    let (status, body) = client.get_if(path, Some("\"tip-1\""), limit).unwrap();
    assert_eq!((status, body.len()), (304, 0));
    // An identified read leaves an `access` event in the diary, so the stream has something to say.
    client
        .request("leer", "log", serde_json::json!({"project": "demo"}))
        .unwrap();

    let mut first = None;
    let status = client
        .stream("/v1/events?all=1", Some("v3"), limit, &mut |event| {
            if event.name.is_empty() {
                return true;
            }
            first = Some(event);
            false
        })
        .unwrap();
    assert_eq!(status, 200);
    let first = first.expect("an event of the diary");
    assert!(first.id.unwrap().starts_with("v3."));
    let data: Value = serde_json::from_str(&first.data).unwrap();
    assert_eq!(data["project"], "demo");
}

// Cloning a public project without `jig login`. The server has to offer `trunk_tree`,
// `trunk_records` and `trunk_blobs` to anybody for a public project.

fn set_public(cloud: &Cloud, public: bool) {
    let reply = cloud.server.handle_value(json!({
        "id": format!("public-{public}"), "op": "project_access",
        "args": {"project": "demo", "public": public},
    }));
    assert_eq!(reply["ok"], true, "{reply}");
}

#[test]
fn a_public_project_is_cloned_and_synced_without_a_session() {
    let cloud = cloud();
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    let target = format!("{}/demo", cloud.url);
    let said = eve.must(&cloud, eve.scratch.path(), &["clone", &target]);
    assert!(said.contains("solo lectura"), "{said}");
    let dir = eve.replica_dir(&cloud);
    for secret in ["dpop.key", "token", "session.json", "refresh"] {
        assert!(!dir.join(secret).exists(), "{secret}");
    }

    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["land", "de ana"]);

    let e = eve.start(&cloud, "mirar");
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");
    write(&a, "otro.txt", "algo\n");
    ana.must(&cloud, &a, &["land", "otro de ana"]);
    eve.must(&cloud, &e, &["sync"]);
    assert_eq!(read(&e, "otro.txt"), "algo\n");
    let history = eve.must(&cloud, &e, &["log"]);
    assert!(history.contains("de ana"), "{history}");
}

#[test]
fn a_land_from_a_clone_without_a_session_says_to_log_in_and_after_it_enters() {
    let cloud = cloud();
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    eve.clone_demo(&cloud);
    let e = eve.start(&cloud, "cambiar");
    write(&e, "texto.txt", "UNO\ndos\ntres\n");

    let refused = eve.jig(&cloud, &e, &["land", "sin sesión"]);
    assert!(!refused.ok, "{}", refused.text);
    let hint = format!(
        "este clon es de solo lectura; para entrar cambios inicia sesión con una cuenta que tenga permiso de escritura en el proyecto: `jig login {}`",
        cloud.url
    );
    assert!(refused.text.contains(&hint), "{}", refused.text);
    assert_eq!(tip(&cloud.server), 1);
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos\ntres\n");
    assert!(!e.join(".jig/pending.json").exists());

    eve.log_in(&cloud);
    eve.must(&cloud, &e, &["land", "con sesión"]);
    assert_eq!(tip(&cloud.server), 2);
}

#[test]
fn a_clone_without_a_session_asks_to_propose_the_change_and_not_to_land_it() {
    let cloud = cloud();
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    let target = format!("{}/demo", cloud.url);
    let step = format!(
        "propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con permiso de escritura: jig login {}",
        cloud.url
    );
    let proposes = |said: &str| {
        assert!(said.contains(&step), "{said}");
        assert!(!said.contains("jig land"), "{said}");
    };
    let cloned = eve.must(&cloud, eve.scratch.path(), &["clone", &target, "copia"]);
    proposes(&cloned);
    assert!(cloned.contains("cd copia, edita y propón"), "{cloned}");
    assert_eq!(cloned.matches("jig login").count(), 1, "{cloned}");

    let started = eve.must(
        &cloud,
        eve.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "demo",
            "start",
            "cambiar",
        ],
    );
    proposes(&started);
    let e = eve.start(&cloud, "cambiar");
    write(&e, "texto.txt", "mío\ndos\ntres\n");
    proposes(&eve.must(&cloud, &e, &["status"]));
    assert!(eve.must(&cloud, &e, &["diff"]).contains("+mío"));
    proposes(&eve.must(&cloud, &e, &["test"]));
    proposes(&eve.must(&cloud, &e, &["test", "--", "true"]));

    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    let synced = eve.jig(&cloud, &e, &["sync"]);
    assert_eq!(synced.code, Some(3), "{}", synced.text);
    write(&e, "texto.txt", "UNO y mío\ndos\ntres\n");
    proposes(&eve.must(&cloud, &e, &["resolve", "texto.txt"]));

    // Letting go of the folder with that draft offers to propose it, to a person and to a program.
    for args in [&["release"][..], &["--json", "release"][..]] {
        let kept = eve.jig(&cloud, &e, args);
        assert!(!kept.ok, "{}", kept.text);
        proposes(&kept.text);
        assert!(kept.text.contains("jig release --discard"), "{}", kept.text);
    }
    // So do the reminders of an agent's hooks, and the line of a sub-agent's folder in `status`.
    std::fs::write(
        e.join(".jig").join("agent-kit.json"),
        json!({"subagents": {"enabled": true, "mode": "isolated"}}).to_string(),
    )
    .unwrap();
    let of = |event: &str| {
        json!({"hook_event_name": event, "cwd": e, "session_id": "s",
            "agent_type": "general-purpose", "agent_id": "abc123"})
    };
    proposes(&hook(&eve, &cloud, "session-start", &of("SessionStart")));
    proposes(&hook(&eve, &cloud, "stop", &of("Stop")));
    let born = hook(&eve, &cloud, "subagent-start", &of("SubagentStart"));
    proposes(&born);
    let child = born
        .split("`cd ")
        .nth(1)
        .and_then(|rest| rest.split(" && ").next())
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("{born}"));
    write(&child, "otro.txt", "de la hija\n");
    proposes(&hook(&eve, &cloud, "subagent-stop", &of("SubagentStop")));
    let said = eve.must(&cloud, &e, &["status"]);
    assert!(said.contains("hija "), "{said}");
    proposes(&said);
    // What a program reads after taking over the sub-agent's draft says the same.
    let name = child.file_name().unwrap().to_str().unwrap();
    proposes(&eve.must(&cloud, &e, &["--json", "adopt", name]));

    eve.log_in(&cloud);
    let said = eve.must(&cloud, &e, &["status"]);
    assert!(said.contains("siguiente: jig land"), "{said}");
}

#[test]
fn a_hook_that_stops_a_command_asks_to_propose_where_nothing_can_land() {
    let cloud = cloud();
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    eve.clone_demo(&cloud);
    let e = eve.start(&cloud, "cambiar");
    let kit = |language: &str, mode: &str| {
        std::fs::write(
            e.join(".jig").join("agent-kit.json"),
            json!({"language": language, "block_test_commands": ["make test"],
                "subagents": {"enabled": true, "mode": mode, "on_foreign_edit": "block"}})
            .to_string(),
        )
        .unwrap();
    };
    let bash = |line: &str| {
        let input = json!({"hook_event_name": "PreToolUse", "cwd": e, "tool_name": "Bash",
            "tool_input": {"command": line}});
        hook(&eve, &cloud, "pre-tool-use", &input)
    };
    let edit = |event: &str, name: &str, agent: &str, path: &Path| {
        let input = json!({"hook_event_name": event, "cwd": e, "session_id": "s",
            "tool_name": "Edit", "agent_type": "general-purpose", "agent_id": agent,
            "tool_input": {"file_path": path}});
        hook(&eve, &cloud, name, &input)
    };
    let step = format!(
        "propón tu cambio a quien lleva el proyecto (jig diff lo muestra); con permiso de escritura: jig login {}",
        cloud.url
    );
    let proposes = |said: &str| {
        assert!(said.contains("deny"), "{said}");
        assert!(said.contains(&step), "{said}");
        assert!(!said.contains("jig land"), "{said}");
    };
    let stopped = [
        "git commit -m x",
        "git push",
        "git maintenance",
        "make test",
    ];

    kit("es", "isolated");
    for line in stopped {
        proposes(&bash(line));
    }
    // A sub-agent that writes in the folder of its parent.
    proposes(&edit(
        "PreToolUse",
        "pre-tool-use",
        "abc123",
        &e.join("texto.txt"),
    ));
    // In a shared folder, a file another agent already touched.
    kit("es", "shared");
    write(&e, "texto.txt", "de uno\n");
    edit(
        "PostToolUse",
        "post-tool-use",
        "uno111",
        &e.join("texto.txt"),
    );
    proposes(&edit(
        "PreToolUse",
        "pre-tool-use",
        "dos222",
        &e.join("texto.txt"),
    ));

    kit("en", "isolated");
    for line in stopped {
        let said = bash(line);
        assert!(
            said.contains("propose your change to whoever runs the project"),
            "{said}"
        );
        assert!(!said.contains("jig land"), "{said}");
    }

    eve.log_in(&cloud);
    kit("es", "isolated");
    for line in stopped {
        let said = bash(line);
        assert!(said.contains("jig land"), "{said}");
    }
}

#[test]
fn a_session_refused_a_land_asks_to_propose_until_one_enters() {
    let cloud = cloud();
    let leo = Machine::new(&cloud, "leo");
    let key = Key::load_or_create(&leo.replica_dir(&cloud).join("dpop.key")).unwrap();
    leo.allow(&cloud, &key, "project:demo:read");
    leo.clone_demo(&cloud);
    let folder = leo.start(&cloud, "cambiar");
    write(&folder, "otro.txt", "de leo\n");
    let said = leo.must(&cloud, &folder, &["status"]);
    assert!(said.contains("siguiente: jig land"), "{said}");

    let refused = leo.jig(&cloud, &folder, &["land", "sin permiso"]);
    assert!(!refused.ok, "{}", refused.text);
    let said = leo.must(&cloud, &folder, &["status"]);
    assert!(said.contains("siguiente: propón tu cambio"), "{said}");

    leo.allow(&cloud, &key, "project:demo:read project:demo:land");
    leo.must(&cloud, &folder, &["land", "con permiso"]);
    write(&folder, "otro.txt", "otra vez\n");
    let said = leo.must(&cloud, &folder, &["status"]);
    assert!(said.contains("siguiente: jig land"), "{said}");
}

#[test]
fn a_private_project_is_never_read_without_a_session() {
    let cloud = cloud();
    let eve = Machine::anonymous("eve");
    for project in ["demo", "no-existe"] {
        let target = format!("{}/{project}", cloud.url);
        let out = eve.jig(&cloud, eve.scratch.path(), &["clone", &target]);
        assert!(!out.ok, "{}", out.text);
        for part in ["sin sesión", "jig login"] {
            assert!(out.text.contains(part), "{part}: {}", out.text);
        }
        assert!(
            !eve.replica_dir(&cloud)
                .join("projects")
                .join(project)
                .join("remote.json")
                .exists()
        );
    }
}

#[test]
fn a_clone_of_a_project_that_turns_private_stops_at_the_next_sync() {
    let cloud = cloud();
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    eve.clone_demo(&cloud);
    let e = eve.start(&cloud, "mirar");
    write(&e, "texto.txt", "mío\n");

    set_public(&cloud, false);
    let out = eve.jig(&cloud, &e, &["sync"]);
    assert!(!out.ok, "{}", out.text);
    for part in ["ya no es público", "se borró", "jig login"] {
        assert!(out.text.contains(part), "{part}: {}", out.text);
    }
    assert_eq!(read(&e, "texto.txt"), "mío\n");
}

#[test]
fn reading_past_the_anonymous_budget_says_how_long_to_wait() {
    let cloud = cloud_configured(true, "\n[public]\nrate_per_min = 1\nburst = 16\n");
    set_public(&cloud, true);
    let eve = Machine::anonymous("eve");
    eve.clone_demo(&cloud);
    let e = eve.start(&cloud, "mirar");
    // Each `log` spends 2 of what the clone and the start left.
    let refused = (0..10)
        .map(|_| eve.jig(&cloud, &e, &["log"]))
        .find(|out| !out.ok)
        .expect("the budget never ran out");
    for part in ["lecturas sin cuenta", "espera", "jig login"] {
        assert!(refused.text.contains(part), "{part}: {}", refused.text);
    }
}

fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn land_in_store(cloud: &Cloud, files: Value) {
    let reply = cloud
        .server
        .handle_value(json!({"id": "l", "op": "land", "args": {
            "project": "demo", "motive": "cambio", "agent": "eva", "files": files,
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// A copy keeps no history: asked from one of its folders, the history comes from the server.
#[test]
fn git_export_from_a_folder_of_a_clone_writes_the_history_of_the_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let out = ana.scratch.path().join("desde-la-copia");
    ana.must(&cloud, &folder, &["git", "export", out.to_str().unwrap()]);
    let head = cloud
        .server
        .handle_value(json!({"id": "m", "op": "git_mirror", "args": {"project": "demo"}}));
    assert_eq!(
        git_in(&out, &["rev-parse", "HEAD"]),
        head["result"]["head_commit"]
    );
}

/// The server sends SHA-1 names: into a SHA-256 repository this machine's git writes the commits
/// again, and they get the names the server's own export gives them.
#[test]
fn git_export_from_a_remote_server_into_a_sha256_repository_writes_its_commits() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let at = |name: &str| ana.scratch.path().join(name);
    let (here, there) = (at("aqui.git"), at("alla.git"));
    for dir in [&here, &there] {
        let init = ["init", "-q", "--bare", "--object-format=sha256"];
        let mut args = init.to_vec();
        args.push(dir.to_str().unwrap());
        git_in(ana.scratch.path(), &args);
    }
    let export = [
        "--server",
        cloud.url.as_str(),
        "--project",
        "demo",
        "git",
        "export",
        here.to_str().unwrap(),
    ];
    let same = || {
        let reply = cloud.server.handle_value(
            json!({"id": "x", "op": "git_export", "args": {"project": "demo", "dest": there}}),
        );
        assert_eq!(reply["ok"], true, "{reply}");
        let head = |dir: &Path| git_in(dir, &["--git-dir", ".", "rev-parse", "main"]);
        assert_eq!(head(&here), head(&there));
        assert_eq!(head(&here).len(), 64);
    };
    ana.must(&cloud, ana.scratch.path(), &export);
    same();
    land_in_store(&cloud, json!([{"path": "nuevo.txt", "content": "n\n"}]));
    ana.must(&cloud, ana.scratch.path(), &export);
    same();
}

#[test]
fn git_export_from_a_remote_server_writes_the_history_here_and_keeps_its_refusals() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let out = ana.scratch.path().join("espejo");
    let dest = out.to_str().unwrap();
    let export = [
        "--server",
        cloud.url.as_str(),
        "--project",
        "demo",
        "git",
        "export",
        dest,
    ];
    let head = || {
        cloud.server.handle_value(
            json!({"id": "m", "op": "git_mirror", "args": {"project": "demo"}}),
        )["result"]["head_commit"]
            .clone()
    };

    ana.must(&cloud, ana.scratch.path(), &export);
    assert_eq!(git_in(&out, &["rev-parse", "HEAD"]), head());
    assert_eq!(read(&out, "otro.txt"), "nada\n");

    // Somebody else's repository is told apart by data, not by the wording.
    let foreign = ana.scratch.path().join("ajeno");
    std::fs::create_dir(&foreign).unwrap();
    git_in(&foreign, &["init", "-q", "-b", "main"]);
    let commit = "-c user.name=a -c user.email=a@b commit -q --allow-empty -m x";
    git_in(&foreign, &commit.split(' ').collect::<Vec<_>>());
    let mut args = export.to_vec();
    args[6] = foreign.to_str().unwrap();
    args.push("--json");
    let said = ana.jig(&cloud, ana.scratch.path(), &args);
    assert!(!said.ok, "{}", said.text);
    let line = said.text.lines().find(|l| l.starts_with('{'));
    let line: Value = serde_json::from_str(line.expect(&said.text)).unwrap();
    assert_eq!(line["error"]["details"]["reason"], "not_a_mirror", "{line}");

    land_in_store(&cloud, json!([{"path": "nuevo.txt", "content": "n\n"}]));
    let text = ana.must(&cloud, ana.scratch.path(), &export);
    assert!(text.contains("confirmaciones nuevas: 1"), "{text}");
    assert_eq!(git_in(&out, &["rev-parse", "HEAD"]), head());
    assert_eq!(read(&out, "nuevo.txt"), "n\n");
    ana.must(&cloud, ana.scratch.path(), &export);

    land_in_store(
        &cloud,
        json!([
            {"path": "jig.toml", "content": "[export]\nprivate = [\"secreto/**\"]\n"},
            {"path": "secreto/x.txt", "content": "x\n"},
        ]),
    );
    let refused = ana.jig(&cloud, ana.scratch.path(), &export);
    assert!(
        !refused.ok && refused.text.contains("private_paths"),
        "{}",
        refused.text
    );
    assert_eq!(git_in(&out, &["rev-list", "--count", "HEAD"]), "2");

    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:otro:read");
    let other = ana.scratch.path().join("otro-espejo");
    let mut args = export;
    args[6] = other.to_str().unwrap();
    let denied = ana.jig(&cloud, ana.scratch.path(), &args);
    assert!(!denied.ok, "{}", denied.text);
    assert!(!other.exists());
}

/// What a person gets who types `line` at a terminal in `cwd`: no `JIG_AGENT`, and a tty.
#[cfg(target_os = "linux")]
fn typed(m: &Machine, cwd: &Path, line: &str) -> Out {
    let jig = format!("'{}'", env!("CARGO_BIN_EXE_jig"));
    let o = Command::new("script")
        .args([
            "-qec",
            &line.replace("jig ", &format!("{jig} ")),
            "/dev/null",
        ])
        .current_dir(cwd)
        .env("PWD", cwd)
        .env("SHELL", "/bin/sh")
        .env("JIG_HOME", m.home.path())
        .env("JIG_JIGD", jigd_path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .env_remove("JIG_AGENT")
        .env_remove("JIG_REMOTE")
        .env_remove("JIG_FOLDER_PATH")
        .env_remove("JIG_TOKEN_FILE")
        .env_remove("JIG_CA_FILE")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    Out {
        ok: o.status.success(),
        code: o.status.code(),
        text: String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_person_who_clones_gets_the_main_folder_to_work_in() {
    let cloud = cloud();
    let scope = "project:demo:read project:demo:land";
    let ana = Machine::logged_in(&cloud, "ana", scope);
    let work = ana.scratch.path();
    let clone = format!("jig clone {}/demo", cloud.url);
    let text = typed(&ana, work, &clone);
    assert!(text.ok, "{}", text.text);
    let next = "cd demo, edita y: jig land \"mensaje\"";
    assert!(text.text.contains(next), "{}", text.text);
    let main = work.join("demo");
    assert!(main.symlink_metadata().unwrap().is_dir());
    assert!(main.join(".jig/folder.json").is_file());

    // What is already there is never touched.
    write(&main, "mio.txt", "mio\n");
    let again = typed(&ana, work, &clone);
    assert!(
        !again.ok && again.text.contains("ya existe"),
        "{}",
        again.text
    );
    assert_eq!(read(&main, "mio.txt"), "mio\n");

    for (n, file) in ["uno.txt", "dos.txt"].iter().enumerate() {
        write(&main, file, "x\n");
        let landed = typed(&ana, &main, "jig land cambio");
        assert!(landed.ok, "land {n}: {}", landed.text);
    }
    let synced = typed(&ana, &main, "jig sync");
    assert!(synced.ok, "{}", synced.text);
    let released = typed(&ana, &main, "jig release");
    assert!(!released.ok, "{}", released.text);
    assert_eq!(read(&main, "uno.txt"), "x\n");

    // An agent gets what was cloned and the command to start with, and no folder.
    let bot = Machine::logged_in(&cloud, "bot", scope);
    let said = bot.must(
        &cloud,
        bot.scratch.path(),
        &["clone", &format!("{}/demo", cloud.url)],
    );
    assert!(
        said.lines().count() == 2
            && said.starts_with("demo  clonado de ")
            && said.contains("\n  siguiente: jig --server "),
        "{said}"
    );
    assert!(bot.scratch.path().join("demo").symlink_metadata().is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn a_person_can_ask_jig_start_for_a_link_to_the_new_folder() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    let work = ana.scratch.path();
    let cloned = typed(&ana, work, &format!("jig clone {}/demo", cloud.url));
    assert!(cloned.ok, "{}", cloned.text);
    let inside = work.join("demo");

    let started = typed(&ana, &inside, "jig start otra --link ../otra");
    assert!(started.ok, "{}", started.text);
    assert!(started.text.contains("cd ../otra"), "{}", started.text);
    let link = work.join("otra");
    assert!(link.symlink_metadata().unwrap().is_symlink());
    write(&link, "tres.txt", "x\n");
    let landed = typed(&ana, &link, "jig land cambio");
    assert!(landed.ok, "{}", landed.text);

    // What is already there is never touched, and nothing is started.
    let taken = typed(&ana, &inside, "jig start mas --link ../otra");
    assert!(
        !taken.ok && taken.text.contains("ya existe"),
        "{}",
        taken.text
    );
    // Links are for people.
    let agent = typed(
        &ana,
        &inside,
        "JIG_AGENT=bot jig start mas --link ../del-bot",
    );
    assert!(!agent.ok && agent.text.contains("--link"), "{}", agent.text);
    assert!(work.join("del-bot").symlink_metadata().is_err());

    let released = typed(&ana, &link, "jig release");
    assert!(released.ok, "{}", released.text);
    assert!(link.symlink_metadata().is_err(), "{}", released.text);
    assert!(inside.symlink_metadata().is_ok(), "{}", released.text);
}

/// Project names ignore ASCII case on every route, and a scope never reaches another project.
#[test]
fn project_names_ignore_case_and_scopes_stay_on_their_project() {
    let cloud = cloud();
    let call = |op: &str, project: &str| {
        cloud
            .server
            .handle_value(json!({"id": "", "op": op, "args": {"project": project}}))
    };
    for name in ["a.foo", "b.foo", "prueba.JigHub", "otra.app"] {
        let made = call("project_create", name);
        assert_eq!(made["ok"], true, "{made}");
    }
    let twice = call("project_create", "Prueba.jighub");
    assert!(
        twice["ok"] == false && twice.to_string().contains("prueba.JigHub"),
        "{twice}"
    );
    let ana = Machine::logged_in(
        &cloud,
        "ana",
        "project:A.FOO:read project:prueba.jighub:read project:Otra.App:read",
    );
    let log = |project: &str| {
        let args = ["--server", &cloud.url, "--project", project, "log"];
        ana.jig(&cloud, ana.scratch.path(), &args)
    };
    for mine in [
        "a.foo",
        "A.Foo",
        "prueba.JigHub",
        "PRUEBA.jighub",
        "otra.app",
        "OTRA.APP",
    ] {
        let out = log(mine);
        assert!(out.ok, "{mine}: {}", out.text);
    }
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let remote = jig_runner::remote::Remote::open(&dir, &cloud.url).unwrap();
    let status = |path: String| remote.get(&path).unwrap().0;
    for other in ["b.foo", "B.Foo", "b.FOO", "B.FOO"] {
        let out = log(other);
        assert!(
            !out.ok && out.text.contains("no tiene acceso"),
            "{other}: {}",
            out.text
        );
        assert_eq!(status(format!("/v1/tip?project={other}")), 403, "{other}");
        assert_eq!(
            status(format!("/v1/events?project={other}")),
            403,
            "{other}"
        );
    }
    assert_eq!(status("/v1/tip?project=a.FoO".into()), 200);
}

#[test]
fn a_clone_by_a_url_in_another_casing_takes_the_stored_name() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    let text = ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/DeMo", cloud.url)],
    );
    assert!(text.starts_with("demo  clonado de "), "{text}");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["--server", &cloud.url, "--project", "DEMO", "start", "x"],
    );
}

#[test]
fn a_remote_export_is_the_history_that_was_uploaded_also_after_a_clone() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    for (n, name) in ["a.txt", "b.txt", "c.txt"].iter().enumerate() {
        write(repo.path(), name, "uno\n");
        git_in(repo.path(), &["add", "-A"]);
        let done = Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["commit", "-q", "-m", &format!("cambio {n}")])
            .env("GIT_AUTHOR_NAME", "Berta")
            .env("GIT_AUTHOR_EMAIL", "berta@example.com")
            .env("GIT_AUTHOR_DATE", format!("{} +0200", 1_600_000_000 + n))
            .env("GIT_COMMITTER_NAME", "Berta")
            .env("GIT_COMMITTER_EMAIL", "berta@example.com")
            .env("GIT_COMMITTER_DATE", format!("{} +0200", 1_600_000_100 + n))
            .status()
            .unwrap();
        assert!(done.success());
    }
    // The commits of the source; the export keeps the empty first change of the project below them.
    let told = |at: &Path| {
        git_in(
            at,
            &["log", "-3", "--date=raw", "--format=%T|%an|%ae|%ad|%s"],
        )
    };
    let server = ["--server", cloud.url.as_str(), "--project", "vacio"];
    let export = |m: &Machine, cwd: &Path, named: bool, dest: &Path| {
        let mut args = if named { server.to_vec() } else { Vec::new() };
        args.extend(["git", "export", dest.to_str().unwrap()]);
        m.jig(&cloud, cwd, &args)
    };
    let mut args = server.to_vec();
    args.extend(["git", "upload", repo.path().to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let check = |named: bool, cwd: &Path, name: &str| {
        let dest = ana.scratch.path().join(name);
        let done = export(&ana, cwd, named, &dest);
        assert!(done.ok, "{name}: {}", done.text);
        assert_eq!(told(&dest), told(repo.path()), "{name}");
    };
    check(true, ana.scratch.path(), "sin-clon");
    ana.must(
        &cloud,
        ana.scratch.path(),
        &["clone", &format!("{}/vacio", cloud.url)],
    );
    check(true, ana.scratch.path(), "tras-clonar");
    let mut args = server.to_vec();
    args.extend(["--json", "start", "mirar"]);
    let text = ana.must(&cloud, ana.scratch.path(), &args);
    let started: Value = serde_json::from_str(&text).unwrap();
    let folder = PathBuf::from(started["result"]["path"].as_str().unwrap());
    check(false, &folder, "desde-la-carpeta");
    // The copy's own server has no history to write.
    let mirror = ana.jig(&cloud, &folder, &["git", "mirror"]);
    assert!(
        !mirror.ok && mirror.text.contains("copia de"),
        "{}",
        mirror.text
    );
    // A stranger, nobody and a token of something else get nothing, and nothing is written.
    let eva = Machine::new(&cloud, "eva");
    let nobody = Machine::new(&cloud, "nadie");
    std::fs::write(&nobody.token, "no.es.token").unwrap();
    for (who, machine) in [("ajena", &eva), ("anonima", &nobody)] {
        let dest = machine.scratch.path().join(who);
        let done = export(machine, machine.scratch.path(), true, &dest);
        assert!(!done.ok, "{who}: {}", done.text);
        assert!(!dest.exists(), "{who}");
    }
    ana.allow(&cloud, &key, "project:vacio:land:otro");
    let dest = ana.scratch.path().join("sin-alcance");
    let done = export(&ana, ana.scratch.path(), true, &dest);
    assert!(!done.ok, "{}", done.text);
    assert!(!dest.exists());
}

#[test]
fn an_export_that_takes_over_a_minute_to_prepare_is_waited_for() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let kept = cloud
        ._home
        .path()
        .join("projects/demo/git-mirror/demo.git/jig-bundles");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("test-delay-ms"), "65000").unwrap();
    let out = ana.scratch.path().join("lento");
    let server = ["--server", cloud.url.as_str(), "--project", "demo"];
    let mut args = server.to_vec();
    args.extend(["git", "export", out.to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    assert_eq!(read(&out, "otro.txt"), "nada\n");
}

/// Slow (every commit is a change of the trunk): run with `--ignored`.
#[test]
#[ignore = "minutes"]
fn a_history_of_3000_commits_goes_up_and_comes_back() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "g", "op": "project_create", "args": {"project": "grande"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:grande:read project:grande:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let mut stream = String::new();
    for n in 0..3000 {
        let text = format!("{n}\n");
        let message = format!("cambio {n}");
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Ana <ana@example.com> {} +0000\ndata {}\n{message}\nM 100644 inline f{}.txt\ndata {}\n{text}\n",
            1_600_000_000 + n,
            message.len(),
            n % 50,
            text.len(),
        ));
    }
    let mut import = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut import.stdin.take().unwrap(), stream.as_bytes()).unwrap();
    assert!(import.wait().unwrap().success());
    git_in(repo.path(), &["reset", "-q", "--hard"]);
    let server = ["--server", cloud.url.as_str(), "--project", "grande"];
    let mut args = server.to_vec();
    args.extend(["git", "upload", repo.path().to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let out = ana.scratch.path().join("grande");
    let mut args = server.to_vec();
    args.extend(["git", "export", out.to_str().unwrap()]);
    ana.must(&cloud, ana.scratch.path(), &args);
    let told = |at: &Path| git_in(at, &["log", "-3000", "--format=%T|%an|%ae|%at|%s"]);
    assert_eq!(told(&out), told(repo.path()));
}

fn files_under(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |all| {
        all.flatten()
            .map(|e| match e.path().is_dir() {
                true => files_under(&e.path()),
                false => 1,
            })
            .sum()
    })
}

#[test]
fn git_upload_dry_run_reports_the_base_and_both_sides_without_writing() {
    let cloud = cloud();
    let reply = cloud
        .server
        .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": "vacio"}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "project:vacio:read project:vacio:land");
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = |name: &str| {
        write(repo.path(), name, "uno\n");
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                name,
            ],
        );
        git_in(repo.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string()
    };
    let source = repo.path().to_str().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec![
            "--server",
            &cloud.url,
            "--project",
            "vacio",
            "git",
            "upload",
            source,
        ];
        args.extend(extra);
        ana.must(&cloud, ana.scratch.path(), &args)
    };
    // A dry run ends as the upload would: `code` 3 when it would be refused.
    let dry_said = |extra: &[&str], code: i32| {
        let mut args = vec!["--server", &cloud.url, "--project", "vacio"];
        args.extend(["git", "upload", source, "--dry-run"]);
        args.extend(extra);
        let said = ana.jig(&cloud, ana.scratch.path(), &args);
        assert_eq!(said.code, Some(code), "{}", said.text);
        said.text
    };
    let dry = |code: i32| -> Value {
        let text = dry_said(&["--json"], code);
        serde_json::from_str::<Value>(&text).unwrap()["result"].clone()
    };
    let server_tip = || {
        let log = cloud
            .server
            .handle_value(json!({"id": "l", "op": "log", "args": {"project": "vacio"}}));
        log["result"]["tip"].as_u64().unwrap()
    };
    commit("a.txt");
    let base = commit("b.txt");
    run(&[]);
    let tip = server_tip();

    for name in ["c.txt", "d.txt", "e.txt"] {
        commit(name);
    }
    let ahead = dry(0);
    assert_eq!(ahead["base"], json!({"commit": base, "tx": tip}), "{ahead}");
    assert_eq!(ahead["commits"], 3, "{ahead}");
    assert_eq!(ahead["jig_only"]["count"], 0, "{ahead}");
    assert_eq!(ahead["would_upload"], true, "{ahead}");

    let reply = cloud
        .server
        .handle_value(json!({"id": "j", "op": "land", "args": {
            "project": "vacio", "agent": "dueno", "motive": "solo en jig",
            "files": [{"path": "jig.txt", "content_base64": "eAo="}],
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
    let diverged = dry(3);
    assert_eq!(
        diverged["base"],
        json!({"commit": base, "tx": tip}),
        "{diverged}"
    );
    assert_eq!(diverged["tx"], tip + 1, "{diverged}");
    assert_eq!(diverged["commits"], 3, "{diverged}");
    assert_eq!(diverged["jig_only"]["count"], 1, "{diverged}");
    assert_eq!(
        diverged["jig_only"]["changes"],
        json!([{"tx": tip + 1, "motive": "solo en jig"}]),
        "{diverged}"
    );
    assert_eq!(diverged["would_upload"], false, "{diverged}");
    let said = dry_said(&[], 3);
    assert!(said.contains("solo en jig"), "{said}");

    assert_eq!(server_tip(), tip + 1);
    assert_eq!(files_under(&cloud._home.path().join("uploads")), 0);
}

#[test]
fn health_with_a_server_asks_that_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(&cloud, &key, "all:admin");
    let ask = ["--server", &cloud.url, "health", "--json"];
    let said = ana.jig(&cloud, ana.scratch.path(), &ask);
    let health: Value = serde_json::from_str(&said.text).unwrap();
    assert_eq!(health["remote"], cloud.url, "{}", said.text);
    let projects = health["projects"].to_string();
    assert!(projects.contains("demo"), "{}", said.text);
    let text = ana.jig(&cloud, ana.scratch.path(), &ask[..3]);
    assert!(text.text.contains(&cloud.url), "{}", text.text);
    // A machine that has a clone still asks the server, not the `jigd` of the clone.
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let dir = beto.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    beto.allow(&cloud, &key, "all:admin");
    let said = beto.jig(&cloud, beto.scratch.path(), &ask);
    let health: Value = serde_json::from_str(&said.text).unwrap();
    assert_eq!(health["remote"], cloud.url, "{}", said.text);
}

#[test]
fn a_refused_land_leaves_no_warning_of_an_unanswered_one() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "texto.txt", "UNO\ndos\ntres\n");
    let good = std::fs::read_to_string(&ana.token).unwrap();
    ana.expire(&cloud);
    let refused = ana.jig(&cloud, &a, &["land", "vencido"]);
    assert!(!refused.ok, "{}", refused.text);
    std::fs::write(&ana.token, good).unwrap();
    let synced = ana.must(&cloud, &a, &["sync"]);
    assert!(!synced.contains("sin respuesta"), "{synced}");
    assert_eq!(tip(&cloud.server), 1);
    assert_eq!(read(&a, "texto.txt"), "UNO\ndos\ntres\n");
    // With no answer at all the warning stays.
    cloud.cut_after(0);
    cloud.proxy.cut();
    let cut = ana.jig(&cloud, &a, &["land", "sin red"]);
    assert!(cut.ok && cut.text.contains("En cola L"), "{}", cut.text);
    cloud.mend();
    let synced = ana.must(&cloud, &a, &["sync"]);
    assert!(synced.contains("entró como @2"), "{synced}");
}

#[test]
fn a_clone_with_an_expired_token_says_so_and_not_whether_the_project_exists() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.expire(&cloud);
    let said = |project: &str| {
        let target = format!("{}/{project}", cloud.url);
        let out = ana.jig(&cloud, ana.scratch.path(), &["clone", &target]);
        assert!(!out.ok, "{}", out.text);
        assert!(out.text.contains("caducó"), "{}", out.text);
        assert!(out.text.contains("jig login"), "{}", out.text);
        out.text.replace(project, "P")
    };
    assert_eq!(said("demo"), said("nada"));
}

#[test]
fn an_upload_waiting_its_turn_says_so_at_the_first_refusal() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("t");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    write(repo.path(), "a.txt", "uno\n");
    git_in(repo.path(), &["add", "-A"]);
    git_in(
        repo.path(),
        &[
            "-c",
            "user.name=Ana",
            "-c",
            "user.email=ana@example.com",
            "commit",
            "-q",
            "-m",
            "c",
        ],
    );
    let turn = json!({"ok": false, "error": {"code": "Busy", "message": "ocupado",
        "details": {"reason": "apply_busy"}}});
    cloud.server.rig("history_apply", Some(turn));
    let source = repo.path().to_str().unwrap();
    let args = [
        "--server",
        &cloud.url,
        "--project",
        "turno",
        "git",
        "upload",
        source,
    ];
    let mut child = ana
        .command(&cloud, ana.scratch.path(), &args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let asked = || {
        let applies = cloud.server.received();
        (applies.iter())
            .filter(|r| r.contains("\"op\":\"history_apply\""))
            .count()
    };
    let lines = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut at_first = None;
    for line in std::io::BufRead::lines(lines) {
        if line.unwrap().contains("esperando turno") {
            at_first = Some(asked());
            cloud.server.rig("history_apply", None);
            break;
        }
    }
    assert!(child.wait().unwrap().success());
    assert_eq!(at_first, Some(1));
}

#[test]
fn stats_shows_the_space_the_server_counts_and_its_quota() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let ask = ["--server", &cloud.url, "--project", "demo", "stats"];
    let free = ana.must(&cloud, ana.scratch.path(), &ask);
    assert!(free.contains("Espacio en el servidor"), "{free}");
    assert!(free.contains("sin tope"), "{free}");
    let set = json!({"id": "q", "op": "project_quota",
        "args": {"project": "demo", "quota_bytes": 100 * 1024 * 1024}});
    assert_eq!(cloud.server.handle_value(set)["ok"], true);
    let capped = ana.must(&cloud, ana.scratch.path(), &ask);
    assert!(capped.contains("de 100,0 MiB"), "{capped}");
    // In a clone the quota that counts is the server's, not the copy's.
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let cloned = ana.must(&cloud, &folder, &["stats"]);
    assert!(cloned.contains("de 100,0 MiB"), "{cloned}");
}

/// Points the session of `machine` at an issuer of its own that renews to a token of `scope`;
/// answers how many times it was asked.
fn renews_to(cloud: &Cloud, machine: &Machine, scope: &str) -> Arc<AtomicU64> {
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    let dir = machine.replica_dir(cloud);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    // Signed when asked for, as an issuer does: one asked after a revocation is good.
    let signer = Key::load_or_create(&cloud.cfg.path().join("issuer.key")).unwrap();
    let (cloud_url, name, jkt) = (cloud.url.clone(), machine.name.clone(), key.thumbprint());
    let scope = scope.to_string();
    let grant = move |jti: u64| {
        let now = now_s();
        let token = signer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({"iss": ISS, "aud": cloud_url, "sub": name, "scope": scope, "client_id": "jig",
                "human": name, "jti": format!("renewed-{jti}"), "iat": now, "exp": now + 3600,
                "cnf": {"jkt": jkt}}),
        );
        json!({"access_token": token, "refresh_token": "r2"}).to_string()
    };
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certified.cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der())
                .into(),
        )
        .unwrap();
    let tls = Arc::new(tls);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}/token", listener.local_addr().unwrap());
    let ca = dir.join("ca.pem");
    let both =
        std::fs::read_to_string(cloud.cfg.path().join("cert.pem")).unwrap() + &certified.cert.pem();
    std::fs::write(&ca, both).unwrap();
    let session = json!({"server": cloud.url, "issuer": ISS, "token_endpoint": url,
        "ca_file": ca, "client_id": "jig"});
    std::fs::write(dir.join("session.json"), session.to_string()).unwrap();
    std::fs::write(dir.join("refresh"), "r1").unwrap();
    let asked = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut session = rustls::ServerConnection::new(Arc::clone(&tls)).unwrap();
            let mut io = rustls::Stream::new(&mut session, &mut stream);
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            // The form is the last thing sent and names the refresh token.
            while !String::from_utf8_lossy(&request).contains("refresh_token=") {
                let Ok(n @ 1..) = io.read(&mut buf) else {
                    break;
                };
                request.extend_from_slice(&buf[..n]);
            }
            let n = count.fetch_add(1, Ordering::SeqCst);
            let reply = grant(n);
            let _ = write!(
                io,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = io.flush();
            session.send_close_notify();
            let _ = session.write_tls(&mut stream);
        }
    });
    asked
}

#[test]
fn a_token_from_before_the_project_is_renewed_once_and_the_clone_works() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:otro:read");
    let asked = renews_to(&cloud, &ana, "project:demo:read project:demo:land");
    ana.clone_demo(&cloud);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

#[test]
fn a_real_refusal_renews_once_and_not_again_at_once() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:otro:read");
    let asked = renews_to(&cloud, &ana, "project:otro:read");
    let target = format!("{}/demo", cloud.url);
    for _ in 0..2 {
        let refused = ana.jig(&cloud, ana.scratch.path(), &["clone", &target]);
        assert!(!refused.ok, "{}", refused.text);
        assert!(refused.text.contains("jig login"), "{}", refused.text);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// Every token of `sub` issued before this second stops counting. Whoever logged in had theirs
/// issued at least a second earlier.
fn revoke(server: &Server, sub: &str) {
    let reply = server.handle_value(json!({"id": "", "op": "token_revoke",
        "args": {"sub": sub, "before": now_s()}}));
    assert_eq!(reply["ok"], true, "{reply}");
}

/// So that a token issued until now is older than a revocation made from now on.
fn a_second_passes() {
    std::thread::sleep(Duration::from_millis(1100));
}

#[test]
fn a_revocation_in_the_middle_of_a_large_upload_is_not_noticed() {
    let cloud = cloud();
    let made = cloud
        .server
        .handle_value(json!({"id": "p", "op": "project_create", "args": {"project": "grande"}}));
    assert_eq!(made["ok"], true, "{made}");
    let ana = Machine::logged_in(&cloud, "ana", "all:admin");
    let asked = renews_to(&cloud, &ana, "all:admin");
    // Six contents that do not compress: the upload takes several requests.
    let repo = temp("k");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    for n in 0..6 {
        let noise: Vec<u8> = (0..900_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed >> 24) as u8
            })
            .collect();
        std::fs::write(repo.path().join(format!("blob{n}.bin")), noise).unwrap();
    }
    git_in(repo.path(), &["add", "-A"]);
    git_in(
        repo.path(),
        &[
            "-c",
            "user.name=Ana",
            "-c",
            "user.email=ana@example.com",
            "commit",
            "-q",
            "-m",
            "grande",
        ],
    );
    a_second_passes();
    let server = Arc::clone(&cloud.server);
    let before = cloud.proxy.up.load(Ordering::SeqCst);
    cloud
        .proxy
        .once_up(3_000_000, move || revoke(&server, "ana"));
    let source = repo.path().to_str().unwrap();
    let ask = [
        "--server",
        &cloud.url,
        "--project",
        "grande",
        "git",
        "upload",
        source,
    ];
    ana.must(&cloud, ana.scratch.path(), &ask);
    assert!(cloud.proxy.mark.lock().unwrap().is_none(), "never revoked");
    // The six go up as some 7 MB: more than that is what the server threw away, sent again.
    let sent = cloud.proxy.up.load(Ordering::SeqCst) - before;
    println!("sent {sent} bytes");
    assert!(sent > 9_000_000, "nothing was sent again: {sent}");
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let log = cloud
        .server
        .handle_value(json!({"id": "", "op": "log", "args": {"project": "grande"}}));
    // @1 is the project being made.
    assert_eq!(log["result"]["tip"], 2, "once: {log}");
}

#[test]
fn a_land_in_the_second_of_a_revocation_enters_once() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    let asked = renews_to(&cloud, &ana, "project:demo:read project:demo:land");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    write(&folder, "texto.txt", "UNO\ndos\ntres\n");
    let before = tip(&cloud.server);
    a_second_passes();
    revoke(&cloud.server, "ana");
    let said = ana.must(&cloud, &folder, &["land", "en el corte"]);
    assert!(!said.contains("jig login"), "{said}");
    assert_eq!(tip(&cloud.server), before + 1);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    // Revoked while the request is on its way.
    write(&folder, "texto.txt", "UNO\nDOS\ntres\n");
    a_second_passes();
    let server = Arc::clone(&cloud.server);
    cloud.proxy.once_up(1, move || revoke(&server, "ana"));
    ana.must(&cloud, &folder, &["land", "cortado en camino"]);
    assert_eq!(tip(&cloud.server), before + 2);
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[test]
fn a_followed_stream_connects_again_after_a_revocation() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    let asked = renews_to(&cloud, &ana, "project:demo:read project:demo:land");
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let folder = beto.start(&cloud, "b");
    let ask = [
        "--server",
        &cloud.url,
        "--project",
        "demo",
        "--json",
        "watch",
    ];
    let mut child = ana
        .command(&cloud, ana.scratch.path(), &ask)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(out)) {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    // The line of the change that entered last.
    let seen = || {
        let line = lines.recv_timeout(Duration::from_secs(30)).unwrap();
        let tx = format!("\"tx\":{}", tip(&cloud.server));
        assert!(line.contains(&tx), "{tx}: {line}");
    };
    let land = |text: &str, motive: &str| {
        write(&folder, "texto.txt", text);
        beto.must(&cloud, &folder, &["land", motive]);
    };
    std::thread::sleep(Duration::from_secs(1));
    land("uno\n", "antes del corte");
    seen();
    a_second_passes();
    revoke(&cloud.server, "ana");
    land("dos\n", "después del corte");
    seen();
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(child.try_wait().unwrap().is_none(), "watch ended");
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn an_agent_in_three_projects_does_not_notice_a_revocation() {
    let cloud = cloud();
    let projects = ["demo", "dos", "tres"];
    for name in &projects[1..] {
        let src = temp("s");
        std::fs::write(src.path().join("texto.txt"), "uno\n").unwrap();
        let reply = cloud
            .server
            .handle_value(json!({"id": format!("i-{name}"), "op": "import",
            "args": {"project": name, "dir": src.path()}}));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let scope = projects
        .map(|p| format!("project:{p}:read project:{p}:land"))
        .join(" ");
    let ana = Machine::logged_in(&cloud, "ana", &scope);
    let asked = renews_to(&cloud, &ana, &scope);
    let folders = projects.map(|p| {
        let target = format!("{}/{p}", cloud.url);
        ana.must(&cloud, ana.scratch.path(), &["clone", &target]);
        let args = [
            "--server",
            &cloud.url,
            "--project",
            p,
            "--json",
            "start",
            "t",
        ];
        let reply: Value =
            serde_json::from_str(&ana.must(&cloud, ana.scratch.path(), &args)).unwrap();
        let folder = PathBuf::from(reply["result"]["path"].as_str().unwrap());
        write(&folder, "nuevo.txt", p);
        folder
    });
    let tip_of = |p: &str| {
        let log = cloud
            .server
            .handle_value(json!({"id": "", "op": "log", "args": {"project": p}}));
        log["result"]["tip"].as_u64().unwrap()
    };
    let before = projects.map(tip_of);
    a_second_passes();
    revoke(&cloud.server, "ana");
    let (ana, cloud_ref) = (&ana, &cloud);
    std::thread::scope(|scope| {
        for folder in &folders {
            scope.spawn(move || {
                let said = ana.must(cloud_ref, folder, &["land", "a la vez"]);
                assert!(!said.contains("jig login"), "{said}");
            });
        }
    });
    assert_eq!(projects.map(tip_of), before.map(|n| n + 1));
    assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// A repository of the person's with a secret at the tip (`.env`) and one only in its history.
fn secretive() -> TempDir {
    let repo = temp("k");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = || {
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                "c",
            ],
        );
    };
    write(repo.path(), "a.txt", "uno\n");
    write(repo.path(), "id.pem", "no-sale-del-pem\n");
    commit();
    std::fs::remove_file(repo.path().join("id.pem")).unwrap();
    write(repo.path(), ".env", "TOKEN=no-sale-del-env\n");
    commit();
    repo
}

/// The requests that would carry content of a repository to the server.
fn carried(cloud: &Cloud) -> Vec<String> {
    let ops = [
        "git_bundle_put",
        "git_bundle_apply",
        "git_import",
        "history_put",
        "history_pack",
    ];
    (cloud.server.received().into_iter())
        .filter(|r| ops.iter().any(|op| r.contains(&format!("\"op\":\"{op}\""))))
        .collect()
}

fn uploader_of(cloud: &Cloud) -> Machine {
    let ana = Machine::new(cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    ana.allow(cloud, &key, "all:read all:land all:create");
    ana
}

/// The server answers as one from before `history_upload`.
fn make_old(cloud: &Cloud) {
    cloud.server.rig(
        "ping",
        Some(json!({"ok": true, "result": {"capabilities": []}})),
    );
    for op in [
        "history_base",
        "history_missing",
        "history_put",
        "history_apply",
    ] {
        let unknown = json!({"ok": false, "error": {"code": "InvalidArgument",
            "message": format!("operación desconocida: {op}")}});
        cloud.server.rig(op, Some(unknown));
    }
}

#[test]
fn an_upload_stops_on_an_error_of_the_server_instead_of_sending_a_bundle() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = secretive();
    let failed = json!({"ok": false, "error": {"code": "Io", "message": "el proxy respondió 500"}});
    cloud.server.rig("history_base", Some(failed));
    let source = repo.path().to_str().unwrap();
    for more in [&[][..], &["--dry-run"][..]] {
        let mut args = vec![
            "--server",
            &cloud.url,
            "--project",
            "nuevo",
            "git",
            "upload",
            source,
        ];
        args.extend(more);
        let said = ana.jig(&cloud, ana.scratch.path(), &args);
        assert!(!said.ok && said.text.contains("500"), "{}", said.text);
        // A dry run names the secrets whatever the server says.
        if !more.is_empty() {
            assert!(said.text.contains("id.pem"), "{}", said.text);
        }
    }
    assert_eq!(carried(&cloud), Vec::<String>::new());
}

#[test]
fn a_server_without_the_filtered_upload_gets_no_secret() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = secretive();
    make_old(&cloud);
    let source = repo.path().to_str().unwrap();
    let upload = [
        "--server",
        &cloud.url,
        "--project",
        "viejo",
        "git",
        "upload",
        source,
    ];
    let import = [
        "--server",
        &cloud.url,
        "--project",
        "viejo",
        "git",
        "import",
        source,
    ];
    let mut dry = upload.to_vec();
    dry.push("--dry-run");
    for args in [&upload[..], &import[..], &dry[..]] {
        let said = ana.jig(&cloud, ana.scratch.path(), args);
        // The dry run ends with the code of the refusal it foretells.
        assert_eq!(said.code, Some(1), "{}", said.text);
        for needle in [".env", "id.pem", "no admite la subida filtrada"] {
            assert!(said.text.contains(needle), "{needle}: {}", said.text);
        }
    }
    assert_eq!(carried(&cloud), Vec::<String>::new());
    let received = cloud.server.received().concat();
    assert!(!received.contains("no-sale-del"), "{received}");

    // Who decides to send them says so, and is still told which.
    let mut decided = upload.to_vec();
    decided.push("--include-secrets");
    let said = ana.must(&cloud, ana.scratch.path(), &decided);
    assert!(said.contains("id.pem") && said.contains("@"), "{said}");
    assert!(!carried(&cloud).is_empty());
}

#[test]
fn a_clean_repository_still_goes_to_an_older_server_as_a_bundle() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    make_old(&cloud);
    let repo = temp("c");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    write(repo.path(), "a.txt", "uno\n");
    write(repo.path(), ".env.example", "TOKEN=\n");
    git_in(repo.path(), &["add", "-A"]);
    git_in(
        repo.path(),
        &[
            "-c",
            "user.name=Ana",
            "-c",
            "user.email=ana@example.com",
            "commit",
            "-q",
            "-m",
            "c",
        ],
    );
    let source = repo.path().to_str().unwrap();
    let said = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "limpio",
            "git",
            "upload",
            source,
        ],
    );
    assert!(
        carried(&cloud)
            .iter()
            .any(|r| r.contains("git_bundle_apply")),
        "{said}"
    );
}

#[test]
fn an_upload_behind_what_jig_has_sends_nothing() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("b");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = || {
        git_in(repo.path(), &["add", "-A"]);
        git_in(
            repo.path(),
            &[
                "-c",
                "user.name=Ana",
                "-c",
                "user.email=ana@example.com",
                "commit",
                "-q",
                "-m",
                "c",
            ],
        );
    };
    write(repo.path(), "a.txt", "uno\n");
    commit();
    let source = repo.path().to_str().unwrap();
    let upload = [
        "--server",
        &cloud.url,
        "--project",
        "atras",
        "git",
        "upload",
        source,
    ];
    ana.must(&cloud, ana.scratch.path(), &upload);
    let reply = cloud
        .server
        .handle_value(json!({"id": "j", "op": "land", "args": {
            "project": "atras", "agent": "dueno", "motive": "solo en jig",
            "files": [{"path": "jig.txt", "content_base64": "eAo="}],
        }}));
    assert_eq!(reply["ok"], true, "{reply}");
    write(repo.path(), ".env", "TOKEN=no-sale-por-detras\n");
    commit();
    let sent = carried(&cloud);
    let said = ana.jig(&cloud, ana.scratch.path(), &upload);
    assert_eq!(said.code, Some(3), "{}", said.text);
    let mut dry = upload.to_vec();
    dry.push("--dry-run");
    let foretold = ana.jig(&cloud, ana.scratch.path(), &dry);
    assert_eq!(foretold.code, Some(3), "{}", foretold.text);
    for text in [&said.text, &foretold.text] {
        assert!(
            text.contains("trae antes los cambios de jig a Git"),
            "{text}"
        );
    }
    assert_eq!(carried(&cloud), sent);
    assert!(
        !cloud
            .server
            .received()
            .concat()
            .contains("no-sale-por-detras")
    );
}

thread_local! {
    static OLD: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn lines(n: usize) -> String {
    (0..n).map(|i| format!("linea {i}\n")).collect()
}

/// `JIG_OLD_DIRS` (`:` between them): releases to try against this server; none, nothing to do.
#[test]
fn an_old_cli_lands_what_would_be_braked_and_is_not_stuck() {
    let Ok(dirs) = std::env::var("JIG_OLD_DIRS") else {
        return;
    };
    for dir in std::env::split_paths(&dirs) {
        OLD.with(|o| *o.borrow_mut() = Some(dir.clone()));
        let cloud = cloud();
        let ana = Machine::new(&cloud, "ana");
        ana.clone_demo(&cloud);
        let a = ana.start(&cloud, "a");
        write(&a, "big.txt", &lines(200));
        ana.must(&cloud, &a, &["land", "grande"]);
        write(&a, "big.txt", "x\n");
        ana.must(&cloud, &a, &["land", "pisa"]);
        write(&a, "new.txt", "y\n");
        ana.must(&cloud, &a, &["land", "otro"]);
        assert_eq!(tip(&cloud.server), 4, "{}", dir.display());
        assert!(!a.join(".jig/pending.json").exists());
        OLD.with(|o| *o.borrow_mut() = None);
    }
}

#[test]
fn a_pending_land_left_by_an_old_cli_does_not_stick() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "big.txt", &lines(200));
    ana.must(&cloud, &a, &["land", "grande"]);
    let before = tip(&cloud.server);

    write(&a, "big.txt", "x\n");
    for n in 0..8 {
        write(
            &a,
            &format!("parte{n}.txt"),
            &format!("{}{n}\n", "p".repeat(30_000)),
        );
    }
    cloud.proxy.mode.store(CUT_EARLY, Ordering::SeqCst);
    // Confirmed here, so that it leaves this machine; then made what an old `jig` sends: the same
    // request without saying it knows the brake, and with nothing confirmed.
    let cut = ana.jig(&cloud, &a, &["land", "pisa", "--replace", "big.txt"]);
    assert!(cut.ok && cut.text.contains("En cola L"), "{}", cut.text);
    cloud.proxy.mode.store(OPEN, Ordering::SeqCst);
    // An old `jig` knows of no queue: only the request waiting is left.
    std::fs::remove_dir_all(a.join(".jig/queue")).unwrap();
    let file = a.join(".jig/pending.json");
    let mut pending: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    pending["args"]
        .as_object_mut()
        .unwrap()
        .remove("clobber_guard");
    pending["args"]["replace"] = serde_json::json!([]);
    std::fs::write(&file, pending.to_string()).unwrap();

    let refused = ana.jig(&cloud, &a, &["land", "pisa"]);
    assert!(
        !refused.ok && refused.text.contains("pisada"),
        "{}",
        refused.text
    );
    assert!(!file.exists(), "a final refusal is not sent again");
    assert_eq!(tip(&cloud.server), before);
    write(&a, "big.txt", &lines(200));
    ana.must(&cloud, &a, &["land", "el resto"]);
    assert_eq!(tip(&cloud.server), before + 1);
}

#[test]
fn no_request_of_an_upload_passes_three_mebibytes() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("m");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = || {
        git_in(repo.path(), &["add", "-A"]);
        let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
        git_in(
            repo.path(),
            &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
        );
    };
    for n in 0..900 {
        write(
            repo.path(),
            &format!("f{n}.txt"),
            &format!("{n} linea\n").repeat(600),
        );
    }
    let rules = "# una regla que no dice nada\nnada-*.tmp\n".repeat(700);
    for n in 0..60 {
        write(repo.path(), ".gitignore", &format!("{rules}v{n}.tmp\n"));
        commit();
    }
    let source = repo.path().to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "grande"];
    args.extend(["git", "upload", source, "--dry-run"]);
    ana.must(&cloud, ana.scratch.path(), &args);
    args.pop();
    ana.must(&cloud, ana.scratch.path(), &args);
    let largest = cloud.server.received().iter().map(String::len).max();
    assert!(largest.unwrap() <= 3 * 1024 * 1024, "{largest:?}");
}

/// To a project that exists, contents go in lots (`history_pack`): one too big to fit a request,
/// a file or a tree, goes in parts instead.
#[test]
fn a_huge_file_and_a_huge_tree_keep_every_request_under_three_mebibytes() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("h");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    write(repo.path(), "a.txt", "a\n");
    git_in(repo.path(), &["add", "-A"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(
        repo.path(),
        &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
    );
    let source = repo.path().to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "enorme"];
    args.extend(["git", "upload", source]);
    ana.must(&cloud, ana.scratch.path(), &args);

    // 10 MiB that do not compress, and a tree of 100,000 entries whose names do not either.
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut random = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let noise: Vec<u8> = (0..(10 << 20) / 8)
        .flat_map(|_| random().to_le_bytes())
        .collect();
    let mut stream = b"commit refs/heads/main\ncommitter Ana <ana@example.com> 1800000000 +0000\n\
        data 1\nc\nfrom refs/heads/main^0\n"
        .to_vec();
    stream.extend(format!("M 100644 inline ruido.bin\ndata {}\n", noise.len()).bytes());
    stream.extend(noise);
    stream.push(b'\n');
    for n in 0..100_000 {
        let text = format!("{n}\n");
        let path = format!("d/{:016x}{:016x}", random(), random());
        stream.extend(format!("M 100644 inline {path}\ndata {}\n{text}\n", text.len()).bytes());
    }
    let mut import = std::process::Command::new("git")
        .current_dir(repo.path())
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut import.stdin.take().unwrap(), &stream).unwrap();
    assert!(import.wait().unwrap().success());

    // Whether the server takes so many files at once is another matter: the requests are what
    // counts, and that all of them were sent.
    let said = ana.jig(&cloud, ana.scratch.path(), &args);
    let received = cloud.server.received();
    let of = |op: &str| {
        let op = format!("\"op\":\"{op}\"");
        received.iter().filter(|r| r.contains(&op)).count()
    };
    assert_eq!(of("history_apply"), 2, "{}", said.text);
    assert!(
        of("history_pack") > 0 && of("history_put") > 3,
        "{}",
        said.text
    );
    let largest = received.iter().map(String::len).max();
    assert!(largest.unwrap() <= 3 * 1024 * 1024, "{largest:?}");
}

/// `JIG_OLD_JIGD`: a released `jigd` to run with `[net]`; none, nothing to do.
#[test]
fn the_new_cli_over_https_against_an_old_jigd() {
    let Some(jigd) = std::env::var_os("JIG_OLD_JIGD") else {
        return;
    };
    let mut cloud = cloud();
    let (home, work) = (temp("oh"), temp("ow"));
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    cloud.url = format!("https://127.0.0.1:{port}");
    let (dir, url) = (cloud.cfg.path().display(), &cloud.url);
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[net]\nlisten = \"127.0.0.1:{port}\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n"
        ),
    )
    .unwrap();
    let mut old = std::process::Command::new(jigd)
        .arg("--home")
        .arg(home.path())
        .arg("--work")
        .arg(work.path())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let ana = uploader_of(&cloud);
    let upload = |project: &str, source: &Path, extra: &[&str]| {
        let mut args = vec![
            "--server",
            &cloud.url,
            "--project",
            project,
            "git",
            "upload",
        ];
        args.push(source.to_str().unwrap());
        args.extend(extra);
        ana.jig(&cloud, ana.scratch.path(), &args)
    };
    let clean = temp("oc");
    git_in(clean.path(), &["init", "-q", "-b", "main"]);
    write(clean.path(), "a.txt", "uno\n");
    git_in(clean.path(), &["add", "-A"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(
        clean.path(),
        &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
    );
    let said = upload("limpio", clean.path(), &[]);
    assert!(said.ok, "{}", said.text);
    let secret = secretive();
    let first = upload("sucio", secret.path(), &[]);
    let bytes_there = |home: &Path| {
        let found = std::process::Command::new("grep")
            .args(["-r", "-l", "no-sale-del"])
            .arg(home)
            .output()
            .unwrap();
        !found.stdout.is_empty()
    };
    let (arrived, staged) = (
        bytes_there(home.path()),
        files_under(&home.path().join("uploads")),
    );
    // A release that leaves secrets out of a history takes it; an older one is refused.
    let filtered = first.ok;
    let sent = (!filtered).then(|| upload("sucio", secret.path(), &["--include-secrets"]));
    old.kill().unwrap();
    old.wait().unwrap();
    assert!(!arrived, "{}", first.text);
    assert_eq!(staged, 0, "{}", first.text);
    match sent {
        None => assert!(first.text.contains("cámbiala"), "{}", first.text),
        Some(sent) => {
            assert_eq!(first.code, Some(1), "{}", first.text);
            assert!(first.text.contains("--include-secrets"), "{}", first.text);
            assert!(sent.ok, "{}", sent.text);
        }
    }
    eprintln!("filtered: {filtered}");
}

#[test]
fn a_copy_of_a_left_out_secret_is_named_and_still_goes() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("t");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    write(
        repo.path(),
        "jig.toml",
        "[scan]\nenv = \"block\"\nkeys = \"block\"\n",
    );
    write(repo.path(), ".env", "TOKEN=abc\n");
    write(repo.path(), "copia.txt", "TOKEN=abc\n");
    git_in(repo.path(), &["add", "-A", "-f"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(
        repo.path(),
        &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
    );
    let source = repo.path().to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "gemelo"];
    args.extend(["git", "upload", source]);
    let said = ana.must(&cloud, ana.scratch.path(), &args);
    assert!(
        said.contains("copia.txt se ha subido y es idéntico a .env"),
        "{said}"
    );
}

/// Without `[scan]` the secrets of a history go in, and a public project is not warned.
#[test]
fn git_upload_to_a_new_project_without_scan_takes_its_secrets() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = secretive();
    let source = repo.path().to_str().unwrap();
    for (op, more) in [
        ("project_create", json!({"project": "libre"})),
        (
            "project_access",
            json!({"project": "libre", "public": true}),
        ),
    ] {
        let done = cloud
            .server
            .handle_value(json!({"id": op, "op": op, "args": more}));
        assert_eq!(done["ok"], true, "{done}");
    }
    let mut args = vec!["--server", &cloud.url, "--project", "libre"];
    args.extend(["git", "upload", source]);
    let said = ana.must(&cloud, ana.scratch.path(), &args);
    assert!(!said.contains("en un proyecto público"), "{said}");
    assert!(!said.contains("cámbiala"), "{said}");
    let file = cloud.server.handle_value(
        json!({"id": "c", "op": "cat", "args": {"project": "libre", "path": ".env"}}),
    );
    assert_eq!(file["ok"], true, "{file}");
}

/// The server applies one history at a time: two uploads at once both go in, the second after its
/// turn, and a `land` of another project does not wait for them.
#[test]
fn two_uploads_at_once_both_enter_while_another_project_lands() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let folder = beto.start(&cloud, "mientras");
    let repo_of = |name: &str| {
        let repo = temp("r");
        git_in(repo.path(), &["init", "-q", "-b", "main"]);
        let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
        for n in 0..5 {
            write(
                repo.path(),
                &format!("{name}{n}.txt"),
                &format!("{name} {n}\n"),
            );
            git_in(repo.path(), &["add", "-A"]);
            git_in(
                repo.path(),
                &[&who[..], &["commit", "-q", "-m", name]].concat(),
            );
        }
        repo
    };
    let (one, two) = (repo_of("uno"), repo_of("dos"));
    let (cloud, ana) = (&cloud, &ana);
    let upload = |project: &str, repo: &Path| {
        let source = repo.to_str().unwrap();
        let mut args = vec!["--server", &cloud.url, "--project", project];
        args.extend(["git", "upload", source]);
        ana.jig(cloud, ana.scratch.path(), &args)
    };
    // An apply that lasts longer than any one request waits: both uploads ask again until it ends.
    let long = cloud.server.hold_apply_turn();
    std::thread::scope(|s| {
        let first = s.spawn(|| upload("uno", one.path()));
        let second = s.spawn(|| upload("dos", two.path()));
        write(&folder, "mientras.txt", "sigue\n");
        beto.must(cloud, &folder, &["land", "mientras"]);
        std::thread::sleep(Duration::from_secs(40));
        assert!(!first.is_finished() && !second.is_finished());
        drop(long);
        for done in [first, second] {
            let out = done.join().unwrap();
            assert!(out.ok, "{}", out.text);
            assert!(out.text.contains("esperando turno"), "{}", out.text);
        }
    });
}

/// A script has no terminal: a folder it names is still where the clone ends up.
#[test]
fn a_clone_without_a_terminal_takes_the_folder_it_is_given() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let target = format!("{}/demo", cloud.url);
    let text = ana.must(&cloud, ana.scratch.path(), &["clone", &target, "aqui"]);
    let folder = ana.scratch.path().join("aqui");
    assert!(folder.join(".jig/folder.json").is_file(), "{text}");
}

#[test]
fn an_upload_cut_before_it_applied_sends_nothing_again() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("r");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    for n in 0..20 {
        write(repo.path(), &format!("f{n}.txt"), &format!("{n}\n"));
    }
    git_in(repo.path(), &["add", "-A"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(
        repo.path(),
        &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
    );
    let source = repo.path().to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "cortada"];
    args.extend(["git", "upload", source]);
    let puts = || {
        let received = cloud.server.received();
        received
            .iter()
            .filter(|r| r.contains("\"history_put\"") || r.contains("\"history_pack\""))
            .count()
    };
    let cut = json!({"ok": false, "error": {"code": "Io", "message": "se cortó"}});
    cloud.server.rig("history_apply", Some(cut));
    let first = ana.jig(&cloud, ana.scratch.path(), &args);
    assert!(!first.ok, "{}", first.text);
    let sent = puts();
    assert!(sent > 0, "{sent}");
    cloud.server.rig("history_apply", None);
    ana.must(&cloud, ana.scratch.path(), &args);
    assert_eq!(puts(), sent, "what already arrived is not sent again");
}

#[test]
fn an_upload_to_a_project_that_exists_travels_in_lots_within_the_announced_size() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    for project in ["lotes", "chicos", "viejos"] {
        let reply = cloud
            .server
            .handle_value(json!({"id": "v", "op": "project_create", "args": {"project": project}}));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let repo = temp("p");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    let commit = || {
        git_in(repo.path(), &["add", "-A"]);
        let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
        git_in(
            repo.path(),
            &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
        );
    };
    // Text that does not compress to nothing, so that a small cap splits it.
    let text = |n: u64| -> String {
        (0..200)
            .map(|i| format!("{:x}\n", (n * 1000 + i).wrapping_mul(0x9E37_79B9_7F4A_7C15)))
            .collect()
    };
    for n in 0..300 {
        write(repo.path(), &format!("f{n}.txt"), &text(n));
    }
    commit();
    let source = repo.path().to_str().unwrap();
    let sent = |op: &str| -> Vec<usize> {
        let op = format!("\"op\":\"{op}\"");
        let received = cloud.server.received();
        received
            .iter()
            .filter(|r| r.contains(&op))
            .map(String::len)
            .collect()
    };
    let upload = |project: &str| {
        let mut args = vec!["--server", &cloud.url, "--project", project];
        args.extend(["git", "upload", source]);
        ana.must(&cloud, ana.scratch.path(), &args)
    };
    upload("lotes");
    assert_eq!(sent("history_put"), Vec::<usize>::new());
    let first = sent("history_pack").len();
    assert!((1..=4).contains(&first), "{first}");
    // What comes after: only what the server lacks, the new version as a delta. A lot of records
    // and a lot of trees and commits.
    write(repo.path(), "f7.txt", &format!("{}otra\n", text(7)));
    commit();
    upload("lotes");
    let after = sent("history_pack");
    assert_eq!(after.len(), first + 2, "{after:?}");
    assert!(after[first..].iter().all(|n| *n < 40_000), "{after:?}");
    assert_eq!(files_under(&cloud._home.path().join("uploads")), 0);

    let ping = |capabilities: Value, max: u64| {
        let result = json!({"capabilities": capabilities, "history_pack_max_bytes": max});
        cloud
            .server
            .rig("ping", Some(json!({"ok": true, "result": result})));
    };
    ping(json!(["history_upload", "history_pack"]), 100_000);
    let before = sent("history_pack").len();
    upload("chicos");
    let small = sent("history_pack");
    assert!(small.len() > before + 4, "{small:?}");
    assert!(small[before..].iter().all(|n| *n <= 100_000), "{small:?}");
    // A server without the operation: one content after another, as before.
    ping(json!(["history_upload"]), 0);
    upload("viejos");
    assert!(sent("history_put").len() > 300);
    assert_eq!(sent("history_pack").len(), small.len());
}

/// The KiB under `dir`.
fn disk(dir: &Path) -> u64 {
    let du = Command::new("du").arg("-sk").arg(dir).output().unwrap();
    let text = String::from_utf8_lossy(&du.stdout);
    text.split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// One request to the `jigd` of `home` over its socket.
fn over_socket(home: &Path, request: &Value) -> Value {
    let socket = jig_fs::os::UnixStream::connect(home.join("jigd.sock")).unwrap();
    (&socket)
        .write_all(format!("{request}\n").as_bytes())
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(&socket), &mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

/// `JIG_MEASURE_REPO` uploaded by this client to the `jigd` of `JIG_MEASURE_JIGD`, at 100 ms of
/// round trip and 4 MB/s up. `JIG_MEASURE_UPLOADS` uploads at once, each to its project, while a
/// third project is asked for its log. `JIG_MEASURE_KILL=1`: `jigd` is killed with -9 while it
/// applies, started again, and the store must be as before. Without them, nothing to do.
#[test]
fn a_real_upload_is_measured_on_a_slow_link() {
    let (Some(repo), Some(jigd)) = (
        std::env::var_os("JIG_MEASURE_REPO"),
        std::env::var_os("JIG_MEASURE_JIGD"),
    ) else {
        return;
    };
    let uploads: usize = std::env::var("JIG_MEASURE_UPLOADS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(1);
    let kill = std::env::var_os("JIG_MEASURE_KILL").is_some();
    let mut cloud = cloud();
    let (home, work) = (temp("mh"), temp("mw"));
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let front = TcpListener::bind("127.0.0.1:0").unwrap();
    cloud.url = format!("https://{}", front.local_addr().unwrap());
    let (dir, url) = (cloud.cfg.path().display(), &cloud.url);
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[net]\nlisten = \"127.0.0.1:{port}\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n\n[intake]\napply_per_identity = 2\n"
        ),
    )
    .unwrap();
    let start = || {
        let server = Command::new(&jigd)
            .arg("--home")
            .arg(home.path())
            .arg("--work")
            .arg(work.path())
            .spawn()
            .unwrap();
        for _ in 0..600 {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        server
    };
    let mut server = start();
    let names: Vec<String> = (0..uploads).map(|n| format!("medida{n}")).collect();
    for name in names.iter().map(String::as_str).chain(["otro"]) {
        let request = json!({"id": "c", "op": "project_create", "args": {"project": name}});
        let reply = over_socket(home.path(), &request);
        assert_eq!(reply["ok"], true, "{reply}");
    }
    DELAY_MS.store(50, Ordering::SeqCst);
    UP_BYTES_PER_S.store(4_000_000, Ordering::SeqCst);
    forward(
        front,
        format!("127.0.0.1:{port}"),
        Arc::clone(&cloud.proxy),
        Arc::clone(&cloud.server),
    );
    let pid = server.id().to_string();
    let done = Arc::new(AtomicU64::new(0));
    let watch = {
        let (done, pid, dir) = (Arc::clone(&done), pid.clone(), home.path().to_path_buf());
        std::thread::spawn(move || {
            // Peak RSS (KiB), peak disk (KiB), slowest log of the other project (ms).
            let (mut rss, mut most, mut slow, mut turn) = (0u64, 0u64, 0u64, 0u64);
            while done.load(Ordering::SeqCst) == 0 {
                let ps = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
                let now = ps.ok().and_then(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .trim()
                        .parse::<u64>()
                        .ok()
                });
                rss = rss.max(now.unwrap_or(0));
                if now.is_some() {
                    let asked = Instant::now();
                    over_socket(
                        &dir,
                        &json!({"id": "p", "op": "log", "args": {"project": "otro"}}),
                    );
                    slow = slow.max(asked.elapsed().as_millis() as u64);
                }
                if turn % 25 == 0 {
                    most = most.max(disk(&dir));
                }
                turn += 1;
                std::thread::sleep(Duration::from_millis(200));
            }
            (rss, most, slow)
        })
    };
    let ana = uploader_of(&cloud);
    let repo = Path::new(&repo).to_str().unwrap().to_string();
    let upload = |name: &str| {
        let started = Instant::now();
        let mut args = vec!["--server", &cloud.url, "--project", name, "git", "upload"];
        args.push(&repo);
        let said = ana.jig(&cloud, ana.scratch.path(), &args);
        let lines: Vec<&str> = said.text.lines().rev().take(3).collect();
        eprintln!(
            "MEDIDA subida {name}: {:.1} s, ok={}\n{}",
            started.elapsed().as_secs_f64(),
            said.ok,
            lines.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
        said.ok
    };
    if kill {
        // Killed some seconds after the last piece arrived: in the middle of the apply.
        let after: u64 = std::env::var("JIG_MEASURE_KILL").unwrap().parse().unwrap();
        let blobs = home.path().join("projects").join(&names[0]).join("blobs");
        std::thread::scope(|scope| {
            let going = scope.spawn(|| upload(&names[0]));
            while !going.is_finished() && files_under(&home.path().join("uploads")) < 70_000 {
                std::thread::sleep(Duration::from_secs(1));
            }
            std::thread::sleep(Duration::from_secs(after));
            server.kill().unwrap();
            server.wait().unwrap();
            eprintln!("MEDIDA matado con {} blobs", files_under(&blobs));
            assert!(!going.join().unwrap(), "it ended before the kill");
        });
        let project = home.path().join("projects").join(&names[0]);
        eprintln!("MEDIDA tras matar, proyecto {} MiB", disk(&project) / 1024);
        server = start();
        let gc = json!({"id": "g", "op": "gc", "args": {"project": &names[0], "grace_s": 0}});
        let reply = over_socket(home.path(), &gc);
        eprintln!(
            "MEDIDA tras matar y gc sin gracia, proyecto {} MiB ({})",
            disk(&project) / 1024,
            reply["result"]["blobs_removed"]
        );
        let log = json!({"id": "l", "op": "log", "args": {"project": &names[0]}});
        let reply = over_socket(home.path(), &log);
        eprintln!("MEDIDA tras matar, log: {reply}");
        assert_eq!(reply["ok"], true);
        assert!(
            !upload(&names[0]),
            "the upload that took it down is refused"
        );
        assert!(upload(&names[0]), "sent again, it enters");
        let reply = over_socket(home.path(), &log);
        eprintln!("MEDIDA tras repetir: {}", &reply.to_string()[..300]);
    } else {
        std::thread::scope(|scope| {
            for name in &names {
                scope.spawn(|| upload(name));
            }
        });
    }
    done.store(1, Ordering::SeqCst);
    let (rss, most, slow) = watch.join().unwrap();
    let after = disk(home.path());
    let request = json!({"id": "g", "op": "gc", "args": {"project": &names[0]}});
    let reply = over_socket(home.path(), &request);
    eprintln!("MEDIDA gc: {reply}");
    eprintln!(
        "MEDIDA jigd pico {} MiB; disco pico {} MiB, tras el apply {} MiB, tras gc {} MiB; log de otro, lo peor {slow} ms",
        rss / 1024,
        most / 1024,
        after / 1024,
        disk(home.path()) / 1024
    );
    server.kill().unwrap();
    server.wait().unwrap();
    DELAY_MS.store(0, Ordering::SeqCst);
    UP_BYTES_PER_S.store(0, Ordering::SeqCst);
}

/// Alone (`--ignored`): it slows every connection of the test binary.
#[test]
#[ignore = "slows the proxy of every test"]
fn a_token_renewed_in_its_file_during_an_upload_is_the_one_sent_next() {
    let cloud = cloud_configured(true, "leeway_s = 0\n");
    let ana = uploader_of(&cloud);
    let repo = temp("t");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    for n in 0..40 {
        write(repo.path(), &format!("f{n}.txt"), &format!("{n}\n"));
    }
    git_in(repo.path(), &["add", "-A"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(
        repo.path(),
        &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
    );
    let key = Key::load_or_create(&ana.replica_dir(&cloud).join("dpop.key")).unwrap();
    let mint = |life: u64| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        cloud.issuer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({"iss": ISS, "aud": cloud.url, "sub": "ana", "client_id": "jig",
                "scope": "all:read all:land all:create", "human": "ana",
                "jti": format!("t{life}"), "iat": now, "exp": now + life,
                "cnf": {"jkt": key.thumbprint()}}),
        )
    };
    DELAY_MS.store(100, Ordering::SeqCst);
    std::fs::write(&ana.token, mint(4)).unwrap();
    let fresh = mint(3600);
    let file = ana.token.clone();
    let renewer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        std::fs::write(file, fresh).unwrap();
    });
    let started = Instant::now();
    let mut args = vec!["--server", &cloud.url, "--project", "larga"];
    args.extend(["git", "upload", repo.path().to_str().unwrap()]);
    let said = ana.jig(&cloud, ana.scratch.path(), &args);
    renewer.join().unwrap();
    DELAY_MS.store(0, Ordering::SeqCst);
    assert!(said.ok, "{}", said.text);
    assert!(
        started.elapsed() > Duration::from_secs(6),
        "it outlived the first token"
    );
}

thread_local! {
    /// How long the `jig` of this test waits for `history_apply`; 0, as long as it does.
    static APPLY_PATIENCE_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The wait of the `jig` released before this (a minute) made short: still longer than the five
/// seconds a retry waits for its turn.
const SHORT_PATIENCE_MS: u64 = 8_000;

/// A project uploaded once and a repository with one commit more to upload to it.
fn grown_upload(cloud: &Cloud, ana: &Machine) -> (TempDir, u64) {
    let repo = temp("r");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    commit_file(repo.path(), "a.txt");
    upload_lento(cloud, ana, repo.path());
    let before = tip_of(cloud, "lento");
    commit_file(repo.path(), "b.txt");
    (repo, before)
}

fn commit_file(repo: &Path, name: &str) {
    write(repo, name, &format!("{name}\n"));
    git_in(repo, &["add", "-A"]);
    let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
    git_in(repo, &[&who[..], &["commit", "-q", "-m", name]].concat());
}

fn upload_lento(cloud: &Cloud, ana: &Machine, repo: &Path) -> String {
    let source = repo.to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "lento"];
    args.extend(["git", "upload", source]);
    ana.must(cloud, ana.scratch.path(), &args)
}

fn tip_of(cloud: &Cloud, project: &str) -> u64 {
    let reply = cloud
        .server
        .handle_value(json!({"id": "tip", "op": "log", "args": {"project": project}}));
    reply["result"]["tip"]
        .as_u64()
        .unwrap_or_else(|| panic!("{reply}"))
}

fn entered_once(cloud: &Cloud, said: &str, before: u64) {
    assert!(!said.contains("unknown_blob"), "{said}");
    assert_eq!(tip_of(cloud, "lento"), before + 1, "{said}");
}

/// A client that stops waiting while the history is being applied asks again, waits its turn and is
/// told what the first request did.
#[test]
fn an_apply_longer_than_the_client_waits_ends_well() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let (repo, before) = grown_upload(&cloud, &ana);
    APPLY_PATIENCE_MS.with(|p| p.set(SHORT_PATIENCE_MS));
    // Longer than all the requests of one id wait for together (seven, of eight seconds).
    cloud
        .server
        .stall_apply(Duration::from_secs(75), Duration::ZERO);
    let said = upload_lento(&cloud, &ana, repo.path());
    entered_once(&cloud, &said, before);
}

/// The same when the retry comes after the first request finished; asked once more, the same upload
/// is answered the same and another history, identity or project is refused.
#[test]
fn a_retry_after_the_apply_finished_is_answered_the_same() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let (repo, before) = grown_upload(&cloud, &ana);
    APPLY_PATIENCE_MS.with(|p| p.set(SHORT_PATIENCE_MS));
    cloud
        .server
        .stall_apply(Duration::ZERO, Duration::from_secs(12));
    let said = upload_lento(&cloud, &ana, repo.path());
    entered_once(&cloud, &said, before);

    let asked: Value = cloud
        .server
        .received()
        .iter()
        .filter(|r| r.contains("\"op\":\"history_apply\""))
        .map(|r| serde_json::from_str(r).unwrap())
        .next_back()
        .unwrap();
    let ask = |id: &str, change: &dyn Fn(&mut Value)| {
        let mut request = asked.clone();
        request["id"] = json!(id);
        change(&mut request);
        cloud.server.handle_value(request)
    };
    let again = ask("otra-vez", &|_| {});
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["result"]["tx"], before + 1, "{again}");
    assert_eq!(again["result"]["commits"], 1, "{again}");
    let other = jig_types::Hash::of(b"otra historia").to_hex();
    for refused in [
        ask("otra-historia", &|r| r["args"]["hash"] = json!(other)),
        ask("otra-identidad", &|r| {
            r["caller"]["id"] = json!("eve");
            r["caller"]["upload"] = json!("eve");
        }),
        ask("otro-proyecto", &|r| r["args"]["project"] = json!("demo")),
    ] {
        assert_eq!(refused["ok"], false, "{refused}");
    }
    assert_eq!(tip_of(&cloud, "lento"), before + 1);
}

/// A proxy that closes the connection while the history is being applied changes nothing.
#[test]
fn a_connection_cut_while_applying_ends_well() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let (repo, before) = grown_upload(&cloud, &ana);
    cloud
        .server
        .stall_apply(Duration::from_secs(12), Duration::ZERO);
    let said = std::thread::scope(|s| {
        let upload = s.spawn(|| upload_lento(&cloud, &ana, repo.path()));
        let started = Instant::now();
        while !cloud.server.apply_stalled() {
            assert!(started.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(1));
        cloud.proxy.cut();
        upload.join().unwrap()
    });
    entered_once(&cloud, &said, before);
}

/// `git_mirror` loads every record of a project anyone may read: they load one at a time, as the
/// bundles are built, and the others are told to come back.
#[test]
fn many_git_mirrors_at_once_load_one_at_a_time() {
    let cloud = cloud();
    let server = &cloud.server;
    let ask = |id: String, args: Value| {
        server.handle_value(json!({"id": id, "op": "git_mirror", "args": args}))
    };
    // Six of three seconds: the last ones wait longer than the ten a turn is waited for.
    server.slow_mirror_loads(Duration::from_secs(3));
    let other = tempfile::tempdir().unwrap();
    write(other.path(), "a.txt", "a\n");
    let made = server.handle_value(
        json!({"id": "o", "op": "import", "args": {"project": "otro", "dir": other.path()}}),
    );
    assert_eq!(made["ok"], true, "{made}");
    let turned_away = std::thread::scope(|s| {
        let all: Vec<_> = (0..6)
            .map(|n| {
                let ask = &ask;
                s.spawn(move || {
                    let args = if n % 2 == 0 {
                        json!({"project": "demo", "sync": true})
                    } else {
                        json!({"project": "demo", "known_of": ["0".repeat(40)]})
                    };
                    for turned_away in 0..20 {
                        let reply = ask(format!("m{n}-{turned_away}"), args.clone());
                        if reply["ok"] == true {
                            return turned_away;
                        }
                        // Busy is what the network answers 429.
                        assert_eq!(reply["error"]["code"], "Busy", "{reply}");
                        assert_eq!(
                            reply["error"]["details"]["reason"], "bundle_busy",
                            "{reply}"
                        );
                        std::thread::sleep(Duration::from_secs(1));
                    }
                    panic!("never served");
                })
            })
            .collect();
        std::thread::sleep(Duration::from_secs(1));
        // A land of another project, and what only reads where the mirror is, do not wait.
        let started = Instant::now();
        let folder = server.handle_value(
            json!({"id": "s", "op": "start", "args": {"project": "otro", "task": "t", "agent": "a"}}),
        );
        assert_eq!(folder["ok"], true, "{folder}");
        write(
            Path::new(folder["result"]["path"].as_str().unwrap()),
            "b.txt",
            "b\n",
        );
        let landed = server.handle_value(json!({"id": "l", "op": "land", "args": {
            "folder": folder["result"]["folder"], "agent": "a", "motive": "m"}}));
        assert_eq!(landed["ok"], true, "{landed}");
        let looked = ask("look".into(), json!({"project": "demo"}));
        assert_eq!(looked["ok"], true, "{looked}");
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "{:?}",
            started.elapsed()
        );
        all.into_iter().map(|t| t.join().unwrap()).sum::<u32>()
    });
    assert_eq!(server.mirror_loads_peak(), 1);
    assert!(turned_away > 0);
}

/// Callers that hang up at once leave their request running: still one load at a time, a short line
/// behind it, and whoever finds it full is told so at once.
#[test]
fn callers_that_hang_up_do_not_pile_loads_up() {
    let cloud = cloud();
    let server = &cloud.server;
    server.slow_mirror_loads(Duration::from_millis(700));
    // What a caller that disconnects leaves behind: the request runs on, with nobody waiting for
    // it (the network front runs it on a blocking thread, which dropping the connection leaves be).
    let hung_up: Vec<_> = (0..30)
        .map(|n| {
            let server = Arc::clone(server);
            std::thread::spawn(move || {
                let (op, args) = match n % 2 {
                    0 => (
                        "git_mirror",
                        json!({"project": "demo", "known_of": ["0".repeat(40)]}),
                    ),
                    _ => ("git_index", json!({"project": "demo", "origin": "0000000"})),
                };
                server.handle_value(json!({"id": format!("h{n}"), "op": op, "args": args}));
            })
        })
        .collect();
    let filling = Instant::now();
    while server.turn_waiting() < 8 {
        assert!(
            filling.elapsed() < Duration::from_secs(60),
            "{}",
            server.turn_waiting()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    // The line is full: the answer does not wait for a turn.
    let asked = Instant::now();
    let full = server.handle_value(json!({"id": "f", "op": "git_mirror",
        "args": {"project": "demo", "sync": true}}));
    assert_eq!(full["error"]["details"]["reason"], "bundle_busy", "{full}");
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "{:?}",
        asked.elapsed()
    );
    // Once what was in line has run, the turn is free again.
    for request in hung_up {
        request.join().unwrap();
    }
    assert_eq!(server.turn_waiting(), 0);
    let later = server.handle_value(json!({"id": "g", "op": "git_mirror",
        "args": {"project": "demo", "sync": true}}));
    assert_eq!(later["ok"], true, "{later}");
    assert_eq!(server.mirror_loads_peak(), 1);
    assert!(server.mirror_loads() <= 11, "{}", server.mirror_loads());
}

/// `jig git mirror --sync` while another load has the turn for longer than one is waited for.
#[test]
fn git_mirror_of_the_cli_waits_its_turn() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let server = &cloud.server;
    server.slow_mirror_loads(Duration::from_secs(12));
    std::thread::scope(|s| {
        let other = s.spawn(|| {
            server.handle_value(json!({"id": "o", "op": "git_mirror",
                "args": {"project": "demo", "sync": true}}))
        });
        // The other load has the turn, and already knows how long it lasts.
        let started = Instant::now();
        while server.mirror_loads_peak() == 0 {
            assert!(started.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        server.slow_mirror_loads(Duration::ZERO);
        let args = [
            "--project",
            "demo",
            "--server",
            &cloud.url,
            "git",
            "mirror",
            "--sync",
        ];
        let mirror = ana.jig(&cloud, ana.scratch.path(), &args);
        assert!(mirror.ok, "{}", mirror.text);
        assert_eq!(other.join().unwrap()["ok"], true);
    });
}

#[test]
fn a_push_without_new_fills_a_project_just_created() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let made = cloud
        .server
        .handle_value(json!({"id": "c", "op": "project_create", "args": {"project": "destino"}}));
    assert_eq!(made["ok"], true, "{made}");
    let source = temp("o");
    write(source.path(), "a.txt", "uno\n");
    std::fs::create_dir(source.path().join("dir")).unwrap();
    write(source.path(), "dir/b.txt", "dos\n");
    let cwd = ana.scratch.path();
    // `start` makes its folder under the real home: a name of its own for each run.
    let origin = format!("origen-push-{}", std::process::id());
    let from = source.path().to_str().unwrap();
    ana.must(&cloud, cwd, &["import", from, "--project", origin.as_str()]);
    let push = |more: &[&str]| {
        let mut args = vec![
            "push",
            cloud.url.as_str(),
            "destino",
            "--project",
            origin.as_str(),
        ];
        args.extend(more);
        ana.must(&cloud, cwd, &args)
    };
    let dry = push(&["--dry-run", "--json"]);
    let dry: Value = serde_json::from_str(dry.trim()).unwrap();
    let id = dry["result"]["report_id"].as_str().unwrap();
    assert!(dry["result"]["report"].is_string(), "{dry}");
    assert!(dry["result"]["tip_review"].is_array(), "{dry}");
    let args = [
        "push",
        cloud.url.as_str(),
        "destino",
        "--project",
        origin.as_str(),
        "--json",
    ];
    let unread = ana.jig(&cloud, cwd, &args);
    assert!(!unread.ok, "{}", unread.text);
    let line = unread.text.lines().find(|l| l.starts_with('{'));
    let said: Value = serde_json::from_str(line.expect(&unread.text)).unwrap();
    assert_eq!(
        said["error"]["details"]["reason"], "rehearsal_unread",
        "{said}"
    );
    assert!(
        said["error"]["details"]["next"]
            .as_str()
            .unwrap()
            .ends_with("destino --dry-run"),
        "{said}"
    );
    push(&["--confirm", id]);

    let received = cloud.server.received();
    for op in [
        "push_state",
        "history_missing",
        "history_pack",
        "push_apply",
    ] {
        let name = format!("\"op\":\"{op}\"");
        let sent: Vec<&String> = received.iter().filter(|r| r.contains(&name)).collect();
        assert!(!sent.is_empty(), "{op}: {received:?}");
        for request in sent {
            assert!(request.contains("\"new\":false"), "{request}");
            assert!(!request.contains("\\/"), "{request}");
        }
    }
    let state = cloud
        .server
        .handle_value(json!({"id": "s", "op": "push_state", "args": {"project": "destino"}}));
    assert_eq!(state["result"]["pushed_up_to"], 1, "{state}");
    let again = push(&["--json"]);
    let again: Value = serde_json::from_str(again.trim()).unwrap();
    assert_eq!(again["result"]["up_to_date"], true, "{again}");
    assert_eq!(again["result"]["tip"], 1, "{again}");
    // A second push sends only what came after.
    let folder = ana.must(
        &cloud,
        cwd,
        &[
            "--project",
            origin.as_str(),
            "--json",
            "start",
            "otro cambio",
        ],
    );
    let folder: Value = serde_json::from_str(folder.trim()).unwrap();
    let folder = PathBuf::from(folder["result"]["path"].as_str().unwrap());
    write(&folder, "a.txt", "uno\ny tres\n");
    ana.must(&cloud, &folder, &["land", "tres"]);
    push(&[]);
    let state = cloud
        .server
        .handle_value(json!({"id": "s2", "op": "push_state", "args": {"project": "destino"}}));
    assert_eq!(state["result"]["pushed_up_to"], 2, "{state}");
}

/// A destination without `[scan]` keeps nothing out, and the rehearsal counts as the push does.
#[test]
fn a_rehearsal_counts_what_the_destination_keeps_out_as_the_push_does() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let made = cloud
        .server
        .handle_value(json!({"id": "c", "op": "project_create", "args": {"project": "destino"}}));
    assert_eq!(made["ok"], true, "{made}");
    let source = temp("o");
    write(source.path(), "a.txt", "uno\n");
    let cwd = ana.scratch.path();
    let origin = format!("origen-env-{}", std::process::id());
    let from = source.path().to_str().unwrap();
    ana.must(&cloud, cwd, &["import", from, "--project", origin.as_str()]);
    let folder = ana.must(
        &cloud,
        cwd,
        &["--project", origin.as_str(), "--json", "start", "env"],
    );
    let folder: Value = serde_json::from_str(folder.trim()).unwrap();
    let folder = PathBuf::from(folder["result"]["path"].as_str().unwrap());
    write(&folder, ".env", "A=1\n");
    ana.must(&cloud, &folder, &["land", "env"]);
    let push = |more: &[&str]| {
        let mut args = vec![
            "push",
            cloud.url.as_str(),
            "destino",
            "--project",
            origin.as_str(),
        ];
        args.extend(more);
        ana.jig(&cloud, cwd, &args)
    };
    let result = |out: &Out| {
        let line = out.text.lines().find(|l| l.starts_with('{'));
        let said: Value = serde_json::from_str(line.expect(&out.text)).unwrap();
        (said["ok"].clone(), said["result"].clone())
    };
    let held = |result: &Value| {
        let held = result["held"].as_array().cloned().unwrap_or_default();
        let paths: Vec<String> = (held.iter())
            .map(|h| h["path"].as_str().unwrap().to_string())
            .collect();
        paths
    };
    // Nothing is held.
    let mut id = String::new();
    for rehearsal in ["--dry-run", "--check-tip"] {
        let out = push(&[rehearsal, "--json"]);
        assert!(out.ok, "{}", out.text);
        let (ok, said) = result(&out);
        assert_eq!(ok, true, "{said}");
        assert_eq!(said["tip_blocked"], false, "{said}");
        assert!(held(&said).is_empty(), "{said}");
        id = said["report_id"].as_str().unwrap().to_string();
    }
    let real = push(&["--confirm", &id, "--json"]);
    assert!(real.ok, "{}", real.text);
    let (ok, said) = result(&real);
    assert_eq!(ok, true, "{said}");
    assert!(held(&said).is_empty(), "{said}");
    let there = |path: &str| {
        let args = json!({"project": "destino", "path": path});
        cloud
            .server
            .handle_value(json!({"id": path, "op": "cat", "args": args}))
    };
    assert_eq!(there("a.txt")["ok"], true, "{}", there("a.txt"));
    assert_eq!(there(".env")["ok"], true, "{}", there(".env"));
}

/// A history with a `revert` of one of the changes sent with it: the tree goes back to one already
/// sent, and what is undone has to be in the trunk of the receiver before the revert.
#[test]
fn a_push_of_a_history_with_a_revert_fills_a_project() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let made = cloud
        .server
        .handle_value(json!({"id": "c", "op": "project_create", "args": {"project": "destino"}}));
    assert_eq!(made["ok"], true, "{made}");
    let source = temp("o");
    write(source.path(), "a.txt", "uno\n");
    let cwd = ana.scratch.path();
    // `start` makes its folder under the real home: a name of its own for each run.
    let origin = format!("origen-revert-{}", std::process::id());
    let from = source.path().to_str().unwrap();
    ana.must(&cloud, cwd, &["import", from, "--project", origin.as_str()]);
    let folder = ana.must(
        &cloud,
        cwd,
        &["--project", origin.as_str(), "--json", "start", "cambios"],
    );
    let folder: Value = serde_json::from_str(folder.trim()).unwrap();
    let folder = PathBuf::from(folder["result"]["path"].as_str().unwrap());
    for name in ["b.txt", "c.txt"] {
        write(&folder, name, "algo\n");
        ana.must(&cloud, &folder, &["land", name]);
    }
    ana.must(
        &cloud,
        cwd,
        &[
            "--project",
            origin.as_str(),
            "revert",
            "@3",
            "--reason",
            "no iba",
        ],
    );
    ana.must(&cloud, &folder, &["sync"]);
    write(&folder, "d.txt", "mas\n");
    ana.must(&cloud, &folder, &["land", "d"]);
    let push = |more: &[&str]| {
        let mut args = vec![
            "push",
            cloud.url.as_str(),
            "destino",
            "--project",
            origin.as_str(),
        ];
        args.extend(more);
        ana.must(&cloud, cwd, &args)
    };
    let dry = push(&["--dry-run", "--json"]);
    let dry: Value = serde_json::from_str(dry.trim()).unwrap();
    push(&["--confirm", dry["result"]["report_id"].as_str().unwrap()]);
    let state = cloud
        .server
        .handle_value(json!({"id": "s", "op": "push_state", "args": {"project": "destino"}}));
    assert_eq!(state["result"]["pushed_up_to"], 5, "{state}");
}

/// Files under a `.cat` directory below `dir`.
fn cat_copies(dir: &Path, in_cat: bool) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.path().is_dir() {
            true => cat_copies(&e.path(), in_cat || e.file_name() == ".cat"),
            false => usize::from(in_cat),
        })
        .sum()
}

/// One request to the local `jigd` of `machine`.
fn local(machine: &Machine, op: &str, args: Value) -> Value {
    use std::io::BufRead as _;
    let socket = machine.home.path().join("jigd.sock");
    let mut socket = jig_fs::os::UnixStream::connect(socket).unwrap();
    let line = format!("{}\n", json!({"id": "local", "op": op, "args": args}));
    socket.write_all(line.as_bytes()).unwrap();
    let mut reply = String::new();
    std::io::BufReader::new(socket)
        .read_line(&mut reply)
        .unwrap();
    serde_json::from_str(&reply).unwrap()
}

/// A push reads packed contents without a copy of each in `blobs/.cat/`.
#[test]
fn a_push_of_packed_contents_writes_no_copy_of_them() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let made = cloud
        .server
        .handle_value(json!({"id": "c", "op": "project_create", "args": {"project": "destino"}}));
    assert_eq!(made["ok"], true, "{made}");
    let source = temp("o");
    for n in 0..20 {
        write(
            source.path(),
            &format!("f{n}.txt"),
            &format!("archivo {n}\n"),
        );
    }
    write(
        source.path(),
        "jig.toml",
        "[export]\nprivate = [\"no/**\"]\n",
    );
    let cwd = ana.scratch.path();
    let origin = format!("origen-copia-{}", std::process::id());
    let from = source.path().to_str().unwrap();
    ana.must(&cloud, cwd, &["import", from, "--project", origin.as_str()]);
    let packed = local(
        &ana,
        "gc",
        json!({"project": origin, "repack": true, "grace_s": 0}),
    );
    assert_eq!(packed["ok"], true, "{packed}");
    let dry = ana.must(
        &cloud,
        cwd,
        &[
            "push",
            cloud.url.as_str(),
            "destino",
            "--project",
            origin.as_str(),
            "--dry-run",
            "--json",
        ],
    );
    let dry: Value = serde_json::from_str(dry.trim()).unwrap();
    assert_eq!(dry["result"]["published_paths"], 21, "{dry}");
    assert_eq!(cat_copies(ana.home.path(), false), 0);
    // The walk asks in batches: no `show`, and one `cat`, for `[export] private` of the tip.
    let log = std::fs::read_to_string(ana.home.path().join("activity.log")).unwrap();
    let asked = |op: &str| -> u64 {
        (log.lines())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|l| l["op"] == op && l["ok"] == true)
            .map(|l| l["repeated"].as_u64().unwrap_or(1))
            .sum()
    };
    assert_eq!(asked("show"), 0, "{log}");
    assert!(asked("cat") <= 2, "{log}");
    assert_eq!(asked("read_batch"), 2, "{log}");
    // Asked the old way, the same content does make its copy: the count above can fail.
    let old = local(
        &ana,
        "cat",
        json!({"project": origin, "tx": 1, "path": "f0.txt"}),
    );
    assert_eq!(old["ok"], true, "{old}");
    assert_eq!(cat_copies(ana.home.path(), false), 1);
}

// The copy that follows the server: several machines on one project (309).

#[test]
fn an_open_folder_follows_the_server_by_itself_and_keeps_its_edits() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let e = eva.start(&cloud, "e");
    write(&e, "mio.txt", "de eva, sin entrar\n");
    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["land", "de ana"]);

    let said = eva.must(&cloud, &e, &["status"]);
    assert!(said.contains("se puso al día"), "{said}");
    assert_eq!(read(&e, "otro.txt"), "de ana\n");
    assert_eq!(read(&e, "mio.txt"), "de eva, sin entrar\n");
    let again = eva.must(&cloud, &e, &["status"]);
    assert!(!again.contains("se puso al día"), "{again}");

    // The same task again: the folder comes back at the tip.
    write(&a, "mas.txt", "más\n");
    ana.must(&cloud, &a, &["land", "más"]);
    assert_eq!(eva.start(&cloud, "e"), e);
    assert_eq!(read(&e, "mas.txt"), "más\n");
    assert_eq!(read(&e, "mio.txt"), "de eva, sin entrar\n");

    // A clash: nothing of the folder is touched, and it is said.
    write(&e, "texto.txt", "UNO\ndos de eva\ntres\n");
    write(&a, "texto.txt", "UNO\ndos de ana\ntres\n");
    write(&a, "tercero.txt", "3\n");
    ana.must(&cloud, &a, &["land", "dos"]);
    let said = eva.must(&cloud, &e, &["status"]);
    assert!(said.contains("Choque  1 archivo por arreglar"), "{said}");
    assert!(!said.contains("se puso al día"), "{said}");
    assert_eq!(read(&e, "texto.txt"), "UNO\ndos de eva\ntres\n");
    assert!(!e.join("tercero.txt").exists());
}

#[test]
fn without_a_connection_a_folder_is_worked_on_and_a_land_enters_once_later() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    cloud.cut_after(0);
    cloud.proxy.cut();
    write(&a, "otro.txt", "sin red\n");

    let status = ana.must(&cloud, &a, &["status"]);
    assert!(status.contains("sin respuesta"), "{status}");
    let diff = ana.must(&cloud, &a, &["diff"]);
    assert!(diff.contains("sin red"), "{diff}");
    for args in [&["log"][..], &["sync"]] {
        let out = ana.jig(&cloud, &a, args);
        assert!(!out.ok, "{args:?}: {}", out.text);
        assert!(out.text.contains("sin respuesta"), "{args:?}: {}", out.text);
    }
    let queued = ana.must(&cloud, &a, &["land", "sin red"]);
    assert!(queued.contains("En cola L1"), "{queued}");
    let again = ana.jig(&cloud, &a, &["land", "sin red"]);
    assert!(
        again.text.contains("Nada nuevo que encolar"),
        "{}",
        again.text
    );
    assert_eq!(tip(&cloud.server), 1);
    assert_eq!(read(&a, "otro.txt"), "sin red\n");
    // The current version is read from the copy, and tests run on what the folder holds.
    let shown = ana.must(&cloud, &a, &["cat", "texto.txt"]);
    assert!(shown.contains("sin conexión"), "{shown}");
    let tested = ana.must(&cloud, &a, &["test", "--", "true"]);
    assert!(tested.contains("sin conexión"), "{tested}");

    cloud.mend();
    ana.must(&cloud, &a, &["land", "sin red"]);
    assert_eq!(tip(&cloud.server), 2);
    assert!(!a.join(".jig/pending.json").exists());
}

#[test]
fn lands_made_without_a_connection_enter_in_order_once_it_is_back() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let (a, b) = (ana.start(&cloud, "a"), ana.start(&cloud, "b"));
    cloud.cut_after(0);
    cloud.proxy.cut();
    write(&a, "uno.txt", "uno\n");
    let first = ana.must(&cloud, &a, &["land", "el primero"]);
    assert!(first.contains("En cola L1"), "{first}");
    write(&a, "uno.txt", "uno\ndos\n");
    let second = ana.must(&cloud, &a, &["land", "el segundo"]);
    assert!(second.contains("En cola L2"), "{second}");
    write(&b, "otro.txt", "de b\n");
    let third = ana.must(&cloud, &b, &["land", "el de b"]);
    assert!(third.contains("En cola L3"), "{third}");
    // Nothing is left as draft, and the folder is not let go with the queue in it.
    assert!(!ana.must(&cloud, &a, &["diff"]).contains("uno.txt"));
    let released = ana.jig(&cloud, &a, &["release", "--discard"]);
    assert!(!released.ok, "{}", released.text);
    for part in ["L1", "L2", "--drop-pending"] {
        assert!(released.text.contains(part), "{part}: {}", released.text);
    }
    assert_eq!(tip(&cloud.server), 1);

    cloud.mend();
    let status = ana.must(&cloud, &a, &["status"]);
    for part in ["L1 entró como @2", "L2 entró como @3", "L3 entró como @4"] {
        assert!(status.contains(part), "{part}: {status}");
    }
    assert_eq!(tip(&cloud.server), 4);
    assert!(!a.join(".jig/queue").exists() && !b.join(".jig/queue").exists());
    assert!(!a.join(".jig/pending.json").exists());
    assert_eq!(read(&a, "uno.txt"), "uno\ndos\n");
}

#[test]
fn a_clash_in_the_queue_stops_that_folder_and_the_next_land_takes_the_rest() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    write(&e, "texto.txt", "uno\nde eva\ntres\n");
    eva.must(&cloud, &e, &["land", "de eva"]);
    cloud.cut_after(0);
    cloud.proxy.cut();
    write(&a, "libre.txt", "libre\n");
    ana.must(&cloud, &a, &["land", "sin choque"]);
    write(&a, "texto.txt", "uno\nde ana\ntres\n");
    ana.must(&cloud, &a, &["land", "choca"]);
    write(&a, "mas.txt", "mas\n");
    ana.must(&cloud, &a, &["land", "detrás"]);

    cloud.mend();
    // Sent by an order of another folder: the stop shows there, and stays until it is fixed.
    let b = ana.start(&cloud, "b");
    for _ in 0..2 {
        let outside = ana.must(&cloud, &b, &["status"]);
        assert!(
            outside.contains("1 carpeta tiene cambios que no entraron"),
            "{outside}"
        );
        let folders = ana.must(&cloud, &b, &["folders"]);
        assert!(folders.contains("PARADA, no entró: L2"), "{folders}");
        assert!(folders.contains("choca"), "{folders}");
    }
    let projects = ana.must(&cloud, &b, &["projects"]);
    assert!(
        projects.contains("1 carpeta con cambios sin entrar"),
        "{projects}"
    );
    // Nothing of `a` changed with the orders of `b`.
    assert_eq!(read(&a, "texto.txt"), "uno\nde ana\ntres\n");
    let status = ana.must(&cloud, &a, &["status"]);
    assert!(status.contains("L1 entró como @3"), "{status}");
    assert!(status.contains("la cola se detuvo"), "{status}");
    assert_eq!(tip(&cloud.server), 3, "{status}");
    assert_eq!(read(&a, "texto.txt"), "uno\nde ana\ntres\n");
    ana.jig(&cloud, &a, &["sync"]);
    assert!(read(&a, "texto.txt").contains("<<<<<<<"));
    write(&a, "texto.txt", "uno\nde las dos\ntres\n");
    ana.must(&cloud, &a, &["resolve", "texto.txt"]);
    ana.must(&cloud, &a, &["land", "lo que quedaba"]);
    assert_eq!(tip(&cloud.server), 4);
    let outside = ana.must(&cloud, &b, &["status"]);
    assert!(!outside.contains("cambios que no entraron"), "{outside}");
    assert!(!a.join(".jig/queue").exists());
    assert_eq!(read(&a, "mas.txt"), "mas\n");
}

#[test]
fn a_copy_is_woken_only_while_a_queue_of_it_waits_for_the_network() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let home = ana.home.path();
    assert!(jig_server::waiting_copies(home).is_empty());
    cloud.cut_after(0);
    cloud.proxy.cut();
    write(&a, "uno.txt", "uno\n");
    ana.must(&cloud, &a, &["land", "solo"]);
    assert_eq!(jig_server::waiting_copies(home), [ana.replica_dir(&cloud)]);
    // A stopped queue wakes nobody.
    std::fs::write(a.join(".jig/queue/stopped"), "parada").unwrap();
    assert!(jig_server::waiting_copies(home).is_empty());
}

// Waits for the minute tick of the copy's `jigd`: nothing runs in the folder meanwhile.
#[test]
fn a_queued_land_is_sent_by_the_tick_and_the_folder_hears_of_it_once() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    cloud.cut_after(0);
    cloud.proxy.cut();
    write(&a, "uno.txt", "uno\n");
    let queued = ana.must(&cloud, &a, &["land", "solo"]);
    assert!(queued.contains("En cola L1"), "{queued}");
    write(&a, "uno.txt", "uno\ny más\n");

    cloud.mend();
    let started = std::time::Instant::now();
    while tip(&cloud.server) < 2 && started.elapsed() < std::time::Duration::from_secs(200) {
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    assert_eq!(tip(&cloud.server), 2);
    // The server has it before the copy has finished with its folder.
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(read(&a, "uno.txt"), "uno\ny más\n");
    assert!(!a.join(".jig/queue").exists() && !a.join(".jig/pending.json").exists());

    let said = ana.must(&cloud, &a, &["status"]);
    assert!(said.contains("L1 entró como @2"), "{said}");
    let again = ana.must(&cloud, &a, &["status"]);
    assert!(!again.contains("L1 entró como @2"), "{again}");
    // What was written after queueing is still there, and still to be landed.
    assert_eq!(read(&a, "uno.txt"), "uno\ny más\n");
    ana.must(&cloud, &a, &["land", "el resto"]);
    assert_eq!(tip(&cloud.server), 3);
}

/// A trunk brought from a machine with a umask of 002 says of each file that the group may write it.
#[cfg(unix)]
#[test]
fn a_land_over_a_file_the_group_may_write_needs_only_its_answer() {
    use std::os::unix::fs::PermissionsExt;
    let cloud = cloud_of_mode(0o664);
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let busy = json!({"ok": false, "error": {"code": "NotFound", "message": "not now"}});
    cloud.server.rig("trunk_records", Some(busy));
    for (n, text) in [(2, "uno\n"), (3, "dos\n")] {
        write(&a, "otro.txt", text);
        write(&a, "nuevo.txt", text);
        let said = ana.must(&cloud, &a, &["--json", "land", text]);
        let reply: Value = serde_json::from_str(&said).unwrap();
        assert!(reply["result"]["sync_failed"].is_null(), "{said}");
        assert_eq!((tip(&cloud.server), base_of(&ana, &cloud, &a)), (n, n));
    }
    cloud.server.rig("trunk_records", None);
    ana.must(&cloud, &a, &["release"]);

    // Another copy, which takes it from the records, holds the same.
    eva.clone_demo(&cloud);
    let e = eva.start(&cloud, "e");
    for (folder, name, mode) in [
        (&a, "otro.txt", 0o664),
        (&e, "otro.txt", 0o664),
        (&e, "nuevo.txt", 0o644),
    ] {
        let meta = std::fs::metadata(folder.join(name)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, mode, "{name} {folder:?}");
        assert_eq!(read(folder, name), "dos\n");
    }
}

/// A umask of 002, the default of many Linux, writes files the server would not record.
#[cfg(unix)]
#[test]
fn a_landed_file_the_group_may_write_is_not_left_as_a_change() {
    use std::os::unix::fs::PermissionsExt;
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    write(&a, "otro.txt", "de ana\n");
    std::fs::set_permissions(a.join("otro.txt"), std::fs::Permissions::from_mode(0o664)).unwrap();
    ana.must(&cloud, &a, &["land", "de ana"]);
    ana.must(&cloud, &a, &["release"]);
}

#[test]
fn a_land_brings_nothing_of_the_others_into_the_folder() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    write(&e, "de-eva.txt", "eva\n");
    eva.must(&cloud, &e, &["land", "de eva"]);

    // Asking for the trunk would fail and be said: nothing asks for it, land after land.
    let busy = json!({"ok": false, "error": {"code": "NotFound", "message": "not now"}});
    cloud.server.rig("trunk_records", Some(busy));
    for (n, text) in [(3, "uno\n"), (4, "dos\n")] {
        write(&a, "de-ana.txt", text);
        let said = ana.must(&cloud, &a, &["--json", "land", text]);
        let reply: Value = serde_json::from_str(&said).unwrap();
        assert!(reply["result"]["sync_failed"].is_null(), "{said}");
        assert_eq!(reply["result"]["base_tx"], 1, "{said}");
        assert_eq!(tip(&cloud.server), n);
    }
    write(&a, "de-ana.txt", "tres\n");
    let said = ana.must(&cloud, &a, &["land", "tres"]);
    assert!(said.contains("tu carpeta sigue en @1"), "{said}");
    assert!(!a.join("de-eva.txt").exists());

    cloud.server.rig("trunk_records", None);
    ana.must(&cloud, &a, &["sync"]);
    assert_eq!(read(&a, "de-eva.txt"), "eva\n");
    assert_eq!(read(&a, "de-ana.txt"), "tres\n");
    assert_eq!(base_of(&ana, &cloud, &a), 5);
}

/// Both `land` at the same time.
fn land_both(cloud: &Cloud, one: (&Machine, &Path), two: (&Machine, &Path)) -> (Out, Out) {
    let together = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let land = |(machine, folder): (&Machine, &Path)| {
            together.wait();
            machine.jig(cloud, folder, &["land", &machine.name])
        };
        let other = scope.spawn(move || land(two));
        let first = land(one);
        (first, other.join().unwrap())
    })
}

#[test]
fn a_land_that_clashes_in_a_clone_marks_that_file_and_touches_nothing_else() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    let old = read(&e, "otro.txt");
    write(&a, "texto.txt", "uno\nDOS de ana\ntres\n");
    write(&a, "otro.txt", "otro de ana\n");
    write(&a, "nuevo.txt", "nuevo de ana\n");
    ana.must(&cloud, &a, &["land", "de ana"]);

    write(&e, "texto.txt", "uno\nDOS de eva\ntres\n");
    write(&e, "mio.txt", "de eva\n");
    let clash = eva.jig(&cloud, &e, &["land", "de eva"]);
    assert_eq!(clash.code, Some(3), "{}", clash.text);
    for said in [
        "Dejé las marcas en texto.txt",
        "la foto #",
        "no se tocó",
        "DOS de ana",
    ] {
        assert!(clash.text.contains(said), "{said}: {}", clash.text);
    }
    assert_eq!(tip(&cloud.server), 2);
    assert_eq!(
        read(&e, "texto.txt"),
        "uno\n<<<<<<< mine\nDOS de eva\n||||||| base\ndos\n=======\nDOS de ana\n>>>>>>> theirs\ntres\n"
    );
    assert_eq!(read(&e, "otro.txt"), old);
    assert!(!e.join("nuevo.txt").exists());
    assert_eq!(read(&e, "mio.txt"), "de eva\n");
    assert_eq!(base_of(&eva, &cloud, &e), 1);

    // Closed from there it enters; the rest of the trunk arrives with a `sync`.
    write(&e, "texto.txt", "uno\nDOS de las dos\ntres\n");
    eva.must(&cloud, &e, &["resolve", "texto.txt"]);
    eva.must(&cloud, &e, &["land", "las dos"]);
    assert_eq!(tip(&cloud.server), 3);
    ana.must(&cloud, &a, &["sync"]);
    eva.must(&cloud, &e, &["sync"]);
    for folder in [&a, &e] {
        assert_eq!(read(folder, "texto.txt"), "uno\nDOS de las dos\ntres\n");
        assert_eq!(read(folder, "otro.txt"), "otro de ana\n");
        assert_eq!(read(folder, "nuevo.txt"), "nuevo de ana\n");
        assert_eq!(read(folder, "mio.txt"), "de eva\n");
    }
}

/// A clone's `jigd` that dies while it writes down its own change, before and after the record.
#[test]
fn a_clone_killed_while_it_keeps_what_it_landed_ends_with_the_trunk_of_the_server() {
    // Over a file with the mode of a umask of 002 too, which the trunk keeps.
    for (point, mode) in [("copy_tree_kept", 0o664), ("copy_change_kept", 0o644)] {
        let cloud = cloud_of_mode(mode);
        let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
        ana.clone_demo(&cloud);
        eva.clone_demo(&cloud);
        let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
        let killed = Command::new("pkill")
            .args(["-9", "-f"])
            .arg(ana.home.path().file_name().unwrap())
            .status()
            .unwrap();
        assert!(killed.success());
        let mut dying = dying_jigd(&cloud, &ana, point);

        // Nothing else may bring the change, or the point would not be reached.
        let busy = json!({"ok": false, "error": {"code": "NotFound", "message": "not now"}});
        cloud.server.rig("trunk_records", Some(busy));
        write(&a, "otro.txt", "de ana\n");
        let out = ana.jig(&cloud, &a, &["land", "de ana"]);
        cloud.server.rig("trunk_records", None);
        if !fell(&mut dying) {
            dying.kill().unwrap();
            panic!("{point}: not reached: {}", out.text);
        }
        // Asked again to a new `jigd`, or told to: either way it is in the trunk once.
        assert_eq!(tip(&cloud.server), 2, "{point}: {}", out.text);

        write(&e, "de-eva.txt", "de eva\n");
        eva.must(&cloud, &e, &["land", "de eva"]);
        ana.must(&cloud, &a, &["sync"]);
        assert_eq!(base_of(&ana, &cloud, &a), 3, "{point}");
        assert_eq!(read(&a, "otro.txt"), "de ana\n");
        assert_eq!(read(&a, "de-eva.txt"), "de eva\n");
        write(&a, "otro.txt", "de ana otra vez\n");
        ana.must(&cloud, &a, &["land", "otra vez"]);
        assert_eq!(tip(&cloud.server), 4, "{point}: once each");
        assert_eq!(base_of(&ana, &cloud, &a), 4, "{point}");
    }
}

#[test]
fn two_machines_that_land_at_once_end_at_the_same_tip() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let e = eva.start(&cloud, "e");

    for round in 0..3u64 {
        write(&a, &format!("a{round}.txt"), "a\n");
        write(&e, &format!("e{round}.txt"), "e\n");
        let (one, two) = land_both(&cloud, (&ana, &a), (&eva, &e));
        assert!(one.ok && two.ok, "{}\n{}", one.text, two.text);
        assert_eq!(tip(&cloud.server), 3 + 2 * round);
    }
    for (machine, folder) in [(&ana, &a), (&eva, &e)] {
        machine.must(&cloud, folder, &["status"]);
        for name in ["a0.txt", "a2.txt", "e0.txt", "e2.txt"] {
            assert!(folder.join(name).is_file(), "{}: {name}", machine.name);
        }
        let status = machine.must(&cloud, folder, &["--json", "status"]);
        let status: Value = serde_json::from_str(&status).unwrap();
        assert_eq!(status["result"]["base_tx"], 7, "{status}");
        assert_eq!(status["result"]["tip"], 7, "{status}");
    }

    write(&a, "texto.txt", "UNO\ndos de ana\ntres\n");
    write(&e, "texto.txt", "UNO\ndos de eva\ntres\n");
    let (one, two) = land_both(&cloud, (&ana, &a), (&eva, &e));
    assert!(one.ok != two.ok, "{}\n{}", one.text, two.text);
    assert_eq!(tip(&cloud.server), 8);
    let (lost, folder) = if one.ok { (two, &e) } else { (one, &a) };
    assert!(lost.text.contains("texto.txt"), "{}", lost.text);
    let marked = read(folder, "texto.txt");
    assert!(
        marked.contains("<<<<<<<")
            && marked.contains("dos de ana")
            && marked.contains("dos de eva"),
        "{marked}"
    );
}

#[test]
#[ignore = "waits for the minute tick"]
fn a_running_copy_brings_the_trunk_without_being_asked() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let e = eva.start(&cloud, "e");
    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["land", "de ana"]);
    std::thread::sleep(Duration::from_secs(75));
    cloud.cut_after(0);
    cloud.proxy.cut();
    eva.must(&cloud, &e, &["status"]);
    assert_eq!(read(&e, "otro.txt"), "de ana\n");
}

#[test]
#[ignore = "a measurement, not a check"]
fn how_long_the_orders_of_a_copy_take() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let e = eva.start(&cloud, "e");
    const ROUNDS: usize = 15;
    let mut times: [(&str, Vec<Duration>); 5] =
        ["start", "cat", "land", "status", "status tras un land"].map(|n| (n, Vec::new()));
    let mut timed = |slot: usize, m: &Machine, cwd: &Path, args: &[&str]| {
        let from = Instant::now();
        m.must(&cloud, cwd, args);
        times[slot].1.push(from.elapsed());
    };
    for round in 0..ROUNDS {
        let task = format!("t{round}");
        let at = ["--server", &cloud.url, "--project", "demo"];
        let start = [&at[..], &["start", &task]].concat();
        timed(0, &ana, ana.scratch.path(), &start);
        let a = ana.start(&cloud, &task);
        timed(1, &ana, &a, &["cat", "texto.txt"]);
        write(&a, &format!("f{round}.txt"), "x\n");
        timed(2, &ana, &a, &["land", "uno"]);
        timed(3, &ana, &a, &["status"]);
        timed(4, &eva, &e, &["status"]);
        ana.must(&cloud, &a, &["release"]);
    }
    for (name, mut all) in times {
        all.sort();
        println!(
            "latencia {name}: mediana {:?}, máx {:?}",
            all[all.len() / 2],
            all[all.len() - 1]
        );
    }
}

/// Every kind of link and every order that until now was only tried on a project of this machine.
#[test]
fn every_link_and_every_order_of_a_folder_works_from_a_copy() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    let authority = cloud.url.trim_start_matches("https://");
    let dir = ana.home.path().join("remotes").join(authority);
    let key = Key::load_or_create(&dir.join("dpop.key")).unwrap();
    let scopes = "project:demo:read project:demo:land project:demo:note project:demo:admin";
    ana.allow(&cloud, &key, scopes);
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let ask = |op: &str, args: Value| {
        cloud
            .server
            .handle_value(json!({"id": "", "op": op, "args": args}))["result"]
            .clone()
    };
    let links = |tx: u64| ask("show", json!({"project": "demo", "tx": tx}))["links"].to_string();
    let mut wrong = Vec::new();
    let mut tried = |name: &str, args: &[&str]| {
        let out = ana.jig(&cloud, &a, args);
        if !out.ok {
            wrong.push(format!("{name} {args:?}: {}", out.text));
        }
        out
    };

    write(&a, "uno.txt", "1\n");
    tried("land", &["land", "uno"]);
    for (n, kind) in ["--follows", "--fixes", "--relates"].iter().enumerate() {
        write(&a, &format!("enlace{n}.txt"), "x\n");
        tried("link", &["land", "enlazado", kind, "@2"]);
    }
    let declared = [links(3), links(4), links(5)].join(" ");
    for kind in ["follows", "fixes", "relates"] {
        assert!(declared.contains(kind), "{declared}");
    }

    // Taken back from the copy, and brought again.
    tried("revert", &["revert", "@2", "--reason", "no era"]);
    assert_eq!(tip(&cloud.server), 6, "revert: {}", links(6));
    tried("sync", &["sync"]);
    assert!(!a.join("uno.txt").exists());
    tried("reapply", &["reapply", "@2"]);
    let again = ana.start(&cloud, "reaplicar @2: uno");
    assert_eq!(read(&again, "uno.txt"), "1\n");
    let out = ana.jig(&cloud, &again, &["land", "otra vez"]);
    assert!(out.ok, "land tras reapply: {}", out.text);
    assert_eq!(tip(&cloud.server), 7);
    assert!(links(7).contains("reapplies"), "{}", links(7));
    write(&again, "despues.txt", "d\n");
    ana.must(&cloud, &again, &["land", "después"]);
    assert!(!links(8).contains("reapplies"), "{}", links(8));
    ana.must(&cloud, &again, &["release"]);

    tried("note", &["note", "@3", "revisado"]);
    let shown = ask("show", json!({"project": "demo", "tx": 3})).to_string();
    assert!(shown.contains("revisado"), "note: {shown}");
    tried(
        "mark",
        &["mark", "create", "v1", "@3", "--fixed", "primera"],
    );
    tried("mark", &["mark", "list"]);
    let marks = ask("markers", json!({"project": "demo"})).to_string();
    assert!(marks.contains("v1"), "mark: {marks}");
    tried("show", &["show", "@7"]);
    tried("log", &["log"]);
    tried("sync", &["sync"]);
    tried("why", &["why", "despues.txt"]);
    let graft = ana.jig(&cloud, &a, &["graft", "v1@3", "no aqui"]);
    assert!(!graft.ok && graft.text.contains("copia"), "{}", graft.text);

    write(&a, "uno.txt", "suelto\n");
    tried("discard", &["discard", "--all"]);
    write(&a, "dos.txt", "a\n");
    write(&a, "tres.txt", "b\n");
    tried(
        "split",
        &[
            "split", "--paths", "dos.txt", "--motive", "dos", "--then", "--paths", "tres.txt",
            "--motive", "tres",
        ],
    );
    assert_eq!(tip(&cloud.server), 10, "split");
    tried("release", &["release"]);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// 309: the server runs no command (`server_exec` off), so the copy regenerates what two changes of
/// the same generated file need, and sends the result as part of its own change.
#[cfg(target_os = "linux")]
#[test]
fn a_copy_regenerates_for_a_server_that_runs_nothing() {
    let cloud = cloud_with(false);
    let toml = "[[merge.rules]]\npaths = [\"lock.txt\"]\nrule = \"regenerate\"\ncommand = \"sort deps.txt > lock.txt\"\n";
    let files = |deps: &str| json!([{"path": "deps.txt", "content": deps}, {"path": "lock.txt", "content": deps}]);
    land_files(
        &cloud,
        "toml",
        json!([
            {"path": "jig.toml", "content": toml},
            {"path": "deps.txt", "content": "a\nm\nz\n"},
            {"path": "lock.txt", "content": "a\nm\nz\n"},
        ]),
    );
    let off = cloud.server.handle_value(
        json!({"id": "", "op": "project_server_exec", "args": {"project": "demo", "allow": false}}),
    );
    assert_eq!(off["ok"], true, "{off}");
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let_jigd_run(&ana, &cloud, "demo");
    let bo = Machine::new(&cloud, "bo");
    bo.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let b = bo.start(&cloud, "b");
    write(&a, "deps.txt", "a\nm\ny\nz\n");
    write(&a, "lock.txt", "a\nm\ny\nz\n");
    write(&b, "deps.txt", "a\nm\nz\nzz\n");
    write(&b, "lock.txt", "a\nm\nz\nzz\n");
    land_files(&cloud, "primero", files("a\nb\nm\nz\n"));

    // The command came from the server: it runs only once this machine's person approves it.
    let asked = ana.jig(&cloud, &a, &["land", "segundo"]);
    assert!(!asked.ok, "{}", asked.text);
    let hash = hash_in(&asked.text);
    assert!(approve(&ana, &cloud, &hash).ok);
    let before = tip(&cloud.server);
    let landed = ana.must(&cloud, &a, &["land", "segundo"]);
    assert!(landed.contains("lock.txt"), "{landed}");
    assert_eq!(tip(&cloud.server), before + 1);
    assert_eq!(read(&a, "deps.txt"), "a\nb\nm\ny\nz\n");
    assert_eq!(read(&a, "lock.txt"), "a\nb\nm\ny\nz\n");

    // A copy that runs nothing either is told how, and does it by hand.
    let refused = bo.jig(&cloud, &b, &["land", "tercero"]);
    assert!(!refused.ok, "{}", refused.text);
    assert!(
        refused.text.contains("server-exec demo on"),
        "{}",
        refused.text
    );
    // Its own version stays, as a conflict it closes and then makes again.
    let synced = bo.jig(&cloud, &b, &["sync"]);
    assert!(
        !synced.ok && synced.text.contains("lock.txt"),
        "{}",
        synced.text
    );
    assert_eq!(read(&b, "lock.txt"), "a\nm\nz\nzz\n");
    bo.must(&cloud, &b, &["resolve", "lock.txt", "--mine"]);
    write(&b, "lock.txt", "a\nb\nm\ny\nz\nzz\n");
    let before = tip(&cloud.server);
    bo.must(&cloud, &b, &["land", "tercero"]);
    assert_eq!(tip(&cloud.server), before + 1);
    assert_eq!(read(&b, "lock.txt"), "a\nb\nm\ny\nz\nzz\n");

    // Undoing the first change needs the file regenerated: said, and nothing enters.
    let before = tip(&cloud.server);
    // A copy does not revert (its trunk is the server's): asked of the server.
    let reverted = cloud.server.handle_value(
        json!({"id": "r", "op": "revert", "args": {"project": "demo", "tx": 3, "motive": "rompe"}}),
    );
    assert_eq!(reverted["ok"], false, "{reverted}");
    assert!(
        reverted["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pide regenerar lock.txt"),
        "{reverted}"
    );
    assert_eq!(tip(&cloud.server), before);
}

/// The presence rows of the cloud once `ready` likes them: the copy announces itself apart.
fn presence(cloud: &Cloud, ready: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    let ask = json!({"id": "f", "op": "folders", "args": {"project": "demo"}});
    let from = Instant::now();
    loop {
        let reply = cloud.server.handle_value(ask.clone());
        let rows = reply["result"]["folders"].as_array().cloned().unwrap();
        if ready(&rows) || from.elapsed() > Duration::from_secs(20) {
            return rows;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_copy_tells_the_server_who_works_on_what_until_it_releases() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let a = ana.start(&cloud, "arreglar");
    let rows = presence(&cloud, |r| r.len() == 1);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["agent"], "ana", "{rows:?}");
    assert_eq!(rows[0]["task"], "arreglar");

    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["status"]);
    let rows = presence(&cloud, |r| r[0]["paths"] == json!(["otro.txt"]));
    assert_eq!(rows[0]["paths"], json!(["otro.txt"]), "{rows:?}");

    eva.start(&cloud, "mirar");
    assert_eq!(presence(&cloud, |r| r.len() == 2).len(), 2);

    ana.must(&cloud, &a, &["land", "de ana"]);
    let landed = |r: &Value| r["agent"] == "ana" && r["base"] == 2 && r["paths"] == json!([]);
    let rows = presence(&cloud, |r| r.iter().any(landed));
    assert!(rows.iter().any(landed), "{rows:?}");
    // A named agent of the same person has its own row, signed like what it enters.
    let out = ana
        .command(
            &cloud,
            ana.scratch.path(),
            &[
                "--server",
                &cloud.url,
                "--project",
                "demo",
                "start",
                "otra cosa",
            ],
        )
        .env("JIG_AGENT", "robot")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let robot = |r: &Value| r["agent"] == "ana/robot";
    let rows = presence(&cloud, |r| r.iter().any(robot));
    assert!(rows.iter().any(robot), "{rows:?}");
    let folder = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(PathBuf::from)
        .unwrap();
    // The folder is the robot's: it is released under its name.
    let out = ana
        .command(&cloud, &folder, &["release"])
        .env("JIG_AGENT", "robot")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!presence(&cloud, |r| !r.iter().any(robot)).iter().any(robot));

    ana.must(&cloud, &a, &["release"]);
    let rows = presence(&cloud, |r| r.len() == 1);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["agent"], "eva");
}

#[test]
fn an_order_says_only_the_row_of_its_own_agent() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "una");
    let server = ["--server", &cloud.url, "--project", "demo", "--json"];
    let start = [&server[..], &["start", "otra"]].concat();
    let mut command = ana.command(&cloud, ana.scratch.path(), &start);
    let out = command.env("JIG_AGENT", "robot").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(presence(&cloud, |r| r.len() == 2).len(), 2);
    // What `start` says apart is all said.
    std::thread::sleep(Duration::from_millis(500));

    let before = requests(&cloud, "presence");
    write(&a, "otro.txt", "de ana\n");
    ana.must(&cloud, &a, &["status"]);
    let said = |r: &Value| r["agent"] == "ana" && r["paths"] == json!(["otro.txt"]);
    let rows = presence(&cloud, |r| r.iter().any(said));
    assert!(rows.iter().any(said), "{rows:?}");
    assert_eq!(rows.len(), 2, "{rows:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(requests(&cloud, "presence") - before, 1);
}

#[test]
fn a_sync_asks_for_the_health_of_the_trunk_once_and_says_that_of_the_tip_it_brought() {
    let cloud = cloud();
    let (ana, eva) = (Machine::new(&cloud, "ana"), Machine::new(&cloud, "eva"));
    ana.clone_demo(&cloud);
    eva.clone_demo(&cloud);
    let (a, e) = (ana.start(&cloud, "a"), eva.start(&cloud, "e"));
    write(&e, "otro.txt", "de eva\n");
    eva.must(&cloud, &e, &["land", "de eva"]);
    let sync = || -> (u64, usize) {
        let before = requests(&cloud, "verify_status");
        let text = ana.must(&cloud, &a, &["--json", "sync"]);
        let reply: Value = serde_json::from_str(&text).unwrap();
        let tip = reply["result"]["trunk"]["tip"].as_u64().unwrap();
        (tip, requests(&cloud, "verify_status") - before)
    };
    assert_eq!(sync(), (2, 1));

    // One that is of another tip is not what this `sync` says: it is asked again.
    let panel = json!({"ok": true, "result": {"project": "demo", "mode": "manual", "tip": 1}});
    cloud.server.rig("verify_status", Some(panel));
    assert_eq!(sync().1, 2);
}

#[test]
fn a_content_a_copy_lost_comes_back_when_a_sync_needs_it() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let (a, late) = (ana.start(&cloud, "a"), ana.start(&cloud, "atrasada"));
    assert_ne!(a, late);
    let text = "contenido que se va a perder\n";
    write(&a, "texto.txt", text);
    ana.must(&cloud, &a, &["land", "uno"]);
    let hex = jig_types::Hash::of(text.as_bytes()).to_hex();
    let blob =
        (ana.replica_dir(&cloud)).join(format!("projects/demo/blobs/{}/{}", &hex[..2], &hex[2..]));
    std::fs::remove_file(&blob).unwrap();

    ana.must(&cloud, &late, &["sync"]);

    assert_eq!(read(&late, "texto.txt"), text);
    assert_eq!(std::fs::read(&blob).unwrap(), text.as_bytes());
}

#[test]
fn the_agent_of_a_persons_session_is_told_of_its_revert_and_its_release_closes_its_row() {
    let cloud = cloud();
    // Its token names the same identity and person: a person's own session.
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let as_x = |cwd: &Path, args: &[&str]| -> String {
        let mut command = ana.command(&cloud, cwd, args);
        let out = command.env("JIG_AGENT", "x").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "jig {args:?}: {text}{errors}");
        text
    };
    let server = ["--server", &cloud.url, "--project", "demo", "--json"];
    let start = [&server[..], &["start", "arreglar"]].concat();
    let reply: Value = serde_json::from_str(&as_x(ana.scratch.path(), &start)).unwrap();
    let a = PathBuf::from(reply["result"]["path"].as_str().unwrap());
    write(&a, "otro.txt", "de x\n");
    as_x(&a, &["land", "de x"]);
    let show = json!({"id": "s", "op": "show", "args": {"project": "demo", "tx": 2}});
    let record = cloud.server.handle_value(show);
    assert_eq!(record["result"]["agent"], "ana/x", "{record}");
    let reverted = cloud.server.handle_value(
        json!({"id": "r", "op": "revert", "args": {"project": "demo", "tx": 2, "motive": "rompe"}}),
    );
    assert_eq!(reverted["ok"], true, "{reverted}");
    let synced: Value = serde_json::from_str(&as_x(&a, &["--json", "sync"])).unwrap();
    assert_eq!(synced["result"]["reverted"][0]["tx"], 2, "{synced}");
    let its_row = |r: &Value| r["agent"] == "ana/x";
    let rows = presence(&cloud, |r| r.iter().any(its_row));
    assert!(rows.iter().any(its_row), "{rows:?}");
    as_x(&a, &["release"]);
    let rows = presence(&cloud, |r| r.is_empty());
    assert!(rows.is_empty(), "{rows:?}");
}

#[test]
fn a_clone_of_a_project_that_only_receives_does_not_invite_to_work_in_it() {
    let cloud = cloud();
    let link = cloud._home.path().join("projects/demo/pushed_from.json");
    std::fs::write(
        link,
        r#"{"linked_origin":"x","pushed_up_to":1,"rules":"r"}"#,
    )
    .unwrap();
    let ana = Machine::new(&cloud, "ana");
    let target = format!("{}/demo", cloud.url);
    let text = ana.must(&cloud, ana.scratch.path(), &["clone", &target, "copia"]);
    assert!(text.contains("solo recibe"), "{text}");
    for invite in ["jig land", " start "] {
        assert!(!text.contains(invite), "{invite}: {text}");
    }
    assert_eq!(
        read(&ana.scratch.path().join("copia"), "otro.txt"),
        "nada\n"
    );
}

#[test]
fn projects_after_a_login_lists_those_of_the_server() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read");
    let text = ana.must(&cloud, ana.scratch.path(), &["projects"]);
    assert!(text.contains(&cloud.url) && text.contains("demo"), "{text}");
    assert!(!text.contains("No hay proyectos"), "{text}");
    let json = ana.must(&cloud, ana.scratch.path(), &["--json", "projects"]);
    let json: Value = serde_json::from_str(json.trim()).unwrap();
    assert_eq!(
        json["result"]["servers"][0]["projects"][0], "demo",
        "{json}"
    );
}

#[test]
fn git_upload_keeps_the_dates_of_the_commits() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = temp("g");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    write(repo.path(), "a.txt", "uno\n");
    git_in(repo.path(), &["add", "-A"]);
    let made = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["-c", "user.name=Ana", "-c", "user.email=ana@example.com"])
        .args(["commit", "-q", "-m", "antiguo"])
        .env("GIT_AUTHOR_DATE", "1577934245 +0000")
        .env("GIT_COMMITTER_DATE", "1577934245 +0000")
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let source = repo.path().to_str().unwrap();
    ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "git",
            "upload",
            source,
            "--project",
            "historia",
        ],
    );
    let log = cloud
        .server
        .handle_value(json!({"id": "l", "op": "log", "args": {"project": "historia"}}));
    let records = log["result"]["records"].as_array().unwrap();
    let dated = records
        .iter()
        .any(|r| r["time_unix_ms"] == 1_577_934_245_000u64);
    assert!(dated, "{log}");
}

#[test]
fn a_copy_asks_its_server_what_is_green_and_says_when_it_cannot() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "a");
    let panel = json!({"ok": true, "result": {"project": "demo", "enabled": true, "mode": "manual",
        "tip": 1, "unverified": 0, "green": {"tx": 1, "scope": "full", "kind": "", "time_ms": 1}}});
    cloud.server.rig("verify_status", Some(panel));
    let said = ana.must(&cloud, &a, &["verify"]);
    assert!(said.contains("Verde @1"), "{said}");
    let said = ana.must(&cloud, &a, &["status"]);
    assert!(said.contains("tronco @1 · verde"), "{said}");
    cloud.server.rig("verify_status", None);

    cloud.cut_after(0);
    cloud.proxy.cut();
    let out = ana.jig(&cloud, &a, &["verify"]);
    assert!(
        !out.ok && out.text.contains("no puedo preguntar al servidor"),
        "{}",
        out.text
    );
    let said = ana.must(&cloud, &a, &["status"]);
    assert!(said.contains("no puedo preguntar al servidor"), "{said}");
    assert!(!said.contains("sin verde"), "{said}");
}

#[test]
fn hot_zones_count_the_agents_of_other_machines() {
    let cloud = cloud_with(false);
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let call = |op: &str, args: Value| {
        let reply = cloud
            .server
            .handle_value(json!({"id": "h", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    };
    let here = call(
        "start",
        json!({"project": "demo", "task": "aqui", "agent": "bea"}),
    );
    let local = PathBuf::from(here["path"].as_str().unwrap());
    std::fs::create_dir_all(local.join("zona")).unwrap();
    write(&local, "zona/comun.txt", "de bea\n");
    let id = local.file_name().unwrap().to_str().unwrap();
    call("status", json!({"folder": id}));

    let a = ana.start(&cloud, "alla");
    std::fs::create_dir_all(a.join("zona")).unwrap();
    write(&a, "zona/comun.txt", "de ana\n");
    ana.must(&cloud, &a, &["status"]);
    presence(&cloud, |r| {
        r.iter()
            .any(|f| f["paths"] == json!(["zona/comun.txt"]) && f["agent"] == "ana")
    });

    let board = call("board", json!({"project": "demo"}));
    let hot = board["hot_zones"].as_array().unwrap();
    assert_eq!(hot.len(), 1, "{board}");
    assert_eq!(hot[0]["folders"].as_array().unwrap().len(), 2, "{board}");
    assert_eq!(hot[0]["shared_paths"], json!(["zona/comun.txt"]), "{board}");
}

/// `jig hook <event>` of a machine, with `input` on its standard input.
fn hook(machine: &Machine, cloud: &Cloud, event: &str, input: &Value) -> String {
    let mut child = machine
        .command(cloud, machine.scratch.path(), &["hook", event])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        input.to_string().as_bytes(),
    )
    .unwrap();
    String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned()
}

#[test]
fn a_copy_says_which_row_a_sub_agent_hangs_from_and_when_it_ends() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let a = ana.start(&cloud, "jefe");
    std::fs::write(
        a.join(".jig").join("agent-kit.json"),
        json!({"subagents": {"enabled": true, "mode": "isolated"}}).to_string(),
    )
    .unwrap();
    let input = json!({"hook_event_name": "SubagentStart", "cwd": a, "session_id": "s",
        "agent_type": "general-purpose", "agent_id": "abc123"});
    let said = hook(&ana, &cloud, "subagent-start", &input);
    let child = |r: &Value| r["parent"].is_string();
    let rows = presence(&cloud, |r| r.iter().any(child));
    let born = rows
        .iter()
        .find(|r| child(r))
        .unwrap_or_else(|| panic!("{said} {rows:?}"));
    let parent = rows.iter().find(|r| r["id"] == born["parent"]).unwrap();
    assert_eq!(born["agent_parent"], parent["agent"], "{rows:?}");

    let input = json!({"hook_event_name": "SubagentStop", "cwd": a, "session_id": "s",
        "agent_type": "general-purpose", "agent_id": "abc123"});
    hook(&ana, &cloud, "subagent-stop", &input);
    let ask = json!({"id": "e", "op": "events", "args": {"project": "demo", "after": 0}});
    let from = Instant::now();
    loop {
        let reply = cloud.server.handle_value(ask.clone());
        let events = reply["result"]["events"].to_string();
        if events.contains("child_finished") {
            break;
        }
        assert!(from.elapsed() < Duration::from_secs(20), "{reply}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How many requests of `op` the server got.
fn requests(cloud: &Cloud, op: &str) -> usize {
    let op = format!("\"op\":\"{op}\"");
    let received = cloud.server.received();
    received.iter().filter(|r| r.contains(&op)).count()
}

/// A repository of `files` files and three commits, the last two changing a few of them.
fn three_commits(files: u64) -> TempDir {
    let repo = temp("lr");
    git_in(repo.path(), &["init", "-q", "-b", "main"]);
    // Text that does not compress to nothing, so that a small cap splits it.
    let text = |n: u64| -> String {
        (0..200)
            .map(|i| format!("{:x}\n", (n * 1000 + i).wrapping_mul(0x9E37_79B9_7F4A_7C15)))
            .collect()
    };
    for round in 0..3 {
        let changed = if round == 0 { files } else { 5 };
        for n in 0..changed {
            let more = "otra\n".repeat(round);
            write(
                repo.path(),
                &format!("f{n}.txt"),
                &format!("{}{more}", text(n)),
            );
        }
        git_in(repo.path(), &["add", "-A"]);
        let who = ["-c", "user.name=Ana", "-c", "user.email=ana@example.com"];
        git_in(
            repo.path(),
            &[&who[..], &["commit", "-q", "-m", "c"]].concat(),
        );
    }
    repo
}

/// The `ping` of a server from before lots could make a project, with lots of at most `max`.
fn pings_as_without_new_lots(cloud: &Cloud, max: u64) {
    let result = json!({"capabilities": ["history_upload", "history_push", "history_pack"],
        "history_pack_max_bytes": max});
    cloud
        .server
        .rig("ping", Some(json!({"ok": true, "result": result})));
}

/// A new project gets its contents in a few lots, not in one request each; a server that does not
/// say it takes them that way gets them one by one, as before.
#[test]
fn a_new_project_is_uploaded_in_lots_and_one_by_one_to_an_older_server() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = three_commits(200);
    let source = repo.path().to_str().unwrap();
    let run = |args: &[&str]| {
        let mut all = vec!["--server", &cloud.url, "--project"];
        all.extend(args);
        ana.must(&cloud, ana.scratch.path(), &all)
    };
    let sent = || {
        (
            requests(&cloud, "history_put"),
            requests(&cloud, "history_pack"),
        )
    };

    run(&["subido", "git", "upload", source]);
    let upload = sent();
    assert!(upload.0 == 0 && (1..=4).contains(&upload.1), "{upload:?}");
    run(&["importado", "git", "import", "--history", source]);
    let import = sent();
    assert!(
        import.0 == 0 && (1..=4).contains(&(import.1 - upload.1)),
        "{import:?}"
    );
    assert_eq!(files_under(&cloud._home.path().join("uploads")), 0);

    pings_as_without_new_lots(&cloud, 3 << 20);
    run(&["viejo", "git", "upload", source]);
    let old = sent();
    assert!(old.0 > 200 && old.1 == import.1, "{old:?}");
    run(&["viejo2", "git", "import", "--history", source]);
    let old2 = sent();
    assert!(old2.0 - old.0 > 200 && old2.1 == import.1, "{old2:?}");
}

/// A lot that does not arrive leaves no project; the same order again sends only what is missing.
#[test]
fn an_upload_to_a_new_project_cut_between_lots_is_completed_by_repeating_it() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let repo = three_commits(300);
    let source = repo.path().to_str().unwrap();
    let mut args = vec!["--server", &cloud.url, "--project", "partido"];
    args.extend(["git", "upload", source]);
    let result = json!({"capabilities": ["history_upload", "history_pack", "history_pack_new"],
        "history_pack_max_bytes": 100_000});
    cloud
        .server
        .rig("ping", Some(json!({"ok": true, "result": result})));
    let lost = json!({"ok": false, "error": {"code": "Io", "message": "se cortó"}});
    cloud.server.rig_after("history_pack", 2, Some(lost));
    let first = ana.jig(&cloud, ana.scratch.path(), &args);
    assert!(!first.ok, "{}", first.text);
    assert_eq!(requests(&cloud, "history_apply"), 0);
    let log = json!({"id": "l", "op": "log", "args": {"project": "partido"}});
    assert_eq!(cloud.server.handle_value(log.clone())["ok"], false);
    let waiting = files_under(&cloud._home.path().join("uploads"));
    assert!(waiting > 0);
    let before = requests(&cloud, "history_pack");

    cloud.server.rig_after("history_pack", 0, None);
    ana.must(&cloud, ana.scratch.path(), &args);
    let again = requests(&cloud, "history_pack") - before;
    assert_eq!(cloud.server.handle_value(log)["result"]["tip"], 3);
    assert_eq!(requests(&cloud, "history_put"), 0);
    // The two lots that arrived are not sent again.
    let so_far = requests(&cloud, "history_pack");
    args[3] = "entero";
    ana.must(&cloud, ana.scratch.path(), &args);
    let whole = requests(&cloud, "history_pack") - so_far;
    assert!(again + 2 <= whole, "{again} of {whole}");
}

/// The first push to a destination sends its contents and its records in lots.
#[test]
fn a_first_push_goes_in_lots() {
    let cloud = cloud();
    let ana = uploader_of(&cloud);
    let source = temp("lp");
    for n in 0..200 {
        write(
            source.path(),
            &format!("f{n}.txt"),
            &format!("contenido {n}\n"),
        );
    }
    let cwd = ana.scratch.path();
    let from = source.path().to_str().unwrap();
    ana.must(&cloud, cwd, &["import", from, "--project", "origen"]);
    let push = |name: &str| {
        let url = cloud.url.as_str();
        let mut args = vec!["--project", "origen", "push", url, name, "--new"];
        let dry: Vec<&str> = args
            .iter()
            .copied()
            .chain(["--dry-run", "--json"])
            .collect();
        let said = ana.must(&cloud, cwd, &dry);
        let said: Value = serde_json::from_str(said.trim().lines().last().unwrap()).unwrap();
        let id = said["result"]["report_id"].as_str().unwrap().to_string();
        args.extend(["--confirm", &id]);
        ana.must(&cloud, cwd, &args)
    };
    let sent = || {
        (
            requests(&cloud, "history_put"),
            requests(&cloud, "history_pack"),
        )
    };
    push("destino");
    let new = sent();
    assert!(new.0 == 0 && (1..=4).contains(&new.1), "{new:?}");
    assert_eq!(files_under(&cloud._home.path().join("uploads")), 0);

    pings_as_without_new_lots(&cloud, 3 << 20);
    push("destino-viejo");
    let old = sent();
    assert!(old.0 > 200 && old.1 == new.1, "{old:?}");
}

/// A clone does not verify anything itself: the status of a red trunk and the log behind it are both the
/// server's.
#[test]
fn a_clone_shows_the_log_of_a_red_trunk_of_the_server() {
    let cloud = cloud_with(false);
    let ok = |op: &str, args: Value| {
        let reply = cloud
            .server
            .handle_value(json!({"id": "s", "op": op, "args": args}));
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["result"].clone()
    };
    let started = ok(
        "start",
        json!({"project": "demo", "task": "t", "agent": "srv"}),
    );
    let folder = PathBuf::from(started["path"].as_str().unwrap());
    write(
        &folder,
        "jig.toml",
        "[commands]\ntest = \"sh t.sh\"\n[verify]\nauto_revert = false\n",
    );
    write(&folder, "t.sh", "echo FIN-DEL-REGISTRO\nexit 1\n");
    ok(
        "land",
        json!({"folder": started["folder"], "agent": "srv", "motive": "m"}),
    );
    ok("verify_now", json!({"project": "demo"}));
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let status = ok("verify_status", json!({"project": "demo"}));
        if status["blocked"].is_object() && status["running"].is_null() {
            break;
        }
        assert!(std::time::Instant::now() < end, "{status}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "a");
    let out = ana.must(&cloud, &folder, &["verify"]);
    assert!(out.contains("│ FIN-DEL-REGISTRO"), "{out}");
}

/// What two runs of a command may differ in: numbers (ids, times, folders, ports).
fn steady(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c.is_ascii_digit() {
            true if out.ends_with('#') => {}
            true => out.push('#'),
            false => out.push(c),
        }
    }
    out
}

#[test]
fn in_a_folder_of_a_clone_naming_its_server_finds_the_same_session() {
    let cloud = cloud();
    let ana = Machine::logged_in(&cloud, "ana", "project:demo:read project:demo:land");
    ana.clone_demo(&cloud);
    let spare = temp("e");
    // Every command that takes `--server` and ends by itself. `{n}` tells apart the two runs.
    const READS: &[&str] = &[
        "status",
        "projects",
        "photos",
        "config lang",
        "log",
        "events",
        "blame texto.txt",
        "queue",
        "tests",
        "runs",
        "zones",
        "git mirror",
        "git mirror status",
        "git index",
        "diff",
        "show",
        "show @1 --diff",
        "show @1 --diff --json",
        "why texto.txt",
        "search dos",
        "search --status",
        "trust",
        "agent-kit show",
        "cat texto.txt",
        "cat texto.txt --inline",
        "cat --base texto.txt",
        "tree",
        "folders",
        "board",
        "leftovers",
        "verify",
        "approvals",
        "derivatives",
        "project show",
        "health",
        "trunk list",
        "stats",
        "cuts",
        "mark list",
        "version",
        "help",
    ];
    const WRITES: &[&str] = &[
        "start otra{n}",
        "land nada",
        "sync",
        "resolve texto.txt --theirs",
        "resolve texto.txt otro.txt --mine",
        "undo 1",
        "discard --all",
        "release",
        "split --paths texto.txt --reason x",
        "adopt demo-99",
        "test -- true",
        "mark create v{n} @1 porque",
        "note @1 hola",
        "export {spare}/e{n}",
        "git export {spare}/g{n}",
        "git upload {spare} --dry-run",
        "git pull origin --dry-run",
        "git mirror off",
        "git mirror run",
        "verify --now",
        "verify --cancel",
        "verify --forget",
        "verify --dismiss 1 no",
        "revert @1",
        "reapply @1",
        "repair @1",
        "gc --dry-run",
        "search --reindex",
        "approve A1",
        "reject A1 no",
        "reclaim A1",
        "runner allow https://iss.test r1",
        "runner revoke https://iss.test r1",
        "trunk create t{n}",
        "graft t9 porque",
        "import {spare} --project imp{n}",
        "init {spare}/i{n}",
        "hook Stop",
    ];
    // These are the server's to answer: named, it is asked; otherwise this machine's `jigd` answers
    // (and says the order is the server's, or makes the new project here).
    const ASKS_THE_SERVER: &[&str] = &[
        "health",
        "git mirror",
        "verify --now",
        "repair @1",
        "approve A1",
        "reject A1 no",
        "graft t9 porque",
        "import {spare} --project imp{n}",
        "init {spare}/i{n}",
        "git export {spare}/g{n}",
        "git upload {spare} --dry-run",
        "runner allow https://iss.test r1",
        "runner revoke https://iss.test r1",
    ];
    let mut wrong = Vec::new();
    let reader = ana.start(&cloud, "leer");
    let commands = READS
        .iter()
        .map(|c| (c, false))
        .chain(WRITES.iter().map(|c| (c, true)));
    for (at, (command, writes)) in commands.enumerate() {
        let run = |n: usize, named: bool| {
            let folder = match writes {
                true => ana.start(&cloud, &format!("t{at}-{n}")),
                false => reader.clone(),
            };
            let words: Vec<String> = command
                .split(' ')
                .map(|w| {
                    w.replace("{n}", &n.to_string())
                        .replace("{spare}", &spare.path().display().to_string())
                })
                .collect();
            let mut args: Vec<&str> = Vec::new();
            if named {
                args.extend(["--server", &cloud.url]);
            }
            args.extend(words.iter().map(String::as_str));
            ana.jig(&cloud, &folder, &args)
        };
        let (plain, named) = (run(1, false), run(2, true));
        let lost = ["no ha entrado", "has not signed in"]
            .iter()
            .any(|words| named.text.contains(words));
        let differs = !ASKS_THE_SERVER.contains(command) && plain.code != named.code;
        if lost || differs {
            wrong.push(format!(
                "jig {command}: {:?} {}\n  with --server: {:?} {}",
                plain.code,
                steady(&plain.text),
                named.code,
                steady(&named.text)
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(!ana.replica_dir(&cloud).join("remotes").exists());

    // Another server is still refused to the working commands of the folder.
    let other = ana.jig(&cloud, &reader, &["log", "--server", "https://other.test"]);
    assert!(
        other.text.contains("no se admite --server")
            || other
                .text
                .contains("--server https://other.test is not accepted"),
        "{}",
        other.text
    );
}

/// The same in the copy of a server: the report is read from the server and the folder is made in
/// the copy.
#[test]
fn a_clone_removes_an_old_change_of_its_server() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let folder = ana.start(&cloud, "nota");
    write(&folder, "nota.txt", "de ana\n");
    ana.must(&cloud, &folder, &["land", "una nota"]);
    let at = format!("@{}", tip(&cloud.server));
    ana.must(&cloud, &folder, &["release"]);
    let demo = ["--server", &cloud.url, "--project", "demo", "remove", &at];
    let report = ana.must(&cloud, ana.scratch.path(), &demo);
    assert!(
        report.starts_with(&format!("Quitar {at}  «una nota»")),
        "{report}"
    );
    let next = format!(
        "siguiente: jig --server {} --project demo remove {at} --prepare",
        cloud.url
    );
    assert!(report.contains(&next), "{report}");
    let mut prepare = demo.to_vec();
    prepare.push("--prepare");
    let prepared = ana.must(&cloud, ana.scratch.path(), &prepare);
    let folder = PathBuf::from(prepared.lines().nth(1).unwrap().trim());
    assert!(
        folder.is_dir() && !folder.join("nota.txt").exists(),
        "{prepared}"
    );
    ana.must(
        &cloud,
        &folder,
        &["land", "quita la nota", "--relates", &at],
    );
    let done = ana.must(&cloud, ana.scratch.path(), &demo);
    assert!(
        done.starts_with(&format!("Ya quitado {at}  en @")),
        "{done}"
    );
}

/// The folders that matter here are copies of a server: what one has and has not photographed is
/// seen by the copy's own `jigd`, and the server never hears of the names.
#[test]
fn two_folders_of_a_clone_that_add_one_name_are_told() {
    let cloud = cloud();
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let first = ana.start(&cloud, "first");
    let second = ana.start(&cloud, "second");
    assert_ne!(first, second);
    let go = "package a\n\nfunc Adelantar() {}\n";
    // The first one runs no command after writing: only its automatic photo can know.
    write(&first, "uno.go", go);
    write(&second, "dos.go", go);
    let asked = Instant::now();
    let status = loop {
        let status = ana.must(&cloud, &second, &["status"]);
        if status.contains("Adelantar (") || asked.elapsed() > Duration::from_secs(40) {
            break status;
        }
        std::thread::sleep(Duration::from_secs(2));
    };
    assert!(status.contains("Adelantar ("), "{status}");
    let landed = ana.must(&cloud, &second, &["land", "second"]);
    assert!(landed.contains("repeated_name_draft"), "{landed}");
}

/// A copy keeps no history: the trees, contents and records `jig remove` reads are the server's.
#[test]
fn a_removal_in_a_copy_reads_the_history_of_the_server() {
    let cloud = cloud();
    let added: Vec<Value> = (0..40)
        .map(|i| json!({"path": format!("gone/f{i}.txt"), "content": format!("line {i}\n")}))
        .collect();
    let reply = cloud
        .server
        .handle_value(json!({"id": "feature", "op": "land",
        "args": {"project": "demo", "agent": "dueno", "motive": "feature", "files": added}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let edited: Vec<Value> = (0..40)
        .map(|i| json!({"path": format!("kept/f{i}.txt"), "content": format!("other {i}\n")}))
        .collect();
    let reply = cloud
        .server
        .handle_value(json!({"id": "later", "op": "land",
        "args": {"project": "demo", "agent": "dueno", "motive": "later", "files": edited}}));
    assert_eq!(reply["ok"], true, "{reply}");
    let ana = Machine::new(&cloud, "ana");
    ana.clone_demo(&cloud);
    let asked = || std::fs::read_to_string(cloud._home.path().join("activity.log")).unwrap();
    let before = asked().len();
    let out = ana.must(
        &cloud,
        ana.scratch.path(),
        &[
            "--server",
            &cloud.url,
            "--project",
            "demo",
            "--json",
            "remove",
            "@2",
        ],
    );
    let reply: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(reply["result"]["files"], 40, "{reply}");
    assert_eq!(reply["result"]["deleted_files"], 40, "{reply}");
    let spent = asked()[before..].to_string();
    assert!(!spent.contains("\"cat\""), "{spent}");
    assert!(spent.contains("\"trunk_blobs\""), "{spent}");
}

/// Where a clone of `demo` says up to which `@N` it keeps the history.
fn history_mark(machine: &Machine, cloud: &Cloud) -> Option<u64> {
    let path = machine
        .replica_dir(cloud)
        .join("projects/demo/history_full.json");
    let mark: Value = serde_json::from_slice(&std::fs::read(path).ok()?).unwrap();
    mark["upto"].as_u64()
}

/// Three versions of `texto.txt` by `ana`: `@2..=@4`, over the import.
fn three_versions(cloud: &Cloud) -> (Machine, PathBuf) {
    let ana = Machine::new(cloud, "ana");
    ana.clone_demo(cloud);
    let a = ana.start(cloud, "versiones");
    for (text, why) in [
        ("primera\ndos\ntres\n", "la primera"),
        ("primera\nsegunda\ntres\n", "la segunda"),
        ("primera\nsegunda\ntercera\n", "la tercera"),
    ] {
        write(&a, "texto.txt", text);
        ana.must(cloud, &a, &["land", why]);
    }
    (ana, a)
}

impl Cloud {
    /// No network from now on, for the connections already open too.
    fn gone(&self) {
        self.cut_after(0);
        self.proxy.cut();
    }
}

#[test]
fn a_clone_that_brought_its_history_reads_it_without_a_network_and_drop_takes_it_out() {
    let cloud = cloud();
    let (ana, a) = three_versions(&cloud);
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let b = beto.start(&cloud, "leer");

    cloud.gone();
    let out = beto.jig(&cloud, &b, &["blame", "texto.txt"]);
    assert!(
        !out.ok && out.text.contains("jig history get"),
        "{}",
        out.text
    );
    cloud.mend();

    let said = beto.must(&cloud, &b, &["history", "get"]);
    assert!(said.contains("@4"), "{said}");
    assert_eq!(history_mark(&beto, &cloud), Some(4));
    let said = beto.must(&cloud, &b, &["history", "get"]);
    assert!(said.contains("ya estaba"), "{said}");
    // A collection right after keeps what came.
    beto.must(&cloud, &b, &["gc"]);

    cloud.gone();
    for args in [
        &["log"][..],
        &["blame", "texto.txt"][..],
        &["why", "texto.txt"][..],
        &["show", "@2"][..],
    ] {
        let said = beto.must(&cloud, &b, args);
        assert!(
            args[0] == "blame" || said.contains("la primera"),
            "{args:?}: {said}"
        );
        assert!(said.contains("hasta @4"), "{args:?}: {said}");
    }
    let old = beto.scratch.path().join("antes");
    beto.must(&cloud, &b, &["export", "@2", old.to_str().unwrap()]);
    assert_eq!(read(&old, "texto.txt"), "primera\ndos\ntres\n");
    let later = beto.jig(&cloud, &b, &["show", "@9"]);
    assert!(!later.ok, "{}", later.text);
    cloud.mend();

    // What enters afterwards comes by itself.
    write(&a, "texto.txt", "cuarta\n");
    ana.must(&cloud, &a, &["land", "la cuarta"]);
    beto.must(&cloud, &b, &["sync"]);
    let deadline = Instant::now() + Duration::from_secs(30);
    while history_mark(&beto, &cloud) != Some(5) {
        assert!(
            Instant::now() < deadline,
            "the history was not kept up to date"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    cloud.gone();
    let said = beto.must(&cloud, &b, &["show", "@5"]);
    assert!(said.contains("la cuarta"), "{said}");

    // Taking it out needs no network, and leaves the folder and what it has not sent.
    write(&b, "mio.txt", "sin enviar\n");
    let said = beto.must(&cloud, &b, &["history", "drop"]);
    assert!(said.contains("liberados"), "{said}");
    assert_eq!(history_mark(&beto, &cloud), None);
    let out = beto.jig(&cloud, &b, &["blame", "texto.txt"]);
    assert!(!out.ok, "{}", out.text);
    assert_eq!(read(&b, "mio.txt"), "sin enviar\n");
    cloud.mend();
    beto.must(&cloud, &b, &["land", "lo mío"]);
    let said = beto.must(&cloud, &b, &["history", "get"]);
    assert!(said.contains("@6"), "{said}");
}

#[test]
fn a_history_get_cut_at_any_point_goes_on_when_repeated() {
    let cloud = cloud();
    three_versions(&cloud);
    for round in 0..10u64 {
        let files: Vec<Value> = (0..4)
            .map(|i| json!({"path": format!("p{i}.txt"), "content": prose(round * 4 + i, 30_000)}))
            .collect();
        let reply = cloud
            .server
            .handle_value(json!({"id": format!("p{round}"), "op": "land",
            "args": {"project": "demo", "motive": "cambio", "agent": "eva", "files": files}}));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let beto = Machine::new(&cloud, "beto");
    beto.clone_demo(&cloud);
    let b = beto.start(&cloud, "bajar");
    let packs = || {
        let dir = beto.replica_dir(&cloud).join("projects/demo/blobs/packs");
        let packs = std::fs::read_dir(dir).into_iter().flatten().flatten();
        packs
            .filter(|f| f.path().extension().is_some_and(|x| x == "pack"))
            .count()
    };
    let cloned = packs();
    for after in [1, 2_000, 8_000, 20_000] {
        let proxy = Arc::clone(&cloud.proxy);
        cloud.proxy.once_up(after, move || {
            proxy.until.store(0, Ordering::SeqCst);
            proxy.mode.store(LIMIT, Ordering::SeqCst);
            proxy.cut();
        });
        // It may end before the cut: what matters is what the next one does.
        beto.jig(&cloud, &b, &["history", "get"]);
        *cloud.proxy.mark.lock().unwrap() = None;
        cloud.mend();
    }
    beto.must(&cloud, &b, &["history", "get"]);
    // What came down is left packed: nobody has to run `gc --repack`.
    assert!(packs() > cloned, "{} packs, {cloned} before", packs());
    // By path, without a network, the answer is as long as asked for.
    cloud.gone();
    let said = beto.must(&cloud, &b, &["log", "texto.txt", "-n", "3"]);
    assert!(said.contains("la primera"), "{said}");
    let old = beto.scratch.path().join("antes");
    beto.must(&cloud, &b, &["export", "@2", old.to_str().unwrap()]);
    assert_eq!(read(&old, "texto.txt"), "primera\ndos\ntres\n");
    let said = beto.must(&cloud, &b, &["blame", "p1.txt"]);
    assert!(said.contains("hasta @"), "{said}");
}

#[test]
fn a_clone_without_a_session_brings_a_history_without_the_private_paths() {
    let cloud = cloud();
    set_public(&cloud, true);
    land_in_store(
        &cloud,
        json!([
            {"path": "jig.toml", "content": "[export]\nprivate = [\"secreto/**\"]\n"},
            {"path": "secreto/x.txt", "content": "x\n"},
        ]),
    );
    three_versions(&cloud);
    let eve = Machine::anonymous("eve");
    eve.clone_demo(&cloud);
    let e = eve.start(&cloud, "leer");
    eve.must(&cloud, &e, &["history", "get"]);
    cloud.gone();
    let said = eve.must(&cloud, &e, &["log"]);
    assert!(said.contains("la primera"), "{said}");
    let said = eve.must(&cloud, &e, &["show", "@2"]);
    assert!(!said.contains("secreto/x.txt"), "{said}");
}
