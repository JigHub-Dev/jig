//! The server's side of the runners (P16 §2.2): the operations a `jig runner` calls. The queue and its
//! rules are `jig_runner::queue`; here are who may ask, what may be downloaded and whose signature counts.
//! A runner is identified by its token (`request.runner`, written by the network transport).

// lang:file

use jig_types::{msg, tr};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jig_fs::{WriteOptions, write_atomic};
use jig_net::runner::{Beat, BlobChunk, Claim, Claimed, Lease, RunnerHost, RunnerId};
use jig_runner::exec::Task;
use jig_runner::queue::{
    ID_SEPARATOR, JobResult, JobSpec, Org, RunnerCard, Who, key_id, runner_key,
};
use jig_store::{read_revoked, seen_file, write_revoked};
use jig_types::{ErrorCode, Hash, JigError, Manifest, ResponsibleKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::organization::no_group_hint;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// The longest `runner_claim` waits for a job.
const MAX_WAIT_MS: u64 = 25_000;
/// Most bytes of content one `blob_get` answers.
const BLOB_PAGE: usize = 3 * 1024 * 1024;

/// Who is calling, as its token says.
struct Identity {
    id: String,
    jkt: Option<String>,
    issuer: String,
    /// The whole identity (`sub`, issuer, key): what a lease belongs to.
    holder: String,
    scopes: Vec<String>,
    group: Option<String>,
    card: RunnerCard,
    owners: Vec<String>,
    org_owner: Option<String>,
    org: Option<Org>,
}

impl Identity {
    /// Its issuer and `sub`.
    fn holder_key(&self) -> String {
        runner_key(&self.issuer, &self.id)
    }
}

fn identity(who: &RunnerId) -> Identity {
    let id = who.sub.clone();
    let jkt = who.jkt.clone();
    let issuer = who.issuer.clone();
    let holder =
        [id.as_str(), &issuer, jkt.as_deref().unwrap_or_default()].join(&ID_SEPARATOR.to_string());
    // The token's own word, compared as it is: never composed, never read.
    let group = who.group.clone();
    let card = RunnerCard {
        issuer: (!issuer.is_empty()).then(|| issuer.clone()),
        name: who.name.clone(),
        group: group.clone(),
        registered_by: who.human.clone(),
    };
    let kind = (who.responsible_kind.as_deref()).and_then(ResponsibleKind::parse);
    let org = (who.responsible.as_deref())
        // Only an object says a kind, so only one can be an organization's.
        .filter(|id| kind == Some(ResponsibleKind::Org) && !id.is_empty() && !issuer.is_empty())
        .map(|id| Org {
            issuer: issuer.clone(),
            responsible: id.to_string(),
        });
    let name = |value: &Option<String>| {
        // Spelling does not make two people out of one.
        value
            .as_deref()
            .map(|owner| owner.trim().to_lowercase())
            .filter(|owner| !owner.is_empty())
    };
    let responsible = name(&who.responsible);
    // A person is their id (a name can change) and also their name (a token may carry no id): two
    // runners that share either are one person's.
    let mut human: Vec<String> = [name(&who.human_id), name(&who.human)]
        .into_iter()
        .flatten()
        .collect();
    human.dedup();
    // An organisation's runner with a person behind it is that person's: two people of one
    // organisation are two owners.
    let (owners, org_owner) = if kind == Some(ResponsibleKind::Org) && !human.is_empty() {
        (human, responsible)
    } else {
        (responsible.into_iter().chain(human).collect(), None)
    };
    Identity {
        id,
        jkt,
        issuer,
        holder,
        scopes: who.scopes.clone(),
        group,
        card,
        owners,
        org_owner,
        org,
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// Serializes the rewrites of the list of revoked runners.
pub(crate) static DENIED: Mutex<()> = Mutex::new(());

/// What `jigd` remembers of a runner that asked for work: what its tokens let it run.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    projects: BTreeSet<String>,
    /// Its token ran every project of the server, also the ones made later.
    #[serde(default)]
    all: bool,
}

/// Serializes the rewrites of `seen.json`.
static SEEN: Mutex<()> = Mutex::new(());

fn read_seen(server: &Server) -> Result<BTreeMap<String, Seen>> {
    match std::fs::read(seen_file(server.home())) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| JigError::corrupt(format!("projects/.runners/seen.json: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.into()),
    }
}

fn remember(server: &Server, id: &str, projects: &[String], all: bool) -> Result<()> {
    let _one = lock(&SEEN);
    let mut seen = read_seen(server)?;
    let mut now = seen.get(id).cloned().unwrap_or_default();
    now.projects.extend(projects.iter().cloned());
    now.all |= all;
    if seen.get(id) == Some(&now) {
        return Ok(());
    }
    seen.insert(id.to_string(), now);
    let file = seen_file(server.home());
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
        jig_fs::sync_dir(&server.home().join("projects"))?;
    }
    let durable = WriteOptions {
        durable: true,
        ..WriteOptions::default()
    };
    write_atomic(&file, &serde_json::to_vec(&seen)?, durable)?;
    Ok(())
}

/// Whether a token with `scopes` may revoke the runner seen as `seen`: it covers every project the
/// runner serves. One that covers none of them is told the runner does not exist.
fn may_revoke(scopes: &[String], id: &str, seen: Option<&Seen>) -> Result<()> {
    if crate::net::may_revoke_runners(scopes, None) {
        return Ok(());
    }
    let covers = |p: &String| crate::net::may_revoke_runners(scopes, Some(p));
    let Some(seen) = seen.filter(|s| s.projects.iter().any(covers)) else {
        return Err(unknown(id));
    };
    if seen.all || !seen.projects.iter().all(covers) {
        return Err(JigError::new(
            ErrorCode::Forbidden,
            msg!(
                es: "ese runner sirve proyectos que el token no cubre: hace falta el alcance runners en todos ellos",
                en: "that runner serves projects the token does not cover: the runners scope is needed on all of them"
            ).get(),
        )
        .with_details(json!({"reason": "scope", "needed": "all:runners"})));
    }
    Ok(())
}

/// What a revocation answers when it holds now but would not after a restart.
fn not_saved(error: JigError, requeued: usize) -> JigError {
    let message = tr!(
            es: "el runner quedó revocado en este servidor, pero la revocación NO se guardó y no sobrevivirá a un \
         reinicio: {}. Arregla projects/.runners/denied y repite la revocación",
            en: "the runner is revoked on this server, but the revocation was NOT saved and will not survive a restart: {}. Fix projects/.runners/denied and revoke again",
        error.message
    );
    JigError::new(error.code, message).with_details(
        json!({"reason": "revocation_not_saved", "applied": true, "requeued": requeued}),
    )
}

fn unknown(id: &str) -> JigError {
    JigError::not_found(tr!(
            es: "no hay ningún runner {id} (el id es el sub de su token, p. ej. runner:mini)",
            en: "there is no runner {id} (the id is its token's sub, e.g. runner:mini)"
    ))
}

impl Server {
    /// Puts back the revocations kept on disk (the server is opening).
    pub(crate) fn load_revoked_runners(&self) -> Result<()> {
        for key in read_revoked(self.home())? {
            match crate::token_revoke::parse_line(&key) {
                Some((sub, before)) => self.token_cutoffs.revoke(sub, before),
                None => {
                    self.runners.revoke(&key);
                }
            }
        }
        Ok(())
    }

    /// Whether some project of this server is of the group `own`. No group matches none.
    fn any_project_of(&self, own: Option<&str>) -> bool {
        own.is_some()
            && self
                .project_names()
                .iter()
                .any(|p| matches!(self.group_of_project(p), Ok(g) if g.as_deref() == own))
    }

    fn projects_without_group(&self) -> Vec<String> {
        let mut names = self.project_names();
        names.retain(|p| matches!(self.group_of_project(p), Ok(None)));
        names.sort();
        names
    }

    /// The projects no runner reaches by itself, when this server has runners at all.
    pub(crate) fn runner_group_warnings(&self) -> Vec<String> {
        if read_seen(self).is_ok_and(|seen| seen.is_empty()) {
            return Vec::new();
        }
        let without = self.projects_without_group();
        without.iter().map(|p| no_group_hint(p)).collect()
    }

    /// Whether this request may still touch a job of `project`: asked on every one, not only when the
    /// job was claimed.
    fn authorize_runner(&self, who: &Identity, project: &str) -> Result<()> {
        let refused = |why: &str, reason: &str| {
            Err(JigError::new(ErrorCode::Forbidden, why).with_details(json!({"reason": reason})))
        };
        if !crate::net::runner_may(&who.scopes, project) {
            return refused(
                msg!(
                    es: "el token no puede correr ese proyecto",
                    en: "the token cannot run that project"
                )
                .get(),
                "scope",
            );
        }
        let own = who.group.as_deref();
        if !self.runner_may_serve(&who.issuer, &who.id, own, project) {
            if matches!(self.group_of_project(project), Ok(None)) {
                return refused(&no_group_hint(project), "group");
            }
            return refused(
                msg!(
                    es: "el proyecto es de otro grupo y nadie ha admitido a este runner",
                    en: "the project belongs to another group and nobody has admitted this runner"
                )
                .get(),
                "group",
            );
        }
        Ok(())
    }

    /// [`Server::authorize_runner`] for the job `who` holds: a refusal also takes the job back.
    fn authorize_holder(
        &self,
        who: &Identity,
        project: &str,
        job_id: &str,
        lease: &str,
    ) -> Result<()> {
        self.authorize_runner(who, project)
            .inspect_err(|_| self.runners.release(job_id, lease))
    }

    /// The runner operations of the socket: the same reading and writing as over the network.
    pub(crate) fn runner_op(&self, op: &str, args: &Args<'_>) -> Result<Value> {
        let who = RunnerId::from_value(&args.0["runner"])?;
        jig_net::runner::answer(self, &who, op, args.0)
    }

    pub(crate) fn runner_list(&self, args: &Args<'_>) -> Result<Value> {
        // `only_group`: the transport's word for a caller that does not administer the server.
        let mine = args.opt_str("only_group")?;
        let theirs: Option<HashSet<String>> = mine.map(|mine| {
            self.project_names()
                .into_iter()
                .filter(|p| {
                    let group = self.group_of_project(p);
                    group.is_ok_and(|g| g.as_deref() == Some(mine))
                })
                .collect()
        });
        let visible = |p: &str| theirs.as_ref().is_none_or(|t| t.contains(p));
        // `reader_scopes`: the transport's word for a caller that does not read every project.
        let reader = args.0.get("reader_scopes").map(strings);
        let readable = |p: &str| {
            visible(p) && (reader.as_ref()).is_none_or(|scopes| crate::net::can_read(scopes, p))
        };
        let asked = args.opt_str("project")?;
        let (_, queued) = self.runners.list(asked, readable, now_ms());
        let (mut runners, _) = self.runners.list(asked, visible, now_ms());
        if let Some(mine) = mine {
            runners.retain_mut(|r| {
                r.projects.retain(|p| visible(p));
                r.group.as_deref() == Some(mine) || !r.projects.is_empty()
            });
        }
        let mut answer = json!({"runners": runners, "queued": queued});
        // Whoever administers the server is told which projects no runner reaches by itself.
        if mine.is_none() {
            let asked = args.opt_str("project")?;
            let without: Vec<String> = self
                .projects_without_group()
                .into_iter()
                .filter(|p| asked.is_none_or(|a| a == p))
                .collect();
            if !without.is_empty() {
                answer["hints"] =
                    json!(without.iter().map(|p| no_group_hint(p)).collect::<Vec<_>>());
                answer["without_group"] = json!(without);
            }
        }
        Ok(answer)
    }

    /// Whether `runner_revoke` named this runner: what whoever issues its tokens asks before giving
    /// it another. Without an issuer, a revocation of that `sub` under any one counts.
    pub(crate) fn runner_revoked(&self, args: &Args<'_>) -> Result<Value> {
        let id = args.str("id")?;
        let issuer = args.opt_str("issuer")?;
        if id.is_empty() || issuer == Some("") {
            return Err(JigError::invalid(
                msg!(es: "'id' o 'issuer' están vacíos", en: "'id' or 'issuer' is empty").get(),
            ));
        }
        let named = issuer.map(|issuer| runner_key(issuer, id));
        let revoked = self.runners.denied().iter().any(|key| match &named {
            Some(named) => key == id || key == named,
            None => key_id(key) == id,
        });
        Ok(json!({"revoked": revoked}))
    }

    pub(crate) fn runner_revoke(&self, args: &Args<'_>) -> Result<Value> {
        let id = args.str("id")?;
        let issuer = args.opt_str("issuer")?;
        // An empty one is a mistake, never "whatever the issuer".
        if issuer == Some("") {
            return Err(JigError::invalid(
                msg!(
                    es: "'issuer' está vacío: pon el iss del emisor, o no lo mandes",
                    en: "'issuer' is empty: give the issuer's iss, or leave it out"
                )
                .get(),
            ));
        }
        let issuer = issuer.unwrap_or_default();
        if id.chars().chain(issuer.chars()).any(char::is_control) {
            return Err(JigError::invalid(
                msg!(es: "id de runner inválido", en: "invalid runner id").get(),
            ));
        }
        // Without an issuer (the local socket) it names every runner of that `sub`.
        let key = runner_key(issuer, id);
        // Over the network the transport says what the token covers; the local socket is the owner.
        let revoker = args.0.get("revoker").map(|r| strings(&r["scopes"]));
        // Neither the owner nor a token for every project depends on what `seen.json` says.
        let global = revoker
            .as_ref()
            .is_none_or(|scopes| crate::net::may_revoke_runners(scopes, None));
        let (seen, unreadable) = match read_seen(self) {
            Ok(all) => {
                let mut seen: Option<Seen> = None;
                for (k, s) in all {
                    if k == key
                        || issuer.is_empty() && k.split(ID_SEPARATOR).next_back() == Some(id)
                    {
                        let sum = seen.get_or_insert_default();
                        sum.projects.extend(s.projects);
                        sum.all |= s.all;
                    }
                }
                (seen, false)
            }
            Err(_) if global => (None, true),
            Err(e) => return Err(e),
        };
        if let Some(scopes) = &revoker {
            may_revoke(scopes, id, seen.as_ref())?;
        }
        let _one = lock(&DENIED);
        let kept = read_revoked(self.home());
        // With what is only in memory because an earlier save failed: this save takes it along.
        let mut denied: BTreeSet<String> = self.runners.denied().into_iter().collect();
        if let Ok(kept) = &kept {
            denied.extend(kept.iter().cloned());
        }
        if seen.is_none() && !unreadable && kept.is_ok() && !denied.contains(&key) {
            return Err(unknown(id));
        }
        denied.insert(key.clone());
        // Saved before it is applied, and applied also when it could not be saved. A list that cannot
        // be read is not written over.
        let saved = kept.and_then(|_| write_revoked(self.home(), &denied));
        let requeued = self.runners.revoke(&key);
        saved.map_err(|e| not_saved(e, requeued))?;
        Ok(json!({"revoked": true, "requeued": requeued}))
    }
}

/// Who may ask what, what may be downloaded and whose signature counts.
impl RunnerHost for Server {
    type Job = JobSpec;
    type Report = JobResult;

    /// Through the same door as the socket: the activity log, the upkeep and the scrubbing of errors.
    fn run(&self, who: &RunnerId, op: &str, args: &Value, id: &Value) -> Value {
        // A runner's operations are of no project: none its arguments name is looked up
        // (`expect_project_id`, `@name`, the trunk), or a runner of one project would learn of another.
        let mut args = args.clone();
        if let Some(map) = args.as_object_mut() {
            let lookups = ["project", "folder", "expect_project_id", "trunk"];
            for key in crate::markers_ops::REF_KEYS.into_iter().chain(lookups) {
                map.remove(key);
            }
        }
        let mut response = self.handle_value(json!({
            "id": id, "op": op, "args": args, "runner": who.to_value(),
            "caller": {"id": who.sub, "act_as": []},
        }));
        if let Some(error) = response.get_mut("error") {
            self.scrub(error);
        }
        if let Some(result) = response.get_mut("result") {
            self.scrub_result(op, result);
        }
        response
    }

    fn claim(&self, who: &RunnerId, req: &Claim) -> Result<Claimed<JobSpec>> {
        let who = identity(who);
        let labels = &req.labels;
        let only = &req.projects;
        let allowed: Vec<String> = self
            .project_names()
            .into_iter()
            .filter(|p| crate::net::runner_may(&who.scopes, p))
            .collect();
        // What it holds of a project its token or group no longer reaches goes back.
        self.runners.release_runner(&who.holder_key(), |p| {
            let own = who.group.as_deref();
            !allowed.iter().any(|a| a == p) || !self.runner_may_serve(&who.issuer, &who.id, own, p)
        });
        remember(
            self,
            &who.holder_key(),
            &allowed,
            crate::net::runner_may_all(&who.scopes),
        )?;
        let wanted: Vec<String> = allowed
            .into_iter()
            .filter(|p| only.is_empty() || only.contains(p))
            .collect();
        // Asked again while it waits: a project may change hands meanwhile.
        let served = || -> Vec<String> {
            let own = who.group.as_deref();
            wanted
                .iter()
                .filter(|p| self.runner_may_serve(&who.issuer, &who.id, own, p))
                .cloned()
                .collect()
        };
        self.runners.introduce(&who.holder, who.card.clone());
        self.runners.identify(
            &who.holder,
            Who {
                jkt: who.jkt.clone().unwrap_or_default(),
                issuer: who.issuer.clone(),
                owners: who.owners.clone(),
                org_owner: who.org_owner.clone(),
                org: who.org.clone(),
                trust_org: self.trust_own_org_runners,
            },
        );
        let wait = u64::try_from(req.wait.as_millis()).unwrap_or(u64::MAX);
        let deadline = Instant::now() + Duration::from_millis(wait.min(MAX_WAIT_MS));
        loop {
            // No new job from a server that is stopping; a runner asks again.
            if self.draining() {
                return Err(crate::server::shutting_down());
            }
            let projects = served();
            if let Some((mut job, lease)) =
                self.runners
                    .claim(&who.holder, labels, &projects, now_ms())?
            {
                let now = self.project_instance(&job.project)?;
                // Asked for a project that has since been made again or changed group.
                if matches!(job.task, Task::Job(_))
                    && (&job.project_id, job.group_generation) != (&now.0, now.1)
                {
                    self.runners.cancel_stale(&job.job_id, now_ms());
                    continue;
                }
                (job.project_id, job.group_generation) = now;
                return Ok(Claimed::Job {
                    job,
                    lease,
                    lease_s: self.runners.lease_ms() / 1000,
                });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Said so that a group that matches nothing is never mistaken for an empty queue.
                let no_group_match =
                    projects.is_empty() && !self.any_project_of(who.group.as_deref());
                return Ok(Claimed::Empty {
                    projects,
                    no_group_match,
                });
            }
            self.runners.wait(left.min(Duration::from_secs(1)));
        }
    }

    fn heartbeat(&self, who: &RunnerId, l: Lease<'_>) -> Result<Beat> {
        let who = identity(who);
        // Allowed first, renewed after. A job that is gone, or no longer its, is told by the renewal.
        let mut job_id = l.job_id;
        match self
            .runners
            .leased(&who.holder, l.job_id, l.token, now_ms())
        {
            Ok((job, _)) => self.authorize_holder(&who, &job.project, l.job_id, l.token)?,
            // One of a project the runner may not serve answers as one that does not exist.
            Err(_) => {
                // Who held it until it was taken away is told that it lost it.
                if !self.runners.withdrawn_from(&who.holder, l.job_id, l.token)
                    && self
                        .runners
                        .project_of(l.job_id)
                        .is_some_and(|project| self.authorize_runner(&who, &project).is_err())
                {
                    job_id = "";
                }
            }
        }
        let cancel = self
            .runners
            .heartbeat(&who.holder, job_id, l.token, now_ms())?;
        Ok(Beat {
            lease_s: self.runners.lease_ms() / 1000,
            cancel,
        })
    }

    fn tree(&self, who: &RunnerId, l: Lease<'_>) -> Result<Arc<Manifest>> {
        let who = identity(who);
        let (job, tree) = self
            .runners
            .leased(&who.holder, l.job_id, l.token, now_ms())?;
        self.authorize_holder(&who, &job.project, l.job_id, l.token)?;
        Ok(tree)
    }

    /// At most [`BLOB_PAGE`] bytes per answer.
    fn blobs(
        &self,
        who: &RunnerId,
        l: Lease<'_>,
        hashes: &[String],
        mut offset: usize,
    ) -> Result<Vec<BlobChunk>> {
        let who = identity(who);
        let (job, tree) = self
            .runners
            .leased(&who.holder, l.job_id, l.token, now_ms())?;
        self.authorize_holder(&who, &job.project, l.job_id, l.token)?;
        let project = self.trunk_project(&job.project, &job.trunk)?;
        let mut room = BLOB_PAGE;
        let mut blobs = Vec::new();
        for text in hashes {
            if room == 0 {
                break;
            }
            let hash = Hash::from_hex(text)?;
            if !tree.entries.values().any(|e| e.hash == hash) {
                return Err(JigError::new(
                    ErrorCode::Forbidden,
                    msg!(
                        es: "ese contenido no es del árbol del trabajo",
                        en: "that content is not in the job's tree"
                    )
                    .get(),
                ));
            }
            let bytes = project.store.blobs().read_verified(&hash)?;
            let from = offset.min(bytes.len());
            let to = bytes.len().min(from + room);
            room -= to - from;
            let next = (to < bytes.len()).then_some(to);
            blobs.push(BlobChunk {
                hash: text.clone(),
                data: bytes[from..to].to_vec(),
                next,
            });
            offset = 0;
            if next.is_some() {
                break;
            }
        }
        Ok(blobs)
    }

    fn report(&self, who: &RunnerId, lease: &str, result: JobResult, signed: &str) -> Result<()> {
        let who = identity(who);
        let jkt = who.jkt.as_deref().unwrap_or_default();
        let (job, _) = self
            .runners
            .leased(&who.holder, &result.job_id, lease, now_ms())?;
        self.authorize_holder(&who, &job.project, &result.job_id, lease)?;
        self.runners
            .complete(&who.holder, lease, result, now_ms())?;
        // The proof of who said so stays with the project. A job of `[tasks]` verifies nothing, and
        // its output is not written to this disk.
        if !matches!(job.task, Task::Job(_))
            && let Ok(project) = self.project(&job.project)
        {
            let dir = project.store.dir().join("verify");
            let line = json!({"job": job.job_id, "tx": job.tx, "runner": who.id, "kid": jkt, "signed": signed});
            let _ = std::fs::create_dir_all(&dir).and_then(|()| {
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join("runner-results.jsonl"))?;
                writeln!(file, "{line}")
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(server: &Server, op: &str, args: Value, scopes: Option<&[&str]>) -> Value {
        let mut request = json!({"id": "", "op": op, "args": args});
        if let Some(scopes) = scopes {
            request["revoker"] = json!({"scopes": scopes});
        }
        server.handle_value(request)
    }

    #[test]
    fn one_sub_of_two_issuers_is_listed_and_revoked_apart() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let claim = |iss: &str| {
            server.handle_value(json!({"id": "", "op": "runner_claim", "args": {},
                "runner": {"sub": "runner:mini", "jkt": iss, "scopes": ["all:run"], "issuer": iss}}))
        };
        let (a, b) = ("https://a.example", "https://b.example");
        assert_eq!(claim(a)["ok"], true);
        assert_eq!(claim(b)["ok"], true);
        let listed = || call(&server, "runner_list", json!({}), None);
        let list = listed();
        assert_eq!(list["result"]["runners"][0]["issuer"], a, "{list}");
        assert_eq!(list["result"]["runners"][1]["issuer"], b, "{list}");
        let args = json!({"id": "runner:mini", "issuer": a});
        let done = call(&server, "runner_revoke", args, None);
        assert_eq!(done["result"]["revoked"], true, "{done}");
        assert_eq!(claim(a)["error"]["details"]["reason"], "runner_revoked");
        assert_eq!(claim(b)["ok"], true);
        let list = listed();
        let left = list["result"]["runners"].as_array().unwrap();
        assert_eq!(left.len(), 1, "{list}");
    }

    #[test]
    fn whether_a_runner_is_revoked_can_be_asked() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for id in [runner_key("https://i", "runner:mini"), "runner:pc".into()] {
            remember(&server, &id, &["a".into()], false).unwrap();
        }
        let asked = |server: &Server, args: Value| {
            let done = call(server, "runner_revoked", args, None);
            done["result"]["revoked"].as_bool().unwrap()
        };
        assert!(!asked(&server, json!({"id": "runner:mini"})));
        let args = json!({"id": "runner:mini", "issuer": "https://i"});
        for named in [args.clone(), json!({"id": "runner:pc"})] {
            let done = call(&server, "runner_revoke", named, None);
            assert_eq!(done["result"]["revoked"], true, "{done}");
        }
        drop(server);
        // Kept over a restart.
        let server = Server::open(home.path(), work.path()).unwrap();
        assert!(asked(&server, args));
        assert!(asked(&server, json!({"id": "runner:mini"})));
        let other = json!({"id": "runner:mini", "issuer": "https://other"});
        assert!(!asked(&server, other));
        let everywhere = json!({"id": "runner:pc", "issuer": "https://i"});
        assert!(asked(&server, everywhere));
        assert!(!asked(&server, json!({"id": "runner:nobody"})));
    }

    #[test]
    fn a_socket_client_cannot_pose_as_a_runner() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let line = json!({"id": "", "op": "runner_claim", "args": {},
            "runner": {"sub": "runner:mini", "jkt": "k", "scopes": ["all:run"],
                "issuer": "https://i", "responsible": {"kind": "org", "id": "1"}}});
        let reply = server.handle_line(line.to_string().as_bytes());
        assert_eq!(reply["error"]["code"], "Forbidden", "{reply}");
        let list = call(&server, "runner_list", json!({}), None);
        assert_eq!(list["result"]["runners"], json!([]), "{list}");
        // Nor does a client say what it may revoke: the socket is the owner's.
        server.handle_value(json!({"id": "", "op": "runner_claim", "args": {},
            "runner": {"sub": "runner:q", "jkt": "k", "scopes": ["all:run"]}}));
        let line = json!({"id": "", "op": "runner_revoke", "args": {"id": "runner:q"},
            "revoker": {"scopes": []}});
        let done = server.handle_line(line.to_string().as_bytes());
        assert_eq!(done["result"]["revoked"], true, "{done}");
    }

    #[test]
    fn revoking_needs_a_known_runner_and_covers_all_its_projects() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let revoke = |id: &str, scopes: Option<&[&str]>| {
            call(&server, "runner_revoke", json!({"id": id}), scopes)
        };
        assert_eq!(revoke("runner:nadie", None)["error"]["code"], "NotFound");
        remember(&server, "runner:mini", &["a".into(), "b".into()], false).unwrap();
        // Another project's token cannot even tell it exists; a partial one may not stop it.
        let other = revoke("runner:mini", Some(&["project:c:runners"]));
        assert_eq!(other["error"]["code"], "NotFound", "{other}");
        let partial = revoke("runner:mini", Some(&["project:a:runners"]));
        assert_eq!(partial["error"]["code"], "Forbidden", "{partial}");
        let both = ["project:a:runners", "project:b:runners"];
        let done = revoke("runner:mini", Some(&both));
        assert_eq!(done["result"]["revoked"], true, "{done}");
        // Again is harmless.
        assert_eq!(revoke("runner:mini", Some(&both))["ok"], true);
        remember(&server, "runner:todo", &["a".into()], true).unwrap();
        let global = revoke("runner:todo", Some(&["project:a:runners"]));
        assert_eq!(global["error"]["code"], "Forbidden", "{global}");
        assert_eq!(revoke("runner:todo", Some(&["all:runners"]))["ok"], true);
    }

    #[test]
    fn a_revoked_runner_is_refused_every_runner_request_also_after_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let keys = tempfile::tempdir().unwrap();
        let key = jig_runner::client::Key::load_or_create(&keys.path().join("key")).unwrap();
        let claims = json!({"job_id": "J1", "manifest": Hash([0; 32]).to_hex(), "ran": false,
            "exit_code": 0, "timed_out": false, "duration_ms": 0, "output": "", "command": "",
            "scope": "unchanged", "fallback": null, "env": ""});
        // Signed for real: the signature is checked before the lease, where the revocation is.
        let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &claims);
        let jkt = key.thumbprint();
        let ask = |server: &Server, op: &str, args: Value| {
            server.handle_value(json!({"id": "", "op": op, "args": args,
                "runner": {"sub": "runner:mini", "jkt": jkt, "scopes": ["all:run"]}}))
        };
        assert_eq!(ask(&server, "runner_claim", json!({}))["ok"], true);
        // Only the whole `sub` names a runner.
        let short = call(&server, "runner_revoke", json!({"id": "mini"}), None);
        assert_eq!(short["error"]["code"], "NotFound", "{short}");
        let done = call(&server, "runner_revoke", json!({"id": "runner:mini"}), None);
        assert_eq!(done["result"]["revoked"], true, "{done}");
        let refused = |server: &Server| {
            let held = json!({"job_id": "J1", "lease": "L1", "hashes": [], "signed": signed});
            for op in [
                "runner_claim",
                "runner_heartbeat",
                "job_tree",
                "blob_get",
                "runner_result",
            ] {
                let reply = ask(server, op, held.clone());
                let reason = &reply["error"]["details"]["reason"];
                assert_eq!(reason, "runner_revoked", "{op}: {reply}");
            }
        };
        refused(&server);
        drop(server);
        refused(&Server::open(home.path(), work.path()).unwrap());
        // What the server remembers of its runners is not a half-made project: a start keeps it.
        assert!(home.path().join("projects/.runners/seen.json").is_file());
        assert!(home.path().join("projects/.runners/denied").is_file());
        assert!(!home.path().join("runners").exists());
    }

    fn claim(server: &Server, id: &str) -> Value {
        server.handle_value(json!({"id": "", "op": "runner_claim", "args": {},
            "runner": {"sub": id, "jkt": "k", "scopes": ["all:run"]}}))
    }

    #[test]
    fn a_revocation_saved_and_never_applied_holds_after_the_restart() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        assert_eq!(claim(&server, "runner:mini")["ok"], true);
        // What a crash between the save and the queue leaves: the list, and nothing else.
        let denied = BTreeSet::from(["runner:mini".to_string()]);
        write_revoked(home.path(), &denied).unwrap();
        assert_eq!(claim(&server, "runner:mini")["ok"], true);
        drop(server);
        assert_revoked(
            &Server::open(home.path(), work.path()).unwrap(),
            &["runner:mini"],
        );
    }

    #[test]
    fn a_revocation_is_kept_by_issuer_and_sub() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let claim_of = |server: &Server, issuer: &str| {
            server.handle_value(json!({"id": "", "op": "runner_claim", "args": {},
                "runner": {"sub": "runner:mini", "issuer": issuer, "jkt": "k",
                    "scopes": ["all:run"]}}))
        };
        let server = Server::open(home.path(), work.path()).unwrap();
        for issuer in ["https://uno.test", "https://dos.test"] {
            assert_eq!(claim_of(&server, issuer)["ok"], true);
        }
        let args = json!({"id": "runner:mini", "issuer": "https://uno.test"});
        let done = call(&server, "runner_revoke", args, None);
        assert_eq!(done["result"]["revoked"], true, "{done}");
        drop(server);
        let server = Server::open(home.path(), work.path()).unwrap();
        let key = runner_key("https://uno.test", "runner:mini");
        assert_eq!(read_revoked(home.path()).unwrap(), BTreeSet::from([key]));
        let gone = claim_of(&server, "https://uno.test");
        assert_eq!(
            gone["error"]["details"]["reason"], "runner_revoked",
            "{gone}"
        );
        let other = claim_of(&server, "https://dos.test");
        assert_eq!(other["ok"], true, "{other}");
    }

    #[cfg(unix)]
    #[test]
    fn a_revocation_that_cannot_be_saved_still_refuses_the_runner_and_says_so() {
        use jig_fs::os::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for id in ["runner:mini", "runner:otro"] {
            assert_eq!(claim(&server, id)["ok"], true);
        }
        let dir = home.path().join("projects/.runners");
        let mode = |m| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o500);
        // Root writes into a read-only directory anyway: there is nothing to see then.
        if std::fs::write(dir.join("probe"), "").is_ok() {
            mode(0o700);
            return;
        }
        let failed = call(&server, "runner_revoke", json!({"id": "runner:mini"}), None);
        mode(0o700);
        let details = &failed["error"]["details"];
        assert_eq!(details["reason"], "revocation_not_saved", "{failed}");
        assert_eq!(details["applied"], true, "{failed}");
        assert_revoked(&server, &["runner:mini"]);
        // The next save that works takes the earlier one with it.
        revoke(&server, "runner:otro");
        drop(server);
        assert_revoked(
            &Server::open(home.path(), work.path()).unwrap(),
            &["runner:mini", "runner:otro"],
        );
    }

    #[test]
    fn a_sub_with_a_control_character_is_no_runner() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for id in ["runner:a\nrunner:b", "runner:a\r", "runner:\u{1f}a"] {
            // The name guard refuses it before it reaches the runner check.
            let reply = claim(&server, id);
            assert_eq!(
                reply["error"]["details"]["reason"], "invalid_agent_name",
                "{reply}"
            );
        }
        assert!(read_seen(&server).unwrap().is_empty());
    }

    #[test]
    fn a_corrupt_seen_file_does_not_stop_the_owner_or_a_global_token_from_revoking() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        assert_eq!(claim(&server, "runner:uno")["ok"], true);
        std::fs::write(home.path().join("projects/.runners/seen.json"), "{roto").unwrap();
        let args = json!({"id": "runner:uno"});
        let partial = call(&server, "runner_revoke", args, Some(&["project:a:runners"]));
        assert_eq!(partial["ok"], false, "{partial}");
        revoke(&server, "runner:uno");
        let args = json!({"id": "runner:dos"});
        let global = call(&server, "runner_revoke", args, Some(&["all:runners"]));
        assert_eq!(global["result"]["revoked"], true, "{global}");
        assert_eq!(
            read_revoked(home.path()).unwrap(),
            BTreeSet::from(["runner:dos".to_string(), "runner:uno".to_string()])
        );
    }

    #[test]
    fn a_list_that_cannot_be_read_stops_the_start_and_is_named() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        drop(Server::open(home.path(), work.path()).unwrap());
        // A directory where the file goes: unreadable for root too.
        let list = home.path().join("projects/.runners/denied");
        std::fs::create_dir_all(&list).unwrap();
        let error = Server::open(home.path(), work.path()).err().unwrap();
        let named = list.display().to_string();
        assert!(error.message.contains(&named), "{}", error.message);
    }

    #[test]
    fn a_local_revocation_without_issuer_blocks_that_sub_of_every_issuer() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let issuers = ["https://uno.test", "https://dos.test"];
        let claim_of = |server: &Server, issuer: &str| {
            server.handle_value(json!({"id": "", "op": "runner_claim", "args": {},
                "runner": {"sub": "runner:mini", "issuer": issuer, "jkt": "k",
                    "scopes": ["all:run"]}}))
        };
        let server = Server::open(home.path(), work.path()).unwrap();
        for issuer in issuers {
            assert_eq!(claim_of(&server, issuer)["ok"], true);
        }
        revoke(&server, "runner:mini");
        let refused = |server: &Server| {
            for issuer in issuers {
                let reply = claim_of(server, issuer);
                let reason = &reply["error"]["details"]["reason"];
                assert_eq!(reason, "runner_revoked", "{issuer}: {reply}");
            }
        };
        refused(&server);
        drop(server);
        refused(&Server::open(home.path(), work.path()).unwrap());
    }

    #[test]
    fn names_that_startup_cleanup_would_remove_are_no_project_names() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        let files = json!([{"path": "a.txt", "content": "uno\n"}]);
        let p = json!({"project": "demo", "files": files});
        assert_eq!(call(&server, "project_create", p, None)["ok"], true);
        let backup = jig_store::backup(home.path(), &out.path().join("b"), &Default::default())
            .unwrap()
            .dir;
        let manifest = backup.join(jig_store::MANIFEST_NAME);
        let whole: Value = serde_json::from_slice(&std::fs::read(&manifest).unwrap()).unwrap();
        for name in [".x.1-2.stage", ".deleted-foo-123"] {
            let create = json!({"project": name, "files": files});
            let import = json!({"project": name, "dir": src.path()});
            for (op, args) in [("project_create", create), ("import", import)] {
                let reply = call(&server, op, args, None);
                assert_eq!(reply["error"]["code"], "InvalidArgument", "{op}: {reply}");
            }
            let mut renamed = whole.clone();
            renamed["projects"][0]["name"] = json!(name);
            std::fs::write(&manifest, serde_json::to_vec(&renamed).unwrap()).unwrap();
            let target = out.path().join("h");
            let error = jig_store::restore(&backup, &target, &Default::default()).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument, "{name}: {error:?}");
            assert!(!target.exists());
        }
    }

    /// A home with `runner:antes` revoked and its backup under `out`.
    fn backed_up(home: &std::path::Path, out: &std::path::Path) -> std::path::PathBuf {
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home, work.path()).unwrap();
        assert_eq!(claim(&server, "runner:antes")["ok"], true);
        revoke(&server, "runner:antes");
        jig_store::backup(home, &out.join("b"), &Default::default())
            .unwrap()
            .dir
    }

    fn write_list(home: &std::path::Path, line: &str) {
        std::fs::create_dir_all(home.join("projects/.runners")).unwrap();
        std::fs::write(home.join("projects/.runners/denied"), format!("{line}\n")).unwrap();
    }

    #[test]
    fn a_restore_onto_the_path_it_came_from_keeps_the_later_revocations() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let backup = backed_up(home.path(), out.path());
        // All that is left of the home is its list, with one revocation the backup never saw.
        std::fs::remove_dir_all(home.path()).unwrap();
        write_list(home.path(), "runner:despues");
        let report = jig_store::restore(&backup, home.path(), &Default::default()).unwrap();
        assert!(report.revocations.found, "{:?}", report.revocations);
        assert_eq!(report.revocations.merged, 2, "{:?}", report.revocations);
        let server = Server::open(home.path(), work.path()).unwrap();
        assert_revoked(&server, &["runner:antes", "runner:despues"]);
    }

    #[test]
    fn a_restore_names_a_source_it_cannot_read_and_takes_another() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let backup = backed_up(home.path(), out.path());
        let list = home.path().join("projects/.runners/denied");
        std::fs::remove_file(&list).unwrap();
        std::fs::create_dir(&list).unwrap();
        let target = out.path().join("nuevo");
        let error = jig_store::restore(&backup, &target, &Default::default()).unwrap_err();
        let named = list.display().to_string();
        assert!(error.message.contains(&named), "{}", error.message);
        assert!(
            error.message.contains("--revoked-from"),
            "{}",
            error.message
        );
        assert!(!target.exists());
        let copy = out.path().join("copia");
        write_list(&copy, "runner:despues");
        let options = jig_store::RestoreOptions {
            revoked_from: Some(copy),
            ..Default::default()
        };
        let report = jig_store::restore(&backup, &target, &options).unwrap();
        assert_eq!(report.revocations.from_source, 1);
        assert!(report.revocations.unread.is_some());
        let server = Server::open(&target, work.path()).unwrap();
        assert_revoked(&server, &["runner:antes", "runner:despues"]);
    }

    #[test]
    fn a_restore_takes_the_list_a_cut_one_set_aside() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let backup = backed_up(home.path(), out.path());
        let left = out.path().join(".nuevo.replaced-999999");
        write_list(&left, "runner:resto");
        let target = out.path().join("nuevo");
        jig_store::restore(&backup, &target, &Default::default()).unwrap();
        assert!(!left.exists());
        let server = Server::open(&target, work.path()).unwrap();
        assert_revoked(&server, &["runner:antes", "runner:resto"]);
    }

    fn assert_revoked(server: &Server, ids: &[&str]) {
        for id in ids {
            let reply = claim(server, id);
            let reason = &reply["error"]["details"]["reason"];
            assert_eq!(reason, "runner_revoked", "{id}: {reply}");
        }
    }

    fn revoke(server: &Server, id: &str) {
        let done = call(server, "runner_revoke", json!({"id": id}), None);
        assert_eq!(done["result"]["revoked"], true, "{done}");
    }

    #[test]
    fn what_is_known_of_the_runners_and_who_is_revoked_survive_restarts() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for id in ["runner:uno", "runner:dos"] {
            assert_eq!(claim(&server, id)["ok"], true);
        }
        revoke(&server, "runner:uno");
        drop(server);
        for _ in 0..2 {
            // Opening runs `clean_staging`, which must leave `projects/.runners` alone.
            let server = Server::open(home.path(), work.path()).unwrap();
            assert_revoked(&server, &["runner:uno"]);
            let seen = read_seen(&server).unwrap();
            assert!(seen.contains_key("runner:dos"), "{seen:?}");
        }
    }

    #[test]
    fn a_restore_keeps_every_revocation_and_never_undoes_a_later_one() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for id in ["runner:antes", "runner:despues"] {
            assert_eq!(claim(&server, id)["ok"], true);
        }
        revoke(&server, "runner:antes");
        for log in ["org.log", "allow.log", "allow.json"] {
            std::fs::write(home.path().join("projects/.runners").join(log), "[]\n").unwrap();
        }
        let backup = jig_store::backup(home.path(), &out.path().join("b"), &Default::default())
            .unwrap()
            .dir;
        revoke(&server, "runner:despues");
        drop(server);
        let restore = |name: &str| {
            let new = out.path().join(name);
            jig_store::restore(&backup, &new, &Default::default()).unwrap();
            new
        };
        let open = |home: &std::path::Path| Server::open(home, work.path()).unwrap();

        // The home the backup came from is still there: its later revocation holds too.
        let both = open(&restore("con-origen"));
        assert_revoked(&both, &["runner:antes", "runner:despues"]);
        assert!(read_seen(&both).unwrap().contains_key("runner:despues"));

        // With that home gone, the backup alone still carries what it saw.
        std::fs::remove_dir_all(home.path()).unwrap();
        let alone = restore("sola");
        assert_revoked(&open(&alone), &["runner:antes"]);
        let records = alone.join("projects/.runners");
        assert!(records.join("org.log").is_file() && records.join("allow.log").is_file());
        assert!(!records.join("allow.json").exists());

        // A list left in the target is merged and does not block the restore.
        let target = out.path().join("con-lista");
        std::fs::create_dir_all(target.join("projects/.runners")).unwrap();
        std::fs::write(target.join("projects/.runners/denied"), "runner:nueva\n").unwrap();
        let merged = open(&restore("con-lista"));
        assert_revoked(&merged, &["runner:antes", "runner:nueva"]);

        // Anything else in the target is still a home that is not written over.
        let used = out.path().join("usado");
        std::fs::create_dir_all(used.join("runners")).unwrap();
        std::fs::write(used.join("runners/otra"), "x").unwrap();
        let refused = jig_store::restore(&backup, &used, &Default::default());
        assert_eq!(refused.unwrap_err().code, jig_types::ErrorCode::Conflict);
    }
}
