//! The walk of `jig push` over the origin's history, filtering each content once, and what this
//! machine keeps of it (`push/<project>/<destination>` in the jig home) so that new work costs what
//! is new: the state of the filter up to `@T`, the lines and filtered contents not yet sent. It is
//! used again only for the same rules, the same client and the same history, and, to send, only
//! when the destination holds what the walk computed; anything else walks everything again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use jig_core::Glob;
use jig_store::{FULL_EVERY, manifest_record};
use jig_types::{Change, Entry, EntryKind, Hash, JigError, RelPath};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::push_content::{ContentRules, Outcome, Stats};
use crate::push_fichas::{Report, TextFilter, ficha};
use crate::push_limits;
use crate::push_manifests::{Filter, Filtered, Version};
use crate::push_paths::{Decision, PathRules};

/// Raised with every change to what the filters answer: what was kept under another is not used.
const FILTER_VERSION: u32 = 2;

/// How every reason why a symlink stays here begins.
const LINK: &str = "enlace simbólico";

pub(crate) struct Rules {
    pub(crate) paths: Option<PathRules>,
    pub(crate) content: ContentRules,
    /// The words file, `.paths`, `.private`, `.allow` and `.replace`, hashed.
    pub(crate) fingerprint: String,
}

/// What the walk asks the project being pushed.
pub(crate) trait Origin {
    /// The content of a path as `@n` holds it.
    fn content(&self, n: u64, path: &str) -> Result<Vec<u8>, String>;
    /// `[export] private` of the `jig.toml` of `@n`.
    fn private(&self, n: u64) -> Result<Vec<Glob>, String>;
    fn show(&self, n: u64) -> Result<Value, String>;
}

/// One change of the origin; the first is `@1`.
pub(crate) struct Record<'a> {
    /// The hash of the whole record: another history has another one.
    pub(crate) stamp: Hash,
    pub(crate) changes: &'a [Change],
}

/// What happened to the last version of one path of the origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Fate {
    AsIs,
    Replaced,
    Omitted(String),
    Unclassified,
    Excluded,
}

/// What one content became: its published hash and size, or the class that keeps it here.
type Became = Result<(Hash, u64), String>;

/// Maps whose keys are not text, as lists of pairs.
mod pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<'a, M, K, V, S>(map: &'a M, to: S) -> Result<S::Ok, S::Error>
    where
        &'a M: IntoIterator<Item = (&'a K, &'a V)>,
        K: Serialize + 'a,
        V: Serialize + 'a,
        S: Serializer,
    {
        to.collect_seq(map)
    }

    pub(super) fn deserialize<'de, M, K, V, D>(from: D) -> Result<M, D::Error>
    where
        M: FromIterator<(K, V)>,
        K: Deserialize<'de>,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        Vec::<(K, V)>::deserialize(from).map(|all| all.into_iter().collect())
    }
}

/// The walk as far as `@tip`.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct State {
    key: String,
    pub(crate) tip: u64,
    /// The stamps of `@1..@tip`, chained.
    chain: String,
    /// Lines and contents are kept for the `@N` after this one.
    floor: u64,
    /// The last `@N` that changed `jig.toml`; 0 when none did.
    private_at: u64,
    /// What each content became at each destination.
    #[serde(with = "pairs")]
    seen: HashMap<(Hash, String), Became>,
    pub(crate) stats: Stats,
    pub(crate) fates: BTreeMap<String, Fate>,
    pub(crate) bytes: u64,
    pub(crate) ever: BTreeSet<String>,
    pub(crate) unclassified: BTreeSet<String>,
    pub(crate) excluded: BTreeSet<String>,
    pub(crate) omitted: BTreeSet<(String, String)>,
    /// The `.env` and key files that stay because `[scan]` keeps their name.
    #[serde(default)]
    pub(crate) held: BTreeSet<String>,
    /// Each symlink that did not leave: its `@N`, path and why.
    pub(crate) skipped_links: BTreeSet<(u64, String, String)>,
    /// The last version published at each path: its content, and where to read it here.
    latest: BTreeMap<String, (Hash, u64, String)>,
    /// The versions that may have to be sent, by path and `@N`.
    #[serde(with = "pairs")]
    pub(crate) wanted: BTreeMap<(String, u64), (Hash, String)>,
    pub(crate) filtered: Filtered,
    pub(crate) fields: Report,
    pub(crate) omitted_at: u64,
    /// The published tree of each `@N`.
    manifests: Vec<Hash>,
    /// Where each filtered content is in the pack: offset and length.
    #[serde(with = "pairs")]
    blobs: HashMap<Hash, (u64, u64)>,
    /// The hash of the file of lines.
    lines: String,
}

