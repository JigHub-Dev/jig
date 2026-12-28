//! What a client's replica asks of the server to copy a trunk (P16 §4): the tree of one `@N`, the
//! contents it lacks and the records that entered since. Everything comes in pages that fit a
//! response, and these bulk reads take turns so that they never slow a `land` down.

// lang:file

use jig_types::{msg, tr};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_store::{ByteLru, Store};
use jig_types::{ErrorCode, Evidence, Hash, JigError, Manifest, TxId, TxRecord};
use serde_json::{Value, json};

use crate::read::Hidden;
use crate::server::Server;
use crate::util::{Args, Result};

/// The most bytes of content one answer carries.
const PAGE: usize = 2 * 1024 * 1024;

/// A `trunk_blobs` that asks for more contents than this is a copy being made (a clone asks in
/// hundreds; a `sync` for what changed).
const SMALL_BLOBS: usize = 32;
/// A `trunk_records` that starts further than this behind the tip is one too.
const SMALL_RECORDS: u64 = 64;
/// How long a read waits for its turn before it is answered `Busy`.
const WAIT: Duration = Duration::from_secs(2);

/// The contents each tree lists, by project directory and manifest hash, so that the hundreds of
/// pages of a clone do not build the set again. Ceiling: [`CONTENTS_BYTES`] for all projects, the
/// least used leaving first (a bigger set is not kept). A set nobody asks for leaves with the rest of
/// the idle memory; it never goes stale, as a manifest does not change under its name. It shows nobody anything new: only the whole tree's set is kept,
/// used only by a request that was just allowed to see all of it (a reader with hidden paths has
/// it from its own filter every time, [`visible_among`]).
static CONTENTS: LazyLock<ByteLru<(PathBuf, Hash), HashSet<Hash>>> =
    LazyLock::new(|| ByteLru::new(CONTENTS_BYTES));
const CONTENTS_BYTES: u64 = 32 << 20;

/// The bytes of the trees that take more than one page, by project directory and manifest hash, so
/// that each page of a copy does not serialize the whole tree again. Ceiling: [`TREES_BYTES`] for all
/// projects, released like [`CONTENTS`]. Only the whole tree is kept, and it is read only for a
/// request that sees all of it: a reader with hidden paths is served from its own filtered tree.
static TREES: LazyLock<ByteLru<(PathBuf, Hash), Vec<u8>>> =
    LazyLock::new(|| ByteLru::new(TREES_BYTES));
const TREES_BYTES: u64 = 48 << 20;

#[cfg(test)]
thread_local! {
    /// How many sets of contents this thread has built.
    static BUILT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How many times this thread has serialized a whole tree.
    static SERIALIZED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Lets go of the sets and trees no copy asked for in the last `after`. Whether any left.
pub(crate) fn release_unused(after: Duration) -> bool {
    CONTENTS.release_unused(after) | TREES.release_unused(after)
}

/// Bytes of the sets and trees kept.
pub(crate) fn cache_held() -> u64 {
    CONTENTS.held() + TREES.held()
}

fn contents_of(tree: &Manifest) -> Arc<HashSet<Hash>> {
    #[cfg(test)]
    BUILT.set(BUILT.get() + 1);
    Arc::new(tree.entries.values().map(|e| e.hash).collect())
}

/// [`contents_of`] the whole tree of `@tx`, remembered in [`CONTENTS`].
fn whole_contents(store: &Store, tx: TxId) -> Result<Arc<HashSet<Hash>>> {
    if tx.0 == 0 {
        return Ok(Default::default());
    }
    let key = (store.dir().to_path_buf(), store.record_head(tx)?.manifest);
    if let Some(kept) = CONTENTS.get(&key) {
        return Ok(kept);
    }
    let set = contents_of(&*store.manifest_at(tx)?);
    // A slot of the table is a hash and a control byte.
    CONTENTS.insert(key, Arc::clone(&set), set.capacity() as u64 * 33);
    Ok(set)
}

/// The canonical bytes of the whole tree named `manifest`, remembered in [`TREES`] when they are
/// more than one page.
fn whole_tree(store: &Store, manifest: Hash) -> Result<Arc<Vec<u8>>> {
    let key = (store.dir().to_path_buf(), manifest);
    if let Some(kept) = TREES.get(&key) {
        return Ok(kept);
    }
    #[cfg(test)]
    SERIALIZED.set(SERIALIZED.get() + 1);
    let mut bytes = store.manifest_shared(&manifest)?.canonical_bytes();
    if bytes.len() <= PAGE {
        return Ok(Arc::new(bytes));
    }
    // What the growing of the buffer left over would count against the ceiling.
    bytes.shrink_to_fit();
    let bytes = Arc::new(bytes);
    TREES.insert(key, Arc::clone(&bytes), bytes.len() as u64);
    Ok(bytes)
}

/// Which of `asked` the tree lists at a path that is not hidden. Only the paths of those are matched
/// against the rules, and no filtered copy of the tree is made.
fn visible_among(tree: &Manifest, hidden: &Hidden, asked: &HashSet<Hash>) -> HashSet<Hash> {
    tree.entries
        .iter()
        .filter(|(path, e)| asked.contains(&e.hash) && !hidden.hides(path.as_str()))
        .map(|(_, e)| e.hash)
        .collect()
}

/// Who asks for a turn.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ask {
    /// The person the network layer verified; `None` on the local socket and for anonymous readers.
    pub who: Option<String>,
    /// A reader without a scope on the project (anonymous or not).
    pub public: bool,
    /// Part of a copy of the project, not of bringing one up to date.
    pub bulk: bool,
}

