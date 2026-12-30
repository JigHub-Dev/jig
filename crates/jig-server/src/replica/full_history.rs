//! The history of a copy's trunk, brought down when asked for (`jig history get`), kept up to date
//! from then on, read without a connection and taken out again (`jig history drop`).
//!
//! It is written in this order: the server's records with their trees take the place of the
//! stand-ins, then the contents their changes name, and last the mark
//! ([`jig_store::FULL_HISTORY_FILE`]). The records name the contents before they arrive, so a
//! collection keeps what has already come, and a `get` that was cut goes on with what is missing.

// lang:file

use jig_store::{FULL_HISTORY_FILE, FullHistory};

use super::*;
use crate::gc::GcOptions;
use crate::server::tx_arg;

/// How long one request of `history_get` downloads before it answers, so that who asked sees how it
/// goes. A content in transit is finished first.
const SLICE: Duration = Duration::from_secs(8);
/// The most contents named by one `trunk_history`: what its server answers at most.
const ITEMS: usize = 1000;
/// The operation a server has to know.
const OP: &str = "trunk_history";

/// A content the history names and the store lacks.
struct Wanted {
    tx: u64,
    hash: Hash,
    size: u64,
    /// The other side of the same change, here by the time this one arrives.
    base: Option<Hash>,
}

/// One history operation at a time on each trunk: a `drop` between the parts of a `get` would
/// leave a mark over stand-ins.
fn history_lock(dir: &Path) -> Arc<Mutex<()>> {
    static ALL: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());
    let mut all = crate::util::lock(&ALL);
    Arc::clone(all.entry(dir.to_path_buf()).or_default())
}

/// Up to which `@N` the copy keeps the whole history; `None` when it does not.
pub(crate) fn full_upto(store: &Store) -> Option<u64> {
    let raw = std::fs::read(store.dir().join(FULL_HISTORY_FILE)).ok()?;
    let mark: FullHistory = serde_json::from_slice(&raw).ok()?;
    (mark.version == 1 && mark.upto >= 1 && mark.upto <= store.tip().0).then_some(mark.upto)
}

fn write_mark(store: &Store, upto: u64) -> Result<()> {
    let mark = FullHistory { version: 1, upto };
    jig_fs::write_atomic(
        &store.dir().join(FULL_HISTORY_FILE),
        &serde_json::to_vec(&mark)?,
        jig_fs::WriteOptions {
            mode: 0o644,
            durable: true,
        },
    )?;
    Ok(())
}