/// The directory of one destination: the state, the lines and the pack of filtered contents. One
/// push of it at a time.
pub(crate) struct Cache {
    dir: PathBuf,
    pack: File,
    _lock: File,
}

fn private_file() -> OpenOptions {
    let mut open = OpenOptions::new();
    open.read(true).write(true).create(true).mode(0o600);
    open
}

impl Cache {
    pub(crate) fn open(dir: &Path) -> Result<Cache, String> {
        let fail = |e: std::io::Error| format!("{}: {e}", dir.display());
        let mut made = std::fs::DirBuilder::new();
        made.recursive(true).mode(0o700);
        made.create(dir).map_err(fail)?;
        let lock = private_file().open(dir.join("lock")).map_err(fail)?;
        lock.lock().map_err(fail)?;
        let pack = private_file().open(dir.join("blobs")).map_err(fail)?;
        Ok(Cache {
            dir: dir.to_path_buf(),
            pack,
            _lock: lock,
        })
    }

    /// What was saved, if all of it is there and whole.
    fn load(&self) -> Option<(State, Vec<String>)> {
        let saved = std::fs::read(self.dir.join("state")).ok()?;
        let at = saved.iter().position(|b| *b == b'\n')?;
        let (sum, body) = (&saved[..at], &saved[at + 1..]);
        if sum != Hash::of(body).to_hex().as_bytes() {
            return None;
        }
        let state: State = serde_json::from_slice(body).ok()?;
        let lines = std::fs::read_to_string(self.dir.join("lines")).ok()?;
        let pack = self.pack.metadata().ok()?.len();
        let whole = Hash::of(lines.as_bytes()).to_hex() == state.lines
            && state.blobs.values().all(|(at, len)| at + len <= pack)
            && state.manifests.len() as u64 == state.tip;
        let lines: Vec<String> = lines.lines().map(str::to_string).collect();
        (whole && lines.len() as u64 == state.tip - state.floor).then_some((state, lines))
    }

    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        let (to, new) = (self.dir.join(name), self.dir.join(format!("{name}.new")));
        (private_file().truncate(true).open(&new))
            .and_then(|mut file| file.write_all(bytes))
            .and_then(|()| std::fs::rename(&new, &to))
            .map_err(|e| format!("{}: {e}", to.display()))
    }

    fn save(&self, state: &mut State, lines: &[String]) -> Result<(), String> {
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        state.lines = Hash::of(text.as_bytes()).to_hex();
        self.write("lines", text.as_bytes())?;
        let body = serde_json::to_vec(state).map_err(|e| e.to_string())?;
        let mut saved = format!("{}\n", Hash::of(&body).to_hex()).into_bytes();
        saved.extend(body);
        self.write("state", &saved)
    }

    fn forget(&self) -> Result<(), String> {
        let _ = std::fs::remove_file(self.dir.join("state"));
        self.pack.set_len(0).map_err(|e| e.to_string())
    }

    fn keep(&self, state: &mut State, hash: Hash, bytes: &[u8]) -> Result<(), String> {
        if state.blobs.contains_key(&hash) {
            return Ok(());
        }
        let at = state
            .blobs
            .values()
            .map(|(at, len)| at + len)
            .max()
            .unwrap_or(0);
        (self.pack.write_all_at(bytes, at))
            .map_err(|e| format!("{}: {e}", self.dir.join("blobs").display()))?;
        state.blobs.insert(hash, (at, bytes.len() as u64));
        Ok(())
    }

    /// The filtered content `hash` as the walk left it.
    pub(crate) fn blob(&self, state: &State, hash: &Hash) -> Option<Vec<u8>> {
        let (at, len) = *state.blobs.get(hash)?;
        let mut bytes = vec![0; usize::try_from(len).ok()?];
        self.pack.read_exact_at(&mut bytes, at).ok()?;
        (Hash::of(&bytes) == *hash).then_some(bytes)
    }

    /// Everything up to the tip is at the destination: only the state of the walk stays.
    pub(crate) fn sent(&self, state: &mut State) -> Result<(), String> {
        state.floor = state.tip;
        state.wanted.clear();
        state.blobs.clear();
        self.pack.set_len(0).map_err(|e| e.to_string())?;
        self.save(state, &[])
    }
}