#[derive(Default)]
struct Turns {
    all: usize,
    public: usize,
    bulk_of: HashMap<String, usize>,
    /// Those waiting, oldest first.
    queue: VecDeque<(u64, Ask)>,
    tickets: u64,
}

/// The turns of the bulk reads. `total` leaves one core for everything else (never fewer than two);
/// one more turn is kept for the small reads, so that a `sync` does not wait behind clones. Readers
/// without a scope hold at most half, and one person at most `per_identity` of the copying ones.
/// Who finds no turn waits for it in order of arrival, skipping those that have none yet.
pub(crate) struct ReadSlots {
    total: usize,
    per_identity: AtomicUsize,
    turns: Mutex<Turns>,
    freed: Condvar,
}

impl Default for ReadSlots {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        ReadSlots::new(cores.saturating_sub(1))
    }
}

/// One of the turns of a copy, given back when it is dropped ([`Server::copy_read`]).
pub struct CopyReadTurn<'a> {
    slots: &'a ReadSlots,
    ask: Ask,
}

impl ReadSlots {
    fn new(total: usize) -> ReadSlots {
        let total = total.max(2);
        ReadSlots {
            total,
            per_identity: AtomicUsize::new(total / 2),
            turns: Mutex::default(),
            freed: Condvar::new(),
        }
    }

    /// `[net.limits] copy_reads_per_identity`; without it, half of the turns.
    pub(crate) fn configure(&self, per_identity: Option<usize>) {
        let most = per_identity.unwrap_or(self.total / 2).max(1);
        self.per_identity.store(most, Ordering::SeqCst);
        self.freed.notify_all();
    }

    fn lock(&self) -> MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn capped(&self, turns: &Turns, ask: &Ask) -> bool {
        let most = self.per_identity.load(Ordering::SeqCst);
        ask.bulk
            && ask
                .who
                .as_ref()
                .is_some_and(|w| turns.bulk_of.get(w).copied().unwrap_or(0) >= most)
    }

    fn fits(&self, turns: &Turns, ask: &Ask) -> bool {
        let room = self.total + usize::from(!ask.bulk);
        turns.all < room
            && (!ask.public || turns.public < self.total / 2)
            && !self.capped(turns, ask)
    }

    fn is_next(&self, turns: &Turns, ticket: u64) -> bool {
        let next = turns.queue.iter().find(|(_, ask)| self.fits(turns, ask));
        next.is_some_and(|(t, _)| *t == ticket)
    }

