//! `push_state` and `push_apply`: the history of a jig project arriving from another jig server, with
//! each change under its own `@N`. The files travel as contents of the waiting room of a history; a
//! file of records (one per `@N`, a "ficha") says what each change was and carries its manifest.
//! Nothing runs here, and nobody is who the origin says: the author is who uploads.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use jig_store::Store;
use jig_types::{
    Author, Change, ChangeOp, Dossier, EntryKind, ErrorCode, Hash, JigError, Manifest, TxId,
    TxRecord,
};
use serde_json::{Value, json};

#[path = "history_push_check.rs"]
mod push_check;
#[path = "history_push_link.rs"]
mod push_link;
use push_check::{Ficha, bad_ficha, fichas};
pub(crate) use push_link::{LINK_FILE, dir_of as link_dir, receive_only};
use push_link::{Linked, dir_of, link, linked, untouched};

use super::{newest_git, pack, refused, uploaded};
use crate::project::Project;
use crate::server::Server;
use crate::util::{Args, Result};

const NOT_PUBLISHED: &str = "no publicado";

fn invalid(reason: &str, message: impl Into<String>) -> JigError {
    refused(ErrorCode::InvalidArgument, reason, message)
}

fn conflict(reason: &str, message: impl Into<String>) -> JigError {
    refused(ErrorCode::Conflict, reason, message)
}

fn behind(pushed_up_to: u64) -> JigError {
    JigError::new(
        ErrorCode::Conflict,
        format!("lo subido no sigue a lo que hay aquí (llega a @{pushed_up_to})"),
    )
    .with_details(json!({"reason": "non_fast_forward", "pushed_up_to": pushed_up_to}))
}

/// Packs the contents waiting in `room` into `store`, as `pack_contents` does for a project.
fn pack_waiting(store: &Store, room: &Path, hashes: &[Hash]) -> Result<()> {
    store.mark_packs_allowed()?;
    let blobs = store.blobs();
    let mut series = blobs.series()?;
    for hash in hashes {
        if blobs.contains(hash) {
            continue;
        }
        let Some((content, _)) = pack::waiting_content(store, room, hash, u8::MAX)? else {
            continue;
        };
        match pack::record_of(room, hash) {
            Some(record) => series.add_record(*hash, record, content)?,
            None => {
                series.add(content)?;
            }
        }
    }
    series.publish()
}

/// What an apply reads of the request and builds in `store`.
struct Upload<'a> {
    store: &'a Store,
    room: &'a Path,
    author_of: &'a dyn Fn(String, Option<String>) -> Author,
}

