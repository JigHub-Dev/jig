//! `jig push <url> <destino>`: this project's history published on another server, each change under
//! its `@N`; `--dry-run` and `--check-tip` say what would go and what would stay, computed over every
//! `@N` of the principal trunk, and send nothing. The rules are in `<home>/export-scan/<project>.*`; without them everything goes, through the fixed
//! filters. What is printed counts by class and names paths, never a value.

use crate::push_limits;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_core::Glob;
use jig_runner::remote::{Remote, server_url, session_dir};
use jig_store::{FULL_EVERY, manifest_record};
use jig_types::{Entry, EntryKind, Hash, JigError, Manifest, RelPath, TxRecord};
use serde_json::{Value, json};

use crate::client::Client;
use crate::push_content::{ContentRules, Outcome, Stats};
use crate::push_fichas::{Report, TextFilter, ficha};
use crate::push_manifests::{Filter, Filtered, Version};
use crate::push_paths::{Decision, PathRules};
use crate::term::{self, err, out};
use crate::upload_pack::{Base, Item, Progress};
use crate::{App, EXIT_OTHER};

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

/// What happened to the last version of one path of the origin.
#[derive(Clone)]
enum Fate {
    AsIs,
    Replaced,
    Omitted(String),
    Unclassified,
    Excluded,
}

struct Rules {
    paths: Option<PathRules>,
    content: ContentRules,
    /// The words file, `.paths`, `.private`, `.allow` and `.replace`, hashed.
    fingerprint: String,
}

fn rules_of(home: &Path, project: &str) -> Result<Rules, String> {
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
        .map(|text| PathRules::parse(&text).map_err(|e| format!("{project}.paths, {e}")))
        .transpose()?;
    let [private, allow, replace] = [read("private")?, read("allow")?, read("replace")?];
    let mut content = ContentRules::parse(
        private.as_deref().unwrap_or(""),
        allow.as_deref().unwrap_or(""),
        replace.as_deref().unwrap_or(""),
    )
    .map_err(|e| format!("{project}.{}, línea {}: {}", e.file, e.line, e.msg))?;
    content.strict |= paths.is_some();
    Ok(Rules {
        paths,
        content,
        fingerprint: Hash::of(&all).to_hex(),
    })
}

/// `[export] private` of a `jig.toml`.
fn private_of(toml: &str) -> Result<Vec<Glob>, String> {
    let value: toml::Value = toml::from_str(toml).map_err(|_| "jig.toml ilegible".to_string())?;
    let list = value
        .get("export")
        .and_then(|e| e.get("private"))
        .and_then(toml::Value::as_array);
    (list.into_iter().flatten())
        .filter_map(toml::Value::as_str)
        .map(|p| Glob::new(p).map_err(|e| format!("[export] private: {e}")))
        .collect()
}

/// The filter of one walk over the history, and what it saw.
struct Walk<'a, F: Fn(u64, &str) -> Result<Vec<u8>, String>> {
    rules: &'a Rules,
    /// The content of a path as `@N` holds it.
    fetch: F,
    n: u64,
    private: Vec<Glob>,
    /// What each content became at each destination.
    seen: HashMap<(Hash, String), Result<(Hash, u64), String>>,
    stats: Stats,
    fates: BTreeMap<String, Fate>,
    published: HashSet<Hash>,
    bytes: u64,
    ever: BTreeSet<String>,
    unclassified: BTreeSet<String>,
    excluded: BTreeSet<String>,
    omitted: BTreeSet<(String, String)>,
    /// What the destination has up to.
    after: u64,
    /// The last version published at each path: its content, and where to read it here.
    latest: BTreeMap<String, (Hash, u64, String)>,
    /// The versions published after `after`, by path and `@N`: what may have to be sent.
    wanted: BTreeMap<(String, u64), (Hash, String)>,
}