/// What one walk is for.
pub(crate) struct Ask<'a> {
    pub(crate) rules: &'a Rules,
    /// The project here, by name and identifier.
    pub(crate) project: &'a str,
    pub(crate) project_id: &'a str,
    /// Whether what comes out is to be sent now, after `after`, to a destination that holds
    /// `there` as its tree and was last pushed under `rules_there`.
    pub(crate) sending: bool,
    pub(crate) after: u64,
    pub(crate) there: Option<&'a str>,
    pub(crate) rules_there: Option<&'a str>,
    /// Whether the fichas are made: `--check-tip` alone looks at files only.
    pub(crate) fichas: bool,
    /// Whether the destination takes symlinks; a rehearsal asks nobody and supposes it does.
    pub(crate) links: bool,
}

pub(crate) struct Walked {
    pub(crate) state: State,
    /// The lines of the `@N` after `after`.
    pub(crate) lines: Vec<String>,
}

/// The filter of one walk, over the state it goes on from.
struct Walk<'a> {
    rules: &'a Rules,
    origin: &'a dyn Origin,
    cache: &'a Cache,
    state: State,
    private: Vec<Glob>,
    published: HashSet<Hash>,
    n: u64,
    /// The filtered contents of the `@N` after this one are kept in the pack.
    keep_after: Option<u64>,
    links: bool,
}

impl Filter for Walk<'_> {
    fn version(&mut self, from: &RelPath, source: &Entry) -> Result<Version, JigError> {
        let path = from.as_str();
        let decision = match &self.rules.paths {
            Some(rules) => rules.decide(path),
            None => Decision::Publish(path.to_string()),
        };
        // What jig holds back by name or by `[export] private` stays, whatever the list says.
        let named = crate::git_history::is_secret(path) && !self.rules.content.takes(path);
        let private = self.private.iter().any(|g| g.matches(path));
        let held = named || private;
        if named && !private && matches!(decision, Decision::Publish(_)) {
            self.state.held.insert(path.to_string());
        }
        let state = &mut self.state;
        let to = match decision {
            Decision::Publish(to) if !held => to,
            Decision::Unclassified => {
                state.unclassified.insert(path.to_string());
                state.fates.insert(path.to_string(), Fate::Unclassified);
                return Ok(Version::Unlisted);
            }
            _ => {
                state.excluded.insert(path.to_string());
                state.fates.insert(path.to_string(), Fate::Excluded);
                return Ok(Version::Unlisted);
            }
        };
        let to_path = RelPath::new(&to)?;
        if source.kind == EntryKind::Dir {
            let entry = *source;
            return Ok(Version::Published { to: to_path, entry });
        }
        // A link and a file of the same content do not answer for each other.
        let is_link = source.kind == EntryKind::Symlink;
        let key = match is_link {
            true => (source.hash, format!("\0{to}")),
            false => (source.hash, to.clone()),
        };
        let became = match state.seen.get(&key) {
            Some(became) => became.clone(),
            None => {
                let became = if is_link && !self.links {
                    Err(format!("{LINK}: el destino no los admite todavía"))
                } else {
                    let bytes = (self.origin.content(self.n, path)).map_err(JigError::internal)?;
                    let outcome = if is_link && !jig_scan::link_stays_inside(&to_path, &bytes) {
                        Outcome::Omit(format!("{LINK} que sale del proyecto"))
                    } else {
                        match self.rules.content.apply(&to, &bytes, &mut state.stats) {
                            // A rewritten target would point somewhere else.
                            Outcome::Publish(new) if is_link && *new != *bytes => {
                                Outcome::Omit(format!("{LINK} con un destino que no puede salir"))
                            }
                            Outcome::Omit(class) if is_link => Outcome::Omit(format!(
                                "{LINK} con un destino que no puede salir ({class})"
                            )),
                            outcome => outcome,
                        }
                    };
                    match outcome {
                        Outcome::Publish(new) => {
                            let hash = match &new {
                                std::borrow::Cow::Borrowed(_) => source.hash,
                                std::borrow::Cow::Owned(new) => Hash::of(new),
                            };
                            if self.published.insert(hash) {
                                state.bytes += new.len() as u64;
                            }
                            if self.keep_after.is_some_and(|after| self.n > after) {
                                (self.cache.keep(state, hash, &new)).map_err(JigError::internal)?;
                            }
                            Ok((hash, new.len() as u64))
                        }
                        Outcome::Omit(class) => Err(class),
                    }
                };
                state.seen.insert(key, became.clone());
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
                state.fates.insert(path.to_string(), fate);
                state
                    .latest
                    .insert(to.clone(), (hash, self.n, path.to_string()));
                if self.n > state.floor {
                    state
                        .wanted
                        .insert((to.clone(), self.n), (hash, path.to_string()));
                }
                state.ever.insert(to);
                let entry = Entry {
                    hash,
                    size,
                    ..*source
                };
                Ok(Version::Published { to: to_path, entry })
            }
            Err(class) => {
                if is_link {
                    state
                        .skipped_links
                        .insert((self.n, path.to_string(), class.clone()));
                }
                state
                    .fates
                    .insert(path.to_string(), Fate::Omitted(class.clone()));
                state.omitted.insert((class, path.to_string()));
                Ok(Version::Omitted { to: to_path })
            }
        }
    }
}