impl Upload<'_> {
    /// The records of `fichas`, which follow the tree `tip`: their manifests rebuilt and checked,
    /// their changes derived here and their contents stored.
    fn records(
        &self,
        server: &Server,
        fichas: Vec<Ficha>,
        tip: Manifest,
        tip_hash: Option<Hash>,
        deadline: Instant,
    ) -> Result<Vec<TxRecord>> {
        let caps = server.intake.tree_caps();
        let mut previous = std::sync::Arc::new(tip);
        let mut previous_hash = tip_hash;
        let mut built = Vec::with_capacity(fichas.len());
        let mut wanted: Vec<(Hash, u64)> = Vec::new();
        let mut seen = HashSet::new();
        let mut changed = 0u64;
        for (at, ficha) in fichas.into_iter().enumerate() {
            crate::landfilter::check_deadline(Some(deadline))?;
            let line = at + 1;
            let (hash, tree, changes) =
                push_check::tree(self.store, &ficha, &previous, previous_hash)?;
            for change in &changes {
                if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &change.op {
                    if change.path.reaches_git() || jig_types::secret_like(change.path.as_str()) {
                        return Err(bad_ficha(line, "lleva una ruta que no puede entrar"));
                    }
                    match e.kind {
                        EntryKind::File { .. } => {
                            if seen.insert(e.hash) {
                                wanted.push((e.hash, e.size));
                            }
                        }
                        EntryKind::Dir => {
                            self.store.put_bytes(b"")?;
                        }
                        EntryKind::Symlink => {
                            return Err(bad_ficha(line, "lleva un enlace simbólico"));
                        }
                    }
                }
            }
            changed = changed.saturating_add(changes.len() as u64);
            caps.check_commit(tree.len() as u64)?;
            caps.check_total(changed)?;
            built.push((ficha, hash, changes));
            previous = tree;
            previous_hash = Some(hash);
        }
        let hashes: Vec<Hash> = wanted.iter().map(|(h, _)| *h).collect();
        pack_waiting(self.store, self.room, &hashes)?;
        let missing: Vec<String> = (hashes.iter())
            .filter(|h| !self.store.blobs().contains(h))
            .map(Hash::to_hex)
            .take(100)
            .collect();
        if !missing.is_empty() {
            return Err(
                JigError::new(ErrorCode::NotFound, "faltan contenidos: súbelos y repite")
                    .with_details(json!({"reason": "unknown_blob", "missing": missing})),
            );
        }
        for (hash, size) in wanted {
            if self.store.blobs().read_verified(&hash)?.len() as u64 != size {
                return Err(invalid(
                    "manifest_mismatch",
                    "un tamaño del manifiesto no es el del contenido",
                ));
            }
        }
        built
            .into_iter()
            .map(|(ficha, manifest, changes)| self.record(ficha, manifest, changes))
            .collect()
    }

    fn record(&self, ficha: Ficha, manifest: Hash, changes: Vec<Change>) -> Result<TxRecord> {
        let text = |t: Option<String>, lacking: &str| {
            t.filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| lacking.to_string())
        };
        let notes = match ficha.notes {
            Some(notes) => Some(notes),
            None => (ficha.omitted.iter().any(|o| o == "notes"))
                .then(|| "nota no publicada".to_string()),
        };
        let stored = match &notes {
            Some(notes) => Some(self.store.put_bytes(notes.as_bytes())?),
            None => None,
        };
        let declared = ficha
            .declared_origin
            .map(serde_json::to_value)
            .transpose()?;
        Ok(TxRecord {
            id: TxId(ficha.n),
            parent: TxId(ficha.parent),
            manifest,
            changes,
            kind: ficha.kind,
            motive: text(ficha.reason, "motivo no publicado"),
            task: text(ficha.task, NOT_PUBLISHED),
            author: (self.author_of)(text(ficha.agent, NOT_PUBLISHED), ficha.model),
            folder: None,
            time_unix_ms: ficha.date,
            dossier: Dossier {
                notes: stored,
                notes_bytes: notes.map_or(0, |n| n.len() as u64),
                links: ficha.links.unwrap_or_default(),
                declared_origin: declared,
                omitted: ficha.omitted,
                ..Dossier::default()
            },
            by_verifier: false,
        })
    }
}

