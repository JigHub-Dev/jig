//! A job somebody asked for (`job_submit`): a command the project declares under `[tasks]`, run on this
//! machine for its effect. It decides no green and leaves no receipt.
//!
//! What it may need from whoever asked (secrets) and what it produces (the live log, files) travel
//! between this machine and the job's outbox, never through `jigd`. Secrets live only in the memory of
//! this process and in the environment of the command: they are not written, returned or put in an error.

// lang:file

use jig_fs::os::MetadataExt as _;
use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use jig_core::Glob;
use jig_types::{JigError, RelPath, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::capture::Capture;
use crate::client::Client;
use crate::redact::redact;
use crate::shell::{CommandOutcome, ExecPermit, PID_DIR, RunSpec, run_shell_tee};

/// The label of a runner started with `--tasks`: without it no job of this kind reaches a machine.
pub const TASKS_LABEL: &str = "jig-tasks";
/// The label of a runner started with `--secrets`.
pub const SECRETS_LABEL: &str = "jig-secrets";

/// The most files one job sends.
pub const MAX_FILES: usize = 20;
/// The largest file one job sends.
pub const MAX_FILE_BYTES: u64 = 25 * 1024 * 1024;
/// The most bytes of files one job sends.
pub const MAX_FILES_BYTES: u64 = 100 * 1024 * 1024;
/// Entries looked at while searching for the files of a job.
const MAX_WALKED: usize = 100_000;
/// The most bytes of log in one request.
const LOG_CHUNK: usize = 64 * 1024;
/// Log kept while the outbox does not take it; the oldest goes first.
const LOG_BACKLOG: usize = 4 * 1024 * 1024;
/// How often the log is sent.
const LOG_EVERY: Duration = Duration::from_secs(1);
/// Failed requests in a row after which the log left at the end is given up.
const LOG_LAST_TRIES: u32 = 3;
/// The shortest line of a secret of several lines that is masked on its own.
const SHORTEST_LINE: usize = 4;
/// Where `base64` wraps its lines.
const BASE64_WRAP: usize = 76;

/// Whether `label` is one only this program gives itself, never `--label`.
pub fn is_reserved_label(label: &str) -> bool {
    [crate::queue::GROUPS_LABEL, TASKS_LABEL, SECRETS_LABEL].contains(&label)
}

/// Whether neither whoever asks for a job nor its secrets may set the variable `name`: it would change
/// what the machine runs or where the runner keeps the job apart.
pub fn forbidden_env(name: &str) -> bool {
    const NAMES: [&str; 8] = [
        "PATH",
        "HOME",
        "SHELL",
        "TMPDIR",
        "RUSTUP_HOME",
        "BASH_ENV",
        "ENV",
        "IFS",
    ];
    NAMES.contains(&name) || ["JIG_", "LD_", "DYLD_"].iter().any(|p| name.starts_with(p))
}

/// Whether `name` is the name of a variable.
pub fn env_name_ok(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Where a job takes its secrets from and leaves its log and files.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outbox {
    pub url: String,
    pub token: String,
}

/// Neither the address nor the token reaches a log through `{:?}`.
impl std::fmt::Debug for Outbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Outbox(..)")
    }
}

/// What a runner is handed for a job of `[tasks]`. The command comes from the trunk, never from the
/// request that asked for the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTask {
    /// The name under `[tasks]`.
    pub name: String,
    /// `run`.
    pub line: String,
    pub timeout_ms: u64,
    /// `files`: patterns of what is sent to the outbox when it ends.
    #[serde(default)]
    pub files: Vec<String>,
    /// What the request set.
    #[serde(default)]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub outbox: Option<Outbox>,
    /// A folder and a `HOME` of its own, removed when it ends.
    #[serde(default)]
    pub fresh: bool,
    /// The job asked for `jig-secrets`: they are taken from the outbox before it runs.
    #[serde(default)]
    pub secrets: bool,
}

/// An outbox address taken apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub(crate) tls: bool,
    pub(crate) host: String,
    pub(crate) authority: String,
    pub(crate) address: String,
    /// The path the outbox hangs from, without a final `/`; empty for the root.
    pub(crate) base: String,
}

