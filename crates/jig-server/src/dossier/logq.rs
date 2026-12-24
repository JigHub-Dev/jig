//! Questions of a web: the trunk's log with a cursor and filters that combine (P4.4) and the
//! attribution of a whole file in one call (P4.2).

use std::ops::Bound;

use jig_types::{ChangeOp, EntryKind, ErrorCode, JigError, RelPath, TxId, TxKind, TxRecord};
use serde_json::{Value, json};

use super::{Project, Since, blame, parse_since};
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
type TreeSlot = (
    &'static str,
    u64,
    Option<String>,
    Option<jig_types::Hash>,
    u64,
);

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
    fn matches(&self, r: &TxRecord) -> bool {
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
            .ok_or_else(|| JigError::invalid(format!("'{key}' inválido"))),
        Some(Value::String(s)) => s
            .trim()
            .trim_start_matches('@')
            .parse()
            .map(Some)
            .map_err(|_| JigError::invalid(format!("'{key}' inválido: {s}; usa un número @N"))),
        Some(_) => Err(JigError::invalid(format!("'{key}' inválido"))),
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
    pub(crate) fn log_query(&self, args: &Args<'_>) -> Result<Value> {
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
                return Err(JigError::invalid(format!(
                    "order {other:?}: usa \"desc\" o \"asc\""
                )));
            }
        };
        let kind = lower(args, "kind")?;
        if let Some(k) = &kind
            && !["land", "revert", "import"].contains(&k.as_str())
        {
            return Err(JigError::invalid(format!(
                "kind {k:?}: usa land, revert o import"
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

        let mut records: Vec<TxRecord> = Vec::new();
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
            let mut r = self.store.record(TxId(*tx))?;
            if !q.matches(&r) {
                continue;
            }
            if let Some(privacy) = &mut privacy {
                privacy.strip(&mut r)?;
            }
            if public
                && let Some(path) = &q.path
                && !r.changes.iter().any(|c| c.path == *path)
            {
                continue;
            }
            if records.len() == q.limit {
                more = true;
                break;
            }
            records.push(r);
        }
        let cursor = if truncated {
            last_examined
        } else {
            records.last().map(|r| r.id.0)
        }
        .filter(|_| more);
        let counts = self.post_notes().counts()?;
        let mut out = json!({
            "project": self.name,
            "tip": tip,
            "order": if q.desc { "desc" } else { "asc" },
            "records": records.iter().map(|r| {
                let mut s = crate::read::summary(r);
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

    /// The changes worth examining for `q`, ascending: the ones that touched the path and/or were
    /// made by the agent when the index knows them, every change otherwise.
    fn candidates(&self, q: &Query) -> Result<Vec<u64>> {
        let tip = self.store.tip().0;
        let mut list = self.with_index(|ix| {
            let by_path = q
                .path
                .as_ref()
                .map(|p| ix.paths.get(p.as_str()).cloned().unwrap_or_default());
            let by_agent = q
                .agent
                .as_ref()
                .map(|a| ix.agents.get(a).cloned().unwrap_or_default());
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
            if q.matches(&self.store.record(TxId(*tx))?) {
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
                "el argumento 'after' es el nombre de una entrada, sin '/'",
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
                return Err(JigError::invalid(format!(
                    "{dir} no es una carpeta en {at}; jig cat la lee"
                )));
            }
        }
        // name -> (kind, size, mode, hash, files below)
        let mut found: std::collections::BTreeMap<String, TreeSlot> =
            std::collections::BTreeMap::new();
        for (p, e) in &manifest.entries {
            let Some(rest) = p.as_str().strip_prefix(prefix.as_str()) else {
                continue;
            };
            if rest.is_empty() {
                continue;
            }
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
                    let (kind, mode) = match e.kind {
                        EntryKind::File { .. } => {
                            ("file", e.file_mode().map(|m| format!("{m:04o}")))
                        }
                        EntryKind::Symlink => ("symlink", None),
                        EntryKind::Dir => ("dir", None),
                    };
                    let hash = (kind != "dir").then_some(e.hash);
                    let slot = found
                        .entry(rest.to_string())
                        .or_insert((kind, 0, None, None, 0));
                    *slot = (kind, e.size, mode, hash, slot.4);
                }
            }
        }
        if found.is_empty() && !dir.is_empty() && manifest.get(&RelPath::new(dir)?).is_none() {
            return Err(JigError::not_found(format!("{dir} no existe en {at}")));
        }
        let start = after.map_or(Bound::Unbounded, Bound::Excluded);
        let mut rest = found.range::<str, _>((start, Bound::Unbounded));
        let page: std::collections::BTreeMap<&str, &TreeSlot> = rest
            .by_ref()
            .take(limit.unwrap_or(usize::MAX))
            .map(|(name, slot)| (name.as_str(), slot))
            .collect();
        let next = rest.next().and(page.keys().next_back().copied());
        let last: std::collections::HashMap<String, u64> = self.with_index(|ix| {
            let mut last = std::collections::HashMap::new();
            for (key, txs) in &ix.paths {
                if hidden.hides(key) {
                    continue;
                }
                let Some(rest) = key.strip_prefix(prefix.as_str()) else {
                    continue;
                };
                let name = rest.split('/').next().unwrap_or(rest);
                if name.is_empty() || !page.contains_key(name) {
                    continue;
                }
                let upto = txs.partition_point(|t| *t <= at.0);
                if upto == 0 {
                    continue;
                }
                let t = txs[upto - 1];
                let slot = last.entry(name.to_string()).or_insert(0u64);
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
                    "mode": mode,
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
            JigError::not_found(format!(
                "{rel} no existe en {at}; jig log --path {rel} dice qué cambios la tocaron"
            ))
        })?;
        if !matches!(entry.kind, EntryKind::File { .. }) {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                format!("{rel} no es un archivo: no tiene líneas que atribuir"),
            )
            .with_details(json!({"reason": "not_a_file"})));
        }
        if entry.size > BLAME_MAX_BYTES {
            return Err(JigError::new(
                ErrorCode::Unsupported,
                format!(
                    "{rel} pesa {} bytes; la atribución por línea llega a {BLAME_MAX_BYTES}",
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
                format!("{rel} es binario: no tiene líneas que atribuir"),
            )
            .with_details(json!({"reason": "binary"})));
        }
        let mut steps = Vec::new();
        let mut renamed_from: Vec<String> = Vec::new();
        let (mut walking, mut upto) = (rel.clone(), at.0);
        'path: loop {
            let txs: Vec<u64> = self
                .with_index(|ix| ix.paths.get(walking.as_str()).cloned().unwrap_or_default())?
                .into_iter()
                .filter(|t| *t <= upto)
                .collect();
            for t in txs.iter().rev() {
                let r = self.store.record(TxId(*t))?;
                let Some(change) = r.changes.iter().find(|c| c.path == walking) else {
                    continue;
                };
                if let Some(privacy) = &mut privacy
                    && privacy.hides(*t, walking.as_str())?
                {
                    concealed.insert(*t);
                }
                let before = match &change.op {
                    ChangeOp::Add(_) => {
                        // Born by a rename: what it had before is the old file, and the walk goes on there.
                        let source = follow_renames
                            .then(|| self.rename_source(&r.changes, walking.as_str()))
                            .flatten()
                            .filter(|(old, _)| !hidden.hides(old))
                            .filter(|(old, _)| {
                                privacy
                                    .as_mut()
                                    .is_none_or(|p| !p.hides(t - 1, old).unwrap_or(true))
                            })
                            .filter(|_| renamed_from.len() < MAX_RENAME_HOPS);
                        match source {
                            Some((old_path, old)) => {
                                steps.push(blame::Step {
                                    tx: *t,
                                    before: Some(self.store.read(&old.hash)?),
                                });
                                renamed_from.push(old_path.clone());
                                walking = RelPath::new(&old_path)?;
                                upto = t - 1;
                                continue 'path;
                            }
                            None => None,
                        }
                    }
                    ChangeOp::Modify { from, .. } => Some(self.store.read(&from.hash)?),
                    // A delete between two lives of the file: the live one starts at the next add.
                    ChangeOp::Delete(_) => continue,
                };
                steps.push(blame::Step { tx: *t, before });
            }
            break;
        }
        let owner = blame::owners(&current, &steps);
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
                        let r = self.store.record(TxId(t))?;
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
