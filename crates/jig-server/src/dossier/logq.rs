//! Questions of a web: the trunk's log with a cursor and filters that combine (P4.4) and the
//! attribution of a whole file in one call (P4.2).

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

use jig_types::{ChangeOp, Entry, EntryKind, ErrorCode, JigError, RelPath, TxId, TxKind, TxRecord};
use serde_json::{Value, json};

use jig_store::TxAbout;

use super::{Project, Since, blame, parse_since};
use crate::gitindex::{Origins, note_origin};
use crate::util::{Args, Result, list_limit};

/// The most records one `log` page returns.
const PAGE_CAP: u64 = 1000;
/// The most records one page examines before it gives up and hands back a cursor.
pub(super) const SCAN_BUDGET: usize = 20_000;
/// The most records `count` examines.
const COUNT_BUDGET: usize = 500_000;
/// The longest file `blame` answers for.
const BLAME_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// The most renames `blame` follows back through.
const MAX_RENAME_HOPS: usize = 20;
/// How many blamed files the server remembers.
const BLAME_CACHE: usize = 128;

/// What `tree` knows about one entry: kind, size, mode, content hash and files below (a folder).
type TreeSlot = (&'static str, u64, Option<u32>, Option<jig_types::Hash>, u64);

/// The entries of the folder `prefix` (empty for the root, else ending in `/`) by name. Only what
/// is under the folder is walked, and the names are those of the tree: nothing is copied.
fn folder_entries<'a>(
    entries: &'a BTreeMap<RelPath, Entry>,
    prefix: &str,
) -> Result<BTreeMap<&'a str, TreeSlot>> {
    // What starts with `prefix` is together in path order, from the lowest name it could hold.
    let from = match prefix {
        "" => Bound::Unbounded,
        _ => Bound::Included(RelPath::new(&format!("{prefix}\u{1}"))?),
    };
    let mut found: BTreeMap<&'a str, TreeSlot> = BTreeMap::new();
    // The folder being added up (name, size, files): all it holds comes together.
    let mut open: Option<(&'a str, u64, u64)> = None;
    let close = |found: &mut BTreeMap<&'a str, TreeSlot>, open: Option<(&'a str, u64, u64)>| {
        if let Some((name, size, files)) = open {
            let slot = found.entry(name).or_insert(("dir", 0, None, None, 0));
            slot.1 += size;
            slot.4 += files;
        }
    };
    for (p, e) in entries.range((from, Bound::Unbounded)) {
        let Some(rest) = p.as_str().strip_prefix(prefix) else {
            break;
        };
        let file = u64::from(!matches!(e.kind, EntryKind::Dir));
        match rest.split_once('/') {
            Some((name, _)) => match &mut open {
                Some((of, size, files)) if *of == name => {
                    *size += e.size;
                    *files += file;
                }
                _ => close(&mut found, open.replace((name, e.size, file))),
            },
            None => {
                let kind = match e.kind {
                    EntryKind::File { .. } => "file",
                    EntryKind::Symlink => "symlink",
                    EntryKind::Dir => "dir",
                };
                let hash = (kind != "dir").then_some(e.hash);
                // A path sorts before what is below it: nothing was added to this name yet.
                found.insert(rest, (kind, e.size, e.file_mode(), hash, 0));
            }
        }
    }
    close(&mut found, open);
    Ok(found)
}

/// The arguments of `log` that only the combined query understands.
const QUERY_KEYS: [&str; 10] = [
    "before",
    "after",
    "order",
    "human",
    "responsible",
    "task",
    "kind",
    "until",
    "text",
    "count",
];

/// Whether `args` ask for the combined query rather than one of the original `log` forms.
pub(crate) fn wants_query(args: &Args<'_>) -> bool {
    let given = |k: &str| args.0.get(k).is_some_and(|v| !v.is_null());
    let text = |k: &str| args.0.get(k).is_some_and(Value::is_string);
    QUERY_KEYS.iter().any(|k| given(k))
        || text("from")
        || text("to")
        || (given("from") || given("to")) && ["path", "agent", "since"].iter().any(|k| given(k))
}

/// The filters of one `log` query.
struct Query {
    lo: u64,
    hi: u64,
    desc: bool,
    limit: usize,
    path: Option<RelPath>,
    agent: Option<String>,
    human: Option<String>,
    /// The `id` of the party answerable for the agent (P13).
    responsible: Option<String>,
    task: Option<String>,
    kind: Option<String>,
    text: Option<String>,
    floor_ms: u64,
    ceil_ms: u64,
    count: bool,
    /// Asked by a public reader: free text is matched against what that reader is shown.
    public: bool,
}

impl Query {
    /// Whether any filter looks at what a record says: without one every candidate passes.
    fn narrows(&self) -> bool {
        self.floor_ms > 0
            || self.ceil_ms < u64::MAX
            || self.agent.is_some()
            || self.human.is_some()
            || self.responsible.is_some()
            || self.task.is_some()
            || self.kind.is_some()
            || self.text.is_some()
    }