    /// `Busy` when no turn came within `wait`: the client waits and asks again.
    fn take(&self, ask: Ask, wait: Duration) -> Result<CopyReadTurn<'_>> {
        let mut turns = self.lock();
        turns.tickets += 1;
        let ticket = turns.tickets;
        turns.queue.push_back((ticket, ask.clone()));
        let (mut turns, _) = self
            .freed
            .wait_timeout_while(turns, wait, |t| !self.is_next(t, ticket))
            .unwrap_or_else(|e| e.into_inner());
        let next = self.is_next(&turns, ticket);
        turns.queue.retain(|(t, _)| *t != ticket);
        // Another may be the next one now.
        self.freed.notify_all();
        if !next {
            let why = if self.capped(&turns, &ask) {
                msg!(
                    es: "ya estás copiando todo lo que se permite a la vez; vuelve a intentarlo en un momento",
                    en: "you are already copying as much as is allowed at once; try again in a moment"
                ).get()
            } else {
                msg!(
                    es: "el servidor está sirviendo otras copias; vuelve a intentarlo en un momento",
                    en: "the server is serving other copies; try again in a moment"
                ).get()
            };
            return Err(JigError::new(ErrorCode::Busy, why));
        }
        turns.all += 1;
        turns.public += usize::from(ask.public);
        if ask.bulk
            && let Some(who) = &ask.who
        {
            *turns.bulk_of.entry(who.clone()).or_insert(0) += 1;
        }
        Ok(CopyReadTurn { slots: self, ask })
    }
}

impl Drop for CopyReadTurn<'_> {
    fn drop(&mut self) {
        let mut turns = self.slots.lock();
        turns.all -= 1;
        turns.public -= usize::from(self.ask.public);
        if self.ask.bulk
            && let Some(who) = &self.ask.who
            && let Some(n) = turns.bulk_of.get_mut(who)
        {
            *n -= 1;
            if *n == 0 {
                turns.bulk_of.remove(who);
            }
        }
        self.slots.freed.notify_all();
    }
}

fn ask(args: &Args<'_>, bulk: bool) -> Ask {
    let who = args.0.get("caller").and_then(|c| c["reads"].as_str());
    Ask {
        who: who.map(str::to_string),
        public: args.flag("public_view"),
        bulk,
    }
}

fn number(args: &Args<'_>, key: &str) -> Option<u64> {
    args.0.get(key).and_then(Value::as_u64)
}

/// The page of `bytes` from `offset`, and where the next one starts.
fn page(bytes: &[u8], offset: u64) -> (String, Option<usize>) {
    let from = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let to = bytes.len().min(from + PAGE);
    (
        STANDARD.encode(&bytes[from..to]),
        (to < bytes.len()).then_some(to),
    )
}

/// What `trunk_records` hands to whoever reads only because the project is public.
fn public_record(mut record: TxRecord) -> Result<Value> {
    record.dossier.origin = None;
    record.dossier.born_from = None;
    record.dossier.graft = None;
    // Of what the server observed, only the batch: the rest says who approved or entered it and how
    // it was verified.
    if let Some(seen) = record.dossier.evidence.as_mut() {
        *seen = Evidence {
            batch_size: seen.batch_size,
            batch_id: seen.batch_id,
            ..Evidence::default()
        };
    }
    // Only the name it shows: the id a record must have says nothing.
    if let Some(who) = record.author.responsible.as_mut() {
        who.id = "oculto".into();
    }
    let agent = crate::redact::root_agent(&record.author.agent).len();
    record.author.agent.truncate(agent);
    let mut seen = serde_json::to_value(&record)?;
    crate::redact::value(&mut seen, &["path"]);
    Ok(seen)
}

impl Server {
    /// `[net.limits] copy_reads_per_identity` from a transport that serves the network itself, as
    /// [`Server::start_net`] does for `jigd` (`None`: half of the turns). Such a transport names the
    /// person in `caller.reads` of each `trunk_*` request, and the server caps them.
    pub fn set_copy_reads_per_identity(&self, per_identity: Option<usize>) {
        self.reads.configure(per_identity);
    }