/// Takes apart the address of an outbox: `https`, or `http` to this machine only. The error never
/// repeats the address.
pub fn parse_outbox(url: &str) -> Result<Target> {
    let bad = || {
        JigError::invalid(
            msg!(
                es: "outbox.url es https://servidor[:puerto][/ruta] (http solo a este equipo), sin usuario, consulta ni fragmento",
                en: "outbox.url is https://server[:port][/path] (http only to this machine), with no user, query or fragment"
            ).get(),
        )
    };
    if url.len() > 2048 || url.chars().any(|c| !c.is_ascii_graphic() || c == '\\') {
        return Err(bad());
    }
    let (tls, rest) = match url.split_once("://") {
        Some(("https", rest)) => (true, rest),
        Some(("http", rest)) => (false, rest),
        _ => return Err(bad()),
    };
    if rest.contains(['@', '?', '#']) {
        return Err(bad());
    }
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']').ok_or_else(bad)?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err(bad()),
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() || port.is_some_and(|p| p.parse::<u16>().is_err()) {
        return Err(bad());
    }
    if !tls && !["localhost", "127.0.0.1", "::1"].contains(&host) {
        return Err(bad());
    }
    let base = path.trim_end_matches('/');
    if base.split('/').any(|c| c == "." || c == "..") {
        return Err(bad());
    }
    let address = match port {
        Some(_) => authority.to_string(),
        None => format!("{authority}:{}", if tls { 443 } else { 80 }),
    };
    Ok(Target {
        tls,
        host: host.to_string(),
        authority: authority.to_string(),
        address,
        base: base.to_string(),
    })
}

/// Whether this program can confine the command of a job. **Not yet**: the sandbox that must wrap
/// `run_shell_tee` is not in this tree. Whoever brings it wraps that call and only then answers `true`;
/// until then `--tasks` needs `--tasks-unconfined`, and no release may turn tasks on without it.
pub fn sandbox_available() -> bool {
    false
}

/// Whether `ip` is an address of the public internet: not this machine, its link or a private network,
/// also when an IPv6 address carries an IPv4 one.
fn is_public(ip: IpAddr) -> bool {
    let v4 = |a: Ipv4Addr| {
        let [x, y, z, _] = a.octets();
        !(a.is_loopback()
            || a.is_private()
            || a.is_link_local()
            || a.is_multicast()
            || a.is_documentation()
            // "This network", shared (CGNAT and overlay networks), protocol assignments,
            // benchmarking and reserved.
            || x == 0
            || (x == 100 && (64..128).contains(&y))
            || (x == 192 && y == 0 && z == 0)
            || (x == 198 && (18..20).contains(&y))
            || x >= 240)
    };
    match ip {
        IpAddr::V4(a) => v4(a),
        IpAddr::V6(a) => {
            let s = a.segments();
            let inside = |hi: u16, lo: u16| {
                let [a, b] = hi.to_be_bytes();
                let [c, d] = lo.to_be_bytes();
                v4(Ipv4Addr::new(a, b, c, d))
            };
            if let Some(mapped) = a.to_ipv4_mapped() {
                v4(mapped)
            } else if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                inside(s[6], s[7])
            } else if s[0] == 0x2002 {
                inside(s[1], s[2])
            } else {
                // Only global unicast, without Teredo and documentation: loopback, unspecified,
                // link-local, unique-local and multicast are all outside it.
                s[0] & 0xe000 == 0x2000 && !(s[0] == 0x2001 && (s[1] == 0 || s[1] == 0x0db8))
            }
        }
    }
}

/// Whether the runner may talk to an outbox that resolved to `addresses`. Unless its owner said
/// `--allow-local-outbox`, only `https` and only public addresses: what is judged is what will be
/// connected to, so a name that changes its answer gains nothing.
pub(crate) fn check_addresses(tls: bool, addresses: &[SocketAddr], local: bool) -> Result<()> {
    if addresses.is_empty() {
        return Err(JigError::invalid(
            msg!(
                es: "el buzón del trabajo no tiene dirección",
                en: "the job's outbox has no address"
            )
            .get(),
        ));
    }
    if local || tls && addresses.iter().all(|a| is_public(a.ip())) {
        return Ok(());
    }
    Err(JigError::invalid(
        msg!(
            es: "el buzón del trabajo es http o apunta a este equipo o a una red privada: este runner solo lo admite con --allow-local-outbox",
            en: "the job's outbox is http or points to this machine or a private network: this runner only accepts it with --allow-local-outbox"
        ).get(),
    ))
}

/// The values that are never shown, as they are, line by line and in base64.
#[derive(Default)]
pub struct Masker {
    /// By their first [`SHORTEST_LINE`] bytes, longest first: a large secret makes thousands of them.
    long: HashMap<[u8; SHORTEST_LINE], Vec<Vec<u8>>>,
    /// Those shorter than that, longest first.
    short: Vec<Vec<u8>>,
    longest: usize,
}