impl<F: Fn(u64, &str) -> Result<Vec<u8>, String>> Filter for Walk<'_, F> {
    fn version(&mut self, from: &RelPath, source: &Entry) -> Result<Version, JigError> {
        let path = from.as_str();
        let decision = match &self.rules.paths {
            Some(rules) => rules.decide(path),
            None => Decision::Publish(path.to_string()),
        };
        // What jig holds back by name or by `[export] private` stays, whatever the list says.
        let held =
            crate::git_history::is_secret(path) || self.private.iter().any(|g| g.matches(path));
        let to = match decision {
            Decision::Publish(to) if !held => to,
            Decision::Unclassified => {
                self.unclassified.insert(path.to_string());
                self.fates.insert(path.to_string(), Fate::Unclassified);
                return Ok(Version::Unlisted);
            }
            _ => {
                self.excluded.insert(path.to_string());
                self.fates.insert(path.to_string(), Fate::Excluded);
                return Ok(Version::Unlisted);
            }
        };
        let to_path = RelPath::new(&to)?;
        if source.kind == EntryKind::Dir {
            let entry = *source;
            return Ok(Version::Published { to: to_path, entry });
        }
        let key = (source.hash, to.clone());
        let became = match self.seen.get(&key) {
            Some(became) => became.clone(),
            None => {
                let became = if source.kind == EntryKind::Symlink {
                    Err("enlace simbólico".to_string())
                } else {
                    let bytes = (self.fetch)(self.n, path).map_err(JigError::internal)?;
                    match self.rules.content.apply(&to, &bytes, &mut self.stats) {
                        Outcome::Publish(new) => {
                            let hash = match &new {
                                Cow::Borrowed(_) => source.hash,
                                Cow::Owned(new) => Hash::of(new),
                            };
                            if self.published.insert(hash) {
                                self.bytes += new.len() as u64;
                            }
                            Ok((hash, new.len() as u64))
                        }
                        Outcome::Omit(class) => Err(class),
                    }
                };
                self.seen.insert(key, became.clone());
                became
            }
        };
        match became {
            Ok((hash, size)) => {
                let fate = if hash == source.hash {
                    Fate::AsIs
                } else {
                    Fate::Replaced
                };
                self.fates.insert(path.to_string(), fate);
                self.latest
                    .insert(to.clone(), (hash, self.n, path.to_string()));
                if self.n > self.after {
                    self.wanted
                        .insert((to.clone(), self.n), (hash, path.to_string()));
                }
                self.ever.insert(to);
                let entry = Entry {
                    hash,
                    size,
                    ..*source
                };
                Ok(Version::Published { to: to_path, entry })
            }
            Err(class) => {
                self.fates
                    .insert(path.to_string(), Fate::Omitted(class.clone()));
                self.omitted.insert((class, path.to_string()));
                Ok(Version::Omitted { to: to_path })
            }
        }
    }
}

fn counted(map: &BTreeMap<String, u64>) -> String {
    if map.is_empty() {
        return "  ninguno\n".into();
    }
    map.iter()
        .map(|(class, n)| format!("  {class}: {n}\n"))
        .collect()
}

fn listed<'a>(title: &str, lines: impl Iterator<Item = &'a str>) -> String {
    let mut text = format!("\n## {title}\n");
    for line in lines {
        let _ = writeln!(text, "{}", term::line(line));
    }
    text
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
}

impl App {
    pub(crate) fn run_push(&self, push: &Push<'_>) -> u8 {
        if !self.cli.dry_run && !push.check_tip && push.target.is_none() {
            err("jig push: falta a dónde: jig push <url> <destino> (o --dry-run, --check-tip)\n");
            return EXIT_OTHER;
        }
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        match self.push_project(&project, push) {
            Ok(code) => code,
            Err(e) => {
                err(&format!("jig push: {e}\n"));
                EXIT_OTHER
            }
        }
    }

    /// The `result` of an operation of the local server.
    fn asked(&self, op: &str, args: Value) -> Result<Value, String> {
        match self.request(op, args) {
            Ok(mut reply) => Ok(reply["result"].take()),
            Err(fail) => {
                self.report(fail);
                Err(format!("no se pudo leer el proyecto ({op})"))
            }
        }
    }

