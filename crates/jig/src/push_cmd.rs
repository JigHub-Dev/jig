// lang:file
//! `jig push <url> <destino>`: this project's history published on another server, each change under
//! its `@N`; `--dry-run` and `--check-tip` say what would go and what would stay, computed over every
//! `@N` of the principal trunk, and send nothing. The rules are in `<home>/export-scan/<project>.*`; without them everything goes, through the fixed
//! filters. The `[scan]` in force here says whether `.env` files, key files and keys written inside
//! files leave; the first two only to a destination that says it takes them. What is printed counts
//! by class and names paths, never a value.

use jig_fs::os::OpenOptionsExt as _;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_core::Glob;
use jig_runner::remote::{Remote, server_url, session_dir};
use jig_types::{ChangeOp, EntryKind, Hash, Manifest, RelPath, TxRecord};
use serde_json::{Value, json};

use crate::client::Client;
use crate::git_cmd::upload_dropped;
use crate::push_content::{ContentRules, Outcome, Stats, shown};
use crate::push_fichas::Report;
use crate::push_paths::{Decision, PathRules};
use crate::push_walk::{self, Ask, Cache, Fate, Origin, Record, Records, Rules, State, Walked};
use crate::term::{self, err, out};
use crate::upload_pack::{Base, Item, Progress};
use crate::{App, EXIT_OTHER, style};
use jig_types::{lang::Text, msg, tr};

/// The most changes of one `push_apply`.
const APPLIED: usize = 10_000;

/// `lines` (the `@N` that follow `applied`) in the batches they are applied in. The receiver reads
/// what a `revert` undoes from its trunk, so one whose target goes in the same batch starts another.
fn batches(lines: &[String], applied: u64) -> Vec<&[String]> {
    let mut out = Vec::new();
    let mut from = 0;
    for (at, line) in lines.iter().enumerate() {
        let undone = (line.contains("\"revert\""))
            .then(|| serde_json::from_str::<Value>(line).ok())
            .flatten()
            .and_then(|l| l["kind"]["of"].as_u64());
        let waits = undone.is_some_and(|of| of > applied + from as u64);
        if at > from && (waits || at - from == APPLIED) {
            out.push(&lines[from..at]);
            from = at;
        }
    }
    if from < lines.len() {
        out.push(&lines[from..]);
    }
    out
}
/// Hashes asked in one `history_missing`.
const ASKED: usize = 5_000;
/// What a lot holds before it goes.
const LOT_RAW: usize = 24 * 1024 * 1024;
const LOT_OBJECTS: usize = 8_000;
/// A larger content goes by `history_put`.
const OBJECT_MAX: usize = 8 * 1024 * 1024;

/// The most items asked of one `read_batch`: what one answer of it takes.
const BATCH: usize = 256;

/// The project being pushed, as this machine's `jigd` holds it.
struct Here<'a> {
    app: &'a App,
    project: &'a str,
    /// The path rules of the push: what they do not publish is not read ahead.
    paths: &'a Option<PathRules>,
    ahead: RefCell<Ahead>,
}

/// What the walk is about to ask, read ahead with `read_batch`. It holds one answer of each kind.
#[derive(Default)]
struct Ahead {
    /// The server does not answer `read_batch`: everything is asked one at a time.
    off: bool,
    /// The versions the records read name, oldest first, each content of a path once.
    plan: Vec<(u64, String)>,
    at: HashMap<(u64, String), usize>,
    tip: u64,
    contents: HashMap<(u64, String), Vec<u8>>,
    shows: HashMap<u64, Value>,
}

impl Ahead {
    fn plan(&mut self, first: u64, records: &[TxRecord], reads: &dyn Fn(&str) -> bool) {
        self.plan.clear();
        self.at.clear();
        self.tip = (first + records.len() as u64).saturating_sub(1);
        let mut seen = HashSet::new();
        for (n, record) in (first..).zip(records) {
            for change in &record.changes {
                let entry = match &change.op {
                    ChangeOp::Add(entry) => entry,
                    ChangeOp::Modify { to, .. } => to,
                    ChangeOp::Delete(_) => continue,
                };
                let path = change.path.as_str();
                if entry.kind != EntryKind::Dir
                    && reads(path)
                    && seen.insert((entry.hash, path.to_string()))
                {
                    self.at.insert((n, path.to_string()), self.plan.len());
                    self.plan.push((n, path.to_string()));
                }
            }
        }
    }
}