    fn matches(&self, r: &TxAbout) -> bool {
        if r.time_unix_ms < self.floor_ms || r.time_unix_ms > self.ceil_ms {
            return false;
        }
        if let Some(a) = &self.agent
            && r.author.agent != *a
        {
            return false;
        }
        if let Some(h) = &self.human
            && r.author.human.as_deref() != Some(h.as_str())
        {
            return false;
        }
        if let Some(who) = &self.responsible
            && r.author.responsible.as_ref().map(|r| r.id.as_str()) != Some(who.as_str())
        {
            return false;
        }
        let read = |text: &str| {
            if self.public {
                crate::redact::emails(text).to_lowercase()
            } else {
                text.to_lowercase()
            }
        };
        if let Some(t) = &self.task
            && !read(&r.task).contains(t)
        {
            return false;
        }
        if let Some(k) = &self.kind {
            let name = match r.kind {
                TxKind::Import => "import",
                TxKind::Origin => "origin",
                TxKind::Land => "land",
                TxKind::Revert { .. } => "revert",
            };
            if name != k {
                return false;
            }
        }
        if let Some(t) = &self.text
            && !read(&r.motive).contains(t)
            && !read(&r.task).contains(t)
        {
            return false;
        }
        true
    }
}

fn lower(args: &Args<'_>, key: &str) -> Result<Option<String>> {
    Ok(args
        .opt_str(key)?
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty()))
}

fn tx_number(args: &Args<'_>, key: &str) -> Result<Option<u64>> {
    match args.0.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| JigError::invalid(tr!(es: "'{key}' inválido", en: "invalid '{key}'"))),
        Some(Value::String(s)) => {
            s.trim()
                .trim_start_matches('@')
                .parse()
                .map(Some)
                .map_err(|_| {
                    JigError::invalid(tr!(
                es: "'{key}' inválido: {s}; usa un número @N",
                en: "invalid '{key}': {s}; use an @N number"))
                })
        }
        Some(_) => Err(JigError::invalid(
            tr!(es: "'{key}' inválido", en: "invalid '{key}'"),
        )),
    }
}