    /// The records of the principal trunk, `@1` on.
    fn origin_records(&self, project: &str) -> Result<Vec<TxRecord>, String> {
        let mut bytes = Vec::new();
        let mut next = json!({"from": 1, "offset": 0});
        while !next.is_null() {
            let args = json!({"project": project, "from": next["from"], "offset": next["offset"]});
            let page = self.asked("trunk_records", args)?;
            let data = page["data"].as_str().unwrap_or("");
            bytes.extend(
                STANDARD
                    .decode(data)
                    .map_err(|e| format!("registros ilegibles: {e}"))?,
            );
            next = page["next"].clone();
        }
        (bytes.split(|b| *b == b'\n'))
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).map_err(|e| format!("registro ilegible: {e}")))
            .collect()
    }

    fn push_project(&self, project: &str, push: &Push<'_>) -> Result<u8, String> {
        let home = &self.client.home;
        let rules = rules_of(home, project)?;
        let private_class = |text: &str| rules.content.private_class(text);
        let texts = TextFilter::new(&private_class);
        let records = self.origin_records(project)?;
        let tip = records.len() as u64;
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
                let to = self.destination(url, name, push.new)?;
                // The first push and a change of rules go only after reading a rehearsal.
                let seen = to.rules.as_deref() == Some(rules.fingerprint.as_str());
                if !seen && push.confirm != Some(id.as_str()) {
                    return Err(format!(
                        "la primera subida, y todo cambio de reglas, pide haber leído el ensayo: jig push {url} {name} --dry-run y repite con --confirm <id>"
                    ));
                }
                Some(to)
            }
            _ => None,
        };
        let after = destination.as_ref().map_or(0, |d| d.pushed_up_to);
        if after > tip {
            return Err(format!(
                "el destino llega a @{after} y este proyecto a @{tip}: no es su continuación"
            ));
        }
        if destination.is_some() && after == tip && tip > 0 {
            out(&format!("El destino ya está al día (@{tip}).\n"));
            return Ok(0);
        }
        let project_id = self.asked("project_info", json!({"project": project}))?["project_id"]
            .as_str()
            .ok_or("el proyecto no tiene identificador")?
            .to_string();
        let fetch = |n: u64, path: &str| -> Result<Vec<u8>, String> {
            let args = json!({"project": project, "tx": n, "path": path});
            let file = self.asked("cat", args)?;
            let blob = file["blob"].as_str().ok_or("cat no dio el contenido")?;
            std::fs::read(blob).map_err(|e| format!("no se pudo leer {path} de @{n}: {e}"))
        };
        // `[export] private` of the tip holds for the whole history, and that of each `@N` too.
        let jig_toml = |record_n: u64| -> Result<Vec<Glob>, String> {
            let args = json!({"project": project, "tx": record_n, "path": "jig.toml"});
            match self.request("cat", args) {
                Ok(reply) => {
                    let blob = reply["result"]["blob"].as_str().unwrap_or("");
                    let text =
                        std::fs::read_to_string(blob).map_err(|e| format!("jig.toml: {e}"))?;
                    private_of(&text)
                }
                Err(crate::Fail::Server { error, .. }) if error["code"] == "NotFound" => {
                    Ok(Vec::new())
                }
                Err(fail) => {
                    self.report(fail);
                    Err("no se pudo leer jig.toml".into())
                }
            }
        };
        let tip_private = if tip == 0 { Vec::new() } else { jig_toml(tip)? };
        let mut walk = Walk {
            rules: &rules,
            fetch,
            n: 0,
            private: tip_private.clone(),
            seen: HashMap::new(),
            stats: Stats::default(),
            fates: BTreeMap::new(),
            published: HashSet::new(),
            bytes: 0,
            ever: BTreeSet::new(),
            unclassified: BTreeSet::new(),
            excluded: BTreeSet::new(),
            omitted: BTreeSet::new(),
            after,
            latest: BTreeMap::new(),
            wanted: BTreeMap::new(),
        };
        let mut filtered = Filtered::new();
        let mut fields = Report::default();
        let mut omitted_at = 0u64;
        let mut lines = Vec::new();
        // What the receiver would refuse, found before anything is sent.
        let mut refused: Vec<String> = Vec::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        // The destination holds another tree than these rules make of its last `@N`.
        let mut differs = false;
        for record in &records {
            let n = record.id.0;
            walk.n = n;
            if record.changes.iter().any(|c| c.path.as_str() == "jig.toml") {
                walk.private = tip_private.clone();
                walk.private.extend(jig_toml(n)?);
            }
            let step = filtered
                .step(&record.changes, &mut walk)
                .map_err(|e| format!("@{n}: {}", e.message))?;
            let files_omitted = !step.omitted.is_empty();
            omitted_at += u64::from(files_omitted);
            // `--check-tip` looks at files only.
            if n > after && (!push.check_tip || self.cli.dry_run) {
                let show = self.asked("show", json!({"project": project, "tx": n}))?;
                let ficha = ficha(&show, &project_id, &texts)?;
                fields.add(&ficha, files_omitted);
                let said = serde_json::from_str::<Value>(&ficha.line("", None, files_omitted))
                    .map_err(|e| e.to_string())?;
                if let Some(why) = push_limits::problem(&said, now) {
                    refused.push(format!("@{n}: {why}"));
                }
                if destination.is_some() {
                    let mut record = step.record;
                    if differs && record.is_none() {
                        let whole =
                            manifest_record(filtered.tree(), None).map_err(|e| e.message)?;
                        record = Some(whole.bytes);
                    }
                    differs = false;
                    lines.push(ficha.line(
                        &step.manifest.to_hex(),
                        record.as_deref(),
                        files_omitted,
                    ));
                }
                if n % 500 == 0 {
                    err(&format!("Revisando: @{n} de @{tip}\n"));
                }
            }
            let there = destination.as_ref().and_then(|d| d.manifest.as_deref());
            if n == after && there.is_some_and(|m| m != step.manifest.to_hex()) {
                // What differs enters with the next change, its list written whole.
                differs = true;
                let tree = filtered.tree().clone();
                filtered.rebase(tree, step.manifest, FULL_EVERY - 1);
                for (to, (hash, n, from)) in &walk.latest {
                    walk.wanted.insert((to.clone(), *n), (*hash, from.clone()));
                }
            }
        }

        if !refused.is_empty() {
            refused.truncate(20);
            return Err(format!(
                "el destino rechazaría estos cambios, no se sube nada: {}",
                refused.join("; ")
            )
            .into());
        }

        // The tip: what of its paths would not go out as it is.
        let origin_tip = match records.last() {
            Some(last) => self.tip_paths(project, last.id.0)?,
            None => BTreeSet::new(),
        };
        let tip_fates: Vec<(&String, String)> = (walk.fates.iter())
            .filter(|(path, _)| origin_tip.contains(*path))
            .filter_map(|(path, fate)| {
                let what = match fate {
                    Fate::AsIs | Fate::Excluded => return None,
                    Fate::Replaced => "reemplazo".to_string(),
                    Fate::Omitted(class) => format!("omisión ({class})"),
                    Fate::Unclassified => "sin clasificar".to_string(),
                };
                Some((path, what))
            })
            .collect();
        let blocked = tip_fates
            .iter()
            .any(|(_, what)| what.starts_with("omisión"));
        let published_tip = &filtered.tree().entries;
        let only_history: Vec<&str> = (walk.ever.iter())
            .filter(|p| RelPath::new(p).is_ok_and(|p| !published_tip.contains_key(&p)))
            .map(String::as_str)
            .collect();

        let mut omitted_classes: BTreeMap<String, u64> = BTreeMap::new();
        for (class, _) in &walk.omitted {
            *omitted_classes.entry(class.clone()).or_default() += 1;
        }
        if let Some(to) = destination {
            if blocked && !push.allow_tip_omissions {
                return Err("la punta tiene omisiones (tip_blocked): mira --check-tip".into());
            }
            return self.send_push(&to, &walk, &lines, &project_id);
        }

        let report = match push.report {
            Some(path) => std::path::PathBuf::from(path),
            None => {
                let dir = home.join("push");
                std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                dir.join(format!("{project}-informe.txt"))
            }
        };
        let omitted_lines: Vec<String> = (walk.omitted.iter())
            .map(|(class, path)| format!("{class}\t{path}"))
            .collect();
        let tip_lines: Vec<String> = (tip_fates.iter())
            .map(|(path, what)| format!("{what}\t{path}"))
            .collect();
        let detail = [
            format!("Ensayo {id} de {project}, @1..@{tip}. Solo para esta máquina.\n"),
            listed("Punta", tip_lines.iter().map(String::as_str)),
            listed(
                "Versiones omitidas",
                omitted_lines.iter().map(String::as_str),
            ),
            listed(
                "Palabras largas al azar en archivos (salen: revisar)",
                walk.stats.entropy_paths.iter().map(String::as_str),
            ),
            listed(
                "Publicadas que solo existen en la historia",
                only_history.iter().copied(),
            ),
            listed(
                "Sin clasificar",
                walk.unclassified.iter().map(String::as_str),
            ),
            listed("Excluidas", walk.excluded.iter().map(String::as_str)),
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
            "published_paths": published_tip.len(), "bytes": walk.bytes,
            "excluded_paths": walk.excluded.len(), "unclassified_paths": walk.unclassified.len(),
            "omitted_versions": omitted_classes, "changes_with_omitted_files": omitted_at,
            "replacements": walk.stats.replaced, "exceptions_used": walk.stats.excepted,
            "omitted_fields": fields.fields, "omitted_field_classes": fields.classes,
            "entropy_paths": walk.stats.entropy_paths.len(), "history_only_paths": only_history.len(),
            "tip_findings": tip_fates.len(), "tip_blocked": blocked,
            "report": report,
        });
        let ok = !blocked || push.allow_tip_omissions;
        if self.cli.json {
            out(&format!("{}\n", json!({"ok": ok, "result": result})));
        } else {
            let mut text = format!(
                "Ensayo de {project} hasta @{tip}: no se ha enviado nada.\nSaldrían {} rutas en la punta ({:.1} MB de contenidos distintos en toda la historia).\nExcluidas: {} · sin clasificar: {} · solo en la historia: {} · con palabras al azar: {}\n",
                published_tip.len(),
                walk.bytes as f64 / 1e6,
                walk.excluded.len(),
                walk.unclassified.len(),
                only_history.len(),
                walk.stats.entropy_paths.len(),
            );
            let _ = write!(
                text,
                "Versiones omitidas, por clase:\n{}Reemplazos:\n{}Excepciones usadas:\n{}",
                counted(&omitted_classes),
                counted(&walk.stats.replaced),
                counted(&walk.stats.excepted),
            );
            if self.cli.dry_run {
                let _ = write!(
                    text,
                    "Textos no publicados, por campo:\n{}y por clase:\n{}",
                    counted(&fields.fields),
                    counted(&fields.classes),
                );
            }
            let _ = writeln!(text, "Punta: {} rutas que revisar.", tip_fates.len());
            if push.check_tip {
                for (path, what) in &tip_fates {
                    let _ = writeln!(text, "  {what}: {}", term::line(path));
                }
            }
            if blocked && !push.allow_tip_omissions {
                text.push_str("La punta tiene omisiones: así no se puede subir (tip_blocked). Arregla con una excepción, un reemplazo o un land, o usa --allow-tip-omissions.\n");
            }
            let _ = writeln!(text, "Informe: {}\nId del ensayo: {id}", report.display());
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
                    .map_err(|e| format!("árbol ilegible: {e}"))?,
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
            },
            folder: None,
        };
        let ping = app.asked("ping", json!({}))?;
        let able = (ping["capabilities"].as_array())
            .is_some_and(|c| c.iter().any(|c| c == "history_push"));
        if !able {
            return Err(format!("{url} no admite subidas de este tipo: actualízalo"));
        }
        let lot_max = ping["history_pack_max_bytes"].as_u64().unwrap_or(0) as usize;
        let state = match new {
            true => Value::Null,
            false => app.asked("push_state", json!({"project": name, "new": false}))?,
        };
        Ok(Destination {
            app,
            name,
            new,
            pushed_up_to: state["pushed_up_to"].as_u64().unwrap_or(0),
            manifest: state["manifest"].as_str().map(str::to_string),
            rules: state["rules"].as_str().map(str::to_string),
            lot_max: lot_max.min(3 * 1024 * 1024),
        })
    }

    /// Uploads what the destination lacks of the contents and applies the fichas.
    fn send_push<F: Fn(u64, &str) -> Result<Vec<u8>, String>>(
        &self,
        to: &Destination<'_>,
        walk: &Walk<'_, F>,
        lines: &[String],
        project_id: &str,
    ) -> Result<u8, String> {
        let there = &to.app;
        let name = to.name;
        let max = if to.lot_max == 0 {
            3 * 1024 * 1024
        } else {
            to.lot_max
        };
        let hashes: BTreeSet<String> = walk.wanted.values().map(|(h, _)| h.to_hex()).collect();
        let hashes: Vec<String> = hashes.into_iter().collect();
        let mut missing = HashSet::new();
        for asked in hashes.chunks(ASKED) {
            let args = json!({"project": name, "new": to.new, "hashes": asked});
            let reply = there.asked("history_missing", args)?;
            missing.extend(
                (reply["missing"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .filter_map(|h| Hash::from_hex(h).ok()),
            );
        }
        let failed = |fail: crate::Fail| {
            there.report(fail);
            "la subida se interrumpió; repite la orden y seguirá donde iba".to_string()
        };
        let progress = Progress {
            json: self.cli.json,
            of: missing.len(),
            sent_bytes: AtomicU64::new(0),
            said: Mutex::new((0, None)),
        };
        // Lots go only to a project that exists; the versions of a path together, oldest first.
        let lots = !to.new && to.lot_max > 0;
        let mut lot: Vec<Item> = Vec::new();
        let mut size = 0;
        let mut previous: Option<(&str, usize)> = None;
        let mut sent = HashSet::new();
        for ((path, n), (hash, from)) in &walk.wanted {
            if !missing.contains(hash) || !sent.insert(*hash) {
                continue;
            }
            let source = (walk.fetch)(*n, from)?;
            let mut stats = Stats::default();
            let bytes = match walk.rules.content.apply(path, &source, &mut stats) {
                Outcome::Publish(bytes) => bytes.into_owned(),
                Outcome::Omit(_) => return Err("un contenido cambió mientras se subía".into()),
            };
            if !lots || bytes.len() > OBJECT_MAX {
                there
                    .put_parts(name, to.new, &hash.to_hex(), &bytes, max)
                    .map_err(failed)?;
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
                there.send_lot(name, &lot, max, &progress).map_err(failed)?;
                lot.clear();
                size = 0;
                previous = None;
            }
        }
        if !lot.is_empty() {
            there.send_lot(name, &lot, max, &progress).map_err(failed)?;
        }

        let mut after = to.pushed_up_to;
        let mut new = to.new;
        let mut last = Value::Null;
        // Said by the batch that links the project, not by the ones after it.
        let mut disabled = false;
        for batch in batches(&lines, after) {
            let file = batch.iter().map(|l| format!("{l}\n")).collect::<String>();
            let hash = Hash::of(file.as_bytes()).to_hex();
            there
                .put_parts(name, new, &hash, file.as_bytes(), max)
                .map_err(failed)?;
            let args = json!({"project": name, "new": new, "hash": hash,
                "linked_origin": project_id, "expect_pushed_up_to": after,
                "replace_initial": !new && after == 0, "rules": walk.rules.fingerprint,
                "agent": self.agent_id(), "model": self.declared_model(),
                "human": self.declared_human(), "responsible": self.declared_responsible(),
                "responsible_kind": self.declared_responsible_kind()});
            last = there.asked("push_apply", args)?;
            disabled |= last["server_exec_disabled"] == true;
            after += batch.len() as u64;
            new = false;
        }
        if self.cli.json {
            if disabled {
                last["server_exec_disabled"] = json!(true);
            }
            out(&format!("{}\n", json!({"ok": true, "result": last})));
        } else {
            out(&format!(
                "Subido a {}: llega a @{after}.\n",
                term::line(name)
            ));
            if disabled {
                out("este proyecto solo recibe: aquí no se ejecuta nada\n");
            }
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