impl<'a> Here<'a> {
    fn new(app: &'a App, project: &'a str, paths: &'a Option<PathRules>) -> Here<'a> {
        Here {
            app,
            project,
            paths,
            ahead: RefCell::default(),
        }
    }

    /// One `read_batch`; `None` turns it off, whatever it failed at: the single reads say why.
    fn read_batch(&self, ahead: &mut Ahead, args: Value) -> Option<Value> {
        let reply = self.app.request("read_batch", args).ok();
        ahead.off = reply.is_none();
        reply.map(|mut reply| reply["result"].take())
    }

    /// Reads `(n, path)` and what follows it in the plan.
    fn fetch_contents(&self, ahead: &mut Ahead, key: &(u64, String)) {
        ahead.contents.clear();
        let Some(&from) = ahead.at.get(key) else {
            return;
        };
        let to = ahead.plan.len().min(from + BATCH);
        let asked = ahead.plan[from..to].to_vec();
        let args = json!({"project": self.project, "contents": asked});
        let Some(result) = self.read_batch(ahead, args) else {
            return;
        };
        let got = result["contents"].as_array().into_iter().flatten();
        for (key, item) in asked.into_iter().zip(got) {
            // A big one has no data: `cat` reads it.
            let data = item["data"].as_str();
            if let Some(bytes) = data.and_then(|d| STANDARD.decode(d).ok()) {
                ahead.contents.insert(key, bytes);
            }
        }
    }

    fn fetch_shows(&self, ahead: &mut Ahead, n: u64) {
        ahead.shows.clear();
        let asked: Vec<u64> = (n..=ahead.tip).take(BATCH).collect();
        if asked.is_empty() {
            return;
        }
        let args = json!({"project": self.project, "shows": asked});
        let Some(mut result) = self.read_batch(ahead, args) else {
            return;
        };
        let got = result["shows"].as_array_mut().map(std::mem::take);
        ahead
            .shows
            .extend(asked.into_iter().zip(got.unwrap_or_default()));
    }

    /// One content by itself, with `cat`.
    fn one(&self, n: u64, path: &str) -> Result<Vec<u8>, String> {
        let args = json!({"project": self.project, "tx": n, "path": path, "no_copy": true});
        let file = self.app.asked("cat", args.clone())?;
        let file = match moved(&file) {
            true => self.app.asked("cat", args)?,
            false => file,
        };
        content_of(&file).map_err(|e| tr!(es: "no se pudo leer {path} de @{n}: {e}", en: "could not read {path} at @{n}: {e}"))
    }
}

impl Origin for Here<'_> {
    fn records(&self, from: u64) -> Result<Records, String> {
        let mut from = from.max(1);
        let mut list = self.app.origin_records(self.project, from)?;
        if list.is_empty() && from > 1 {
            // The project does not reach it: this is another history.
            from = 1;
            list = self.app.origin_records(self.project, from)?;
        }
        let paths = self.paths;
        let reads = |path: &str| {
            paths
                .as_ref()
                .is_none_or(|rules| matches!(rules.decide(path), Decision::Publish(_)))
        };
        self.ahead.borrow_mut().plan(from, &list, &reads);
        let list = (list.into_iter())
            .map(|record| {
                let bytes = serde_json::to_vec(&record).map_err(|e| e.to_string())?;
                Ok(Record {
                    stamp: Hash::of(&bytes),
                    changes: record.changes,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Records { first: from, list })
    }

    fn content(&self, n: u64, path: &str) -> Result<Vec<u8>, String> {
        let key = (n, path.to_string());
        let mut ahead = self.ahead.borrow_mut();
        if !ahead.off && !ahead.contents.contains_key(&key) {
            self.fetch_contents(&mut ahead, &key);
        }
        match ahead.contents.remove(&key) {
            Some(bytes) => Ok(bytes),
            None => self.one(n, path),
        }
    }

    fn private(&self, n: u64) -> Result<Vec<Glob>, String> {
        let args = json!({"project": self.project, "tx": n, "path": "jig.toml", "no_copy": true});
        let mut reply = self.app.request("cat", args.clone());
        if reply.as_ref().is_ok_and(|reply| moved(&reply["result"])) {
            reply = self.app.request("cat", args);
        }
        match reply {
            Ok(reply) => {
                let bytes = content_of(&reply["result"])
                    .map_err(|e| tr!(es: "jig.toml: {e}", en: "jig.toml: {e}"))?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| tr!(es: "jig.toml: {e}", en: "jig.toml: {e}"))?;
                private_of(&text)
            }
            Err(crate::Fail::Server { error, .. }) if error["code"] == "NotFound" => Ok(Vec::new()),
            Err(fail) => {
                self.app.report(fail);
                Err(
                    msg!(es: "no se pudo leer jig.toml", en: "could not read jig.toml")
                        .get()
                        .into(),
                )
            }
        }
    }

    fn show(&self, n: u64) -> Result<Value, String> {
        let mut ahead = self.ahead.borrow_mut();
        if !ahead.off && !ahead.shows.contains_key(&n) {
            self.fetch_shows(&mut ahead, n);
        }
        if let Some(shown) = ahead.shows.remove(&n) {
            return Ok(shown);
        }
        self.app
            .asked("show", json!({"project": self.project, "tx": n}))
    }
}

/// Whether the file a `cat` named is gone: packed since, and asking again gives the content.
fn moved(file: &Value) -> bool {
    file["blob"].as_str().is_some_and(|blob| {
        std::fs::symlink_metadata(blob).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    })
}

/// The content a `cat` answered: the file it names (`blob`, also what a server that does not know
/// `no_copy` gives), or the whole content in the answer.
fn content_of(file: &Value) -> Result<Vec<u8>, String> {
    if let Some(blob) = file["blob"].as_str() {
        return std::fs::read(blob).map_err(|e| e.to_string());
    }
    if file["eof"] != true {
        return Err(
            msg!(es: "cat no dio el contenido", en: "cat did not give the content")
                .get()
                .into(),
        );
    }
    match (file["content"].as_str(), file["content_base64"].as_str()) {
        (Some(text), _) => Ok(text.as_bytes().to_vec()),
        (None, Some(data)) => STANDARD.decode(data).map_err(|e| e.to_string()),
        (None, None) => Err(
            msg!(es: "cat no dio el contenido", en: "cat did not give the content")
                .get()
                .into(),
        ),
    }
}

/// What the `[scan]` in force says of secrets, from a `project_info`. What cannot be read stops
/// them.
pub(crate) struct Scan {
    /// `jig.toml` or `none`; empty when it cannot be read.
    source: String,
    /// Keys written inside files leave: `off` or `warn`.
    pass: bool,
    /// Some rule is `warn`: the paths are said wherever they go.
    warn: bool,
    /// `.env` files, and key files, leave by their name.
    env: bool,
    key_files: bool,
    /// `[[scan.allow]]` of `keys`: path pattern and, optionally, the value.
    allow: Vec<(String, Option<String>)>,
    /// `[[scan.allow]]` of `env` or `keys` without a value: its names leave (`true` for `env`).
    names: Vec<(bool, String)>,
    public_warning: bool,
    public_warning_off: Vec<String>,
}

/// Whether the name of `path` is of the class `env`; else it is of `keys`.
pub(crate) fn env_named(path: &str) -> bool {
    let name = jig_types::zone_key(path.rsplit('/').next().unwrap_or(path));
    name == ".env" || name.starts_with(".env.")
}

fn matches(pattern: &str, path: &str) -> bool {
    Glob::new(pattern).is_ok_and(|g| g.matches_exact(path))
}

impl Scan {
    pub(crate) fn of(scan: &Value) -> Scan {
        let source = scan["source"].as_str().unwrap_or("");
        let keys = scan["keys_content"].as_str().unwrap_or("block");
        let written = matches!(source, "none" | "jig.toml");
        let lets = |k: &str| written && matches!(scan[k].as_str(), Some("off" | "warn"));
        let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let allow = list(&scan["allow"]);
        Scan {
            source: source.to_string(),
            pass: written && matches!(keys, "off" | "warn"),
            warn: source == "jig.toml"
                && (keys == "warn" || scan["env"] == "warn" || scan["keys"] == "warn"),
            env: lets("env"),
            key_files: lets("keys"),
            names: (allow.iter())
                .filter(|a| a["value"].is_null() && (a["class"] == "env" || a["class"] == "keys"))
                .filter_map(|a| Some((a["class"] == "env", a["path"].as_str()?.to_string())))
                .collect(),
            allow: (allow.iter())
                .filter(|a| a["class"] == "keys")
                .filter_map(|a| {
                    let value = a["value"].as_str().map(str::to_string);
                    Some((a["path"].as_str()?.to_string(), value))
                })
                .collect(),
            public_warning: scan["public_warning"].as_bool().unwrap_or(true),
            public_warning_off: (list(&scan["public_warning_off"]).iter())
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect(),
        }
    }

    /// What is said of the `paths` that went out with secrets, as `land` says it: `public_secret`
    /// on a public project, `secret_sent` when the destination does not say whether it is one, else
    /// `scan_warn` where a rule is `warn`. Never a value.
    pub(crate) fn warnings<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
        public: Option<bool>,
    ) -> Vec<Value> {
        (paths.into_iter())
            .filter_map(|path| {
                let env = env_named(path);
                let allowed = (self.names.iter())
                    .any(|(of_env, at)| *of_env == env && matches(at, path));
                if allowed {
                    return None;
                }
                let quiet = (self.public_warning_off.iter()).any(|p| matches(p, path));
                let kind = if env { "env" } else { "key" };
                if public.is_none() && self.public_warning && !quiet {
                    return Some(json!({"code": "secret_sent", "path": path, "type": kind,
                        "line": null,
                        "message": tr!(es: "{path}: lleva claves; si el proyecto es público, las verá cualquiera", en: "{path}: holds keys; if the project is public, anyone will see them"),
                        "next": msg!(es: "si es público, cambia las claves; para no avisar: [scan] public_warning_off", en: "if it is public, change the keys; to silence this: [scan] public_warning_off").get()}));
                }
                if public == Some(true) && self.public_warning && !quiet {
                    return Some(json!({"code": "public_secret", "path": path, "type": kind,
                        "line": null,
                        "message": tr!(es: "{path}: {kind} en un proyecto público; cualquiera puede verlo", en: "{path}: {kind} in a public project; anyone can see it"),
                        "next": msg!(es: "cambia las claves; para no avisar: [scan] public_warning_off", en: "change the keys; to silence this: [scan] public_warning_off").get()}));
                }
                self.warn.then(|| {
                    let class = if env { "env" } else { "keys" };
                    json!({"code": "scan_warn", "path": path, "field": null, "type": class,
                        "line": null, "message": format!("{path}: {class}"),
                        "next": msg!(es: "quítalo o declara [[scan.allow]]", en: "remove it or declare [[scan.allow]]").get()})
                })
            })
            .collect()
    }

    /// The files that stay by a rule of `[scan]`, each with the rule and how to let it go: the
    /// `.env` and key files kept by name, and those left out for a key written inside.
    fn held<'a>(
        &self,
        named: impl IntoIterator<Item = &'a str>,
        keyed: impl IntoIterator<Item = &'a str>,
    ) -> Vec<Value> {
        let named = (named.into_iter()).map(|path| {
            let env = env_named(path);
            (path, env, if env { self.env } else { self.key_files })
        });
        let keyed = (keyed.into_iter()).map(|path| (path, false, self.pass));
        (named.chain(keyed))
            .map(|(path, env, let_here)| {
                let class = if env { "env" } else { "keys" };
                let allow = format!(
                    "[[scan.allow]] class = \"{class}\", path = \"{path}\", reason = \"…\""
                );
                let (rule, next) = if let_here {
                    (
                        msg!(es: "el destino no lo admite", en: "the destination does not take it").get().to_string(),
                        msg!(es: "permítelo en el [scan] de su jig.toml o actualiza su servidor", en: "allow it in the [scan] of its jig.toml or update its server").get().to_string(),
                    )
                } else if self.source == "jig.toml" {
                    (
                        format!("[scan] {class} = \"block\""),
                        tr!(es: "en jig.toml, {allow}", en: "in jig.toml, {allow}"),
                    )
                } else {
                    (
                        msg!(es: "no se pudo leer el [scan] del proyecto", en: "could not read the project’s [scan]").get().to_string(),
                        tr!(es: "corrige su jig.toml; para dejarlo salir, {allow}", en: "fix its jig.toml; to let it out, {allow}"),
                    )
                };
                json!({"path": path, "class": class, "rule": rule, "next": next})
            })
            .collect()
    }
}