impl Project {
    /// `log` with a cursor and every filter combinable: `before`/`after` (exclusive `@N`),
    /// `from`/`to` (inclusive), `order` (`desc`, the default, or `asc`), `limit`, `path`, `agent`,
    /// `human`, `task` and `text` (case-insensitive substrings), `kind` (`land`, `revert`,
    /// `import`), `since`/`until` (`2h`, `@N` or milliseconds) and `count` (the total of matches).
    ///
    /// `next_before` (descending) or `next_after` (ascending) is the cursor to pass back for the
    /// next page, `null` when there is nothing more. A page examines at most [`SCAN_BUDGET`]
    /// records; when a sparse filter exhausts it the answer says `truncated` and its cursor
    /// continues from where it stopped.
    pub(crate) fn log_query(&self, args: &Args<'_>, seen: &mut Origins) -> Result<Value> {
        let tip = self.store.tip().0;
        let (mut floor_tx, mut floor_ms) = (0, 0);
        match args.opt_str("since")?.map(parse_since).transpose()? {
            Some(Since::Tx(n)) => floor_tx = n,
            Some(Since::Ms(ms)) => floor_ms = ms,
            None => {}
        }
        let (mut ceil_tx, mut ceil_ms) = (u64::MAX, u64::MAX);
        match args.opt_str("until")?.map(parse_since).transpose()? {
            Some(Since::Tx(n)) => ceil_tx = n,
            Some(Since::Ms(ms)) => ceil_ms = ms,
            None => {}
        }
        let mut lo = tx_number(args, "from")?.unwrap_or(1).max(floor_tx).max(1);
        let mut hi = tx_number(args, "to")?.unwrap_or(tip).min(tip).min(ceil_tx);
        if let Some(a) = tx_number(args, "after")? {
            lo = lo.max(a.saturating_add(1));
        }
        if let Some(b) = tx_number(args, "before")? {
            hi = hi.min(b.saturating_sub(1));
        }
        let desc = match args.opt_str("order")? {
            None | Some("desc") => true,
            Some("asc") => false,
            Some(other) => {
                return Err(JigError::invalid(tr!(
                        es: "order {other:?}: usa \"desc\" o \"asc\"",
                        en: "order {other:?}: use \"desc\" or \"asc\""
                )));
            }
        };
        let kind = lower(args, "kind")?;
        if let Some(k) = &kind
            && !["land", "revert", "import"].contains(&k.as_str())
        {
            return Err(JigError::invalid(tr!(
                    es: "kind {k:?}: usa land, revert o import",
                    en: "kind {k:?}: use land, revert or import"
            )));
        }
        let q = Query {
            lo,
            hi,
            desc,
            limit: args.opt_u64("limit")?.unwrap_or(20).clamp(1, PAGE_CAP) as usize,
            path: args
                .opt_str("path")?
                .map(|p| RelPath::new(p.trim_start_matches("./")))
                .transpose()?,
            agent: args.opt_str("agent")?.map(str::to_string),
            human: args.opt_str("human")?.map(str::to_string),
            responsible: args.opt_str("responsible")?.map(str::to_string),
            task: lower(args, "task")?,
            kind,
            text: lower(args, "text")?,
            floor_ms,
            ceil_ms,
            count: args.flag("count"),
            public: args.flag("public_view"),
        };
        let public = q.public;
        let mut privacy = public.then(|| self.privacy()).transpose()?;
        let mut candidates = self.candidates(&q)?;
        // A public reader does not ask about people (it would confirm a guess) nor about sub-agents:
        // the answer is the one for a value nothing matches.
        if public
            && (q.human.is_some()
                || q.responsible.is_some()
                || q.agent.as_deref().is_some_and(|a| a.contains('/')))
        {
            candidates.clear();
        }
        if let (Some(privacy), Some(path)) = (&privacy, &q.path)
            && privacy.hidden_today(path.as_str())
        {
            candidates.clear();
        }
        // The range, by binary search over the sorted candidates.
        let start = candidates.partition_point(|t| *t < q.lo);
        let end = candidates.partition_point(|t| *t <= q.hi);
        candidates = candidates[start..end.max(start)].to_vec();
        if q.desc {
            candidates.reverse();
        }

        let mut records: Vec<(TxRecord, usize)> = Vec::new();
        let mut more = false;
        let mut truncated = false;
        let mut last_examined = None;
        for (examined, tx) in candidates.iter().enumerate() {
            if examined >= SCAN_BUDGET {
                truncated = true;
                more = true;
                break;
            }
            last_examined = Some(*tx);
            if !self.passes(&q, *tx)? {
                continue;
            }
            // One match beyond the page only says there is more: it is not read whole, unless
            // whether it counts for a public reader depends on its changes.
            if records.len() == q.limit && !(public && q.path.is_some()) {
                more = true;
                break;
            }
            let (r, files) = self.listed_change(*tx, privacy.as_mut(), q.path.as_ref())?;
            if public && q.path.is_some() && r.changes.is_empty() {
                continue;
            }
            if records.len() == q.limit {
                more = true;
                break;
            }
            records.push((r, files));
        }
        let cursor = if truncated {
            last_examined
        } else {
            records.last().map(|(r, _)| r.id.0)
        }
        .filter(|_| more);
        let counts = self.post_notes().counts()?;
        for (record, _) in &records {
            note_origin(seen, record);
        }
        let mut out = json!({
            "project": self.name,
            "tip": tip,
            "order": if q.desc { "desc" } else { "asc" },
            "records": records.iter().map(|(r, files)| {
                let mut s = crate::read::summary_of(r, *files);
                s["post_notes"] = json!(counts.get(&r.id.0).copied().unwrap_or(0));
                s
            }).collect::<Vec<_>>(),
            "more": more,
            "truncated": truncated,
            "next_before": if q.desc { json!(cursor) } else { Value::Null },
            "next_after": if q.desc { Value::Null } else { json!(cursor) },
        });
        if q.count {
            out["total_matching"] = self.count_matching(&q, &candidates, privacy.as_mut())?;
        }
        Ok(out)
    }

    /// Whether the change `tx` passes the filters of `q`, without reading its changes.
    fn passes(&self, q: &Query, tx: u64) -> Result<bool> {
        Ok(!q.narrows() || q.matches(&*self.store.record_about(TxId(tx))?))
    }

    /// The changes worth examining for `q`, ascending: the ones that touched the path and/or were
    /// made by the agent when the index knows them, every change otherwise.
    fn candidates(&self, q: &Query) -> Result<Vec<u64>> {
        let tip = self.store.tip().0;
        let mut list = self.with_index(|ix| {
            let by_path = q.path.as_ref().map(|p| ix.touching(p.as_str()));
            let by_agent = q.agent.as_ref().map(|a| ix.by_agent(a));
            match (by_path, by_agent) {
                (Some(p), Some(a)) => {
                    let a: std::collections::BTreeSet<u64> = a.into_iter().collect();
                    p.into_iter().filter(|t| a.contains(t)).collect()
                }
                (Some(p), None) => p,
                (None, Some(a)) => a,
                (None, None) => (1..=tip).collect(),
            }
        })?;
        list.sort_unstable();
        list.dedup();
        Ok(list)
    }