impl Server {
    /// The apply of `push_apply`, with its turn taken. `room` holds the file of fichas `hash` and the
    /// contents; what it used is added to `named`.
    pub(super) fn apply_push(
        &self,
        request_id: &str,
        args: &Args<'_>,
        project: Option<&Project>,
        room: &Path,
        hash: &Hash,
        named: &mut Vec<Hash>,
    ) -> Result<Value> {
        let name = args.str("project")?;
        let origin = args.str("linked_origin")?;
        if origin.is_empty() || origin.len() > 64 {
            return Err(JigError::invalid("'linked_origin' no es un identificador"));
        }
        let rules = args.opt_str("rules")?.unwrap_or("").to_string();
        if rules.len() > 128 {
            return Err(JigError::invalid("'rules' no es una huella"));
        }
        let expected = args.opt_u64("expect_pushed_up_to")?.unwrap_or(0);
        let linked = match project {
            Some(p) => linked(&dir_of(p))?,
            None => None,
        };
        let mut replace = false;
        match (&linked, project) {
            (Some(l), _) if l.linked_origin != origin => {
                return Err(conflict("origin_mismatch", "enlazado a otro origen"));
            }
            (None, Some(p)) => {
                if newest_git(p)?.is_some() {
                    return Err(conflict(
                        "from_git",
                        "el destino se importó de otro formato y no admite subidas",
                    ));
                }
                if !(args.flag("replace_initial") && untouched(p)?) {
                    return Err(conflict(
                        "not_linked_or_empty",
                        "el destino no está enlazado ni es un proyecto recién creado",
                    ));
                }
                replace = true;
            }
            _ => {}
        }
        let after = linked.as_ref().map_or(0, |l| l.pushed_up_to);
        if expected != after {
            return Err(behind(after));
        }
        // A project that receives its first push stops running commands with it; any other one
        // that runs them takes no push.
        let mut runs = false;
        if let Some(p) = project {
            p.ensure_open()?;
            runs = jig_store::read_server_exec(&dir_of(p)) == Some(true);
            if runs && !replace {
                return Err(conflict("server_exec_on", "apaga antes server_exec"));
            }
        }
        let text = match project {
            Some(p) => uploaded(&p.store, room, hash)?,
            None => pack::whole(room, hash)
                .filter(|b| Hash::of(b) == *hash)
                .ok_or_else(|| {
                    refused(
                        ErrorCode::NotFound,
                        "unknown_blob",
                        "falta el archivo de fichas",
                    )
                })?,
        };
        let fichas = fichas(&text, after)?;
        for ficha in &fichas {
            if (ficha.declared_origin.as_ref()).is_some_and(|o| o.project_id != origin) {
                return Err(conflict("origin_mismatch", "una ficha declara otro origen"));
            }
        }
        let count = fichas.len() as u64;
        if count == 0 {
            return match &linked {
                Some(_) => Ok(json!({"project": name, "tx": after, "created": null,
                                     "pushed_up_to": after, "up_to_date": true})),
                None => Err(invalid("bad_ficha", "no hay ninguna ficha")),
            };
        }
        let pushed = Linked {
            linked_origin: origin.to_string(),
            pushed_up_to: after + count,
            rules,
        };
        let mut response = json!({"project": name, "tx": after + count,
            "created": {"from": after + 1, "to": after + count},
            "pushed_up_to": after + count, "up_to_date": false});
        if replace || project.is_none() {
            response["server_exec_disabled"] = json!(true);
        }
        let human = super::declared(args, "human")?;
        let responsible = crate::caller::responsible_of(args)?;
        let author_of = move |agent: String, model: Option<String>| Author {
            agent,
            model,
            human: human.clone(),
            responsible: responsible.clone(),
        };
        let deadline = Instant::now() + Duration::from_secs(self.intake.import_timeout_s);
        named.extend(
            fichas
                .iter()
                .filter_map(|f| Hash::from_hex(&f.manifest).ok()),
        );
        let mut used = |records: &[TxRecord]| {
            named.extend(
                records
                    .iter()
                    .flat_map(|r| &r.changes)
                    .filter_map(|c| match &c.op {
                        ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e.hash),
                        ChangeOp::Delete(_) => None,
                    }),
            );
        };
        let Some(project) = project else {
            self.imports.begin(name)?;
            let outcome = (|| {
                let staged = Store::stage(&self.home, name)?;
                let staging = staged.dir().to_path_buf();
                let built = self.prepare_new(&staged, args).and_then(|slot| {
                    let upload = Upload {
                        store: &staged,
                        room,
                        author_of: &author_of,
                    };
                    let records = upload.records(self, fichas, Manifest::new(), None, deadline)?;
                    used(&records);
                    for record in &records {
                        staged.append_unsynced(record)?;
                    }
                    staged.sync_blobs()?;
                    staged.sync_log()?;
                    jig_store::write_server_exec(staged.dir(), false, false)?;
                    link(staged.dir(), &pushed)?;
                    Ok(slot)
                });
                match built {
                    Ok(_slot) => self.publish_import(request_id, name, staged, response.clone()),
                    Err(e) => {
                        drop(staged);
                        let _ = std::fs::remove_dir_all(&staging);
                        Err(e)
                    }
                }
            })();
            self.imports.finish(name, &outcome);
            return outcome;
        };
        let tip = project.store.tip();
        let (tree, tree_hash) = if replace || tip.0 == 0 {
            (Manifest::new(), None)
        } else {
            (
                project.store.manifest(tip)?,
                Some(project.store.record(tip)?.manifest),
            )
        };
        if !replace && tip.0 != after {
            return Err(behind(after));
        }
        let upload = Upload {
            store: &project.store,
            room,
            author_of: &author_of,
        };
        let _gate = project.ext.gate.enter();
        let records = upload.records(self, fichas, tree, tree_hash, deadline)?;
        used(&records);
        crate::writer::Writer::current()
            .admit_paths(records.iter().flat_map(|r| &r.changes).map(|c| &c.path))?;
        // Off before anything enters: a death between the steps leaves nothing that runs.
        if runs {
            project.set_server_exec(false)?;
        }
        let entered = match replace {
            true => project.store.replace_initial(&records),
            false => project.store.append_history(&records),
        }
        .map_err(JigError::from)
        .and_then(|()| link(&dir_of(project), &pushed));
        if let Err(e) = entered {
            if runs {
                project.set_server_exec(true)?;
            }
            return Err(e);
        }
        Ok(response)
    }
}

#[cfg(test)]
#[path = "history_push_tests.rs"]
mod tests;