/// How the fate of a path left out begins, as it is shown.
const OMITTED: Text = msg!(es: "omisión", en: "omitted");

/// The most files one push names on screen, of each kind.
const SAID: usize = 20;

fn said_lines(lines: impl ExactSizeIterator<Item = String>) -> String {
    let all = lines.len();
    let mut text = String::new();
    for line in lines.take(SAID) {
        let _ = writeln!(text, "{}", term::line(&line));
    }
    if all > SAID {
        let _ = writeln!(
            text,
            "{}",
            tr!(es: "  … y {} más", en: "  … and {} more", all - SAID)
        );
    }
    text
}

pub(crate) fn warnings_said(warnings: &[Value]) -> String {
    said_lines(
        (warnings.iter()).map(
            |w| tr!(es: "  aviso: {}", en: "  warning: {}", w["message"].as_str().unwrap_or("")),
        ),
    )
}

fn held_said(held: &[Value]) -> String {
    said_lines(held.iter().map(|h| {
        let text = |key: &str| h[key].as_str().unwrap_or("").to_string();
        tr!(es: "  retenido: {}: {}; para que vaya: {}", en: "  held back: {}: {}; to send it: {}",
            text("path"),
            text("rule"),
            text("next")
        )
    }))
}

/// The paths of the tip that would not go out, each with the rule; never a value.
/// The most paths of `tip_review`: the report file names them all.
const TIP_REVIEW_MAX: usize = 1000;

/// The paths of the tip that would not go out as they are: what the report lists under "Punta".
fn tip_review(state: &State, origin_tip: &BTreeSet<String>) -> Vec<Value> {
    (state.fates.iter())
        .filter(|(path, _)| origin_tip.contains(*path))
        .filter_map(|(path, fate)| {
            let (what, class) = match fate {
                Fate::AsIs | Fate::Excluded => return None,
                Fate::Replaced => ("replaced", None),
                Fate::Omitted(class) if push_walk::is_link(class) => ("link", Some(class)),
                Fate::Omitted(class) => ("omitted", Some(class)),
                Fate::Unclassified => ("unclassified", None),
            };
            Some(json!({"path": path, "fate": what, "class": class}))
        })
        .take(TIP_REVIEW_MAX)
        .collect()
}

fn omitted_said(tip_fates: &[(&String, String)]) -> String {
    let lines: Vec<String> = (tip_fates.iter())
        .filter(|(_, what)| what.starts_with(OMITTED.get()))
        .map(|(path, what)| format!("  {what}: {path}"))
        .collect();
    said_lines(lines.into_iter())
}

/// The refusal of a push that would leave the tip incomplete.
fn tip_refusal(tip_fates: &[(&String, String)], held: &[Value]) -> String {
    tr!(es: "la punta tiene omisiones (tip_blocked):\n{}{}  mira: jig push --check-tip", en: "the tip has omissions (tip_blocked):\n{}{}  see: jig push --check-tip",
        omitted_said(tip_fates),
        held_said(held)
    )
}

/// The paths left out for a key written inside them.
fn keyed_out(state: &State) -> impl Iterator<Item = &str> {
    use jig_core::review::{ASSIGNED, PRIVATE_KEY, TOKEN};
    let paths: BTreeSet<&str> = (state.omitted.iter())
        .filter(|(class, _)| [PRIVATE_KEY, TOKEN, ASSIGNED].contains(&class.as_str()))
        .map(|(_, path)| path.as_str())
        .collect();
    paths.into_iter()
}

/// Which names of a secret `name` takes there, `.env` and a key file, as its preview of an upload
/// says; neither when it does not say.
pub(crate) fn taken_by(app: &App, name: &str, new: bool) -> (bool, bool) {
    let file = |path: &str| json!({"path": path, "size": 0, "link": false, "commit": "", "deleted": false, "head": ""});
    let asked = json!({"project": name, "new": new, "hashes": [], "takes_secrets": true,
        "files": [file(".env"), file("id_rsa")]});
    let Ok(reply) = app.request("history_missing", asked) else {
        return (false, false);
    };
    let result = &reply["result"];
    let Some(left) = result["excluded"].as_array() else {
        return (false, false);
    };
    let kept = result["kept_by_filter"].as_array().into_iter().flatten();
    let held: HashSet<&str> = (left.iter().chain(kept))
        .filter(|f| f["exposed_in_git"] == true)
        .filter_map(|f| f["path"].as_str())
        .collect();
    (!held.contains(".env"), !held.contains("id_rsa"))
}

fn rules_of(home: &Path, project: &str, scan: &Scan) -> Result<Rules, String> {
    let dir = home.join("export-scan");
    let read = |kind: &str| -> Result<Option<String>, String> {
        let file = dir.join(format!("{project}.{kind}"));
        match std::fs::read_to_string(&file) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", file.display())),
        }
    };
    let mut all = Vec::new();
    for kind in ["paths", "private", "allow", "replace", "txt"] {
        let text = read(kind)?;
        all.extend_from_slice(
            format!("{kind}:{}\n", text.as_ref().map_or(0, String::len)).as_bytes(),
        );
        all.extend_from_slice(text.as_deref().unwrap_or("").as_bytes());
    }
    let paths = read("paths")?
        .map(|text| {
            PathRules::parse(&text)
                .map_err(|e| tr!(es: "{project}.paths, {e}", en: "{project}.paths, {e}"))
        })
        .transpose()?;
    let [private, allow, replace] = [read("private")?, read("allow")?, read("replace")?];
    let mut content = ContentRules::parse(
        private.as_deref().unwrap_or(""),
        allow.as_deref().unwrap_or(""),
        replace.as_deref().unwrap_or(""),
    )
    .map_err(|e| tr!(es: "{project}.{}, línea {}: {}", en: "{project}.{}, line {}: {}", e.file, e.line, e.msg))?;
    content.strict |= paths.is_some();
    content.keys_pass = scan.pass;
    // An exception that does not compile here does not apply.
    content.admitted = (scan.allow.iter())
        .filter_map(|(path, value)| {
            let value = value.as_deref().map(regex::Regex::new).transpose().ok()?;
            Some((Glob::new(path).ok()?, value))
        })
        .collect();
    content.lets_env = scan.env;
    content.lets_keys = scan.key_files;
    content.admitted_names = (scan.names.iter())
        .filter_map(|(env, path)| Some((*env, Glob::new(path).ok()?)))
        .collect();
    // As before `[scan]` when it changes nothing, so that nothing is asked to be read again.
    if scan.pass || scan.env || scan.key_files || !scan.names.is_empty() || !scan.allow.is_empty() {
        let said = (scan.pass, scan.env, scan.key_files, &scan.allow);
        all.extend_from_slice(format!("scan:{said:?}\n").as_bytes());
    }
    // A name admitted or no longer admitted is a change of rules too: what leaves is another thing.
    if !scan.names.is_empty() {
        all.extend_from_slice(format!("names:{:?}\n", scan.names).as_bytes());
    }
    Ok(Rules {
        paths,
        content,
        fingerprint: Hash::of(&all).to_hex(),
    })
}

/// `[export] private` of a `jig.toml`.
fn private_of(toml: &str) -> Result<Vec<Glob>, String> {
    let value: toml::Value = toml::from_str(toml).map_err(|_| {
        msg!(es: "jig.toml ilegible", en: "unreadable jig.toml")
            .get()
            .to_string()
    })?;
    let list = value
        .get("export")
        .and_then(|e| e.get("private"))
        .and_then(toml::Value::as_array);
    (list.into_iter().flatten())
        .filter_map(toml::Value::as_str)
        .map(|p| Glob::new(p).map_err(|e| format!("[export] private: {e}")))
        .collect()
}