fn remove_mark(store: &Store) -> Result<()> {
    match std::fs::remove_file(store.dir().join(FULL_HISTORY_FILE)) {
        Ok(()) => Ok(jig_fs::sync_dir(store.dir())?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn is_stand_in(record: &TxRecord) -> bool {
    record.time_unix_ms == 0 && record.motive == STAND_IN && record.author.agent == "jig"
}

/// The two sides of a change that are contents: before and after.
fn sides(change: &Change) -> (Option<&Entry>, Option<&Entry>) {
    let (from, to) = match &change.op {
        ChangeOp::Add(e) => (None, Some(e)),
        ChangeOp::Modify { from, to } => (Some(from), Some(to)),
        ChangeOp::Delete(e) => (Some(e), None),
    };
    let content = |e: &&Entry| e.kind != EntryKind::Dir;
    (from.filter(content), to.filter(content))
}

/// What the changes of `records` name and `store` lacks, newest first: the later side of a change
/// is then here, or asked before, and the earlier one can come as a difference against it.
fn missing(store: &Store, records: &[TxRecord]) -> Vec<Wanted> {
    let mut planned = HashSet::new();
    let mut wanted = Vec::new();
    for record in records.iter().rev() {
        for change in &record.changes {
            let (from, to) = sides(change);
            let mut ask = |entry: &Entry, base: Option<Hash>| {
                if !store.has_content(&entry.hash, entry.size) && planned.insert(entry.hash) {
                    wanted.push(Wanted {
                        tx: record.id.0,
                        hash: entry.hash,
                        size: entry.size,
                        base: base.filter(|b| *b != entry.hash),
                    });
                }
            };
            if let Some(entry) = to {
                ask(entry, None);
            }
            if let Some(entry) = from {
                ask(entry, to.map(|e| e.hash));
            }
        }
    }
    wanted
}

/// What the changes of `records` name and the tip does not have, with sizes: what is there only
/// for the history.
fn only_history(store: &Store, records: &[TxRecord]) -> Result<BTreeMap<Hash, u64>> {
    let tip: HashSet<Hash> = (store.manifest_at(store.tip())?.entries.values())
        .map(|e| e.hash)
        .collect();
    let mut named = BTreeMap::new();
    for change in records.iter().flat_map(|r| &r.changes) {
        let (from, to) = sides(change);
        for entry in [from, to].into_iter().flatten() {
            if !tip.contains(&entry.hash) {
                named.insert(entry.hash, entry.size);
            }
        }
    }
    Ok(named)
}

/// The bytes the contents of the project take on disk.
fn used_bytes(store: &Store) -> u64 {
    let usage = store.blobs().usage();
    usage.loose_bytes + usage.pack_bytes
}

/// Whether the server has `trunk_history`: an error that says so when it does not. Without a
/// session there is no `ping`, and the request itself is asked with nothing wanted.
fn server_knows(source: &Source<'_>, have: u64) -> Result<()> {
    let replica = source.replica;
    let known = if has_session(source.home) {
        let ping = bulk(source, "ping", &json!({}))?;
        ping["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == OP))
    } else {
        let asked = json!({"project": replica.project, "wanted": []});
        match bulk(source, OP, &asked) {
            Ok(_) => true,
            Err(e) if not_offered(&e) => false,
            // A server before it refuses whoever has no account what it does not list: it is that
            // one when it still lets the records be read.
            Err(e) if e.details["reason"] == "access" => {
                let records = json!({"project": replica.project, "from": have.max(1)});
                bulk(source, "trunk_records", &records)?;
                false
            }
            Err(e) => return Err(e),
        }
    };
    if known {
        return Ok(());
    }
    Err(JigError::new(
        ErrorCode::Unsupported,
        tr!(es: "el servidor no conoce la petición {op}: {url} no sabe bajar la historia, hay que actualizarlo. No se ha cambiado nada", en: "the server does not know the {op} request: {url} cannot send the history down, it has to be updated. Nothing was changed", op = OP, url = replica.url),
    )
    .with_details(json!({"reason": "server_unknown", "server": replica.url})))
}

/// Says first which of the two it was: no permission or no network.
fn told_apart(mut e: JigError) -> JigError {
    match e.details["reason"].as_str() {
        Some("offline") => {
            e.message = tr!(es: "sin red: {why}", en: "no network: {why}", why = e.message);
        }
        Some("access") => {
            e.message = tr!(es: "sin permiso: {why}", en: "no permission: {why}", why = e.message);
        }
        _ => {}
    }
    e
}

/// The server's records `@from..=@upto`.
fn records_upto(source: &Source<'_>, from: u64, upto: u64) -> Result<Vec<TxRecord>> {
    let mut args = json!({"project": source.replica.project, "from": from});
    let mut bytes = Vec::new();
    loop {
        let page = bulk(source, "trunk_records", &args)?;
        bytes.extend(decode(&page["data"])?);
        let Some(next) = page.get("next").filter(|n| !n.is_null()) else {
            break;
        };
        if next["from"].as_u64().is_some_and(|n| n > upto) {
            break;
        }
        args["from"] = next["from"].clone();
        args["offset"] = next["offset"].clone();
    }
    // Stopping early may leave part of a record past `upto`.
    let whole = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    let mut records = Vec::new();
    for line in bytes[..whole]
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
    {
        let record: TxRecord = serde_json::from_slice(line)?;
        if record.id.0 <= upto {
            records.push(record);
        }
    }
    let ids = records.iter().map(|r| r.id.0);
    if !ids.eq(from..=upto) {
        return Err(JigError::corrupt(
            tr!(es: "el servidor no envió los registros de @{from} a @{upto}", en: "the server did not send the records from @{from} to @{upto}", from = from, upto = upto),
        ));
    }
    Ok(records)
}

/// The content of `item` out of the record at the start of `left`, checked against what was asked.
fn rebuilt(store: &Store, item: &Wanted, left: &mut &[u8]) -> Result<Vec<u8>> {
    let different = || {
        JigError::corrupt(
            tr!(es: "un contenido llegó distinto del pedido", en: "a content arrived different from the one asked for"),
        )
    };
    let (hash, record) = crate::history::unframe(left)?;
    if hash != item.hash || record.size != item.size {
        return Err(different());
    }
    let base = match record.base {
        None => None,
        Some(base) if item.base == Some(base) => Some(store.read(&base)?),
        Some(_) => return Err(different()),
    };
    let content = record.rebuild(base.as_deref())?;
    if content.len() as u64 != item.size || Hash::of(&content) != item.hash {
        return Err(different());
    }
    Ok(content)
}

/// Stores the contents of `wanted`, in order, until `until`; how many came.
fn bring_contents(
    source: &Source<'_>,
    store: &Store,
    wanted: &[Wanted],
    until: Option<Instant>,
) -> Result<usize> {
    let (mut at, mut offset, mut held) = (0usize, 0u64, Vec::new());
    // The content that arrived wrong once: it is asked again from the start, whole.
    let mut again: Option<Hash> = None;
    // A content half here is finished before stopping: the next request would start it over.
    while at < wanted.len() && (!held.is_empty() || until.is_none_or(|t| Instant::now() < t)) {
        let items: Vec<Value> = (wanted[at..].iter().take(ITEMS))
            .map(|w| match w.base.filter(|_| again != Some(w.hash)) {
                Some(base) => json!([w.tx, w.hash.to_hex(), base.to_hex()]),
                None => json!([w.tx, w.hash.to_hex()]),
            })
            .collect();
        let asked = items.len();
        let reply = bulk(
            source,
            OP,
            &json!({"project": source.replica.project, "wanted": items, "offset": offset}),
        )?;
        let data = decode(&reply["data"])?;
        let done = reply["done"].as_u64().unwrap_or(0) as usize;
        let next = reply["offset"].as_u64().unwrap_or(0);
        if done > asked || (done == 0 && next <= offset) {
            return Err(JigError::corrupt(
                tr!(es: "el servidor no envió el contenido pedido", en: "the server did not send the content asked for"),
            ));
        }
        held.extend(data);
        let mut left = held.as_slice();
        let mut wrong = false;
        for _ in 0..done {
            let item = &wanted[at];
            match rebuilt(store, item, &mut left) {
                Ok(content) => {
                    store.put_bytes(&content)?;
                    at += 1;
                }
                Err(e) if again == Some(item.hash) => return Err(e),
                Err(_) => {
                    again = Some(item.hash);
                    wrong = true;
                    break;
                }
            }
        }
        if wrong {
            held.clear();
            offset = 0;
            continue;
        }
        let used = held.len() - left.len();
        held.drain(..used);
        offset = next;
    }
    Ok(at)
}

impl Project {
    /// Forgets what was worked out from a log that has just been rewritten.
    fn forget_rewritten(&self) {
        self.dossier.forget_history();
        *crate::util::lock(&self.grafts) = Default::default();
        *crate::util::lock(&self.tip_size) = None;
        crate::stats::forget(self.store.dir());
    }

    /// Puts the server's records `@have+1..=@upto` and their trees in the place of what the copy
    /// had under those numbers; `@1..=@have` are the server's already.
    fn bring_records(&self, source: &Source<'_>, have: u64, upto: u64) -> Result<()> {
        if have >= upto {
            return Ok(());
        }
        // Asked before the turn: a `land` does not wait for the network.
        let records = records_upto(source, have + 1, upto)?;
        // No collection runs while the trees are stored and the log changes, and the next one reads
        // it whole: what it remembers of this one would let it delete what is about to come. Taken
        // before the turn, so that a long collection does not hold the other writers.
        let mut memory = self
            .family
            .collecting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let writers = Writers::of(self.store.dir());
        let _turn = writers.turn();
        let mut log = self.store.records(1..=self.store.tip().0)?;
        if (records.iter()).all(|r| log.get(r.id.0 as usize - 1) == Some(r)) {
            return Ok(());
        }
        let mut tree = Arc::unwrap_or_clone(self.store.manifest_at(TxId(have))?);
        let previous = match have {
            0 => None,
            _ => Some(self.store.record_head(TxId(have))?.manifest),
        };
        let mut chain = self.store.manifest_chain(previous.as_ref(), &tree)?;
        for record in &records {
            let after = applied(tree.clone(), &record.changes);
            let changed = jig_core::diff(&tree, &after);
            tree = after;
            if self.store.put_in_chain(&mut chain, &tree, &changed)? != record.manifest {
                // A reader without a scope, whose private paths changed since.
                tree = fetch_tree(source, Some(record.id.0), None)?.1;
                if self.store.put_manifest(&tree)? != record.manifest {
                    return Err(JigError::corrupt(tr!(es: "el árbol de {id} no coincide con su registro", en: "the tree of {id} does not match its record", id = record.id))
                    .with_details(json!({"reason": "tree_mismatch"})));
                }
                chain = self.store.manifest_chain(Some(&record.manifest), &tree)?;
            }
        }
        self.store.close_chain(&chain, &tree)?;
        self.store.sync_blobs()?;
        for record in records {
            let at = record.id.0 as usize - 1;
            log[at] = record;
        }
        self.store.replace_history(&log)?;
        *memory = Default::default();
        drop(memory);
        self.forget_rewritten();
        // The cards of the stand-ins said nothing; later ones only gain what they already had.
        if have == 0 {
            self.forget_search()?;
        }
        Ok(())
    }

    /// Packs what the records `@from..=@upto` name, the tip does not have and is loose: nobody is
    /// going to run a `gc --repack` for it. The versions of a path go one after another, so that
    /// each can be kept as a difference against the one before.
    fn pack_history(&self, from: u64, upto: u64) -> Result<()> {
        let records = self.store.records(from..=upto)?;
        let only = only_history(&self.store, &records)?;
        let mut versions = BTreeMap::new();
        for record in &records {
            for change in &record.changes {
                let (before, after) = sides(change);
                for (side, entry) in [before, after].into_iter().enumerate() {
                    if let Some(entry) = entry
                        && only.contains_key(&entry.hash)
                    {
                        versions.insert((&change.path, record.id.0, side), entry.hash);
                    }
                }
            }
        }
        let (mut seen, mut loose) = (HashSet::new(), Vec::new());
        for hash in versions.into_values() {
            if seen.insert(hash) && self.store.loose_path(&hash)?.is_some() {
                loose.push(hash);
            }
        }
        self.store.mark_packs_allowed()?;
        let mut left = loose.into_iter().peekable();
        while left.peek().is_some() {
            // Inside the gate: a collection does not swap packs meanwhile.
            let _inside = self.ext.gate.enter();
            let mut series = self.store.blobs().series()?;
            for hash in left.by_ref() {
                series.add(self.store.read(&hash)?)?;
                if series.held() >= PACK_HELD {
                    break;
                }
            }
            series.publish()?;
        }
        Ok(())
    }

    /// Writes the mark once the records `@from..=@upto` are the server's; `false` when one is not.
    fn mark_full(&self, from: u64, upto: u64) -> Result<bool> {
        self.store.sync_blobs()?;
        // Before the turn: packing takes a while and no `land` waits for it.
        self.pack_history(from, upto)?;
        let writers = Writers::of(self.store.dir());
        let _turn = writers.turn();
        if self.store.records(from..=upto)?.iter().any(is_stand_in) {
            return Ok(false);
        }
        write_mark(&self.store, upto)?;
        Ok(true)
    }

    /// The answer of a `get` that ended.
    fn whole_history(&self, upto: u64, already: bool) -> Result<Value> {
        let records = self.store.records(1..=upto)?;
        let named = only_history(&self.store, &records)?;
        Ok(json!({
            "done": true,
            "already": already,
            "upto": upto,
            "contents": named.len(),
            "bytes": named.values().sum::<u64>(),
            "used_bytes": used_bytes(&self.store),
        }))
    }

    /// One part of a `get`. Without `upto`, the records are brought and what is missing is counted
    /// and said; with the `upto` that answer gave, contents come for a while.
    fn history_step(&self, replica: &Replica, upto: Option<u64>) -> Result<Value> {
        let source = Source::new(&self.home, replica);
        let have = full_upto(&self.store).unwrap_or(0);
        let target = match upto {
            Some(upto) => upto.min(self.store.tip().0),
            None => {
                server_knows(&source, self.store.tip().0)?;
                self.pull()?;
                let tip = self.store.tip().0;
                if have == tip {
                    return self.whole_history(tip, true);
                }
                self.bring_records(&source, have, tip)?;
                tip
            }
        };
        if have >= target {
            return self.whole_history(have, true);
        }
        let records = self.store.records(have + 1..=target)?;
        if records.iter().any(is_stand_in) {
            return Ok(json!({"done": false, "refetch": true}));
        }
        let wanted = missing(&self.store, &records);
        let mut came = 0;
        // The first answer only says what is coming.
        if upto.is_some() {
            let until = Instant::now() + SLICE;
            came = match bring_contents(&source, &self.store, &wanted, Some(until)) {
                Ok(came) => came,
                // Which paths are private changed meanwhile: the records say something else now.
                Err(e) if e.details["reason"] == "not_in_change" => {
                    return Ok(json!({"done": false, "refetch": true}));
                }
                Err(e) => return Err(e),
            };
            self.store.sync_blobs()?;
        }
        let left = &wanted[came..];
        if left.is_empty() {
            return match self.mark_full(have + 1, target)? {
                true => self.whole_history(target, false),
                false => Ok(json!({"done": false, "refetch": true})),
            };
        }
        Ok(json!({
            "done": false,
            "upto": target,
            "missing": left.len(),
            "missing_bytes": left.iter().map(|w| w.size).sum::<u64>(),
            "used_bytes": used_bytes(&self.store),
        }))
    }

    /// Takes the history out. Records a folder of this copy starts from, or later ones, stay.
    fn history_remove(&self) -> Result<Value> {
        let tip = self.store.tip().0;
        let before = used_bytes(&self.store);
        let marked = full_upto(&self.store);
        let mut memory = self
            .family
            .collecting
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let writers = Writers::of(self.store.dir());
        let turn = writers.turn();
        let cards = self.list_cards()?;
        let oldest_base = (cards.iter())
            .filter(|c| c.state == FolderState::Busy)
            .map(|c| c.base_tx)
            .min();
        let upto = marked.unwrap_or(tip);
        let upto = oldest_base.map_or(upto, |base| upto.min(base));
        let mut log = self.store.records(1..=tip)?;
        // A `get`, whole or cut short, starts at the first record: a stand-in there, and no mark,
        // means there is no history to take out.
        let brought = marked.is_some() || log.first().is_some_and(|r| !is_stand_in(r));
        // The mark goes before anything it speaks of.
        remove_mark(&self.store)?;
        let mut candidates = HashSet::new();
        if brought && upto > 0 {
            candidates = only_history(&self.store, &log[..upto as usize])?
                .into_keys()
                .collect();
            let now = self.store.record_head(TxId(tip))?.manifest;
            for (at, record) in log.iter_mut().take(upto as usize).enumerate() {
                let id = at as u64 + 1;
                // The last one keeps its tree: the records after it are changes of that tree.
                let tree = if id == upto { record.manifest } else { now };
                // The first one says how the trunk began: it keeps its kind.
                let first = (id == 1).then_some(record.kind);
                *record = placeholder(id, tree);
                if let Some(kind) = first {
                    record.kind = kind;
                }
            }
            self.store.replace_history(&log)?;
            *memory = Default::default();
            self.forget_rewritten();
            self.forget_search()?;
        }
        // The collection waits for the operations in progress, which may wait for the turn.
        drop(turn);
        drop(memory);
        // What no record, folder or queue names goes at once; what a collection cannot do now, the
        // next one does.
        let mut cleaned = self.sweep(&candidates).is_ok();
        if (self.store.blobs())
            .packed_stored_total(|h| candidates.contains(h))
            .0
            > 0
        {
            let options = GcOptions {
                repack: true,
                ..GcOptions::default()
            };
            cleaned &= self.gc(&options).is_ok();
        }
        Ok(json!({
            "removed": brought,
            "freed_bytes": before.saturating_sub(used_bytes(&self.store)),
            "cleaned": cleaned,
        }))
    }

    /// Brings what entered since the mark. Nobody asked, so nobody is told of a failure: the next
    /// turn tries again.
    fn keep_history(&self) {
        let Some(replica) = self.replica() else {
            return;
        };
        let lock = history_lock(self.store.dir());
        // Somebody is at it.
        let Ok(_one) = lock.try_lock() else {
            return;
        };
        let Some(have) = full_upto(&self.store) else {
            return;
        };
        let tip = self.store.tip().0;
        if have >= tip {
            return;
        }
        let source = Source::new(&self.home, &replica);
        let _ = self.bring_records(&source, have, tip).and_then(|()| {
            let records = self.store.records(have + 1..=tip)?;
            let wanted = missing(&self.store, &records);
            bring_contents(&source, &self.store, &wanted, None)?;
            self.mark_full(have + 1, tip).map(drop)
        });
    }

    /// [`Project::keep_history`] apart, for a copy that asked for its history and is behind. For
    /// any other it costs one look at a file.
    pub(crate) fn follow_history(self: &Arc<Self>) {
        if full_upto(&self.store).is_none_or(|upto| upto >= self.store.tip().0) {
            return;
        }
        let project = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("jig-history".into())
            .spawn(move || project.keep_history());
    }

    /// The arguments with which this copy answers a read of history whose server did not answer,
    /// and up to which `@N` it knows. `e` is that failure, given back when the copy cannot.
    pub(crate) fn offline_history(
        &self,
        op: &str,
        args: &Value,
        e: JigError,
    ) -> Result<(Value, u64)> {
        let Some(upto) = full_upto(&self.store) else {
            return Err(how_to_read_offline(e));
        };
        let beyond = |tx: u64| {
            JigError::new(
                ErrorCode::Io,
                tr!(es: "@{tx} es posterior a lo que guarda esta copia (hasta @{upto}): necesita conexión", en: "@{tx} is later than what this copy keeps (up to @{upto}): it needs a connection", tx = tx, upto = upto),
            )
            .with_details(json!({"reason": "offline", "history_upto": upto}))
        };
        let within = |tx: u64| match tx > upto {
            true => Err(beyond(tx)),
            false => Ok(tx),
        };
        let mut sent = args.clone();
        if op == "log" {
            // A search by path, agent or date has no `to`: it looks no further than this.
            sent["history_upto"] = json!(upto);
            if let Some(from) = args.get("from").and_then(Value::as_u64) {
                within(from)?;
            }
            let to = args.get("to").and_then(Value::as_u64);
            sent["to"] = json!(to.map_or(upto, |to| to.min(upto)));
        } else if let Some((from, to)) = match op {
            "diff" => crate::server::range_arg(&Args(args))?,
            _ => None,
        } {
            let (from, to) = (within(from)?, within(to.unwrap_or(upto))?);
            sent["tx"] = json!(format!("@{from}..@{to}"));
        } else {
            let tx = tx_arg(&Args(args))?.unwrap_or(upto);
            sent["tx"] = json!(within(tx)?);
        }
        Ok((sent, upto))
    }

    /// `why` of the draft of a folder when the server did not answer, as of what the copy keeps.
    pub(crate) fn why_from_copy(
        &self,
        path: &str,
        line: Option<u64>,
        at: TxId,
        e: JigError,
    ) -> Result<Value> {
        let Some(upto) = full_upto(&self.store) else {
            return Err(how_to_read_offline(e));
        };
        let mut out = self.why(path, line, Some(at.0.min(upto)), false)?;
        from_the_copy(&mut out, upto);
        Ok(out)
    }
}

fn how_to_read_offline(mut e: JigError) -> JigError {
    e.message = tr!(es: "{why}. Con `jig history get`, estando en línea, la historia se puede leer también sin red", en: "{why}. With `jig history get`, run while online, the history can be read without a network too", why = e.message);
    e
}

/// Says that an answer comes from the copy and up to which `@N`.
pub(crate) fn from_the_copy(answer: &mut Value, upto: u64) {
    answer["history_upto"] = json!(upto);
    jig_types::lang::add_notice(
        answer,
        &tr!(es: "sin conexión: según la copia de este equipo, hasta @{upto}", en: "no connection: according to the copy on this computer, up to @{upto}", upto = upto),
    );
}

impl Server {
    /// The copy of the server's trunk that `project` names.
    fn copy_of_server(&self, args: &Args<'_>) -> Result<(Arc<Project>, Replica)> {
        let project = self.project(args.str("project")?)?;
        match project.replica() {
            Some(replica) => Ok((project, replica)),
            None => Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(es: "{name} no es una copia de un servidor: su historia ya está entera en este equipo", en: "{name} is not a copy of a server: its whole history is already on this computer", name = project.name),
            )),
        }
    }

    /// `history_get(project, upto?)`: one part of bringing the history down.
    pub(crate) fn history_get(&self, args: &Args<'_>) -> Result<Value> {
        let (project, replica) = self.copy_of_server(args)?;
        let lock = history_lock(project.store.dir());
        let _one = crate::util::lock(&lock);
        let upto = args.0.get("upto").and_then(Value::as_u64);
        project.history_step(&replica, upto).map_err(told_apart)
    }

    /// `history_drop(project)`: takes the history out of the copy. It asks the server nothing.
    pub(crate) fn history_drop(&self, args: &Args<'_>) -> Result<Value> {
        let (project, _) = self.copy_of_server(args)?;
        let lock = history_lock(project.store.dir());
        let _one = crate::util::lock(&lock);
        project.history_remove()
    }
}
