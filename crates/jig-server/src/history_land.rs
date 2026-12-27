//! A history that enters as many `@N` without going through the batch queue, one commit at a
//! time: only the tree of the commit before and the records are kept, so the memory does not grow
//! with the length of the history. All of it enters with one write, or none does.

use jig_types::tr;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use jig_store::Store;
use jig_types::{Author, Change, ChangeOp, Manifest, NameIndex, TxKind, TxRecord};

use super::*;
use crate::CONFIG_FILE;
use crate::dossier::GateEvidence;
use crate::inline_land::{InlineFile, applied, check_sent_keeping, refuse_over_quota};
use crate::util::{busy, now_ms};

/// When a commit was made, as its committer says; now for one that says none, or a later one.
fn commit_time(committer: &str) -> u64 {
    let said = crate::gitbridge::ident_seconds(committer).saturating_mul(1000);
    match said {
        0 => now_ms(),
        said => said.min(now_ms()),
    }
}

/// What the walk of a history leaves for the write.
struct Chain {
    records: Vec<TxRecord>,
    /// Each commit, with its place among the records if it changed something.
    queued: Vec<(String, Option<usize>)>,
    touched: BTreeSet<RelPath>,
    /// Keeps `gc` off what the records name until they are written.
    _pins: Vec<Pinned>,
}

/// The checks of a history that look at a whole tree, asked of what each commit changes. Where one
/// of them could refuse, the whole check is run and says it, so the refusals are the same.
pub(crate) struct Watched {
    names: NameIndex,
    /// The ignore rules of the tree, until a commit changes one of them.
    pub(crate) rules: Option<jig_scan::TreeRules>,
}

impl Watched {
    pub(crate) fn of(tree: &Manifest) -> Watched {
        Watched {
            names: NameIndex::of(tree),
            rules: None,
        }
    }

    /// `next` is the tree before with `files` applied: fails if one of them left a path both a file
    /// and a directory.
    pub(crate) fn check_clashes(next: &Manifest, files: &[InlineFile]) -> Result<()> {
        match next.clashes_at(files.iter().map(|f| &f.path)) {
            true => next.validate(),
            false => Ok(()),
        }
    }

    /// [`Manifest::check_new_names`] of `next` after `old`, which differ in `mine`.
    pub(crate) fn check_names(
        &mut self,
        old: &Manifest,
        next: &Manifest,
        mine: &[Change],
    ) -> Result<()> {
        let removed = (mine.iter())
            .filter(|c| matches!(c.op, ChangeOp::Delete(_)))
            .map(|c| &c.path);
        let added = (mine.iter())
            .filter(|c| matches!(c.op, ChangeOp::Add(_)))
            .map(|c| &c.path);
        match self.names.apply(removed, added) {
            true => next.check_new_names(old),
            false => Ok(()),
        }
    }
}

/// [`Project::check_land_size`], which reads the whole base, only for a change that brings in more
/// than the cap even counting what the base already holds.
pub(crate) fn check_land_size(project: &Project, base: &Manifest, mine: &[Change]) -> Result<()> {
    let brought: u64 = (mine.iter())
        .filter_map(|c| match &c.op {
            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e.size),
            ChangeOp::Delete(_) => None,
        })
        .sum();
    match brought > project.land_max.load(Ordering::Relaxed) {
        true => project.check_land_size(base, mine),
        false => Ok(()),
    }
}

/// How many other changes of its history a card links one by one.
const LINKED: usize = 32;

impl Server {
    /// Whether no command of the project would have to look at a history before it enters.
    pub(crate) fn enters_without_gate(&self, project: &Project) -> Result<bool> {
        let cfg = project.tip_state()?.2;
        Ok(project.exec_off().is_some()
            || (cfg.commands.check.is_none()
                && cfg.zone_list()?.iter().all(|z| z.command.is_none())))
    }