fn counted(map: &BTreeMap<String, u64>) -> String {
    if map.is_empty() {
        return msg!(es: "    ninguno\n", en: "    none\n").get().into();
    }
    map.iter()
        .map(|(class, n)| format!("    {}: {n}\n", shown(class)))
        .collect()
}

fn listed<'a>(title: &str, lines: impl Iterator<Item = &'a str>) -> String {
    let mut text = format!("\n## {title}\n");
    for line in lines {
        let _ = writeln!(text, "{}", term::line(line));
    }
    text
}

/// One line for each field that stays behind of the `@N` after `after`.
fn left_out_lines(fields: &Report, after: u64) -> Vec<String> {
    (fields.left_out.iter())
        .filter(|l| l.tx > after)
        .map(|l| format!("@{} {}: {}", l.tx, l.field, shown(&l.why)))
        .collect()
}

/// Why the destination did not take `op`, in its own words.
fn refusal(op: &str, fail: &crate::Fail) -> String {
    let said = match fail {
        crate::Fail::Server { error, .. } => error["message"]
            .as_str()
            .unwrap_or(msg!(es: "sin motivo", en: "no reason given").get()),
        crate::Fail::Down(message) => message,
    };
    tr!(es: "el destino no admite la subida ({op}): {}", en: "the destination does not take the upload ({op}): {}",
        term::line(said)
    )
}

/// Where sending a push stopped.
enum Halt {
    Said(String),
    Missing(crate::Fail),
    Put(crate::Fail),
    Apply(crate::Fail),
}

/// What a push is asked to do.
pub(crate) struct Push<'a> {
    pub(crate) target: Option<(&'a str, &'a str)>,
    pub(crate) new: bool,
    pub(crate) check_tip: bool,
    pub(crate) allow_tip_omissions: bool,
    pub(crate) confirm: Option<&'a str>,
    pub(crate) report: Option<&'a str>,
}

/// The destination of a push and what it holds.
struct Destination<'a> {
    app: App,
    name: &'a str,
    new: bool,
    pushed_up_to: u64,
    manifest: Option<String>,
    rules: Option<String>,
    lot_max: usize,
    /// Lots may also go to a project that does not exist yet.
    lots_new: bool,
    links: bool,
    /// It exists and does not say what its `[scan]` is.
    unsaid: bool,
    /// Whether it takes `.env` files, and key files, by their name.
    takes: (bool, bool),
    public: Option<bool>,
}

/// Whether a `project_info` says what the `[scan]` of the project is.
fn says_scan(info: &Value) -> bool {
    matches!(info["scan"]["source"].as_str(), Some("none" | "jig.toml"))
}

/// Whether a `project_info` is of a public project: listed as one, or read without a token. `None`
/// when it does not say: a server that does not offer the question, or no answer.
pub(crate) fn said_public(info: &Value) -> Option<bool> {
    let said = |key: &str| info[key].as_bool();
    match (said("public_project"), said("public")) {
        (None, None) => None,
        (listed, open) => Some(listed == Some(true) || open == Some(true)),
    }
}

impl App {
    pub(crate) fn run_push(&self, push: &Push<'_>) -> u8 {
        if !self.cli.dry_run && !push.check_tip && push.target.is_none() {
            let why = msg!(es: "falta a dónde", en: "where to is missing").get();
            let how = msg!(es: "jig push <url> <destino>  (o --dry-run, --check-tip)", en: "jig push <url> <destination>  (or --dry-run, --check-tip)").get();
            err(&(style::head(not_pushed(), why) + &style::next(how)));
            return EXIT_OTHER;
        }
        let project = match self.push_source() {
            Ok(p) => p,
            Err(code) => return code,
        };
        match self.push_project(&project, push) {
            Ok(code) => code,
            Err(e) => {
                let mut said = style::head(not_pushed(), e.trim_end());
                // A failure always names what to run.
                if !e.contains("jig ") {
                    said.push_str(&style::next("jig help push"));
                }
                err(&said);
                EXIT_OTHER
            }
        }
    }