impl Masker {
    pub fn new<'a>(values: impl Iterator<Item = &'a str>) -> Masker {
        let mut patterns = std::collections::BTreeSet::new();
        for value in values.filter(|v| !v.is_empty()) {
            patterns.insert(value.as_bytes().to_vec());
            for line in value.lines().map(str::trim) {
                if line.len() >= SHORTEST_LINE {
                    patterns.insert(line.as_bytes().to_vec());
                }
            }
            for text in [value.to_string(), format!("{value}\n")] {
                for coded in [
                    STANDARD.encode(&text),
                    STANDARD_NO_PAD.encode(&text),
                    URL_SAFE.encode(&text),
                    URL_SAFE_NO_PAD.encode(&text),
                ] {
                    for wrapped in coded.as_bytes().chunks(BASE64_WRAP) {
                        if wrapped.len() >= SHORTEST_LINE {
                            patterns.insert(wrapped.to_vec());
                        }
                    }
                    patterns.insert(coded.into_bytes());
                }
            }
        }
        let mut patterns: Vec<Vec<u8>> = patterns.into_iter().collect();
        patterns.sort_by_key(|p| std::cmp::Reverse(p.len()));
        let mut masker = Masker {
            longest: patterns.first().map_or(0, Vec::len),
            ..Masker::default()
        };
        for pattern in patterns {
            match pattern.first_chunk::<SHORTEST_LINE>() {
                Some(start) => masker.long.entry(*start).or_default().push(pattern),
                None => masker.short.push(pattern),
            }
        }
        masker
    }

    fn longest(&self) -> usize {
        self.longest
    }

    /// Where the first secret at or after `from` starts, and how long it is.
    fn find(&self, bytes: &[u8], from: usize) -> Option<(usize, usize)> {
        (from..bytes.len()).find_map(|i| {
            let rest = &bytes[i..];
            let long = rest
                .first_chunk::<SHORTEST_LINE>()
                .and_then(|start| self.long.get(start));
            let found = long
                .into_iter()
                .flatten()
                .chain(&self.short)
                .find(|p| rest.starts_with(p))?;
            Some((i, found.len()))
        })
    }

    pub fn contains(&self, bytes: &[u8]) -> bool {
        self.find(bytes, 0).is_some()
    }

    /// `bytes` with every secret replaced by `***`.
    pub fn mask(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while let Some((start, len)) = self.find(bytes, at) {
            out.extend_from_slice(&bytes[at..start]);
            out.extend_from_slice(b"***");
            at = start + len;
        }
        out.extend_from_slice(&bytes[at..]);
        out
    }
}

#[derive(Default)]
struct LogState {
    /// Read and not yet a whole line.
    part: Vec<u8>,
    /// Masked, not yet taken by the outbox.
    pending: Vec<u8>,
    /// Where `pending` begins in the masked log.
    offset: u64,
    /// The end of the masked log, for the result.
    tail: Capture,
    closed: bool,
}