    fn count_matching(
        &self,
        q: &Query,
        candidates: &[u64],
        mut privacy: Option<&mut crate::read::Privacy<'_>>,
    ) -> Result<Value> {
        let mut total = 0u64;
        // For a directory, a public reader counts only the changes it can see something of.
        let directory = match &q.path {
            Some(path) if q.public => self.changes_of(path.as_str())?.is_empty(),
            _ => false,
        };
        for (i, tx) in candidates.iter().enumerate() {
            // A public reader counting along a path gets the scan budget of the records.
            let budget = if q.public && q.path.is_some() {
                SCAN_BUDGET
            } else {
                COUNT_BUDGET
            };
            if i >= budget {
                return Ok(json!({"at_least": total}));
            }
            if let (Some(privacy), Some(path)) = (privacy.as_deref_mut(), &q.path)
                && privacy.hides(*tx, path.as_str())?
            {
                continue;
            }
            if directory && let (Some(privacy), Some(path)) = (privacy.as_deref_mut(), &q.path) {
                let mut r = self.store.record(TxId(*tx))?;
                privacy.strip(&mut r)?;
                if !r
                    .changes
                    .iter()
                    .any(|c| super::at_or_below(c.path.as_str(), path.as_str()))
                {
                    continue;
                }
            }
            if self.passes(q, *tx)? {
                total += 1;
            }
        }
        Ok(json!(total))
    }

