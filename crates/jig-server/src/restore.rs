//! `restore_paths`: some files or folders of a snapshot back into a work folder, and nothing else.

// lang:file

use jig_types::{JigError, PhotoId, RelPath, msg, name_key, tr};
use serde_json::{Value, json};

use crate::card::PendingApply;
use crate::project::Project;
use crate::util::Result;

/// How many paths of each list the answer names.
const LISTED: usize = 1000;

impl Project {
    /// Leaves each of `paths` as snapshot `photo_id` holds it, after a safety photo. Under a folder,
    /// what was added since goes too, except what the snapshot's own rules ignore. Every path is
    /// checked before anything is written, and a write cut short is finished by the next operation
    /// on the folder, as that of a `sync` is.
    pub fn restore_paths(
        &self,
        folder: &str,
        caller: Option<&str>,
        photo_id: u64,
        paths: &[String],
    ) -> Result<Value> {
        if paths.is_empty() {
            return Err(JigError::invalid(
                msg!(es: "di qué traer: jig undo <foto> <ruta>...", en: "say what to bring back: jig undo <snapshot> <path>...").get(),
            ));
        }
        self.with_folder(folder, |ctx| {
            ctx.check_owner(caller)?;
            ctx.require_busy()?;
            let target = (ctx.card.photos.iter())
                .find(|p| p.id == PhotoId(photo_id))
                .map(|p| p.manifest)
                .ok_or_else(|| {
                    JigError::not_found(tr!(es: "la carpeta {} no tiene la foto {photo_id}", en: "folder {} has no snapshot {photo_id}",
                        ctx.card.id
                    ))
                    .with_details(json!({"next": msg!(es: "jig photos lista las fotos de tu carpeta", en: "jig photos lists your folder’s snapshots").get()}))
                })?;
            let wanted = self.store.read_manifest(&target)?;
            let folds = ctx.folds();
            // Where the disk folds names, both spellings are one file.
            let key = |p: &RelPath| match folds {
                true => name_key(p.as_str()),
                false => p.as_str().to_string(),
            };
            let covers = |named: &RelPath, path: &RelPath| {
                key(path)
                    .strip_prefix(&key(named))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            let mut named = Vec::new();
            for raw in paths {
                let trimmed = raw.trim_start_matches("./").trim_end_matches('/');
                if trimmed.is_empty() || trimmed == "." {
                    return Err(JigError::invalid(tr!(es: "esa ruta es la carpeta entera: para volver entera a la foto usa jig undo {photo_id}", en: "that path is the whole folder: to take all of it back to the snapshot use jig undo {photo_id}"
                    )));
                }
                let name = ctx.inside(raw)?;
                if !wanted.entries.keys().any(|p| covers(&name, p)) {
                    return Err(JigError::not_found(tr!(es: "{name} no estaba en la foto {photo_id}: no se cambió nada", en: "{name} was not in snapshot {photo_id}: nothing was changed"
                    ))
                    .with_details(json!({"reason": "not_in_snapshot", "path": name.as_str()})));
                }
                named.push(name);
            }
            let covered = |p: &RelPath| named.iter().any(|n| covers(n, p));
            let safety = ctx.photo("undo")?;
            let mut rules = ctx.tree_rules(&wanted)?;
            let mut to = safety.manifest.clone();
            let mut ignored: Vec<String> = Vec::new();
            to.entries.retain(|path, _| {
                if !covered(path) || wanted.entries.contains_key(path) {
                    return true;
                }
                // The snapshot could not hold it: it is not something added since.
                let kept = rules.is_ignored(path);
                if kept {
                    ignored.push(path.as_str().to_string());
                }
                kept
            });
            for (path, entry) in wanted.entries.iter().filter(|(p, _)| covered(p)) {
                to.entries.insert(path.clone(), *entry);
            }
            to.prune_dirs();
            if let Err(e) = to.validate() {
                return Err(JigError::invalid(tr!(es: "no se puede traer solo eso: una ruta es archivo en la foto y carpeta en la tuya, o al revés ({}). Nombra la ruta que la contiene", en: "that cannot be brought back on its own: a path is a file in the snapshot and a folder in yours, or the other way round ({}). Name the path that contains it",
                    e.message
                )));
            }
            let mut out = jig_scan::ApplyOutcome::default();
            if to.entries != safety.manifest.entries {
                // Refused before the intent is saved: a saved one is retried until it succeeds.
                jig_scan::check_writable(&ctx.path(), &to)?;
                ctx.check_respelling(&ctx.base()?, &to)?;
                let pending = PendingApply {
                    from: self.store.put_manifest(&safety.manifest)?,
                    to: self.store.put_manifest(&to)?,
                    base: ctx.card.base,
                    base_tx: ctx.card.base_tx,
                    marked: None,
                    graft: None,
                };
                self.store.sync_blobs()?;
                ctx.card.pending = Some(pending.clone());
                ctx.save()?;
                crate::util::crash_point("restore_intent");
                out = ctx.finish_pending(&pending)?;
                ctx.forget_marks_undone(&out.written, &to);
                ctx.card
                    .marked
                    .retain(|m| !out.deleted.iter().any(|p| p.as_str() == m.path));
                ctx.save()?;
            }
            let skipped: Vec<&str> = (out.skipped_dirty.iter())
                .chain(&out.skipped_ignored)
                .map(RelPath::as_str)
                .collect();
            let listed = |all: &[RelPath]| -> Vec<String> {
                all.iter().take(LISTED).map(|p| p.as_str().to_string()).collect()
            };
            Ok(json!({
                "folder": ctx.card.id,
                "photo": photo_id,
                "written": listed(&out.written),
                "written_total": out.written.len(),
                "deleted": listed(&out.deleted),
                "deleted_total": out.deleted.len(),
                "safety_photo": safety.id.0,
                "ignored": ignored,
                "skipped": skipped,
            }))
        })
    }
}