/// The output of a job on its way out: everything is masked before it is kept or sent, and whole lines
/// only, so that no cut shows part of a secret.
pub(crate) struct Log {
    masker: Masker,
    paths: Vec<(PathBuf, &'static str)>,
    state: Mutex<LogState>,
}

impl Log {
    pub(crate) fn new(masker: Masker, paths: Vec<(PathBuf, &'static str)>) -> Log {
        Log {
            masker,
            paths,
            state: Mutex::new(LogState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn emit(&self, state: &mut LogState, masked: &[u8]) {
        let paths: Vec<(&Path, &str)> = self.paths.iter().map(|(p, n)| (p.as_path(), *n)).collect();
        let text = redact(&String::from_utf8_lossy(masked), &paths);
        state.tail.feed(text.as_bytes());
        state.pending.extend_from_slice(text.as_bytes());
        if state.pending.len() > LOG_BACKLOG {
            let gone = state.pending.len() - LOG_BACKLOG;
            state.pending.drain(..gone);
            state.offset += gone as u64;
        }
    }

    pub(crate) fn push(&self, bytes: &[u8]) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        state.part.extend_from_slice(bytes);
        if let Some(end) = state.part.iter().rposition(|b| *b == b'\n') {
            let lines: Vec<u8> = state.part.drain(..=end).collect();
            let masked = self.masker.mask(&lines);
            self.emit(&mut state, &masked);
        }
        let keep = self.masker.longest();
        if state.part.len() > LOG_CHUNK + keep {
            // A line without an end: what goes out cannot hold the start of a secret still arriving.
            let mut masked = self.masker.mask(&state.part);
            state.part = masked.split_off(masked.len().saturating_sub(keep));
            self.emit(&mut state, &masked);
        }
    }

    /// A line the runner says in the log of the job.
    pub(crate) fn note(&self, text: &str) {
        let mut state = self.lock();
        let line = format!("jig runner: {text}\n");
        let masked = self.masker.mask(line.as_bytes());
        self.emit(&mut state, &masked);
    }

    /// Takes what is left and ignores whatever arrives later.
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        let rest = std::mem::take(&mut state.part);
        if !rest.is_empty() {
            let masked = self.masker.mask(&rest);
            self.emit(&mut state, &masked);
        }
        state.closed = true;
    }

    pub(crate) fn tail(&self) -> String {
        self.lock().tail.finish()
    }

    /// The next piece to send: its offset and at most [`LOG_CHUNK`] bytes, ending a line when one ends
    /// within them.
    fn next_chunk(&self) -> Option<(u64, Vec<u8>)> {
        let state = self.lock();
        if state.pending.is_empty() {
            return None;
        }
        let most = &state.pending[..state.pending.len().min(LOG_CHUNK)];
        let end = most.iter().rposition(|b| *b == b'\n');
        let chunk = &most[..end.map_or(most.len(), |e| e + 1)];
        Some((state.offset, chunk.to_vec()))
    }

    /// The outbox took everything up to `upto`.
    fn taken(&self, upto: u64) {
        let mut state = self.lock();
        let gone = usize::try_from(upto.saturating_sub(state.offset)).unwrap_or(0);
        let gone = gone.min(state.pending.len());
        state.pending.drain(..gone);
        state.offset += gone as u64;
    }
}

/// The outbox of one job, asked with its token and a proof of this runner's key.
struct Mailbox<'a> {
    client: &'a Client,
    target: Target,
    url: String,
    token: &'a str,
    /// `--allow-local-outbox`.
    local: bool,
}

impl<'a> Mailbox<'a> {
    fn new(client: &'a Client, outbox: &'a Outbox, local: bool) -> Result<Mailbox<'a>> {
        let target = parse_outbox(&outbox.url)?;
        // Before anything runs; every request checks again what it connects to.
        client.check_outbox(&target, local)?;
        Ok(Mailbox {
            client,
            target,
            url: outbox.url.trim_end_matches('/').to_string(),
            token: &outbox.token,
            local,
        })
    }

    fn call(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        limit: Duration,
    ) -> Result<(u16, Vec<u8>)> {
        let url = format!("{}{path}", self.url);
        self.client.outbox_request(
            &self.target,
            self.local,
            method,
            path,
            &url,
            self.token,
            body,
            limit,
        )
    }

    /// `GET /secrets`.
    fn secrets(&self) -> Result<BTreeMap<String, String>> {
        let limit = Duration::from_secs(30);
        let (status, body) = self.call("GET", "/secrets", Vec::new(), limit)?;
        if status != 200 {
            return Err(JigError::invalid(tr!(
                    es: "el buzón del trabajo no entregó los secretos (código {status})",
                    en: "the job's outbox did not hand over the secrets (status {status})"
            )));
        }
        let unreadable = || {
            JigError::invalid(
                msg!(
                    es: "el buzón del trabajo respondió algo ilegible",
                    en: "the job's outbox answered something unreadable"
                )
                .get(),
            )
        };
        let reply: Value = serde_json::from_slice(&body).map_err(|_| unreadable())?;
        let env = reply["env"].as_object().ok_or_else(unreadable)?;
        env.iter()
            .map(|(name, value)| {
                let value = value.as_str().ok_or_else(unreadable)?;
                if !env_name_ok(name) || forbidden_env(name) || value.contains('\0') {
                    return Err(JigError::invalid(
                        msg!(
                            es: "el buzón del trabajo entregó una variable no admitida",
                            en: "the job's outbox handed over a variable that is not allowed"
                        )
                        .get(),
                    ));
                }
                Ok((name.clone(), value.to_string()))
            })
            .collect()
    }

    /// Sends the log until `stopped` is told or closed, then what is left.
    fn follow(&self, log: &Log, stopped: &mpsc::Receiver<()>) {
        let mut failures = 0;
        let mut last = false;
        loop {
            if !last {
                last = stopped.recv_timeout(LOG_EVERY) != Err(mpsc::RecvTimeoutError::Timeout);
            }
            while let Some((offset, data)) = log.next_chunk() {
                let body = json!({"offset": offset, "data": STANDARD.encode(&data)});
                let limit = Duration::from_secs(10);
                match self.call("POST", "/log", body.to_string().into_bytes(), limit) {
                    Ok((200..=299, reply)) => {
                        failures = 0;
                        log.taken(offset + data.len() as u64);
                        let stop = serde_json::from_slice::<Value>(&reply)
                            .is_ok_and(|v| v["stop"] == true);
                        if stop {
                            return;
                        }
                    }
                    // A cut does not stop the command: the same piece is tried again.
                    _ => {
                        failures += 1;
                        break;
                    }
                }
            }
            if last && (log.next_chunk().is_none() || failures >= LOG_LAST_TRIES) {
                return;
            }
            if last {
                std::thread::sleep(LOG_EVERY);
            }
        }
    }