/// Whether an omission is one of a symlink: it is named and does not stop a push.
pub(crate) fn is_link(class: &str) -> bool {
    class.starts_with(LINK)
}

fn chained(chain: &str, stamp: Hash) -> String {
    let mut bytes = chain.as_bytes().to_vec();
    bytes.extend_from_slice(&stamp.0);
    Hash::of(&bytes).to_hex()
}

/// Whether what was kept answers `ask`.
fn answers(state: &State, key: &str, records: &[Record<'_>], ask: &Ask<'_>) -> bool {
    let same = state.key == key
        && state.tip <= records.len() as u64
        && records[..state.tip as usize]
            .iter()
            .fold(String::new(), |chain, r| chained(&chain, r.stamp))
            == state.chain;
    if !same || !ask.sending {
        return same;
    }
    // The destination holds, at its last `@N`, the tree this walk made of it.
    state.floor <= ask.after
        && ask.after <= state.tip
        && (ask.after == 0 || {
            let ours = state.manifests[ask.after as usize - 1].to_hex();
            ask.there.is_none_or(|there| there == ours)
        })
}

/// Walks what of `records` the cache does not already answer, and keeps the result in it.
pub(crate) fn walk(
    origin: &dyn Origin,
    records: &[Record<'_>],
    ask: &Ask<'_>,
    cache: &Cache,
    progress: &dyn Fn(u64),
) -> Result<Walked, String> {
    let rules = ask.rules;
    let tip = records.len() as u64;
    // `[export] private` of the tip holds for the whole history, and that of each `@N` too.
    let tip_private = if tip == 0 {
        Vec::new()
    } else {
        origin.private(tip)?
    };
    let key = Hash::of(
        format!(
            "{FILTER_VERSION}\n{}\n{}\n{:?}\n{:?}\n{}\n{}\n{}\n{tip_private:?}",
            ask.links,
            env!("CARGO_PKG_VERSION"),
            crate::newcomer::built_from(),
            (
                rules.content.keys_pass,
                rules.content.lets_env,
                rules.content.lets_keys,
                rules.content.admitted_names.len(),
            ),
            rules.fingerprint,
            ask.project,
            ask.project_id,
        )
        .as_bytes(),
    )
    .to_hex();
    let kept = (cache.load()).filter(|(state, _)| answers(state, &key, records, ask));
    let resumed = kept.is_some();
    let (state, mut lines) = match kept {
        Some(kept) => kept,
        None => {
            cache.forget()?;
            let state = State {
                key,
                floor: ask.after,
                filtered: Filtered::new(),
                ..State::default()
            };
            (state, Vec::new())
        }
    };
    let mut private = tip_private.clone();
    if state.private_at > 0 {
        private.extend(origin.private(state.private_at)?);
    }
    // Under new rules the destination may lack what it was sent before: all of it is kept.
    let everything = !resumed && ask.rules_there.is_some_and(|r| r != rules.fingerprint);
    let keep_after = ask.fichas.then_some(match everything {
        true => 0,
        false => state.floor,
    });
    let published = (state.seen.values().flatten().map(|(hash, _)| *hash)).collect();
    let mut walk = Walk {
        rules,
        origin,
        cache,
        state,
        private,
        published,
        n: 0,
        keep_after,
        links: ask.links,
    };
    let private_class = |text: &str| rules.content.private_class(text);
    let texts = TextFilter::new(&private_class);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    // What the receiver would refuse, found before anything is sent.
    let mut refused: Vec<String> = Vec::new();
    // The destination holds another tree than these rules make of its last `@N`.
    let mut differs = false;
    let done = walk.state.tip as usize;
    let mut filtered = std::mem::take(&mut walk.state.filtered);
    for (n, record) in (1..).zip(records).skip(done) {
        walk.n = n;
        if record.changes.iter().any(|c| c.path.as_str() == "jig.toml") {
            walk.state.private_at = n;
            walk.private = tip_private.clone();
            walk.private.extend(origin.private(n)?);
        }
        let step = filtered
            .step(record.changes, &mut walk)
            .map_err(|e| format!("@{n}: {}", e.message))?;
        let files_omitted = !step.omitted.is_empty();
        walk.state.omitted_at += u64::from(files_omitted);
        if ask.fichas {
            let ficha = ficha(&origin.show(n)?, ask.project_id, &texts)?;
            walk.state.fields.add(&ficha, files_omitted);
            if n > ask.after {
                let said = serde_json::from_str::<Value>(&ficha.line("", None, files_omitted))
                    .map_err(|e| e.to_string())?;
                if let Some(why) = push_limits::problem(&said, now) {
                    refused.push(format!("@{n}: {why}"));
                }
            }
            if n > walk.state.floor {
                let mut tree = step.record;
                if differs && tree.is_none() {
                    let whole = manifest_record(filtered.tree(), None).map_err(|e| e.message)?;
                    tree = Some(whole.bytes);
                }
                differs = false;
                lines.push(ficha.line(&step.manifest.to_hex(), tree.as_deref(), files_omitted));
            }
            progress(n);
        }
        walk.state.manifests.push(step.manifest);
        walk.state.chain = chained(&walk.state.chain, record.stamp);
        walk.state.tip = n;
        if ask.sending && n == ask.after && ask.there.is_some_and(|m| m != step.manifest.to_hex()) {
            // What differs enters with the next change, its list written whole.
            differs = true;
            let tree = filtered.tree().clone();
            filtered.rebase(tree, step.manifest, FULL_EVERY - 1);
            let state = &mut walk.state;
            for (to, (hash, n, from)) in &state.latest {
                state.wanted.insert((to.clone(), *n), (*hash, from.clone()));
            }
        }
    }
    if !refused.is_empty() {
        refused.truncate(20);
        return Err(format!(
            "el destino rechazaría estos cambios, no se sube nada: {}",
            refused.join("; ")
        ));
    }
    let mut state = walk.state;
    state.filtered = filtered;
    if ask.fichas {
        cache.save(&mut state, &lines)?;
    }
    // What was kept starts at `floor`; what goes starts after `after`.
    if resumed && ask.sending {
        let there = (ask.after - state.floor) as usize;
        lines.drain(..there.min(lines.len()));
        state.wanted.retain(|(_, n), _| *n > ask.after);
    }
    Ok(Walked { state, lines })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use jig_types::ChangeOp;
    use serde_json::json;

    use super::*;

    /// Contents by their text; counts what is read.
    struct Fake {
        contents: HashMap<(u64, String), Vec<u8>>,
        changes: Vec<Vec<Change>>,
        read: RefCell<Vec<(u64, String)>>,
    }

    impl Fake {
        /// `history[n - 1]`: the files `@n` writes.
        fn new(history: &[&[(&str, &str)]]) -> Fake {
            let mut contents = HashMap::new();
            let mut changes = Vec::new();
            for (n, files) in (1..).zip(history) {
                let mut of = Vec::new();
                for (path, text) in *files {
                    // `->target` is a symlink.
                    let (kind, text) = match text.strip_prefix("->") {
                        Some(target) => (EntryKind::Symlink, target),
                        None => (EntryKind::File { executable: false }, *text),
                    };
                    contents.insert((n, (*path).to_string()), text.as_bytes().to_vec());
                    let entry = Entry {
                        kind,
                        hash: Hash::of(text.as_bytes()),
                        size: text.len() as u64,
                        mode: None,
                    };
                    of.push(Change {
                        path: RelPath::new(path).unwrap(),
                        op: ChangeOp::Add(entry),
                    });
                }
                changes.push(of);
            }
            Fake {
                contents,
                changes,
                read: RefCell::default(),
            }
        }

        fn records(&self) -> Vec<Record<'_>> {
            (self.changes.iter())
                .map(|changes| Record {
                    stamp: Hash::of(format!("{changes:?}").as_bytes()),
                    changes,
                })
                .collect()
        }

        fn reads(&self) -> usize {
            self.read.take().len()
        }
    }

    impl Origin for Fake {
        fn content(&self, n: u64, path: &str) -> Result<Vec<u8>, String> {
            self.read.borrow_mut().push((n, path.to_string()));
            Ok(self.contents[&(n, path.to_string())].clone())
        }

        fn private(&self, _: u64) -> Result<Vec<Glob>, String> {
            Ok(Vec::new())
        }

        fn show(&self, n: u64) -> Result<Value, String> {
            Ok(json!({"tx": n, "parent": n - 1, "time_unix_ms": 5, "motive": "cambio"}))
        }
    }

    fn rules(replace: &str) -> Rules {
        Rules {
            paths: None,
            content: ContentRules::parse("", "", replace).unwrap(),
            fingerprint: Hash::of(replace.as_bytes()).to_hex(),
        }
    }

    fn ask<'a>(rules: &'a Rules, sending: bool, after: u64, there: Option<&'a str>) -> Ask<'a> {
        Ask {
            rules,
            project: "p",
            project_id: "id",
            sending,
            after,
            there,
            rules_there: None,
            fichas: true,
            links: true,
        }
    }

    fn go(fake: &Fake, records: usize, ask: &Ask<'_>, cache: &Cache) -> Walked {
        walk(fake, &fake.records()[..records], ask, cache, &|_| {}).unwrap()
    }

    const HISTORY: [&[(&str, &str)]; 4] = [
        &[("a", "uno\n"), ("b", "secreto aqui\n")],
        // The same content again at the same path.
        &[("a", "dos\n")],
        &[("a", "uno\n"), ("c", "tres\n")],
        &[("d", "cuatro\n")],
    ];
    const REPLACE: &str = "palabra\tsecreto\tdato\n";

    fn sent(walked: &Walked, cache: &Cache) -> Vec<Vec<u8>> {
        (walked.state.wanted.values())
            .map(|(hash, _)| cache.blob(&walked.state, hash).expect("kept"))
            .collect()
    }

    #[test]
    fn a_link_inside_travels_and_one_that_leaves_is_named_and_left() {
        let fake = Fake::new(&[
            &[("a", "uno\n"), ("in", "->a"), ("sub/in", "->../a")],
            &[
                ("sub/out", "->../../x"),
                ("abs", "->/etc/hosts"),
                ("file", "a"),
            ],
        ]);
        let (rules, dir) = (rules(REPLACE), tempfile::tempdir().unwrap());
        let cache = Cache::open(dir.path()).unwrap();
        let walked = go(&fake, 2, &ask(&rules, true, 0, None), &cache);
        assert_eq!(walked.lines.len(), 2);
        let tree = &walked.state.filtered.tree().entries;
        let kinds: Vec<(&str, bool)> = (tree.iter())
            .map(|(p, e)| (p.as_str(), e.kind == EntryKind::Symlink))
            .collect();
        assert_eq!(
            kinds,
            [
                ("a", false),
                ("file", false),
                ("in", true),
                ("sub/in", true)
            ]
        );
        let left: Vec<(u64, &str)> = (walked.state.skipped_links.iter())
            .map(|(n, path, _)| (*n, path.as_str()))
            .collect();
        assert_eq!(left, [(2, "abs"), (2, "sub/out")]);
    }

    #[test]
    fn a_destination_that_takes_no_links_gets_the_rest() {
        let fake = Fake::new(&[&[("a", "uno\n"), ("in", "->a")]]);
        let (rules, dir) = (rules(REPLACE), tempfile::tempdir().unwrap());
        let cache = Cache::open(dir.path()).unwrap();
        let mut asked = ask(&rules, true, 0, None);
        asked.links = false;
        let walked = go(&fake, 1, &asked, &cache);
        assert_eq!(walked.state.filtered.tree().entries.len(), 1);
        assert_eq!(walked.state.skipped_links.len(), 1);
    }

    #[test]
    fn each_content_is_read_once_and_sending_reads_nothing_more() {
        let (fake, rules, dir) = (
            Fake::new(&HISTORY),
            rules(REPLACE),
            tempfile::tempdir().unwrap(),
        );
        let cache = Cache::open(dir.path()).unwrap();
        let walked = go(&fake, 4, &ask(&rules, true, 0, None), &cache);
        assert_eq!(fake.reads(), 5);
        assert_eq!(walked.lines.len(), 4);
        let all = sent(&walked, &cache);
        assert!(all.contains(&b"dato aqui\n".to_vec()));
        assert_eq!(fake.reads(), 0);
    }

    #[test]
    fn confirming_a_dry_run_reads_nothing() {
        let (fake, rules, dir) = (
            Fake::new(&HISTORY),
            rules(REPLACE),
            tempfile::tempdir().unwrap(),
        );
        let cache = Cache::open(dir.path()).unwrap();
        let dry = go(&fake, 4, &ask(&rules, false, 0, None), &cache);
        assert_eq!(fake.reads(), 5);
        let walked = go(&fake, 4, &ask(&rules, true, 0, None), &cache);
        assert_eq!(fake.reads(), 0);
        assert_eq!(walked.lines, dry.lines);
        assert_eq!(sent(&walked, &cache).len(), walked.state.wanted.len());
    }

    #[test]
    fn new_changes_read_only_themselves_and_give_what_a_full_walk_gives() {
        let (fake, rules) = (Fake::new(&HISTORY), rules(REPLACE));
        let (kept, fresh) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cache = Cache::open(kept.path()).unwrap();
        let mut first = go(&fake, 2, &ask(&rules, true, 0, None), &cache);
        let there = first.state.manifests[1].to_hex();
        cache.sent(&mut first.state).unwrap();
        fake.reads();
        let next = go(&fake, 4, &ask(&rules, true, 2, Some(&there)), &cache);
        // `uno` was read at `@1`: only `tres` and `cuatro` are new.
        assert_eq!(fake.reads(), 2);
        let whole = Cache::open(fresh.path()).unwrap();
        let full = go(&fake, 4, &ask(&rules, true, 2, Some(&there)), &whole);
        assert_eq!(next.lines, full.lines);
        assert_eq!(next.lines.len(), 2);
        assert_eq!(next.state.bytes, full.state.bytes);
        assert_eq!(next.state.stats, full.state.stats);
        assert_eq!(next.state.filtered.tree(), full.state.filtered.tree());
    }

    #[test]
    fn changed_rules_walk_everything_again() {
        let (fake, dir) = (Fake::new(&HISTORY), tempfile::tempdir().unwrap());
        let cache = Cache::open(dir.path()).unwrap();
        go(&fake, 4, &ask(&rules(REPLACE), false, 0, None), &cache);
        fake.reads();
        go(&fake, 4, &ask(&rules(""), false, 0, None), &cache);
        assert_eq!(fake.reads(), 5);
    }

    #[test]
    fn a_missing_or_damaged_cache_walks_everything_again() {
        let (fake, rules, dir) = (
            Fake::new(&HISTORY),
            rules(REPLACE),
            tempfile::tempdir().unwrap(),
        );
        let cache = Cache::open(dir.path()).unwrap();
        let dry = ask(&rules, false, 0, None);
        go(&fake, 4, &dry, &cache);
        fake.reads();
        for file in ["state", "lines"] {
            std::fs::write(dir.path().join(file), "roto").unwrap();
            go(&fake, 4, &dry, &cache);
            assert_eq!(fake.reads(), 5, "{file}");
        }
        std::fs::remove_file(dir.path().join("state")).unwrap();
        go(&fake, 4, &dry, &cache);
        assert_eq!(fake.reads(), 5);
    }

    #[test]
    fn a_destination_or_a_history_that_does_not_match_walks_everything_again() {
        let (fake, rules, dir) = (
            Fake::new(&HISTORY),
            rules(REPLACE),
            tempfile::tempdir().unwrap(),
        );
        let cache = Cache::open(dir.path()).unwrap();
        go(&fake, 4, &ask(&rules, false, 0, None), &cache);
        fake.reads();
        let other = Hash::of(b"otro").to_hex();
        go(&fake, 4, &ask(&rules, true, 2, Some(&other)), &cache);
        assert_eq!(fake.reads(), 5);
        // Another history of the same length.
        let mut history = HISTORY;
        history[0] = &[("a", "cero\n")];
        let changed = Fake::new(&history);
        go(&changed, 4, &ask(&rules, false, 0, None), &cache);
        assert_eq!(changed.reads(), 5);
    }
}