    // lang:begin
    /// The same as [`Server::land_bundle`] for a history of several changes with no gate to run.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn land_chain(
        &self,
        args: &Args<'_>,
        project: &Project,
        mut tip: TxId,
        head: &str,
        steps: &[Step],
        deadline: Instant,
        keep_author: bool,
    ) -> Result<Value> {
        let sizes: Vec<usize> = (steps.iter())
            .filter(|s| !s.files.is_empty())
            .map(|s| s.files.len())
            .collect();
        let charge = crate::identity_caps::charge(project.base_name(), &sizes)?;
        let batch_id = project.batcher.next_batch_id();
        for _ in 0..8 {
            let chain =
                self.chain_records(args, project, tip, steps, deadline, keep_author, batch_id)?;
            // Held until a record names what the chain stored: `gc` waits.
            let gate = project.ext.gate.enter();
            let entered = project.commit_chain(&chain.records)?;
            drop(gate);
            match entered {
                None => {
                    charge.keep();
                    project.announce_chain(&chain.records, batch_id);
                    return Ok(chain_reply(project, head, chain));
                }
                // Something else entered meanwhile: the same work again over it, unless it
                // wrote where this history writes.
                Some(now) => {
                    for n in tip.0 + 1..=now.0 {
                        let entered = project.store.record(TxId(n))?;
                        if entered
                            .changes
                            .iter()
                            .any(|c| chain.touched.contains(&c.path))
                        {
                            return Err(crate::history::non_fast_forward(now));
                        }
                    }
                    tip = now;
                }
            }
        }
        Err(busy(
            tr!(es: "el tronco avanzó demasiado rápido para confirmar el cambio; vuelve a intentarlo", en: "the trunk moved too fast to confirm the change; try again"),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn chain_records(
        &self,
        args: &Args<'_>,
        project: &Project,
        tip: TxId,
        steps: &[Step],
        deadline: Instant,
        keep_author: bool,
        batch_id: u64,
    ) -> Result<Chain> {
        let responsible = crate::caller::responsible_of(args)?;
        let (_, tip_manifest, cfg) = project.tip_state()?;
        if responsible.is_none() && cfg.project.require_responsible {
            return Err(JigError::forbidden(
                tr!(es: "este proyecto exige un responsable del agente ([project] require_responsible) y esta identidad no lo tiene", en: "this project requires the agent to have a responsible ([project] require_responsible) and this identity has none"),
                "responsible",
                &tr!(es: "declara JIG_RESPONSIBLE=<id> (o --responsible <id>), o entra con un token que lleve la reclamación responsible", en: "declare JIG_RESPONSIBLE=<id> (or --responsible <id>), or come in with a token that carries the responsible claim"),
            ));
        }
        let declared = |key: &str| -> Result<Option<String>> {
            Ok(args
                .opt_str(key)?
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string))
        };
        let (agent, model, human) = (declared("agent")?, declared("model")?, declared("human")?);
        let store: &Store = &project.store;
        let changing = steps.iter().filter(|s| !s.files.is_empty()).count();
        let exec_off = project.exec_off().filter(|_| cfg.commands.check.is_some());
        let gate_evidence = GateEvidence {
            exec_off,
            ..Default::default()
        };
        let mut chain = Chain {
            records: Vec::with_capacity(changing),
            queued: Vec::with_capacity(steps.len()),
            touched: BTreeSet::new(),
            _pins: Vec::with_capacity(changing),
        };
        let mut old = (*tip_manifest).clone();
        // The manifest each commit's one is kept as changes against.
        let previous = match tip.0 {
            0 => None,
            _ => Some(store.record(tip)?.manifest),
        };
        let mut manifests = store.manifest_chain(previous.as_ref(), &old)?;
        let mut watched = Watched::of(&old);
        for step in steps {
            let sha = step.commit.sha.clone();
            if step.files.is_empty() {
                chain.queued.push((sha, None));
                continue;
            }
            let wrap = |e: JigError| not_entered(&step.commit.sha, 0, e);
            check_deadline(Some(deadline)).map_err(wrap)?;
            crate::writer::Writer::current()
                .check_token()
                .map_err(wrap)?;
            let gate = project.ext.gate.enter();
            let (extras, motive) = step_extras(&step.commit, step.merged.clone(), keep_author);
            refuse_over_quota(project, &step.files).map_err(wrap)?;
            let next = applied(store, &old, &step.files).map_err(wrap)?;
            Watched::check_clashes(&next, &step.files).map_err(wrap)?;
            check_sent_keeping(project, &next, &step.files, &mut watched.rules).map_err(wrap)?;
            let mine = diff(&old, &next);
            watched.check_names(&old, &next, &mine).map_err(wrap)?;
            if mine.is_empty() {
                chain.queued.push((sha, None));
                continue;
            }
            let settings = &cfg.land;
            let mut warnings =
                crate::landfilter::screen(store, settings, project.widens_filter(), &mine)
                    .map_err(wrap)?;
            // The `[scan]` of the destination, on the contents as they would enter, as `land` does.
            warnings.extend(
                crate::landfilter::secret_gate(project, &cfg, &mine, &[], &[]).map_err(wrap)?,
            );
            check_land_size(project, &old, &mine).map_err(wrap)?;
            store.check_new_entries(&mine).map_err(wrap)?;
            if mine.iter().any(|c| !matches!(c.op, ChangeOp::Delete(_))) {
                project.check_quota().map_err(wrap)?;
            }
            crate::land::guard_mass_delete(
                &mine,
                old.len(),
                settings,
                args.flag("allow_mass_delete"),
            )
            .map_err(wrap)?;
            if mine.iter().any(|c| {
                c.path.as_str() == CONFIG_FILE || jig_scan::RULE_FILES.contains(&c.path.file_name())
            }) {
                crate::land::validate_config_change(store, &next, &old).map_err(wrap)?;
            }
            let mut dossier = project.prepare_dossier(&extras).map_err(wrap)?;
            if !warnings.is_empty() {
                let codes = warnings.iter().filter_map(|w| {
                    let code = w["code"].as_str()?;
                    Some(match w["path"].as_str() {
                        Some(path) => format!("{code}: {path}"),
                        None => code.to_string(),
                    })
                });
                dossier
                    .evidence
                    .get_or_insert_with(Default::default)
                    .warnings = codes.collect();
            }
            let uploader = Author {
                agent: agent.clone().unwrap_or_else(|| "agent".into()),
                model: model.clone(),
                human: extras.author.clone().or_else(|| human.clone()),
                responsible: responsible.clone(),
            };
            let author = match keep_author {
                true => uploader,
                false => crate::gitbridge::author_for(&dossier, uploader),
            };
            let held = project.hold_reasons(&old, &next, &mine, None, &motive);
            if !held.map_err(wrap)?.is_empty() {
                return Err(wrap(
                    JigError::new(
                        ErrorCode::Conflict,
                        tr!(es: "toca algo que pide la aprobación de una persona y una subida de historia no puede esperarla: entra ese cambio con jig land", en: "it touches something that needs a person’s approval and a history upload cannot wait for it: land that change with jig land"),
                    )
                    .with_details(json!({"reason": "needs_approval"})).with_next("jig land"),
                ));
            }
            let manifest = store
                .put_in_chain(&mut manifests, &next, &mine)
                .map_err(wrap)?;
            let place = chain.records.len();
            let id = TxId(tip.0 + 1 + place as u64);
            let linked: Vec<u64> = match changing <= LINKED {
                true => (1..=changing as u64).map(|j| tip.0 + j).collect(),
                false => Vec::new(),
            };
            let mut dossier = crate::dossier::final_dossier(
                &dossier,
                &gate_evidence,
                None,
                &linked,
                batch_id,
                id.0,
            );
            if let Some(evidence) = &mut dossier.evidence {
                evidence.batch_size = u32::try_from(changing).unwrap_or(u32::MAX);
            }
            chain._pins.push(
                project.pin(
                    (mine.iter())
                        .filter_map(|c| match &c.op {
                            ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } => Some(e.hash),
                            ChangeOp::Delete(_) => None,
                        })
                        .chain([manifest])
                        .chain(dossier.notes),
                ),
            );
            drop(gate);
            chain.touched.extend(mine.iter().map(|c| c.path.clone()));
            chain.records.push(TxRecord {
                by_verifier: false,
                id,
                parent: TxId(id.0 - 1),
                manifest,
                changes: mine,
                kind: TxKind::Land,
                motive,
                task: extras.record_task.clone().unwrap_or_default(),
                author: crate::batch::recorded_author(&author),
                folder: None,
                time_unix_ms: commit_time(&step.commit.committer),
                dossier,
            });
            chain.queued.push((sha, Some(place)));
            old = next;
        }
        // Once for the whole history, what was asked commit by commit of the changes.
        old.check_new_names(&tip_manifest)?;
        store.close_chain(&manifests, &old)?;
        store.sync_blobs()?;
        Ok(chain)
    }
    // lang:end
}

fn chain_reply(project: &Project, head: &str, chain: Chain) -> Value {
    let entered: Vec<Value> = (chain.queued.iter())
        .map(|(sha, at)| match at {
            Some(at) => json!({"commit": sha, "tx": chain.records[*at].id.0}),
            None => json!({"commit": sha, "tx": null, "skipped": "sin cambios"}),
        })
        .collect();
    let tx = project.store.tip().0;
    json!({"project": project.name, "tx": tx, "commits": entered.len(), "head": head,
           "up_to_date": false, "entered": entered})
}