    /// `PUT /files/<path>`.
    fn put_file(&self, path: &str, bytes: Vec<u8>) -> Result<bool> {
        let limit = Duration::from_secs(600);
        let (status, _) = self.call("PUT", &format!("/files/{}", encoded(path)), bytes, limit)?;
        Ok((200..300).contains(&status))
    }
}

/// `path` for a URL: every byte but the unreserved ones and `/` is percent-encoded.
fn encoded(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                char::from(b).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The regular files under `root` that `patterns` name, sorted. No link is followed, nothing under
/// `.jig/` is looked at, and a file with another name elsewhere (a hard link) is left out.
pub(crate) fn matching_files(root: &Path, patterns: &[String]) -> Vec<(String, u64)> {
    let globs: Vec<Glob> = patterns
        .iter()
        .filter(|p| RelPath::new(p).is_ok())
        .filter_map(|p| Glob::new(p).ok())
        .collect();
    let mut found = BTreeMap::new();
    let mut walked = 0;
    for glob in &globs {
        // Only the folder the pattern fixes is walked: `dist/*.tar.gz` looks in `dist`.
        let parts: Vec<&str> = glob.as_str().split('/').collect();
        let fixed: Vec<&str> = parts[..parts.len() - 1]
            .iter()
            .take_while(|c| !c.contains(['*', '?']))
            .copied()
            .collect();
        let mut at = root.to_path_buf();
        let real = fixed.iter().all(|c| {
            at.push(c);
            std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
        });
        if !real {
            continue;
        }
        let mut folders = vec![(at, fixed.join("/"))];
        while let Some((dir, prefix)) = folders.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                walked += 1;
                if walked > MAX_WALKED {
                    return found.into_iter().collect();
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let path = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                // A valid project path: no `..`, not absolute, not under `.jig/`.
                if RelPath::new(&path).is_err() {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                    continue;
                };
                if meta.is_dir() {
                    folders.push((entry.path(), path));
                } else if meta.is_file() && meta.nlink() == 1 && glob.matches_exact(&path) {
                    found.insert(path, meta.len());
                }
            }
        }
    }
    found.into_iter().collect()
}

/// The content of a file found by [`matching_files`], if it is still that plain file.
fn read_plain(path: &Path) -> Option<Vec<u8>> {
    let seen = std::fs::symlink_metadata(path).ok()?;
    if !seen.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let open = file.metadata().ok()?;
    // Swapped for a link between the two looks.
    if (open.dev(), open.ino()) != (seen.dev(), seen.ino()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes)
}

fn send_files(
    mailbox: &Mailbox<'_>,
    log: &Log,
    root: &Path,
    patterns: &[String],
    cancel: &AtomicBool,
) {
    let (mut sent, mut total) = (0, 0u64);
    for (path, size) in matching_files(root, patterns) {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if sent == MAX_FILES {
            log.note(&tr!(
                es: "no se guardan más de {MAX_FILES} archivos",
                en: "no more than {MAX_FILES} files are kept"));
            return;
        }
        if size > MAX_FILE_BYTES || total + size > MAX_FILES_BYTES {
            log.note(&tr!(
                    es: "{path} no se guarda: pasa de 25 MiB o el total de 100 MiB",
                    en: "{path} is not kept: over 25 MiB or the 100 MiB total"
            ));
            continue;
        }
        let Some(bytes) = read_plain(&root.join(&path)) else {
            log.note(&tr!(
                es: "{path} no se guarda: cambió mientras se leía",
                en: "{path} is not kept: it changed while being read"));
            continue;
        };
        if log.masker.contains(&bytes) || log.masker.contains(path.as_bytes()) {
            log.note(
                msg!(
                    es: "un archivo no se guarda: contiene un secreto",
                    en: "a file is not kept: it contains a secret"
                )
                .get(),
            );
            continue;
        }
        let length = bytes.len() as u64;
        match mailbox.put_file(&path, bytes) {
            Ok(true) => {
                sent += 1;
                total += length;
            }
            _ => log.note(&tr!(es: "{path} no se pudo enviar", en: "{path} could not be sent")),
        }
    }
}

/// What [`run`] needs besides the job.
pub(crate) struct Place<'a> {
    pub client: &'a Client,
    /// The working folder, already holding the tree of the job.
    pub root: PathBuf,
    pub home: PathBuf,
    /// The variables of the project.
    pub env: Vec<(String, String)>,
    /// The variables of the runner, which win over everything.
    pub own: Vec<(String, String)>,
    pub passthrough: Vec<String>,
    pub cancel: &'a AtomicBool,
    /// `--allow-local-outbox`.
    pub local_outbox: bool,
}