    /// `tree(path?, tx?)`: the entries of one folder of the tree of `tx` (the tip by default; the
    /// root without `path`), each with its kind, size, mode, content hash and the change that
    /// touched it last (for a folder, the last change that touched anything below it).
    /// `limit` and `after` ask for a page: the entries whose name sorts after `after`, at most
    /// `limit`, plus `total` (all of the folder) and `next` (`null` on the last page).
    pub(crate) fn tree_op(
        &self,
        path: Option<&str>,
        tx: Option<u64>,
        limit: Option<u64>,
        after: Option<&str>,
        public: bool,
    ) -> Result<Value> {
        let paged = limit.is_some() || after.is_some();
        let limit = limit.map(list_limit).transpose()?;
        if let Some(name) = after
            && (matches!(name, "" | "." | "..") || name.contains(['/', '\0']))
        {
            return Err(JigError::invalid(
                msg!(
                    es: "el argumento 'after' es el nombre de una entrada, sin '/'",
                    en: "the 'after' argument is the name of an entry, without '/'"
                )
                .get(),
            ));
        }
        let at = self.tx_id(tx)?;
        let dir = path
            .unwrap_or("")
            .trim_matches('/')
            .trim_start_matches("./");
        let dir = if dir == "." { "" } else { dir };
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            RelPath::new(dir)?;
            format!("{dir}/")
        };
        let hidden = self.hidden_from(public, &[Some(at.0)])?;
        let manifest = hidden.tree_shared(self.store.manifest_at(at)?);
        if !dir.is_empty() {
            let here = RelPath::new(dir)?;
            if let Some(e) = manifest.get(&here)
                && !matches!(e.kind, EntryKind::Dir)
            {
                return Err(JigError::invalid(tr!(
                        es: "{dir} no es una carpeta en {at}; jig cat la lee",
                        en: "{dir} is not a folder at {at}; jig cat reads it"
                ))
                .with_next(format!("jig cat {dir}")));
            }
        }
        let found = folder_entries(&manifest.entries, &prefix)?;
        if found.is_empty() && !dir.is_empty() && manifest.get(&RelPath::new(dir)?).is_none() {
            return Err(JigError::not_found(
                tr!(es: "{dir} no existe en {at}", en: "{dir} does not exist at {at}"),
            ));
        }
        let start = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut rest = found.range::<str, _>((start, Bound::Unbounded));
        let page: BTreeMap<&str, &TreeSlot> = rest
            .by_ref()
            .take(limit.unwrap_or(usize::MAX))
            .map(|(name, slot)| (*name, slot))
            .collect();
        let next = rest.next().and(page.keys().next_back().copied());
        let last: HashMap<&str, u64> = self.with_index(|ix| {
            let mut last = HashMap::new();
            for (key, txs) in &ix.paths {
                if hidden.hides(key) {
                    continue;
                }
                let Some(rest) = key.strip_prefix(prefix.as_str()) else {
                    continue;
                };
                let name = rest.split('/').next().unwrap_or(rest);
                let Some((&name, _)) = page.get_key_value(name) else {
                    continue;
                };
                let txs = txs.as_slice();
                let upto = txs.partition_point(|t| u64::from(*t) <= at.0);
                if upto == 0 {
                    continue;
                }
                let t = u64::from(txs[upto - 1]);
                let slot = last.entry(name).or_insert(0u64);
                *slot = (*slot).max(t);
            }
            last
        })?;
        let entries: Vec<Value> = page
            .iter()
            .map(|(name, (kind, size, mode, hash, files))| {
                let mut e = json!({
                    "name": name,
                    "path": format!("{prefix}{name}"),
                    "kind": kind,
                    "size": size,
                    "mode": mode.map(|m| format!("{m:04o}")),
                    "hash": hash,
                    "last_tx": last.get(*name),
                });
                if *kind == "dir" {
                    e["files"] = json!(files);
                }
                e
            })
            .collect();
        let mut out = json!({
            "project": self.name,
            "tx": at.0,
            "path": dir,
            "entries": entries,
        });
        if paged {
            out["total"] = json!(found.len());
            out["next"] = json!(next);
        }
        Ok(out)
    }

    /// `blame(path, tx?)`: who wrote every line of a file as of `tx` (the tip by default), as
    /// contiguous ranges with the change that introduced them, who made it and why.
    ///
    /// The answer for a `(tx, path)` is immutable, so it is remembered. Renames are not followed:
    /// a delete and a later add start the history over (as in `why`), unless `follow_renames` is set:
    /// then a change that renamed the file (the rule of `diff`: identical content or at least 50 % of
    /// the lines) hands the walk to the old path, and `renamed_from` lists the paths it went through.
    pub(crate) fn blame_file(
        &self,
        path: &str,
        tx: Option<u64>,
        follow_renames: bool,
        public: bool,
    ) -> Result<Value> {
        let at = self.tx_id(tx)?;
        let rel = RelPath::new(path.trim_start_matches("./"))?;
        let hidden = self.hidden_from(public, &[Some(at.0)])?;
        let key = (at.0, rel.as_str().to_string(), follow_renames);
        // What a public reader is told also depends on the rules of each older change: such an
        // answer is neither taken from the memory nor kept in it.
        let mut privacy = public.then(|| self.privacy()).transpose()?;
        // The changes made while the file was private: they place lines and are not named.
        let mut concealed = std::collections::HashSet::new();
        if !public && let Some(hit) = self.dossier.kept_blame(&key) {
            return Ok(hit);
        }
        let manifest = hidden.tree_shared(self.store.manifest_at(at)?);
        let entry = manifest.get(&rel).ok_or_else(|| {
            JigError::not_found(tr!(
                    es: "{rel} no existe en {at}; jig log {rel} dice qué cambios la tocaron",
                    en: "{rel} does not exist at {at}; jig log {rel} shows which changes touched it"
            ))
        })?;
        if !matches!(entry.kind, EntryKind::File { .. }) {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(
                    es: "{rel} no es un archivo: no tiene líneas que atribuir",
                    en: "{rel} is not a file: it has no lines to attribute"),
            )
            .with_details(json!({"reason": "not_a_file"})));
        }
        if entry.size > BLAME_MAX_BYTES {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(
                        es: "{rel} pesa {} bytes; la atribución por línea llega a {BLAME_MAX_BYTES}",
                        en: "{rel} is {} bytes; line attribution goes up to {BLAME_MAX_BYTES}",
                    entry.size
                ),
            )
            .with_details(
                json!({"reason": "too_big", "size": entry.size, "limit": BLAME_MAX_BYTES}),
            ));
        }
        let current = self.store.read(&entry.hash)?;
        if current[..current.len().min(8192)].contains(&0) {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                tr!(
                    es: "{rel} es binario: no tiene líneas que atribuir",
                    en: "{rel} is binary: it has no lines to attribute"),
            )
            .with_details(json!({"reason": "binary"})));
        }
        let mut renamed_from: Vec<String> = Vec::new();
        let mut walking = rel.clone();
        let changes_upto = |path: &RelPath, upto: u64| -> Result<Vec<u64>> {
            let mut txs = self.changes_of(path.as_str())?;
            txs.retain(|t| *t <= upto);
            Ok(txs)
        };
        let mut pending = changes_upto(&walking, at.0)?;
        let owner = {
            // Newest first: each change that touched the file, with the content it started from,
            // which is read only while some line is still to be placed.
            let mut next = || -> Result<Option<(u64, Option<jig_types::Hash>)>> {
                while let Some(t) = pending.pop() {
                    let r = self
                        .store
                        .record_picked(TxId(t), |p| p == walking.as_str())?;
                    let Some(change) = r.changes.first() else {
                        continue;
                    };
                    if let Some(privacy) = &mut privacy
                        && privacy.hides(t, walking.as_str())?
                    {
                        concealed.insert(t);
                    }
                    let before = match &change.op {
                        ChangeOp::Add(_) => {
                            // Born by a rename: what it had before is the old file, and the walk
                            // goes on there. Finding it takes the whole change.
                            let whole = follow_renames
                                .then(|| self.store.record(TxId(t)))
                                .transpose()?;
                            let source = whole
                                .and_then(|w| self.rename_source(&w.changes, walking.as_str()))
                                .filter(|(old, _)| !hidden.hides(old))
                                .filter(|(old, _)| {
                                    privacy
                                        .as_mut()
                                        .is_none_or(|p| !p.hides(t - 1, old).unwrap_or(true))
                                })
                                .filter(|_| renamed_from.len() < MAX_RENAME_HOPS);
                            match source {
                                Some((old_path, old)) => {
                                    walking = RelPath::new(&old_path)?;
                                    renamed_from.push(old_path);
                                    pending = changes_upto(&walking, t - 1)?;
                                    Some(old.hash)
                                }
                                None => None,
                            }
                        }
                        ChangeOp::Modify { from, .. } => Some(from.hash),
                        // A delete between two lives of the file: the live one starts at the next add.
                        ChangeOp::Delete(_) => continue,
                    };
                    return Ok(Some((t, before)));
                }
                Ok(None)
            };
            let mut history = std::iter::from_fn(|| next().transpose());
            let steps = history.by_ref().map(|step| {
                let (tx, before) = step?;
                let before = before.map(|h| self.store.read(&h)).transpose()?;
                Ok::<_, JigError>(blame::Step { tx, before })
            });
            let owner = blame::owners(&current, steps)?;
            // `renamed_from` says every path the file went through, however soon the lines ran out.
            if follow_renames {
                for rest in history {
                    rest?;
                }
            }
            owner
        };
        let mut ranges: Vec<Value> = Vec::new();
        let mut infos: std::collections::HashMap<u64, Value> = std::collections::HashMap::new();
        let mut line = 0usize;
        while line < owner.len() {
            let who = owner[line];
            let mut end = line;
            while end + 1 < owner.len() && owner[end + 1] == who {
                end += 1;
            }
            let mut range = match who {
                Some(t) if concealed.contains(&t) => json!({"tx": null}),
                Some(t) => {
                    if let std::collections::hash_map::Entry::Vacant(slot) = infos.entry(t) {
                        let r = self.store.record_picked(TxId(t), |_| false)?;
                        slot.insert(json!({
                            "tx": t,
                            "agent": r.author.agent,
                            "model": r.author.model,
                            "human": r.author.human,
                            "responsible": r.author.responsible,
                            "merged_by": r.dossier.evidence.as_ref().and_then(|e| e.merged_by.as_deref()),
                            "task": r.task,
                            "motive": crate::dossier::brief(&r.motive),
                            "time_unix_ms": r.time_unix_ms,
                        }));
                    }
                    infos[&t].clone()
                }
                None => json!({"tx": null}),
            };
            range["from"] = json!(line + 1);
            range["to"] = json!(end + 1);
            ranges.push(range);
            line = end + 1;
        }
        let out = json!({
            "project": self.name,
            "path": rel.as_str(),
            "tx": at.0,
            "content_hash": entry.hash,
            "lines": owner.len(),
            "ranges": ranges,
            "truncated": false,
            "follow_renames": follow_renames,
            "renamed_from": renamed_from,
        });
        if !public {
            let mut cache = super::lock(&self.dossier.blame_cache);
            if cache.len() >= BLAME_CACHE {
                cache.clear();
            }
            cache.insert(key, (out.clone(), std::time::Instant::now()));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::summary;
    use crate::server::Server;
    use jig_types::Hash;

    /// The direct way: every entry of the tree, one name copied for each.
    fn direct(entries: &BTreeMap<RelPath, Entry>, prefix: &str) -> BTreeMap<String, TreeSlot> {
        let mut found: BTreeMap<String, TreeSlot> = BTreeMap::new();
        for (p, e) in entries {
            let Some(rest) = p.as_str().strip_prefix(prefix) else {
                continue;
            };
            match rest.split_once('/') {
                Some((name, _)) => {
                    let slot = found
                        .entry(name.to_string())
                        .or_insert(("dir", 0, None, None, 0));
                    slot.1 += e.size;
                    if !matches!(e.kind, EntryKind::Dir) {
                        slot.4 += 1;
                    }
                }
                None => {
                    let kind = match e.kind {
                        EntryKind::File { .. } => "file",
                        EntryKind::Symlink => "symlink",
                        EntryKind::Dir => "dir",
                    };
                    let hash = (kind != "dir").then_some(e.hash);
                    let slot = found
                        .entry(rest.to_string())
                        .or_insert((kind, 0, None, None, 0));
                    *slot = (kind, e.size, e.file_mode(), hash, slot.4);
                }
            }
        }
        found
    }

    #[test]
    fn a_folder_reads_as_when_the_whole_tree_is_walked() {
        let file = EntryKind::File { executable: false };
        let paths = [
            ("a/b", file),
            ("a/c/d", EntryKind::Symlink),
            ("a/c/e", file),
            ("a/empty", EntryKind::Dir),
            ("a-b/x", file),
            ("a-b/y/z", file),
            ("a.txt", file),
            ("a0", file),
            ("ab/a/b", file),
            ("empty", EntryKind::Dir),
            ("\u{f1}/n", file),
            ("z", EntryKind::File { executable: true }),
        ];
        let entries: BTreeMap<RelPath, Entry> = paths
            .iter()
            .enumerate()
            .map(|(i, (path, kind))| {
                let entry = Entry {
                    mode: None,
                    kind: *kind,
                    hash: Hash([i as u8; 32]),
                    size: i as u64 + 1,
                };
                (RelPath::new(path).unwrap(), entry)
            })
            .collect();
        let prefixes = [
            "",
            "a/",
            "a-b/",
            "a-b/y/",
            "a/c/",
            "ab/",
            "a/empty/",
            "empty/",
            "no/",
            "a.txt/",
            "\u{f1}/",
            "n\u{303}/",
        ];
        for prefix in prefixes {
            let found: BTreeMap<String, TreeSlot> = folder_entries(&entries, prefix)
                .unwrap()
                .into_iter()
                .map(|(name, slot)| (name.to_string(), slot))
                .collect();
            assert_eq!(found, direct(&entries, prefix), "{prefix:?}");
        }
        assert_eq!(folder_entries(&entries, "").unwrap().len(), 8);
    }

    fn ask(server: &Server, op: &str, args: Value) -> Value {
        let answer = server.handle_value(json!({"id": op, "op": op, "args": args}));
        assert_eq!(answer["ok"], true, "{answer}");
        answer["result"].clone()
    }

    fn query(project: &Project, args: Value) -> Value {
        project
            .log_query(&Args(&args), &mut Origins::new())
            .unwrap()
    }

    #[test]
    fn a_directory_lists_what_touched_below_it_and_tells_the_public_nothing_hidden() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("jig.toml"),
            "[export]\nprivate = [\"mix/hidden*\"]\n",
        )
        .unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        ask(
            &server,
            "import",
            json!({"project": "demo", "dir": src.path()}),
        );
        for path in ["mix/hidden.txt", "mix/deep/shown.txt", "mixed.txt"] {
            ask(
                &server,
                "land",
                json!({"project": "demo", "motive": path, "agent": "a", "files": [{"path": path, "content": "x\n"}]}),
            );
        }
        let project = server.project("demo").unwrap();
        // @2 is the hidden file, @3 the shown one, @4 a name that only starts alike.
        for (public, expected) in [(false, vec![3, 2]), (true, vec![3])] {
            let got = query(
                &project,
                json!({"path": "mix", "count": true, "public_view": public}),
            );
            let txs: Vec<u64> = (got["records"].as_array().unwrap().iter())
                .map(|r| r["tx"].as_u64().unwrap())
                .collect();
            assert_eq!(txs, expected, "{got}");
            assert_eq!(got["total_matching"], expected.len(), "{got}");
        }
    }

    /// What a search answers against what reading every record whole says, and what asking again
    /// reads from disk.
    #[test]
    fn a_search_answers_as_reading_every_record_and_reads_them_once() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("jig.toml"),
            "[export]\nprivate = [\"secret/**\"]\n",
        )
        .unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        ask(
            &server,
            "import",
            json!({"project": "demo", "dir": src.path()}),
        );
        for n in 0..12 {
            let motive = match n % 3 {
                0 => format!("fix the Needle {n}"),
                1 => format!("write to someone@example.com {n}"),
                _ => format!("other {n}"),
            };
            let mut files = vec![json!({"path": format!("f{n}.txt"), "content": "x\n"})];
            if n % 2 == 0 {
                files.push(json!({"path": format!("secret/s{n}"), "content": "y\n"}));
            }
            ask(
                &server,
                "land",
                json!({"project": "demo", "motive": motive, "agent": "a", "files": files}),
            );
        }
        let project = server.project("demo").unwrap();
        let whole = project.store.records(..).unwrap();

        for public in [false, true] {
            for text in [
                None,
                Some("needle"),
                Some("example.com"),
                Some("nothing says this"),
            ] {
                for limit in [2, 100] {
                    let mut expected: Vec<TxRecord> = whole
                        .iter()
                        .rev()
                        .filter(|r| {
                            text.is_none_or(|t| {
                                [&r.motive, &r.task].iter().any(|said| {
                                    let said = if public {
                                        crate::redact::emails(said)
                                    } else {
                                        said.to_string()
                                    };
                                    said.to_lowercase().contains(t)
                                })
                            })
                        })
                        .cloned()
                        .collect();
                    let total = expected.len();
                    expected.truncate(limit);
                    let args = json!({"text": text, "limit": limit, "count": true, "public_view": public, "order": "desc"});
                    let answer = query(&project, args.clone());
                    let said = format!("{args}");
                    assert_eq!(answer["total_matching"], total, "{said}");
                    assert_eq!(answer["more"], total > limit, "{said}");
                    let got = answer["records"].as_array().unwrap();
                    assert_eq!(got.len(), expected.len(), "{said}");
                    for (got, mut r) in got.iter().zip(expected) {
                        if public {
                            r.changes
                                .retain(|c| !c.path.as_str().starts_with("secret/"));
                        }
                        let mut want = summary(&r);
                        want["post_notes"] = json!(0);
                        assert_eq!(*got, want, "{said}");
                    }
                    let whole_reads = project.store.record_reads();
                    let about_reads = project.store.about_reads();
                    let again = query(&project, args);
                    assert_eq!(again, answer, "{said}");
                    assert_eq!(project.store.about_reads(), about_reads, "{said}");
                    assert_eq!(
                        project.store.record_reads() - whole_reads,
                        got.len() as u64,
                        "{said}"
                    );
                }
            }
        }

        // `health` needs the tip's time only.
        let reads = project.store.record_reads();
        let health = ask(&server, "health", json!({}));
        assert!(health["projects"][0]["tip_age_s"].is_u64(), "{health}");
        assert_eq!(project.store.record_reads(), reads);
    }

    /// `cargo test --release -p jig-server --lib history_search_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "bench"]
    fn history_search_bench() {
        use jig_types::{Author, Change, Manifest};
        use std::time::Instant;

        const CHANGES: u64 = 5236;
        const FILES: u64 = 10_058;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let store = jig_store::Store::create(home.path(), "demo").unwrap();
        let manifest = store.put_manifest(&Manifest::new()).unwrap();
        let entry = |n: u64| Entry {
            kind: EntryKind::File { executable: false },
            hash: Hash([(n % 251) as u8; 32]),
            size: 1000 + n,
            mode: None,
        };
        let path = |n: u64| {
            RelPath::new(&format!("crates/part-{}/src/module/file_{n}.rs", n % 40)).unwrap()
        };
        let record = |id: u64, changes: Vec<Change>| TxRecord {
            id: TxId(id),
            parent: TxId(id - 1),
            manifest,
            changes,
            kind: TxKind::Land,
            motive: format!(
                "change {id}: {}",
                "why it was done, in a sentence. ".repeat(8)
            ),
            task: format!("task number {id}"),
            author: Author {
                agent: "agent".into(),
                model: Some("model".into()),
                human: Some("someone".into()),
                responsible: None,
            },
            folder: None,
            time_unix_ms: id,
            dossier: Default::default(),
            by_verifier: false,
        };
        let everything = |id| {
            record(
                id,
                (0..FILES)
                    .map(|n| Change {
                        path: path(n),
                        op: ChangeOp::Add(entry(n)),
                    })
                    .collect(),
            )
        };
        store.append_unsynced(&everything(1)).unwrap();
        for id in 2..CHANGES {
            let changes = (0..1 + id % 7)
                .map(|n| Change {
                    path: path((id * 13 + n) % FILES),
                    op: ChangeOp::Modify {
                        from: entry(id),
                        to: entry(id + 1),
                    },
                })
                .collect();
            store.append_unsynced(&record(id, changes)).unwrap();
        }
        // The worst tip there is: one that touches every file.
        store.append_unsynced(&everything(CHANGES)).unwrap();
        store.sync_log().unwrap();
        drop(store);

        let median = |mut run: Box<dyn FnMut() + '_>| {
            let mut times: Vec<f64> = (0..9)
                .map(|_| {
                    let at = Instant::now();
                    run();
                    at.elapsed().as_secs_f64() * 1000.0
                })
                .collect();
            times.sort_by(f64::total_cmp);
            times[times.len() / 2]
        };
        let server = Server::open(home.path(), work.path()).unwrap();
        let project = server.project("demo").unwrap();
        let tip = project.store.tip();
        let old = median(Box::new(|| {
            std::hint::black_box(project.store.record(tip).unwrap().time_unix_ms);
        }));
        let at = Instant::now();
        project.store.record_head(tip).unwrap();
        let first = at.elapsed().as_secs_f64() * 1000.0;
        let health = median(Box::new(|| {
            ask(&server, "health", json!({}));
        }));
        println!(
            "tip of {FILES} files: record {old:.3} ms; record_head first {first:.3} ms; health now {health:.3} ms"
        );

        let needle = "nothing says this";
        let old = median(Box::new(|| {
            for n in (1..=tip.0).rev() {
                let r = project.store.record(TxId(n)).unwrap();
                std::hint::black_box(
                    r.motive.to_lowercase().contains(needle)
                        || r.task.to_lowercase().contains(needle),
                );
            }
        }));
        let at = Instant::now();
        query(&project, json!({"text": needle}));
        let cold = at.elapsed().as_secs_f64() * 1000.0;
        let warm = median(Box::new(|| {
            query(&project, json!({"text": needle}));
        }));
        let hits = median(Box::new(|| {
            query(&project, json!({"text": "change 4", "count": true}));
        }));
        let public = median(Box::new(|| {
            query(&project, json!({"text": needle, "public_view": true}));
        }));
        println!(
            "search {} changes: old {old:.2} ms; new cold {cold:.2} ms, warm {warm:.2} ms, with hits and count {hits:.2} ms, public {public:.2} ms",
            tip.0
        );
    }
}