    /// The project to push: the one named, the one of this folder or of the directory it was made
    /// from. Never another one, even when it is the only one here: what goes out cannot be taken back.
    fn push_source(&self) -> Result<String, u8> {
        if self.cli.project.is_some() || self.folder.is_some() {
            return self.project();
        }
        let reply = match self.request("projects", json!({})) {
            Ok(r) => r,
            Err(fail) => return Err(self.report(fail)),
        };
        let names: Vec<&str> = (reply["result"]["projects"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        if names.is_empty() {
            // Says how to make one.
            return self.project();
        }
        if self.client.remote.is_none()
            && let Some(project) = std::env::current_dir()
                .ok()
                .and_then(|d| crate::newcomer::source_project(&self.client.home, &d, &names))
        {
            return Ok(project);
        }
        let names: Vec<String> = names.iter().map(|n| term::line(n)).collect();
        let why = msg!(es: "esta carpeta no es de ningún proyecto y no elijo uno por ti", en: "this folder does not belong to any project and I will not pick one for you").get();
        let said = style::head(not_pushed(), why)
            + &style::plain(msg!(es: "entra en la carpeta del proyecto (la de jig, o aquella donde hiciste jig init), o dilo con --project <nombre>", en: "go into the project folder (jig’s, or the one where you ran jig init), or say it with --project <name>").get())
            + &style::plain(&tr!(es: "proyectos aquí: {}", en: "projects here: {}", names.join(", ")))
            + &style::plain(msg!(es: "si lo que quieres subir es esta carpeta: jig init primero", en: "if what you want to upload is this folder: jig init first").get());
        err(&said);
        Err(crate::EXIT_USAGE)
    }

    /// The `result` of an operation of the local server.
    fn asked(&self, op: &str, args: Value) -> Result<Value, String> {
        match self.request(op, args) {
            Ok(mut reply) => Ok(reply["result"].take()),
            Err(fail) => {
                self.report(fail);
                Err(
                    tr!(es: "no se pudo leer el proyecto ({op})", en: "could not read the project ({op})"),
                )
            }
        }
    }

    /// The records of the principal trunk from `@from` on.
    fn origin_records(&self, project: &str, from: u64) -> Result<Vec<TxRecord>, String> {
        let mut bytes = Vec::new();
        let mut next = json!({"from": from, "offset": 0});
        while !next.is_null() {
            let args = json!({"project": project, "from": next["from"], "offset": next["offset"]});
            let page = self.asked("trunk_records", args)?;
            let data = page["data"].as_str().unwrap_or("");
            bytes.extend(
                STANDARD.decode(data).map_err(
                    |e| tr!(es: "registros ilegibles: {e}", en: "unreadable records: {e}"),
                )?,
            );
            next = page["next"].clone();
        }
        (bytes.split(|b| *b == b'\n'))
            .filter(|line| !line.is_empty())
            .map(|line| {
                serde_json::from_slice(line)
                    .map_err(|e| tr!(es: "registro ilegible: {e}", en: "unreadable record: {e}"))
            })
            .collect()
    }

    fn push_project(&self, project: &str, push: &Push<'_>) -> Result<u8, String> {
        let home = &self.client.home;
        let info = self.asked("project_info", json!({"project": project}))?;
        let scan = Scan::of(&info["scan"]);
        let mut rules = rules_of(home, project, &scan)?;
        // One cache for each destination, so that two of them do not undo each other's. What it
        // already walked is not asked for again.
        let at = Hash::of(format!("{:?}", push.target).as_bytes()).to_hex();
        let dir = home.join("push").join(project).join(&at[..16]);
        let mut cache = match dir.join("state").exists() {
            true => Some(Cache::open(&dir)?),
            false => None,
        };
        let kept = cache.as_ref().and_then(Cache::load);
        let here = Here::new(self, project, &rules.paths);
        let records = here.records(kept.as_ref().map_or(1, |(state, _)| state.tip))?;
        let tip = records.tip();
        let id = Hash::of(
            format!(
                "{}\n{tip}\n{:?}\n{}",
                rules.fingerprint, push.target, push.new
            )
            .as_bytes(),
        )
        .to_hex();
        let sending = !self.cli.dry_run && !push.check_tip;
        let destination = match (sending, push.target) {
            (true, Some((url, name))) => {
                if self.cli.json {
                    self.signed_in(url)?;
                }
                let to = self.destination(url, name, push.new)?;
                // The first push and a change of rules go only after reading a rehearsal.
                let seen = to.rules.as_deref() == Some(rules.fingerprint.as_str());
                if !seen && push.confirm != Some(id.as_str()) {
                    let message = tr!(es: "la primera subida, y todo cambio de reglas, pide haber leído el ensayo: jig push {url} {name} --dry-run y repite con --confirm <id>", en: "the first upload, and every change of rules, requires having read the dry run: jig push {url} {name} --dry-run and run again with --confirm <id>"
                    );
                    if self.cli.json {
                        let next = format!("jig push {url} {name} --dry-run");
                        crate::json_error(
                            "InvalidArgument",
                            &tr!(es: "jig push: {message}", en: "jig push: {message}"),
                            json!({"reason": "rehearsal_unread", "next": next}),
                        );
                    }
                    return Err(message);
                }
                Some(to)
            }
            _ => None,
        };
        // What the destination takes by name, and whether it says its `[scan]`: a rehearsal that
        // names it asks it too, so that it says what the push will.
        let takes_there = match (&destination, push.target) {
            (Some(to), _) => Some((to.takes, to.unsaid, to.public)),
            (None, Some((url, name))) if !sending => match self.destination(url, name, push.new) {
                Ok(to) => Some((to.takes, to.unsaid, to.public)),
                Err(e) => {
                    err(&style::head(
                        warning(),
                        &tr!(es: "sin respuesta del destino ({e}); el ensayo no cuenta lo que él no admite", en: "no answer from the destination ({e}); the dry run does not count what it does not take"
                        ),
                    ));
                    None
                }
            },
            _ => None,
        };
        let after = destination.as_ref().map_or(0, |d| d.pushed_up_to);
        if after > tip {
            return Err(
                tr!(es: "el destino llega a @{after} y este proyecto a @{tip}: no es su continuación", en: "the destination reaches @{after} and this project @{tip}: it is not its continuation"
                ),
            );
        }
        if destination.is_some() && after == tip && tip > 0 {
            if self.cli.json {
                let result = json!({"project": project, "tip": tip, "up_to_date": true});
                out(&format!("{}\n", json!({"ok": true, "result": result})));
            } else {
                out(&style::head(
                    style::good(msg!(es: "Al día", en: "Up to date").get()),
                    &tr!(es: "el destino ya está al día (@{tip})", en: "the destination is already up to date (@{tip})"),
                ));
            }
            return Ok(0);
        }
        // Where no rule is written here, a destination that exists keeps its own.
        if scan.pass && scan.source == "none" && takes_there.is_some_and(|(_, unsaid, _)| unsaid) {
            rules.content.keys_pass = false;
        }
        // A destination that does not take a name refuses the whole push: it stays here.
        if let Some((takes, ..)) = takes_there {
            let content = &mut rules.content;
            let asked = content.lets_env || content.lets_keys || !content.admitted_names.is_empty();
            if asked && (!takes.0 || !takes.1) {
                content.lets_env &= takes.0;
                content.lets_keys &= takes.1;
                content
                    .admitted_names
                    .retain(|(env, _)| if *env { takes.0 } else { takes.1 });
            }
        }
        let project_id = info["project_id"]
            .as_str()
            .ok_or(
                msg!(es: "el proyecto no tiene identificador", en: "the project has no identifier")
                    .get(),
            )?
            .to_string();
        let cache = match cache.take() {
            Some(cache) => cache,
            None => Cache::open(&dir)?,
        };
        let ask = Ask {
            rules: &rules,
            project,
            project_id: &project_id,
            sending: destination.is_some(),
            after,
            there: destination.as_ref().and_then(|d| d.manifest.as_deref()),
            rules_there: destination.as_ref().and_then(|d| d.rules.as_deref()),
            // `--check-tip` looks at files only.
            fichas: !push.check_tip || self.cli.dry_run,
            links: destination.as_ref().is_none_or(|d| d.links),
        };
        let progress = |n: u64| {
            if n.is_multiple_of(500) {
                err(&tr!(es: "Revisando: @{n} de @{tip}\n", en: "Checking: @{n} of @{tip}\n"));
            }
        };
        let Walked { mut state, lines } =
            push_walk::walk(&here, records, kept, &ask, &cache, &progress)?;

        let held = scan.held(state.held.iter().map(String::as_str), keyed_out(&state));
        // The tip: what of its paths would not go out as it is.
        let origin_tip = match tip {
            0 => BTreeSet::new(),
            tip => self.tip_paths(project, tip)?,
        };
        let tip_fates: Vec<(&String, String)> = (state.fates.iter())
            .filter(|(path, _)| origin_tip.contains(*path))
            .filter_map(|(path, fate)| {
                let what = match fate {
                    Fate::AsIs | Fate::Excluded => return None,
                    Fate::Replaced => msg!(es: "reemplazo", en: "replaced").get().to_string(),
                    Fate::Omitted(class) if push_walk::is_link(class) => {
                        tr!(es: "enlace que no sale ({})", en: "link that is not sent ({})", shown(class))
                    }
                    Fate::Omitted(class) => tr!(es: "omisión ({})", en: "omitted ({})", shown(class)),
                    Fate::Unclassified => msg!(es: "sin clasificar", en: "unclassified").get().to_string(),
                };
                Some((path, what))
            })
            .collect();
        let blocked = tip_fates
            .iter()
            .any(|(_, what)| what.starts_with(OMITTED.get()));
        if let Some(to) = &destination {
            if blocked && !push.allow_tip_omissions {
                return Err(tip_refusal(&tip_fates, &held));
            }
            let said = (&scan, held);
            self.send_push(to, &here, &rules, &cache, &state, &lines, &project_id, said)?;
            // What was sent stays sent; without this the next push only walks more.
            if let Err(e) = cache.sent(&mut state) {
                err(&style::head(warning(), &e.to_string()));
            }
            return Ok(0);
        }
        let published_tip = &state.filtered.tree().entries;
        let only_history: Vec<&str> = (state.ever.iter())
            .filter(|p| RelPath::new(p).is_ok_and(|p| !published_tip.contains_key(&p)))
            .map(String::as_str)
            .collect();

        let mut omitted_classes: BTreeMap<String, u64> = BTreeMap::new();
        for (class, _) in &state.omitted {
            *omitted_classes.entry(class.clone()).or_default() += 1;
        }

        let report = match push.report {
            Some(path) => std::path::PathBuf::from(path),
            None => {
                let dir = home.join("push");
                std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                dir.join(format!("{project}-informe.txt"))
            }
        };
        let omitted_lines: Vec<String> = (state.omitted.iter())
            .map(|(class, path)| format!("{}\t{path}", shown(class)))
            .collect();
        let tip_lines: Vec<String> = (tip_fates.iter())
            .map(|(path, what)| format!("{what}\t{path}"))
            .collect();
        let public = takes_there.and_then(|(.., public)| public);
        // Without a destination nothing says what it takes: a count of zero would promise it.
        if push.target.is_none() && !state.stats.secret_paths.is_empty() {
            err(&style::head(
                warning(),
                msg!(es: "ensayo sin destino: no cuenta lo que el destino no admita por su [scan] (.env, claves). Con jig push <url> <destino> --dry-run lo cuenta", en: "dry run without a destination: it does not count what the destination refuses by its [scan] (.env, keys). jig push <url> <destination> --dry-run counts it").get(),
            ));
        }
        let paths = state.stats.secret_paths.iter().map(String::as_str);
        let warnings = scan.warnings(paths, public);
        let detail = [
            tr!(es: "Ensayo {id} de {project}, @1..@{tip}. Solo para esta máquina.\n", en: "Dry run {id} of {project}, @1..@{tip}. For this machine only.\n"),
            listed(msg!(es: "Punta", en: "Tip").get(), tip_lines.iter().map(String::as_str)),
            listed(
                msg!(es: "Versiones omitidas", en: "Omitted versions").get(),
                omitted_lines.iter().map(String::as_str),
            ),
            listed(
                msg!(es: "Campos de texto que no salen", en: "Text fields that are not sent").get(),
                left_out_lines(&state.fields, 0).iter().map(String::as_str),
            ),
            listed(
                msg!(es: "Palabras largas al azar en archivos (salen: revisar)", en: "Long random words in files (sent: check them)").get(),
                state.stats.entropy_paths.iter().map(String::as_str),
            ),
            listed(
                msg!(es: "Publicadas que solo existen en la historia", en: "Published paths that only exist in the history").get(),
                only_history.iter().copied(),
            ),
            listed(
                msg!(es: "Publicadas con claves", en: "Published with keys").get(),
                state.stats.secret_paths.iter().map(String::as_str),
            ),
            listed(
                msg!(es: "Retenidas por [scan]", en: "Held back by [scan]").get(),
                held.iter().filter_map(|h| h["path"].as_str()),
            ),
            listed(
                msg!(es: "Sin clasificar", en: "Unclassified").get(),
                state.unclassified.iter().map(String::as_str),
            ),
            listed(msg!(es: "Excluidas", en: "Excluded").get(), state.excluded.iter().map(String::as_str)),
        ]
        .concat();
        let _ = std::fs::remove_file(&report);
        (std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600))
        .open(&report)
        .and_then(|mut file| file.write_all(detail.as_bytes()))
        .map_err(|e| format!("{}: {e}", report.display()))?;

        let result = json!({
            "project": project, "dry_run": true, "report_id": id, "tip": tip,
            "published_paths": published_tip.len(), "bytes": state.bytes,
            "excluded_paths": state.excluded.len(), "unclassified_paths": state.unclassified.len(),
            "omitted_versions": omitted_classes, "changes_with_omitted_files": state.omitted_at,
            "replacements": state.stats.replaced, "exceptions_used": state.stats.excepted,
            "omitted_fields": state.fields.fields, "omitted_field_classes": state.fields.classes,
            "left_out": state.fields.left_out,
            "entropy_paths": state.stats.entropy_paths.len(), "history_only_paths": only_history.len(),
            "tip_findings": tip_fates.len(), "tip_blocked": blocked,
            "tip_review": tip_review(&state, &origin_tip),
            "secret_paths": state.stats.secret_paths.len(),
            "warnings": warnings, "held": held,
            "report": report,
            "skipped_links": skipped_links(&state, 0).0,
            "skipped_links_total": skipped_links(&state, 0).1,
        });
        let ok = !blocked || push.allow_tip_omissions;
        if self.cli.json {
            out(&format!("{}\n", json!({"ok": ok, "result": result})));
        } else {
            let mut text = style::head(
                style::good(msg!(es: "Ensayo", en: "Dry run").get()),
                &tr!(es: "{project} hasta @{tip}: no se ha enviado nada", en: "{project} up to @{tip}: nothing was sent"),
            );
            text.push_str(&style::plain(&tr!(es: "saldrían {} rutas en la punta ({:.1} MB de contenidos distintos en toda la historia)", en: "{} paths would go out at the tip ({:.1} MB of distinct contents across the history)",
                published_tip.len(),
                state.bytes as f64 / 1e6
            )));
            text.push_str(&style::plain(&tr!(es: "excluidas: {} · sin clasificar: {} · solo en la historia: {} · con palabras al azar: {}", en: "excluded: {} · unclassified: {} · only in the history: {} · with random words: {}",
                state.excluded.len(),
                state.unclassified.len(),
                only_history.len(),
                state.stats.entropy_paths.len()
            )));
            let _ = write!(
                text,
                "{}",
                tr!(es: "  versiones omitidas, por clase:\n{}  reemplazos:\n{}  excepciones usadas:\n{}", en: "  omitted versions, by class:\n{}  replacements:\n{}  exceptions used:\n{}",
                    counted(&omitted_classes),
                    counted(&state.stats.replaced),
                    counted(&state.stats.excepted),
                )
            );
            if self.cli.dry_run {
                let _ = write!(
                    text,
                    "{}",
                    tr!(es: "  textos no publicados, por campo:\n{}  y por clase:\n{}", en: "  unpublished texts, by field:\n{}  and by class:\n{}",
                        counted(&state.fields.fields),
                        counted(&state.fields.classes),
                    )
                );
            }
            text.push_str(&warnings_said(&warnings));
            text.push_str(&held_said(&held));
            text.push_str(&skipped_links_text(&state, 0));
            for line in left_out_lines(&state.fields, 0) {
                let _ = writeln!(
                    text,
                    "{}",
                    tr!(es: "  no sale {}", en: "  not sent {}", term::line(&line))
                );
            }
            let _ = writeln!(
                text,
                "{}",
                tr!(es: "  punta: {} rutas que revisar", en: "  tip: {} paths to check", tip_fates.len())
            );
            if push.check_tip {
                for (path, what) in &tip_fates {
                    let _ = writeln!(text, "    {what}: {}", term::line(path));
                }
            }
            if blocked && !push.allow_tip_omissions {
                // `--check-tip` has named them above.
                if !push.check_tip {
                    text.push_str(&omitted_said(&tip_fates));
                }
                text.push_str(&style::plain(&style::bad(msg!(es: "La punta tiene omisiones: así no se puede subir (tip_blocked). Arregla con una excepción, un reemplazo o un land, o usa --allow-tip-omissions", en: "The tip has omissions: it cannot be uploaded like this (tip_blocked). Fix it with an exception, a replacement or a land, or use --allow-tip-omissions").get())));
            }
            let _ = writeln!(
                text,
                "{}",
                tr!(es: "Informe: {}\nId del ensayo: {id}", en: "Report: {}\nDry run id: {id}", report.display())
            );
            if ok && let Some((url, name)) = push.target {
                text.push_str(&style::next(&format!(
                    "jig push {url} {name} --confirm {id}"
                )));
            }
            out(&text);
        }
        Ok(if ok { 0 } else { EXIT_OTHER })
    }

    /// The paths of the tree of `@n`.
    fn tip_paths(&self, project: &str, n: u64) -> Result<BTreeSet<String>, String> {
        let mut bytes = Vec::new();
        let mut offset = json!(0);
        while !offset.is_null() {
            let args = json!({"project": project, "tx": n, "offset": offset});
            let page = self.asked("trunk_tree", args)?;
            let data = page["data"].as_str().unwrap_or("");
            bytes.extend(
                STANDARD
                    .decode(data)
                    .map_err(|e| tr!(es: "árbol ilegible: {e}", en: "unreadable tree: {e}"))?,
            );
            offset = page["next"].clone();
        }
        let tree = Manifest::from_bytes(&bytes).map_err(|e| e.message)?;
        Ok(tree
            .entries
            .keys()
            .map(|p| p.as_str().to_string())
            .collect())
    }

    /// The server at `url`, with this machine's session there, and what `name` holds on it.
    /// Says as data that this machine has no session in the server of `url`.
    fn signed_in(&self, url: &str) -> Result<(), String> {
        let url = server_url(url).map_err(|e| e.message)?;
        let dir = session_dir(&self.client.home, &url);
        match Remote::open(&dir, &url) {
            Err(e) if e.details["reason"] == "not_signed_in" => {
                let message = tr!(es: "jig push: {}", en: "jig push: {}", e.message);
                crate::json_error(e.code.as_str(), &message, e.details);
                Err(e.message)
            }
            _ => Ok(()),
        }
    }

    fn destination<'a>(
        &self,
        url: &str,
        name: &'a str,
        new: bool,
    ) -> Result<Destination<'a>, String> {
        let url = server_url(url).map_err(|e| e.message)?;
        let dir = session_dir(&self.client.home, &url);
        let remote = Remote::open(&dir, &url).map_err(|e| e.message)?;
        let mut words = vec!["projects".to_string()];
        if self.cli.json {
            words.push("--json".into());
        }
        let app = App {
            cli: crate::cli::parse(&words)?,
            client: Client {
                socket: jig_fs::socket_path(&dir),
                home: dir,
                autostart: false,
                remote: Some(remote),
                upstream: None,
            },
            folder: None,
        };
        let ping = app.asked("ping", json!({}))?;
        let able = |wanted: &str| {
            (ping["capabilities"].as_array()).is_some_and(|c| c.iter().any(|c| c == wanted))
        };
        if !able("history_push") {
            return Err(
                tr!(es: "{url} no admite subidas de este tipo: actualízalo", en: "{url} does not take uploads of this kind: update it"),
            );
        }
        let lots = crate::upload_pack::lots_of(&ping);
        let state = match new {
            true => Value::Null,
            false => app.asked("push_state", json!({"project": name, "new": false}))?,
        };
        // Whoever may not read it, or a server that does not say, counts as keeping them.
        let info = match new {
            true => None,
            false => Some(
                (app.request("project_info", json!({"project": name})))
                    .map_or(Value::Null, |mut reply| reply["result"].take()),
            ),
        };
        let takes = taken_by(&app, name, new);
        Ok(Destination {
            takes,
            public: info.as_ref().and_then(said_public),
            app,
            name,
            new,
            pushed_up_to: state["pushed_up_to"].as_u64().unwrap_or(0),
            manifest: state["manifest"].as_str().map(str::to_string),
            rules: state["rules"].as_str().map(str::to_string),
            lot_max: lots.map_or(0, |l| l.max),
            lots_new: lots.is_some_and(|l| l.creating),
            links: able("push_links"),
            unsaid: info.is_some_and(|i| !says_scan(&i)),
        })
    }

    /// Uploads what the destination lacks of the contents and applies the fichas.
    #[allow(clippy::too_many_arguments)]
    fn send_push(
        &self,
        to: &Destination<'_>,
        here: &Here<'_>,
        rules: &Rules,
        cache: &Cache,
        state: &State,
        lines: &[String],
        project_id: &str,
        (scan, held): (&Scan, Vec<Value>),
    ) -> Result<u8, String> {
        let there = &to.app;
        let name = to.name;
        let max = if to.lot_max == 0 {
            3 * 1024 * 1024
        } else {
            to.lot_max
        };
        let hashes: BTreeSet<String> = state.wanted.values().map(|(h, _)| h.to_hex()).collect();
        let hashes: Vec<String> = hashes.into_iter().collect();
        let mut after = to.pushed_up_to;
        let mut new = to.new;
        // Said by the batch that links the project, not by the ones after it.
        let mut disabled = false;
        // What it sends is what the server lacks now, so it can be run again.
        let mut attempt = || -> Result<Value, Halt> {
            let mut missing = HashSet::new();
            for asked in hashes.chunks(ASKED) {
                let args = json!({"project": name, "new": new, "hashes": asked});
                let reply =
                    (there.request("history_missing", args)).map_err(Halt::Missing)?["result"]
                        .take();
                missing.extend(
                    (reply["missing"].as_array().into_iter().flatten())
                        .filter_map(Value::as_str)
                        .filter_map(|h| Hash::from_hex(h).ok()),
                );
            }
            let progress = Progress {
                json: self.cli.json,
                of: missing.len(),
                sent_bytes: AtomicU64::new(0),
                said: Mutex::new((0, None)),
            };
            // To a project that does not exist yet, only where the server says so; the versions of a
            // path together, oldest first.
            let lots = to.lot_max > 0 && (!new || to.lots_new);
            let mut lot: Vec<Item> = Vec::new();
            let mut size = 0;
            let mut previous: Option<(&str, usize)> = None;
            let mut sent = HashSet::new();
            for ((path, n), (hash, from)) in &state.wanted {
                if !missing.contains(hash) || !sent.insert(*hash) {
                    continue;
                }
                // As the walk left it; read and filtered again only if it is not there.
                let bytes = match cache.blob(state, hash) {
                    Some(bytes) => bytes,
                    None => {
                        // Here and there, not in the order of the history: one at a time.
                        let source = here.one(*n, from).map_err(Halt::Said)?;
                        let mut stats = Stats::default();
                        match rules.content.apply(path, &source, &mut stats) {
                            Outcome::Publish(bytes) if Hash::of(&bytes) == *hash => bytes.into_owned(),
                            _ => return Err(Halt::Said(msg!(es: "un contenido cambió mientras se subía", en: "a content changed while it was being uploaded").get().into())),
                        }
                    }
                };
                if !lots || bytes.len() > OBJECT_MAX {
                    there
                        .put_parts(name, new, &hash.to_hex(), &bytes, max)
                        .map_err(Halt::Put)?;
                    previous = None;
                    continue;
                }
                let base = previous
                    .filter(|(p, _)| p == path)
                    .map(|(_, at)| (lot[at].hash, Base::Lot(at)));
                size += bytes.len();
                previous = Some((path, lot.len()));
                lot.push(Item {
                    hash: *hash,
                    bytes,
                    base,
                });
                if size >= LOT_RAW || lot.len() >= LOT_OBJECTS {
                    there
                        .send_lot(name, new, &lot, max, &progress)
                        .map_err(Halt::Put)?;
                    lot.clear();
                    size = 0;
                    previous = None;
                }
            }
            if !lot.is_empty() {
                there
                    .send_lot(name, new, &lot, max, &progress)
                    .map_err(Halt::Put)?;
            }

            let mut last = Value::Null;
            for batch in batches(lines, after) {
                let file = batch.iter().map(|l| format!("{l}\n")).collect::<String>();
                let hash = Hash::of(file.as_bytes()).to_hex();
                // Compressed where the server takes it: a lot of one.
                let framed = (!new || to.lots_new)
                    && to.lot_max > 0
                    && file.len() <= OBJECT_MAX
                    && there.put_framed(name, new, file.as_bytes(), max);
                if !framed {
                    there
                        .put_parts(name, new, &hash, file.as_bytes(), max)
                        .map_err(Halt::Put)?;
                }
                let args = json!({"project": name, "new": new, "hash": hash,
                    "linked_origin": project_id, "expect_pushed_up_to": after,
                    "replace_initial": !new && after == 0, "rules": rules.fingerprint,
                    "agent": self.agent_id(), "model": self.declared_model(),
                    "human": self.declared_human(), "responsible": self.declared_responsible(),
                    "responsible_kind": self.declared_responsible_kind()});
                last = there.request("push_apply", args).map_err(Halt::Apply)?["result"].take();
                disabled |= last["server_exec_disabled"] == true;
                after += batch.len() as u64;
                new = false;
            }
            Ok(last)
        };
        let mut again = true;
        let mut last = loop {
            match attempt() {
                Ok(last) => break last,
                // A revocation takes away what was under way: once more, from what is still there.
                Err(Halt::Put(fail) | Halt::Apply(fail)) if again && upload_dropped(&fail) => {
                    again = false;
                }
                Err(Halt::Said(why)) => return Err(why),
                Err(Halt::Missing(fail)) => return Err(refusal("history_missing", &fail)),
                Err(Halt::Put(fail)) => {
                    there.report(fail);
                    return Err(msg!(es: "la subida se interrumpió; repite la orden y seguirá donde iba", en: "the upload was interrupted; run the command again and it will continue where it was").get().to_string());
                }
                Err(Halt::Apply(fail)) => {
                    there.report(fail);
                    return Err(
                        tr!(es: "no se pudo leer el proyecto ({op})", en: "could not read the project ({op})", op = "push_apply"),
                    );
                }
            }
        };
        let public = there
            .request("project_info", json!({"project": name}))
            .ok()
            .and_then(|reply| said_public(&reply["result"]));
        let paths = state.stats.secret_paths.iter().map(String::as_str);
        let warnings = scan.warnings(paths, public);
        err(&warnings_said(&warnings));
        err(&held_said(&held));
        if self.cli.json {
            last["warnings"] = json!(warnings);
            last["held"] = json!(held);
            let (links, total) = skipped_links(state, to.pushed_up_to);
            last["skipped_links"] = json!(links);
            last["skipped_links_total"] = json!(total);
            if disabled {
                last["server_exec_disabled"] = json!(true);
            }
            let left_out: Vec<_> = (state.fields.left_out.iter())
                .filter(|l| l.tx > to.pushed_up_to)
                .collect();
            last["left_out"] = json!(left_out);
            out(&format!("{}\n", json!({"ok": true, "result": last})));
        } else {
            out(&style::head(
                style::good(msg!(es: "Subido", en: "Uploaded").get()),
                &tr!(es: "a {}: llega a @{after}", en: "to {}: it reaches @{after}",
                    term::line(name)
                ),
            ));
            out(&skipped_links_text(state, to.pushed_up_to));
            for line in left_out_lines(&state.fields, to.pushed_up_to) {
                out(&style::plain(
                    &tr!(es: "no salió {}", en: "not sent {}", term::line(&line)),
                ));
            }
            if disabled {
                out(&style::plain(msg!(es: "este proyecto solo recibe: aquí no se ejecuta nada", en: "this project is receive-only: nothing runs here").get()));
            }
        }
        Ok(0)
    }
}