/// Runs the job: secrets first (without them nothing runs), then the command while the log goes out,
/// then its files. The output of the answer is masked.
pub(crate) fn run(place: Place<'_>, task: &JobTask) -> Result<CommandOutcome> {
    let mailbox = task
        .outbox
        .as_ref()
        .map(|o| Mailbox::new(place.client, o, place.local_outbox))
        .transpose()?;
    let secrets = match (&mailbox, task.secrets) {
        (Some(mailbox), true) => mailbox.secrets()?,
        (None, true) => {
            return Err(JigError::invalid(
                msg!(
                    es: "el trabajo pide secretos y no trae buzón",
                    en: "the job asks for secrets and has no outbox"
                )
                .get(),
            ));
        }
        _ => BTreeMap::new(),
    };
    let log = Arc::new(Log::new(
        Masker::new(secrets.values().map(String::as_str)),
        vec![
            (place.root.clone(), "<project>"),
            (place.home.clone(), "<home>"),
        ],
    ));
    let mut env = place.env;
    env.extend(
        task.env
            .iter()
            .filter(|(k, _)| env_name_ok(k) && !forbidden_env(k))
            .cloned(),
    );
    env.extend(secrets);
    env.extend(place.own);
    let (root, cancel) = (&place.root, place.cancel);
    let ran = std::thread::scope(|s| {
        let (stop, stopped) = mpsc::channel::<()>();
        if let Some(mailbox) = &mailbox {
            let log = &log;
            s.spawn(move || mailbox.follow(log, &stopped));
        }
        let tee = Arc::clone(&log);
        let ran = run_shell_tee(
            &RunSpec {
                // The runner is the machine that runs them.
                permit: ExecPermit::grant(),
                command: &task.line,
                dir: root,
                env: &env,
                passthrough: &place.passthrough,
                timeout: Some(Duration::from_millis(task.timeout_ms)),
                pid_dir: Some(root.join(".jig").join(PID_DIR)),
                cancel: Some(cancel),
            },
            Some(Box::new(move |bytes: &[u8]| tee.push(bytes))),
        );
        log.close();
        if let Some(mailbox) = &mailbox
            && ran.is_ok()
            && !task.files.is_empty()
            && !cancel.load(Ordering::SeqCst)
        {
            send_files(mailbox, &log, root, &task.files, cancel);
        }
        drop(stop);
        ran
    })?;
    Ok(CommandOutcome {
        // Never the runner's own copy of the output, which is not masked.
        output: log.tail(),
        ..ran
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_masked_as_they_are_line_by_line_and_in_base64() {
        let key = "first-line-of-key\nsecond-line-of-key";
        let masker = Masker::new(["s3cr3t-value", key].into_iter());
        let said = format!(
            "a s3cr3t-value b {} c second-line-of-key d {}",
            STANDARD.encode("s3cr3t-value"),
            STANDARD.encode("s3cr3t-value\n"),
        );
        let masked = String::from_utf8(masker.mask(said.as_bytes())).unwrap();
        assert_eq!(masked, "a *** b *** c *** d ***");
    }

    #[test]
    fn a_secret_split_between_two_reads_never_leaves_in_part() {
        let log = Log::new(Masker::new(["s3cr3t-value"].into_iter()), Vec::new());
        log.push(b"one s3cr3");
        assert!(log.next_chunk().is_none(), "no line has ended");
        log.push(b"t-value two\nthree s3cr3t-");
        let (offset, sent) = log.next_chunk().unwrap();
        assert_eq!((offset, sent.as_slice()), (0, &b"one *** two\n"[..]));
        log.taken(sent.len() as u64);
        log.push(b"value");
        log.close();
        assert_eq!(log.next_chunk().unwrap(), (12, b"three ***".to_vec()));
        assert!(!log.tail().contains("s3cr3"), "{}", log.tail());
        log.push(b"late");
        assert!(!log.tail().contains("late"));
    }

    #[test]
    fn a_line_without_an_end_is_cut_without_cutting_a_secret() {
        let log = Log::new(Masker::new(["s3cr3t-value"].into_iter()), Vec::new());
        let mut long = vec![b'x'; 2 * LOG_CHUNK];
        long.extend_from_slice(b"s3cr3t-");
        log.push(&long);
        log.push(b"value end\n");
        let mut all = Vec::new();
        while let Some((offset, chunk)) = log.next_chunk() {
            log.taken(offset + chunk.len() as u64);
            all.extend(chunk);
        }
        let all = String::from_utf8(all).unwrap();
        assert!(!all.contains("s3cr3"), "a part of the secret left");
        assert!(all.ends_with("*** end\n"));
    }

    #[test]
    fn an_outbox_is_https_or_this_machine() {
        for good in [
            "https://hub.example/runs/1",
            "https://hub.example:8443",
            "http://localhost:9000/o",
            "http://127.0.0.1:9000",
            "http://[::1]:9000",
        ] {
            assert!(parse_outbox(good).is_ok(), "{good}");
        }
        for bad in [
            "http://hub.example",
            "ftp://hub.example",
            "https://u@hub.example",
            "https://hub.example/a?b",
            "https://hub.example/a#b",
            "https://hub.example/../b",
            "https://",
            "https://hub.example/a b",
            "http://localhost.evil.example",
        ] {
            assert!(parse_outbox(bad).is_err(), "{bad}");
        }
        let outbox = Outbox {
            url: "https://hub.example".into(),
            token: "do-not-print".into(),
        };
        assert!(!format!("{outbox:?}").contains("do-not-print"));
    }

    #[test]
    fn variables_that_change_what_the_machine_runs_are_refused() {
        for name in ["PATH", "HOME", "JIG_X", "LD_PRELOAD", "DYLD_X", "BASH_ENV"] {
            assert!(forbidden_env(name), "{name}");
        }
        assert!(!forbidden_env("PARAM_ENTORNO") && env_name_ok("PARAM_ENTORNO"));
        assert!(!env_name_ok("A=B") && !env_name_ok("1A") && !env_name_ok(""));
    }

    type Requests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// An outbox on this machine that hands out `secrets` and records `(request head, body)`.
    fn outbox(secrets: &'static str) -> (String, Requests) {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/o", listener.local_addr().unwrap());
        let seen: Requests = Arc::default();
        let kept = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    head.push_str(&line);
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let reply = if head.starts_with("GET /o/secrets ") {
                    secrets
                } else {
                    "{}"
                };
                kept.lock().unwrap().push((head, body));
                let _ = write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        (url, seen)
    }

    fn run_in(dir: &Path, task: &JobTask) -> Result<CommandOutcome> {
        run_with(dir, task, true)
    }

    fn run_with(dir: &Path, task: &JobTask, local_outbox: bool) -> Result<CommandOutcome> {
        let key = crate::client::Key::load_or_create(&dir.join("key"))?;
        let client = Client::new(
            crate::client::Endpoint {
                url: "https://jigd.invalid".into(),
                connect: None,
                ca_file: None,
                token_file: dir.join("token"),
            },
            key,
        )?;
        let root = dir.join("work");
        std::fs::create_dir_all(root.join(".jig"))?;
        let cancel = AtomicBool::new(false);
        run(
            Place {
                client: &client,
                root,
                home: dir.join("home"),
                env: Vec::new(),
                own: Vec::new(),
                passthrough: Vec::new(),
                cancel: &cancel,
                local_outbox,
            },
            task,
        )
    }

    #[test]
    fn without_the_owners_word_no_local_outbox_is_reached_and_nothing_runs() {
        let (url, seen) = outbox(r#"{"env": {}}"#);
        let dir = tempfile::tempdir().unwrap();
        let port = url.rsplit(':').next().unwrap().to_string();
        for url in [
            url.clone(),
            format!("http://localhost:{port}"),
            // A name is judged by what it resolves to.
            format!("https://localhost:{port}"),
            "https://127.0.0.1".into(),
            "https://169.254.169.254".into(),
            "https://10.0.0.1".into(),
            "https://[::1]".into(),
        ] {
            let job = task("echo ran > ran.txt", &url, false);
            let refused = run_with(dir.path(), &job, false).unwrap_err();
            assert!(
                refused.message.contains("--allow-local-outbox"),
                "{url}: {refused:?}"
            );
        }
        assert!(!dir.path().join("work/ran.txt").exists());
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn what_is_judged_is_every_address_a_name_resolves_to() {
        let at = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 443);
        for private in [
            "127.0.0.1",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::1",
        ] {
            assert!(
                check_addresses(true, &[at(private)], false).is_err(),
                "{private}"
            );
            // A second answer of a rebinding name is not hidden by a public first one.
            let both = [at("93.184.216.34"), at(private)];
            assert!(check_addresses(true, &both, false).is_err(), "{private}");
            assert!(
                check_addresses(false, &[at(private)], true).is_ok(),
                "{private}"
            );
        }
        for public in ["93.184.216.34", "2606:2800:220:1::1"] {
            assert!(
                check_addresses(true, &[at(public)], false).is_ok(),
                "{public}"
            );
            assert!(
                check_addresses(false, &[at(public)], false).is_err(),
                "{public}"
            );
        }
        assert!(check_addresses(true, &[], true).is_err());
    }

    fn task(line: &str, url: &str, secrets: bool) -> JobTask {
        JobTask {
            name: "deploy".into(),
            line: line.into(),
            timeout_ms: 60_000,
            files: vec!["out.txt".into(), "leak.txt".into()],
            env: vec![("PARAM_X".into(), "plain".into())],
            outbox: Some(Outbox {
                url: url.into(),
                token: "job-token".into(),
            }),
            fresh: true,
            secrets,
        }
    }

    #[test]
    fn a_job_gets_its_secrets_and_nothing_it_sends_shows_them() {
        let (url, seen) = outbox(r#"{"env": {"TOKEN": "s3cr3t-value"}}"#);
        let dir = tempfile::tempdir().unwrap();
        let line =
            "echo $TOKEN $PARAM_X; echo $TOKEN | base64; echo ok > out.txt; echo $TOKEN > leak.txt";
        let out = run_in(dir.path(), &task(line, &url, true)).unwrap();
        assert!(out.success(), "{}", out.output);
        // The runner also says, in the same output, that it kept back the file with the secret.
        assert_eq!(
            out.output,
            "*** plain\n***\njig runner: un archivo no se guarda: contiene un secreto\n"
        );
        let seen = seen.lock().unwrap();
        let shows = |body: &[u8]| body.windows(6).any(|w| w == b"s3cr3t");
        assert!(
            seen.iter()
                .all(|(head, body)| !shows(head.as_bytes()) && !shows(body))
        );
        assert!(seen[0].0.starts_with("GET /o/secrets "));
        assert!(
            seen.iter()
                .all(|(head, _)| head.contains("Bearer job-token"))
        );
        let mut log = Vec::new();
        for (head, body) in seen.iter().filter(|(h, _)| h.starts_with("POST /o/log ")) {
            let body: Value = serde_json::from_slice(body).unwrap_or_else(|_| panic!("{head}"));
            log.extend(STANDARD.decode(body["data"].as_str().unwrap()).unwrap());
        }
        let log = String::from_utf8(log).unwrap();
        assert!(
            log.contains("*** plain") && !log.contains("s3cr3t"),
            "{log}"
        );
        let files: Vec<&str> = seen
            .iter()
            .filter_map(|(h, _)| h.strip_prefix("PUT /o/files/"))
            .filter_map(|h| h.split(' ').next())
            .collect();
        assert_eq!(files, ["out.txt"]);
    }

    #[test]
    fn without_the_secrets_nothing_runs_and_a_job_that_asks_none_sees_none() {
        let (url, seen) = outbox(r#"{"env": {"PATH": "/elsewhere"}}"#);
        let dir = tempfile::tempdir().unwrap();
        let line = "echo ran > ran.txt; echo [$TOKEN]";
        assert!(run_in(dir.path(), &task(line, &url, true)).is_err());
        assert!(!dir.path().join("work/ran.txt").exists());
        let out = run_in(dir.path(), &task(line, &url, false)).unwrap();
        assert_eq!(out.output, "[]\n");
        let asked = seen.lock().unwrap();
        let secrets = asked.iter().filter(|(h, _)| h.starts_with("GET "));
        assert_eq!(secrets.count(), 1);
    }

    #[test]
    fn only_plain_files_inside_the_folder_are_sent() {
        let dir = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dist")).unwrap();
        std::fs::create_dir_all(root.join(".jig")).unwrap();
        std::fs::write(root.join("dist/a.tar.gz"), "a").unwrap();
        std::fs::write(root.join(".jig/b.tar.gz"), "b").unwrap();
        std::fs::write(out.path().join("private"), "p").unwrap();
        jig_fs::os::symlink(out.path().join("private"), root.join("dist/c.tar.gz")).unwrap();
        std::fs::hard_link(out.path().join("private"), root.join("dist/d.tar.gz")).unwrap();
        jig_fs::os::symlink(out.path(), root.join("linked")).unwrap();
        let found = matching_files(
            root,
            &[
                "dist/*.tar.gz".into(),
                "**/*.tar.gz".into(),
                "linked/*".into(),
                "../*".into(),
            ],
        );
        assert_eq!(found, [("dist/a.tar.gz".to_string(), 1)]);
        assert_eq!(encoded("dist/a b#.gz"), "dist/a%20b%23.gz");
    }
}