    /// Takes one of the turns of a copy for `who`, for a transport that moves part of a copy by its
    /// own means: it counts against the same caps as the `trunk_*` reads, until dropped. `public`:
    /// a reader without a scope on the project. `Busy` when none came in time.
    pub fn copy_read(&self, who: &str, public: bool) -> Result<CopyReadTurn<'_>> {
        let ask = Ask {
            who: Some(who.to_string()),
            public,
            bulk: true,
        };
        self.reads.take(ask, WAIT)
    }

    /// `trunk_tree(project, tx?, offset?)`: the manifest of `@tx` (the tip by default), as bytes.
    pub(crate) fn trunk_tree(&self, args: &Args<'_>) -> Result<Value> {
        let _turn = self.reads.take(ask(args, false), WAIT)?;
        let project = self.project(args.str("project")?)?;
        let tip = project.store.tip().0;
        let tx = number(args, "tx").unwrap_or(tip);
        let record = project.store.record_head(TxId(tx))?;
        let hidden = project.hidden_from(args.flag("public_view"), &[Some(tx)])?;
        let offset = number(args, "offset").unwrap_or(0);
        // A copy checks its tree against this hash: it is the one of what it was sent.
        let (hash, (data, next)) = if hidden.is_empty() {
            let bytes = whole_tree(&project.store, record.manifest)?;
            (record.manifest, page(&bytes, offset))
        } else {
            let shared = project.store.manifest_shared(&record.manifest)?;
            let bytes = hidden.tree_shared(shared).canonical_bytes();
            (Hash::of(&bytes), page(&bytes, offset))
        };
        let mut reply = json!({"project": project.base_name(), "tx": tx, "tip": tip, "manifest": hash,
                  "data": null, "next": next,
                  "receive_only": crate::history::only_receives(&project)});
        // Moved in: `json!` would copy the page.
        reply["data"] = Value::String(data);
        Ok(reply)
    }

    /// `trunk_records(project, from, offset?)`: the records from `@from` on, one JSON per line.
    /// `public_view` (set by the network layer for whoever reads only because the project is public)
    /// drops from each record what such a reader does not see in `show` either, and every e-mail
    /// address; on the three `trunk_*` it also says which turns they take.
    pub(crate) fn trunk_records(&self, args: &Args<'_>) -> Result<Value> {
        let project = self.project(args.str("project")?)?;
        let tip = project.store.tip().0;
        let behind = tip.saturating_sub(number(args, "from").unwrap_or(1));
        let _turn = self.reads.take(ask(args, behind > SMALL_RECORDS), WAIT)?;
        let mut tx = number(args, "from").unwrap_or(1).max(1);
        let mut offset = usize::try_from(number(args, "offset").unwrap_or(0)).unwrap_or(0);
        let mut bytes = Vec::new();
        let mut next = None;
        let public = args.flag("public_view");
        let mut privacy = public.then(|| project.privacy()).transpose()?;
        while tx <= tip {
            let mut record = project.store.record(TxId(tx))?;
            // A folder of the server means nothing to whoever copies the trunk.
            record.folder = None;
            if let Some(privacy) = &mut privacy {
                let hidden = privacy.strip(&mut record)?;
                if !hidden.is_empty() {
                    record.manifest = hidden.tree(project.store.manifest(record.id)?).hash();
                }
            }
            let mut line = if public {
                serde_json::to_vec(&public_record(record)?)?
            } else {
                serde_json::to_vec(&record)?
            };
            line.push(b'\n');
            let from = offset.min(line.len());
            let to = line.len().min(from + PAGE.saturating_sub(bytes.len()));
            bytes.extend_from_slice(&line[from..to]);
            if to < line.len() {
                next = Some(json!({"from": tx, "offset": to}));
                break;
            }
            offset = 0;
            tx += 1;
        }
        let mut reply = json!({"tip": tip, "data": null, "next": next});
        reply["data"] = Value::String(STANDARD.encode(&bytes));
        Ok(reply)
    }

    /// `trunk_blobs(project, tx, hashes, offset?)`: contents of the tree of `@tx`; `offset` is the one
    /// of the first hash.
    pub(crate) fn trunk_blobs(&self, args: &Args<'_>) -> Result<Value> {
        let wanted = args.0.get("hashes").and_then(Value::as_array);
        let bulk = wanted.is_some_and(|h| h.len() > SMALL_BLOBS);
        let _turn = self.reads.take(ask(args, bulk), WAIT)?;
        let project = self.project(args.str("project")?)?;
        let tx = number(args, "tx").ok_or_else(|| {
            JigError::invalid(msg!(es: "falta 'tx'", en: "'tx' is missing").get())
        })?;
        let hidden = project.hidden_from(args.flag("public_view"), &[Some(tx)])?;
        let texts = || wanted.into_iter().flatten().filter_map(Value::as_str);
        let mine = if hidden.is_empty() {
            whole_contents(&project.store, TxId(tx))?
        } else {
            let asked = texts().filter_map(|t| Hash::from_hex(t).ok()).collect();
            let tree = project.store.manifest_at(TxId(tx))?;
            Arc::new(visible_among(&tree, &hidden, &asked))
        };
        let mut offset = usize::try_from(number(args, "offset").unwrap_or(0)).unwrap_or(0);
        let mut room = PAGE;
        let mut blobs = Vec::new();
        for text in texts() {
            if room == 0 {
                break;
            }
            let hash = Hash::from_hex(text)?;
            if !mine.contains(&hash) {
                return Err(JigError::not_found(tr!(
                        es: "ese contenido no es del árbol de @{tx}",
                        en: "that content is not in the tree of @{tx}"
                )));
            }
            let bytes = project.store.blobs().read_verified(&hash)?;
            let from = offset.min(bytes.len());
            let to = bytes.len().min(from + room);
            room -= to - from;
            let next = (to < bytes.len()).then_some(to);
            let mut blob = json!({"hash": text, "data": null, "next": next});
            blob["data"] = Value::String(STANDARD.encode(&bytes[from..to]));
            blobs.push(blob);
            offset = 0;
            if next.is_some() {
                break;
            }
        }
        let mut reply = json!({"blobs": null});
        reply["blobs"] = Value::Array(blobs);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_copy_of_a_record_says_nothing_of_who_approved_or_how_it_was_verified() {
        let record: TxRecord = serde_json::from_value(json!({
            "id": 2, "parent": 1,
            "manifest": "0000000000000000000000000000000000000000000000000000000000000009",
            "changes": [], "kind": {"type": "land"}, "motive": "m de ana@ejemplo.com", "task": "t",
            "author": {"agent": "sesion/hija", "model": null, "human": "Ana <ana@ejemplo.com>",
                "responsible": {"kind": "org", "id": "id-secreto", "display": "Acme", "verified": true}},
            "folder": null, "time_unix_ms": 5,
            "dossier": {
                "origin": {"agent_path": "sesion/hija", "parent_folder": "demo-01"},
                "evidence": {
                    "check": {"command": "/srv/secreto/check", "duration_ms": 1},
                    "zones": [{"command": "zona-x", "duration_ms": 1}],
                    "agent_test": {"command": "c", "exit_code": 0, "duration_ms": 1, "receipt": "recibo-x"},
                    "approved_by": "jefa", "merged_by": "local:operador",
                    "warnings": ["aviso-x"], "batch_size": 2, "batch_id": 7
                }
            }
        }))
        .unwrap();
        let seen = public_record(record).unwrap();
        let text = seen.to_string();
        for private in [
            "sesion/hija",
            "id-secreto",
            "demo-01",
            "secreto",
            "zona-x",
            "recibo-x",
            "jefa",
            "operador",
            "aviso-x",
            "@ejemplo",
        ] {
            assert!(!text.contains(private), "{private}: {text}");
        }
        assert_eq!(seen["author"]["agent"], "sesion");
        assert_eq!(seen["author"]["responsible"]["display"], "Acme");
        assert_eq!(
            seen["dossier"]["evidence"],
            json!({"batch_size": 2, "batch_id": 7})
        );
        // It is still a record a copy can read.
        serde_json::from_value::<TxRecord>(seen).unwrap();
    }

    #[test]
    fn a_copy_takes_the_tree_from_the_cache_and_is_answered_the_same() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let call = |id: &str, op: &str, args: Value| {
            let line = json!({"id": id, "op": op, "args": args}).to_string();
            server.handle_line(line.as_bytes())
        };
        let files = json!([
            {"path": "a.txt", "content": "uno\n"},
            {"path": "d/b.txt", "content": ""}
        ]);
        let p = json!({"project": "demo", "files": files});
        assert_eq!(call("c", "project_create", p)["ok"], true);
        let tree = json!({"project": "demo", "tx": 1});
        let hashes = [Hash::of(b"uno\n").to_hex(), Hash::of(b"").to_hex()];
        let blobs = json!({"project": "demo", "tx": 1, "hashes": hashes});
        let first_tree = call("t1", "trunk_tree", tree.clone());
        let built = BUILT.get();
        let first_blobs = call("b1", "trunk_blobs", blobs.clone());
        assert_eq!(BUILT.get(), built + 1);

        let project = server.project("demo").unwrap();
        let read = project.store.manifest_reads();
        let again_tree = call("t2", "trunk_tree", tree);
        let again_blobs = call("b2", "trunk_blobs", blobs);
        assert_eq!(project.store.manifest_reads(), read, "read again from disk");
        assert_eq!(
            BUILT.get(),
            built + 1,
            "the set of contents was built again"
        );
        let not_its = json!({"project": "demo", "tx": 1, "hashes": [Hash::of(b"otro").to_hex()]});
        assert_eq!(
            call("b3", "trunk_blobs", not_its)["error"]["code"],
            "NotFound"
        );
        assert_eq!(again_tree["result"], first_tree["result"]);
        assert_eq!(again_blobs["result"], first_blobs["result"]);

        let direct = project.store.manifest(TxId(1)).unwrap();
        assert_eq!(
            first_tree["result"]["data"],
            STANDARD.encode(direct.canonical_bytes())
        );
        let sent = &first_blobs["result"]["blobs"];
        assert_eq!(sent[0]["data"], STANDARD.encode(b"uno\n"));
        assert_eq!(sent[1]["data"], "");
    }

    fn ok(server: &Server, op: &str, args: Value) -> Value {
        let line = json!({"id": op, "op": op, "args": args}).to_string();
        let mut answer = server.handle_line(line.as_bytes());
        assert_eq!(answer["ok"], true, "{answer}");
        answer["result"].take()
    }

    fn decoded(data: &Value) -> Vec<u8> {
        STANDARD.decode(data.as_str().unwrap()).unwrap()
    }

    #[test]
    fn the_pages_of_a_big_tree_are_the_tree_serialized_once() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let files = json!([{"path": "a.txt", "content": "uno\n"}]);
        ok(
            &server,
            "project_create",
            json!({"project": "big", "files": files}),
        );
        // Long names that no disk is asked to hold: the tree is written straight to the store.
        let project = server.project("big").unwrap();
        let mut record = project.store.record(TxId(1)).unwrap();
        let mut tree = project.store.manifest(TxId(1)).unwrap();
        let entry = *tree.entries.values().next().unwrap();
        for i in 0..12_000 {
            let path = format!("d/{i:05}-{}", "x".repeat(180));
            tree.insert(jig_types::RelPath::new(&path).unwrap(), entry);
        }
        record.id = TxId(2);
        record.parent = TxId(1);
        record.kind = jig_types::TxKind::Land;
        record.changes.clear();
        record.manifest = project.store.put_manifest(&tree).unwrap();
        project.store.append_unsynced(&record).unwrap();

        let direct = tree.canonical_bytes();
        assert!(direct.len() > PAGE);
        let before = SERIALIZED.get();
        let mut args = json!({"project": "big", "tx": 2});
        let mut bytes = Vec::new();
        let mut pages = 0;
        loop {
            let page = ok(&server, "trunk_tree", args.clone());
            assert_eq!(page["manifest"], json!(record.manifest));
            bytes.extend(decoded(&page["data"]));
            pages += 1;
            let Some(next) = page["next"].as_u64() else {
                break;
            };
            args["offset"] = json!(next);
        }
        assert!(pages > 1);
        assert_eq!(bytes, direct);
        assert_eq!(SERIALIZED.get(), before + 1);
    }

    #[test]
    fn what_was_kept_for_a_member_shows_a_public_reader_no_hidden_path() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let files = json!([
            {"path": "jig.toml", "content": "[export]\nprivate = [\"secret/**\"]\n"},
            {"path": "open.txt", "content": "shared\n"},
            {"path": "secret/copy.txt", "content": "shared\n"},
            {"path": "secret/only.txt", "content": "hidden\n"}
        ]);
        ok(
            &server,
            "project_create",
            json!({"project": "demo", "files": files}),
        );
        let shared = Hash::of(b"shared\n").to_hex();
        let hidden = Hash::of(b"hidden\n").to_hex();
        // The member first, so that the whole tree and its set are asked for before.
        let member = ok(&server, "trunk_tree", json!({"project": "demo", "tx": 1}));
        ok(
            &server,
            "trunk_blobs",
            json!({"project": "demo", "tx": 1, "hashes": [hidden]}),
        );

        let public = ok(
            &server,
            "trunk_tree",
            json!({"project": "demo", "tx": 1, "public_view": true}),
        );
        let mut direct = server
            .project("demo")
            .unwrap()
            .store
            .manifest(TxId(1))
            .unwrap();
        assert_eq!(decoded(&member["data"]), direct.canonical_bytes());
        direct
            .entries
            .retain(|p, _| !p.as_str().starts_with("secret/"));
        assert_eq!(decoded(&public["data"]), direct.canonical_bytes());
        assert_eq!(public["manifest"], json!(direct.hash()));

        let seen = ok(
            &server,
            "trunk_blobs",
            json!({"project": "demo", "tx": 1, "hashes": [shared], "public_view": true}),
        );
        assert_eq!(decoded(&seen["blobs"][0]["data"]), b"shared\n");
        let asked = json!({"id": "x", "op": "trunk_blobs", "args":
            {"project": "demo", "tx": 1, "hashes": [shared, hidden], "public_view": true}});
        let refused = server.handle_line(asked.to_string().as_bytes());
        assert_eq!(refused["error"]["code"], "NotFound", "{refused}");
    }

    fn read(who: &str, bulk: bool) -> Ask {
        Ask {
            who: Some(who.into()),
            public: false,
            bulk,
        }
    }

    fn now(slots: &ReadSlots, ask: Ask) -> Result<CopyReadTurn<'_>> {
        slots.take(ask, Duration::ZERO)
    }

    #[test]
    fn a_small_read_has_a_turn_while_copies_hold_all_of_theirs() {
        let slots = ReadSlots::new(2);
        let _ana = now(&slots, read("ana", true)).unwrap();
        let _bob = now(&slots, read("bob", true)).unwrap();
        assert!(now(&slots, read("eva", true)).is_err());
        let _sync = now(&slots, read("eva", false)).unwrap();
        assert!(
            now(&slots, read("carl", false)).is_err(),
            "one kept, not more"
        );
    }

    #[test]
    fn one_person_holds_only_so_many_of_the_copying_turns() {
        let slots = ReadSlots::new(4);
        slots.configure(Some(1));
        let ana = now(&slots, read("ana", true)).unwrap();
        assert!(now(&slots, read("ana", true)).is_err());
        let _sync = now(&slots, read("ana", false)).unwrap();
        let _bob = now(&slots, read("bob", true)).unwrap();
        drop(ana);
        let _again = now(&slots, read("ana", true)).unwrap();
    }

    #[test]
    fn a_turn_goes_to_who_waited_longer_unless_that_one_is_at_its_cap() {
        let slots = ReadSlots::new(4);
        slots.configure(Some(1));
        let _ana = now(&slots, read("ana", true)).unwrap();
        slots.lock().queue.push_back((0, read("ana", true)));
        let _bob = now(&slots, read("bob", true)).unwrap();
        slots.lock().queue[0] = (0, read("eva", true));
        assert!(now(&slots, read("carl", true)).is_err(), "eva came first");
    }

    #[test]
    fn who_waits_is_served_in_the_order_it_came() {
        let slots = ReadSlots::new(2);
        let held = now(&slots, read("eva", true)).unwrap();
        let _other = now(&slots, read("eva2", true)).unwrap();
        let order = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for (i, who) in ["ana", "bob", "carl"].into_iter().enumerate() {
                let (slots, order) = (&slots, &order);
                s.spawn(move || {
                    let _turn = slots
                        .take(read(who, true), Duration::from_secs(60))
                        .unwrap();
                    order.lock().unwrap().push(who);
                });
                while slots.lock().queue.len() != i + 1 {
                    std::thread::yield_now();
                }
            }
            drop(held);
        });
        assert_eq!(*order.lock().unwrap(), ["ana", "bob", "carl"]);
    }

    #[test]
    fn readers_without_a_scope_hold_at_most_half_of_the_copy_turns() {
        let slots = ReadSlots::new(7);
        let stranger = || Ask {
            who: None,
            public: true,
            bulk: true,
        };
        let public: Vec<_> = (0..3).map(|_| now(&slots, stranger()).unwrap()).collect();
        assert!(now(&slots, stranger()).is_err(), "half is 3 of 7");
        let members: Vec<_> = (0..4)
            .map(|i| now(&slots, read(&format!("m{i}"), true)).unwrap())
            .collect();
        assert!(now(&slots, read("eva", true)).is_err());
        drop((public, members));
        assert!(now(&slots, stranger()).is_ok());
    }
}