fn not_pushed() -> String {
    style::bad(msg!(es: "No subido", en: "Not pushed").get())
}

fn warning() -> String {
    style::bold(msg!(es: "Aviso", en: "Warning").get())
}

/// The most skipped symlinks an answer names.
const LINKS_SAID: usize = 100;

/// The symlinks of the `@N` after `after` that did not leave, and how many they are.
fn skipped_links(state: &State, after: u64) -> (Vec<Value>, usize) {
    let of = || (state.skipped_links.iter()).filter(move |(n, ..)| *n > after);
    let said = (of().take(LINKS_SAID))
        .map(|(n, path, why)| json!({"tx": n, "path": path, "why": why}))
        .collect();
    (said, of().count())
}

fn skipped_links_text(state: &State, after: u64) -> String {
    let (said, total) = skipped_links(state, after);
    if said.is_empty() {
        return String::new();
    }
    let mut text = tr!(es: "  enlaces simbólicos que no salen: {total}\n", en: "  symlinks that are not sent: {total}\n");
    for link in &said {
        let _ = writeln!(
            text,
            "    @{} {}: {}",
            link["tx"],
            term::line(link["path"].as_str().unwrap_or("")),
            term::line(&shown(link["why"].as_str().unwrap_or("")))
        );
    }
    if total > said.len() {
        let _ = writeln!(
            text,
            "{}",
            tr!(es: "    … y {} más", en: "    … and {} more", total - said.len())
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_paths_of_the_tip_to_review_come_as_data() {
        let mut state = State::default();
        for (path, fate) in [
            ("a", Fate::AsIs),
            ("b", Fate::Replaced),
            ("c", Fate::Omitted("env".into())),
            ("d", Fate::Unclassified),
            ("gone", Fate::Unclassified),
        ] {
            state.fates.insert(path.into(), fate);
        }
        let tip = ["a", "b", "c", "d"].map(String::from).into_iter().collect();
        assert_eq!(
            Value::from(tip_review(&state, &tip)),
            json!([
                {"path": "b", "fate": "replaced", "class": null},
                {"path": "c", "fate": "omitted", "class": "env"},
                {"path": "d", "fate": "unclassified", "class": null},
            ])
        );
    }

    #[test]
    fn a_listed_public_project_is_public_without_anonymous_reads() {
        let public = |info: Value| said_public(&info);
        assert_eq!(
            public(json!({"public": false, "public_project": true})),
            Some(true)
        );
        assert_eq!(public(json!({"public": true})), Some(true));
        assert_eq!(
            public(json!({"public": false, "public_project": false})),
            Some(false)
        );
    }

    #[test]
    fn a_server_that_answers_404_to_project_info_still_gets_the_keys_named() {
        // What a failed `project_info` leaves to read: no result.
        let unknown = said_public(&Value::Null);
        assert_eq!(unknown, None);
        let said = Scan::of(&json!({"source": "none"})).warnings([".env"], unknown);
        assert_eq!(said[0]["code"], "secret_sent", "{said:?}");
        let message = said[0]["message"].as_str().unwrap_or_default();
        assert!(message.contains("si el proyecto es público"), "{message}");
        let off = Scan::of(&json!({"source": "none", "public_warning": false}));
        assert!(off.warnings([".env"], unknown).is_empty());
    }

    #[test]
    fn a_content_comes_from_its_file_or_whole_in_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blob");
        std::fs::write(&file, b"de archivo").unwrap();
        // A server that does not know `no_copy` names the file and may send a first part too.
        let old = json!({"blob": file, "content": "de ar", "eof": false});
        assert_eq!(content_of(&old).unwrap(), b"de archivo");
        let text = json!({"content": "entero\n", "eof": true});
        assert_eq!(content_of(&text).unwrap(), b"entero\n");
        let bytes = json!({"content_base64": STANDARD.encode([0xff, 0]), "eof": true});
        assert_eq!(content_of(&bytes).unwrap(), [0xff, 0]);
        assert!(content_of(&json!({"content": "medio", "eof": false})).is_err());
        assert!(content_of(&json!({})).is_err());
    }

    #[test]
    fn another_admitted_env_file_is_another_set_of_rules() {
        let home = tempfile::tempdir().unwrap();
        let rules = |path: &str| {
            let allow = json!([{"class": "env", "path": path}]);
            let scan = Scan::of(&json!({"source": "jig.toml", "allow": allow}));
            rules_of(home.path(), "p", &scan).unwrap().fingerprint
        };
        // Only the rehearsal of these rules may be confirmed.
        assert_ne!(rules("a/.env"), rules("b/.env"));
    }

    #[test]
    fn a_refusal_of_the_destination_says_why() {
        let fail = crate::Fail::Server {
            error: json!({"message": "el disco está lleno"}),
            response: Value::Null,
        };
        let said = refusal("history_missing", &fail);
        assert!(said.contains("el disco está lleno"), "{said}");
    }

    #[test]
    fn keys_leave_as_the_scan_of_the_origin_says() {
        for stops in [
            Value::Null,
            json!({"error": "jig.toml inválido"}),
            json!({"keys_content": "off"}),
            json!({"source": "jig.toml", "keys_content": "block"}),
        ] {
            assert!(!Scan::of(&stops).pass, "{stops}");
        }
        let born = Scan::of(&json!({"source": "none", "keys_content": "off",
            "env": "off", "keys": "off"}));
        assert!(born.pass && born.env && born.key_files && !born.warn);
        let paths = ["a/.env", "tests/b.pem"];
        assert!(born.warnings(paths, Some(false)).is_empty());
        let public = born.warnings(paths, Some(true));
        assert_eq!(public[0]["code"], "public_secret");
        assert_eq!(public[0]["type"], "env");
        assert_eq!(public[1]["type"], "key");
        let unread = Scan::of(&json!({"error": "jig.toml inválido"}));
        assert!(!unread.env && !unread.key_files);
        let held = unread.held(paths, []);
        assert_eq!(held[0]["class"], "env");
        assert!(held[1]["next"].as_str().unwrap().contains("scan.allow"));
        let warns = Scan::of(&json!({"source": "jig.toml", "keys_content": "warn",
            "public_warning_off": ["tests/**"]}));
        assert!(warns.pass);
        assert_eq!(warns.warnings(paths, Some(false)).len(), 2);
        assert_eq!(warns.warnings(paths, Some(true))[1]["code"], "scan_warn");
    }

    #[test]
    fn a_revert_never_goes_in_the_batch_of_what_it_undoes() {
        let land = || json!({"kind": {"type": "land"}}).to_string();
        let revert = |of: u64| json!({"kind": {"type": "revert", "of": of}}).to_string();
        let cut = |lines: &[String], applied| -> Vec<usize> {
            batches(lines, applied).iter().map(|b| b.len()).collect()
        };
        // @11 to @15: @13 undoes @12, sent here; @14 undoes @9, there already; @15 undoes @13.
        let lines = [land(), land(), revert(12), revert(9), revert(13)];
        assert_eq!(cut(&lines, 10), [2, 2, 1]);
        assert_eq!(cut(&vec![land(); APPLIED + 1], 0), [APPLIED, 1]);
        assert!(cut(&[], 0).is_empty());
    }

    #[test]
    fn a_push_refused_for_its_tip_names_the_files_and_the_rule() {
        let (a, b) = ("conf/a.txt".to_string(), "b.txt".to_string());
        let fates = [
            (&a, "omisión (token)".to_string()),
            (&b, "reemplazo".to_string()),
        ];
        let held =
            [json!({"path": "k.txt", "rule": "el destino no lo admite", "next": "permítelo"})];
        let said = tip_refusal(&fates, &held);
        assert!(said.contains("tip_blocked"), "{said}");
        assert!(said.contains("omisión (token): conf/a.txt"), "{said}");
        assert!(said.contains("k.txt: el destino no lo admite"), "{said}");
        assert!(!said.contains("b.txt:"), "{said}");
    }
}
