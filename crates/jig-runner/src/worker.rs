//! `jig runner` (P16 §2): claim a job, put its tree in a folder that is kept between runs (so build caches
//! stay warm), run it with the shared executor, sign the result and send it, with heartbeats meanwhile.
//! Every project of every server has a folder, a `HOME` and a content cache of its own (see `area`).

// lang:file

use jig_fs::os::OsStrExt;
use jig_types::{msg, tr};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_fs::Names;
use jig_types::{Entry, EntryKind, ErrorCode, Hash, JigError, Manifest, Result};
use serde_json::{Value, json};

use crate::area::{Area, job_env, write_new};
use crate::client::Client;
use crate::exec::{self, Scope, Task, Workspace};
use crate::job::{self, SECRETS_LABEL, TASKS_LABEL, is_reserved_label};
use crate::queue::{GROUPS_LABEL, JobResult, JobSpec, own_labels};
use crate::shell::{CommandOutcome, ExecPermit, PID_DIR, RunSpec, reap_leftovers, run_shell};

/// How often a held lease is renewed.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// Most contents asked for in one request.
const BLOBS_PER_REQUEST: usize = 200;

/// What the person who runs the machine decides.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    /// Extra labels besides os and arch.
    pub labels: Vec<String>,
    /// Only these projects (empty: all the token allows).
    pub projects: Vec<String>,
    /// Variables of this machine's environment a project may ask to see.
    pub allow_env: Vec<String>,
    /// Passed as `JIG_JOBS`, `CARGO_BUILD_JOBS` and `GOMAXPROCS`.
    pub cpus: Option<u32>,
    /// `--tasks`: take jobs of `[tasks]`.
    pub tasks: bool,
    /// `--secrets`: take the jobs that ask for secrets.
    pub secrets: bool,
    /// `--tasks-unconfined`: run jobs although this program cannot confine them.
    pub tasks_unconfined: bool,
    /// `--allow-local-outbox`: the outbox of a job may be `http`, this machine or a private network.
    pub local_outbox: bool,
}

impl Limits {
    /// Refuses `--tasks` where the command of a job would run unconfined and its owner did not say so.
    pub fn check(&self) -> Result<()> {
        if self.tasks && !self.tasks_unconfined && !job::sandbox_available() {
            return Err(JigError::invalid(
                msg!(
                    es: "--tasks necesita aislar las órdenes y este runner aún no puede: añade --tasks-unconfined solo si esta máquina o usuario son desechables",
                    en: "--tasks needs to isolate commands and this runner cannot yet: add --tasks-unconfined only if this machine or user is disposable"
                ).get(),
            ));
        }
        Ok(())
    }
}

/// The longest pause between attempts after errors.
const MAX_PAUSE: Duration = Duration::from_secs(300);

/// The pause before trying again after `failures` errors in a row (0 is the first): it doubles from one
/// second up to five minutes, and `random` spreads it over the upper half so that runners that lost the
/// server together do not come back together.
pub fn backoff(failures: u32, random: u64) -> Duration {
    let full = Duration::from_secs(1u64 << failures.min(9)).min(MAX_PAUSE);
    let half = u64::try_from(full.as_millis() / 2).unwrap_or(0);
    Duration::from_millis(half + random % (half + 1))
}

/// Whether `error` says that this runner is no longer wanted, so that asking again is pointless.
pub fn revoked(error: &JigError) -> bool {
    matches!(
        error.details["reason"].as_str(),
        Some("runner_revoked" | "login_revoked")
    )
}

/// What the answer to a heartbeat means for the job being run.
#[derive(Debug)]
enum Beat {
    Keep,
    /// The job is not wanted any more.
    Cancel,
    /// Nor is the runner.
    Revoked(JigError),
}

fn beat(answer: Result<Value>) -> Beat {
    match answer {
        Ok(v) if v["cancel"] == true => Beat::Cancel,
        Ok(_) => Beat::Keep,
        Err(e) if revoked(&e) => Beat::Revoked(e),
        Err(e) if matches!(e.code, ErrorCode::Gone | ErrorCode::Forbidden) => Beat::Cancel,
        // A network hiccup is tried again.
        Err(_) => Beat::Keep,
    }
}

/// A job that was run and reported.
#[derive(Debug, Clone)]
pub struct Report {
    pub job: JobSpec,
    pub exit_code: i32,
    /// `false` when the server no longer wanted the result.
    pub accepted: bool,
}

pub struct Worker {
    pub client: Client,
    /// `~/.jig/runner`: `projects/<project>/{work,home,blobs}`.
    pub dir: PathBuf,
    pub limits: Limits,
}

struct Folder<'a> {
    root: PathBuf,
    env: Vec<(String, String)>,
    passthrough: Vec<String>,
    cancel: &'a AtomicBool,
}

impl Workspace for Folder<'_> {
    fn dir(&self) -> PathBuf {
        self.root.clone()
    }

    fn battery(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome> {
        run_shell(&RunSpec {
            // The runner is the machine that runs them.
            permit: ExecPermit::grant(),
            command: line,
            dir: &self.root,
            env: &self.env,
            passthrough: &self.passthrough,
            timeout: Some(timeout),
            pid_dir: Some(self.root.join(".jig").join(PID_DIR)),
            cancel: Some(self.cancel),
        })
    }

    fn helper(&mut self, line: &str, timeout: Duration) -> Result<CommandOutcome> {
        self.battery(line, timeout)
    }
}

fn plain_name(name: &str) -> Result<&str> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok {
        Ok(name)
    } else {
        Err(JigError::invalid(
            tr!(es: "nombre no admitido: {name}", en: "name not allowed: {name}"),
        ))
    }
}

/// Says once, until it changes, that the server has no project of this runner's group.
fn say_group_mismatch(claimed: &serde_json::Value) {
    static SAID: AtomicBool = AtomicBool::new(false);
    let mismatch = claimed["reason"] == "no_group_match";
    if SAID.swap(mismatch, Ordering::SeqCst) || !mismatch {
        return;
    }
    let group = claimed["group"]
        .as_str()
        .unwrap_or(msg!(es: "(el token no trae group)", en: "(the token has no group)").get());
    eprintln!(
        "{}",
        tr!(
                es: "no_group_match: ningún proyecto del servidor es del grupo de este runner: {group}. Solo \
             trabajará en los proyectos que lo admitan con `jig runner allow`.",
                en: "no_group_match: no project on the server is in this runner's group: {group}. It will only work on projects that admit it with `jig runner allow`."
        )
    );
}

impl Worker {
    /// To be called once when the runner starts: see [`crate::area`].
    pub fn remove_old_layout(&self) {
        crate::area::remove_old_layout(&self.dir);
    }

    /// Waits up to `wait_ms` for a job and, if one comes, runs and reports it. A revocation learnt while
    /// the job runs stops it and is the error returned.
    pub fn run_once(&self, wait_ms: u64) -> Result<Option<Report>> {
        self.limits.check()?;
        let mut labels = own_labels();
        let extra = self.limits.labels.iter().filter(|l| !is_reserved_label(l));
        labels.extend(extra.cloned());
        labels.push(GROUPS_LABEL.to_string());
        if self.limits.tasks {
            labels.push(TASKS_LABEL.to_string());
        }
        if self.limits.secrets {
            labels.push(SECRETS_LABEL.to_string());
        }
        let claimed = self.client.call(
            "runner_claim",
            json!({"labels": labels, "projects": self.limits.projects, "wait_ms": wait_ms}),
        )?;
        if claimed["job"].is_null() {
            say_group_mismatch(&claimed);
            return Ok(None);
        }
        let job: JobSpec = serde_json::from_value(claimed["job"].clone()).map_err(|e| {
            JigError::invalid(tr!(es: "trabajo ilegible: {e}", en: "unreadable job: {e}"))
        })?;
        let lease = claimed["lease"].as_str().unwrap_or_default().to_string();
        let cancel = AtomicBool::new(false);
        let held = json!({"job_id": job.job_id, "lease": lease});
        let result = std::thread::scope(|s| {
            let (stop, stopped) = mpsc::channel::<()>();
            let (client, cancel, held) = (&self.client, &cancel, &held);
            let beats = s.spawn(move || {
                while stopped.recv_timeout(HEARTBEAT) == Err(mpsc::RecvTimeoutError::Timeout) {
                    match beat(client.call("runner_heartbeat", held.clone())) {
                        Beat::Keep => {}
                        Beat::Cancel => cancel.store(true, Ordering::SeqCst),
                        Beat::Revoked(e) => {
                            cancel.store(true, Ordering::SeqCst);
                            return Some(e);
                        }
                    }
                }
                None
            });
            let result = self.work(&job, &lease, cancel);
            drop(stop);
            (result, beats.join().unwrap_or(None))
        });
        let (result, gone) = result;
        if let Some(e) = gone {
            return Err(e);
        }
        let result = result.unwrap_or_else(|e| JobResult {
            job_id: job.job_id.clone(),
            manifest: job.manifest.clone(),
            ran: true,
            // A runner that could not do the job says nothing about the code.
            exit_code: -1,
            timed_out: false,
            duration_ms: 0,
            output: tr!(
                es: "el runner no pudo correr el trabajo: {}",
                en: "the runner could not run the job: {}", e.message),
            command: String::new(),
            scope: Scope::Given,
            fallback: None,
            env: String::new(),
            selected: Vec::new(),
        });
        let exit_code = result.exit_code;
        let accepted = !cancel.load(Ordering::SeqCst) && self.report(&result, &lease)?;
        Ok(Some(Report {
            job,
            exit_code,
            accepted,
        }))
    }

    fn report(&self, result: &JobResult, lease: &str) -> Result<bool> {
        let claims = serde_json::to_value(result)?;
        let signed = self.client.key.jws(
            &json!({"alg": "Ed25519", "jwk": self.client.key.jwk()}),
            &claims,
        );
        match self
            .client
            .call("runner_result", json!({"lease": lease, "signed": signed}))
        {
            Ok(_) => Ok(true),
            Err(e) if e.code == ErrorCode::Gone => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn work(&self, job: &JobSpec, lease: &str, cancel: &AtomicBool) -> Result<JobResult> {
        plain_name(&job.project)?;
        let area = Area::of(
            &self.dir,
            self.client.server(),
            &job.project_id,
            job.group_generation,
        );
        let trunk = plain_name(&job.trunk)?;
        area.refuse_links()?;
        let one = match &job.task {
            Task::Job(task) => Some(&**task),
            _ => None,
        };
        // Checked here too: a machine never takes on what its owner did not turn on.
        if let Some(task) = one
            && (!self.limits.tasks || task.secrets && !self.limits.secrets)
        {
            return Err(JigError::invalid(
                msg!(
                    es: "este runner no admite ese trabajo: arráncalo con --tasks (y --secrets)",
                    en: "this runner does not accept that job: start it with --tasks (and --secrets)"
                ).get(),
            ));
        }
        // Secrets never run where something is kept afterwards.
        let place = match one {
            Some(t) => Some(area.job_place(plain_name(&t.name)?, t.fresh || t.secrets)?),
            None => None,
        };
        let (root, written, home) = match &place {
            Some(p) => (p.work.clone(), p.written.clone(), p.home.clone()),
            None => (area.work(trunk), area.written(trunk), area.home()),
        };
        // A job may have left a link where the runner writes: it is removed, not followed.
        for path in [
            root.clone(),
            root.join(".jig"),
            root.join(".jig").join(PID_DIR),
        ] {
            if path.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
                std::fs::remove_file(&path)?;
            }
        }
        std::fs::create_dir_all(root.join(".jig"))?;
        reap_leftovers(&root);
        self.materialize(job, lease, &area, &root, &written)?;
        let mut own = Vec::new();
        if let Some(cpus) = self.limits.cpus {
            for name in ["JIG_JOBS", "CARGO_BUILD_JOBS", "GOMAXPROCS"] {
                own.push((name.to_string(), cpus.to_string()));
            }
        }
        // Always, whatever `isolated_home` says: this machine runs more than one project.
        std::fs::create_dir_all(&home)?;
        // Removed when the job ends.
        let tmp = tempfile::Builder::new().prefix("jig-job-").tempdir()?;
        own.extend(job_env(&area, tmp.path())?);
        if let Some((_, value)) = own.iter_mut().find(|(name, _)| name == "HOME") {
            *value = home.to_string_lossy().into_owned();
        }
        let passthrough = job
            .env_passthrough
            .iter()
            .filter(|name| self.limits.allow_env.contains(name))
            .cloned()
            .collect();
        if let Some(task) = one {
            let out = job::run(
                job::Place {
                    client: &self.client,
                    root,
                    home,
                    env: job.env.clone(),
                    own,
                    passthrough,
                    cancel,
                    local_outbox: self.limits.local_outbox,
                },
                task,
            )?;
            return Ok(JobResult {
                job_id: job.job_id.clone(),
                manifest: job.manifest.clone(),
                ran: true,
                exit_code: out.exit_code,
                timed_out: out.timed_out,
                duration_ms: out.duration_ms,
                output: out.output,
                command: task.line.clone(),
                scope: Scope::Given,
                fallback: None,
                env: String::new(),
                selected: Vec::new(),
            });
        }
        let mut env = job.env.clone();
        env.extend(own);
        let ran = exec::execute(
            &mut Folder {
                root,
                env,
                passthrough,
                cancel,
            },
            &job.task,
        );
        // What the commands read was read by now.
        if let Ok(note) = std::fs::File::options().write(true).open(&written) {
            let _ = note.set_modified(std::time::SystemTime::now());
        }
        let ran = ran?;
        let out = ran.run;
        Ok(JobResult {
            job_id: job.job_id.clone(),
            manifest: job.manifest.clone(),
            ran: out.is_some(),
            exit_code: out.as_ref().map_or(0, |o| o.exit_code),
            timed_out: out.as_ref().is_some_and(|o| o.timed_out),
            duration_ms: out.as_ref().map_or(0, |o| o.duration_ms),
            output: out.map(|o| o.output).unwrap_or_default(),
            command: ran.command,
            scope: ran.scope,
            fallback: ran.fallback,
            env: ran.env,
            selected: ran.selected,
        })
    }

    /// The content of `hash` from the project's cache, downloaded again if the cache does not have it whole.
    fn content(&self, job: &JobSpec, lease: &str, area: &Area, hash: &Hash) -> Result<Vec<u8>> {
        if let Some(bytes) = area.cached(hash)? {
            return Ok(bytes);
        }
        self.fetch(job, lease, area, &[*hash])?;
        area.cached(hash)?.ok_or_else(|| {
            JigError::invalid(tr!(
                es: "el contenido {hash} no llegó entero",
                en: "content {hash} did not arrive whole"))
        })
    }

    /// Downloads into the cache the contents it lacks.
    fn fetch(&self, job: &JobSpec, lease: &str, area: &Area, need: &[Hash]) -> Result<()> {
        let mut done = 0;
        let mut partial: Vec<u8> = Vec::new();
        while done < need.len() {
            let hashes = &need[done..need.len().min(done + BLOBS_PER_REQUEST)];
            let reply = self.client.call(
                "blob_get",
                json!({"job_id": job.job_id, "lease": lease, "hashes": hashes, "offset": partial.len()}),
            )?;
            let blobs: &[Value] = reply["blobs"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            if blobs.is_empty() {
                return Err(JigError::invalid(
                    msg!(es: "blob_get no devolvió contenido", en: "blob_get returned no content")
                        .get(),
                ));
            }
            for blob in blobs {
                let data = STANDARD
                    .decode(blob["data"].as_str().unwrap_or_default())
                    .map_err(|_| {
                        JigError::invalid(
                            msg!(
                                es: "blob_get devolvió base64 ilegible",
                                en: "blob_get returned unreadable base64"
                            )
                            .get(),
                        )
                    })?;
                partial.extend(data);
                if !blob["next"].is_null() {
                    break;
                }
                area.keep(&need[done], &partial)?;
                partial.clear();
                done += 1;
            }
        }
        Ok(())
    }

    /// Brings `root` to the tree of the job: what the previous tree had and this one does not goes away,
    /// and every file that differs on disk (a test may have written it) is written again. What the commands
    /// generated (build caches) stays.
    fn materialize(
        &self,
        job: &JobSpec,
        lease: &str,
        area: &Area,
        root: &Path,
        written: &Path,
    ) -> Result<()> {
        let reply = self
            .client
            .call("job_tree", json!({"job_id": job.job_id, "lease": lease}))?;
        let tree: Manifest = serde_json::from_value(reply["manifest"].clone()).map_err(|e| {
            JigError::invalid(tr!(es: "árbol ilegible: {e}", en: "unreadable tree: {e}"))
        })?;
        for path in tree.entries.keys() {
            if path.as_str() == ".jig" || path.as_str().starts_with(".jig/") {
                return Err(JigError::invalid(
                    msg!(
                        es: "el árbol trae una ruta reservada (.jig)",
                        en: "the tree carries a reserved path (.jig)"
                    )
                    .get(),
                ));
            }
        }
        let pairs = jig_types::same_key_pairs(tree.entries.keys());
        if let Some((a, b)) = jig_fs::merged_by_disk(root, pairs)? {
            return Err(jig_types::merged_on_disk(a, b));
        }
        let old: Manifest = std::fs::read(written)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let mut names = Names::default();
        for (path, entry) in old.entries.iter().rev() {
            if tree.entries.contains_key(path) {
                continue;
            }
            if !parents_are_dirs(root, path.as_str())
                || names.aliased(root, path.as_str())?.is_some()
            {
                continue;
            }
            let full = root.join(path.as_str());
            let _ = match entry.kind {
                EntryKind::Dir => std::fs::remove_dir(&full),
                _ => std::fs::remove_file(&full),
            };
            // Directories left empty go too.
            let mut parent = full.parent();
            while let Some(dir) = parent.filter(|d| *d != root) {
                if std::fs::remove_dir(dir).is_err() {
                    break;
                }
                parent = dir.parent();
            }
        }
        // Something on disk that this disk takes for a path of the tree (what a job left, or a
        // change of spelling): the folder starts over, losing only its caches.
        let mut names = Names::default();
        for path in tree.entries.keys() {
            if names.aliased(root, path.as_str())?.is_some() {
                std::fs::remove_dir_all(root)?;
                std::fs::create_dir_all(root.join(".jig"))?;
                break;
            }
        }
        let mut stale = Vec::new();
        let mut need = BTreeSet::new();
        for (path, entry) in &tree.entries {
            let full = root.join(path.as_str());
            if entry.kind != EntryKind::Dir
                && parents_are_dirs(root, path.as_str())
                && up_to_date(&full, entry)
            {
                continue;
            }
            if entry.kind != EntryKind::Dir && area.cached(&entry.hash)?.is_none() {
                need.insert(entry.hash);
            }
            stale.push((path, entry));
        }
        let need: Vec<Hash> = need.into_iter().collect();
        self.fetch(job, lease, area, &need)?;
        // A tree replaces another: no file it brings may share a second with what a command already
        // read there. The note of what was written says when the folder was last used.
        if !old.entries.is_empty() && stale.iter().any(|(_, e)| e.kind != EntryKind::Dir) {
            let used = std::fs::metadata(written).and_then(|m| m.modified());
            jig_fs::wait_past_second(used.unwrap_or_else(|_| std::time::SystemTime::now()));
        }
        // Listings are read once: what follows only adds entries under the tree's own names, and
        // `verify_names` reads them again at the end.
        let mut names = Names::default();
        for (path, entry) in stale {
            names.check(root, path.as_str())?;
            make_parents(root, path.as_str())?;
            let full = root.join(path.as_str());
            match std::fs::symlink_metadata(&full) {
                Ok(m) if m.is_dir() && entry.kind == EntryKind::Dir => continue,
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&full)?,
                Ok(_) => std::fs::remove_file(&full)?,
                Err(_) => {}
            }
            match entry.kind {
                EntryKind::Dir => std::fs::create_dir(&full)?,
                EntryKind::Symlink => {
                    let target = self.content(job, lease, area, &entry.hash)?;
                    jig_fs::os::symlink(std::ffi::OsStr::from_bytes(&target), &full)?;
                }
                EntryKind::File { .. } => {
                    std::fs::write(&full, self.content(job, lease, area, &entry.hash)?)?;
                    jig_fs::os::set_mode(&full, mode(entry))?;
                }
            }
        }
        jig_fs::verify_names(root, tree.entries.keys().map(|p| p.as_str()))?;
        if let Some(dir) = written.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_new(written, &serde_json::to_vec(&tree)?)?;
        Ok(())
    }
}

fn mode(entry: &Entry) -> u32 {
    match (entry.mode, entry.kind) {
        // The server says the mode: never set-user-ID or set-group-ID on this machine.
        (Some(mode), _) => u32::from(mode) & 0o1777,
        (None, EntryKind::File { executable: true }) => 0o755,
        _ => 0o644,
    }
}

fn up_to_date(full: &Path, entry: &Entry) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(full) else {
        return false;
    };
    match entry.kind {
        EntryKind::Dir => meta.is_dir(),
        EntryKind::Symlink => {
            std::fs::read_link(full).is_ok_and(|t| Hash::of(t.as_os_str().as_bytes()) == entry.hash)
        }
        EntryKind::File { .. } => {
            meta.is_file()
                && meta.len() == entry.size
                && jig_fs::os::has_mode(&meta, mode(entry))
                && std::fs::read(full).is_ok_and(|b| Hash::of(&b) == entry.hash)
        }
    }
}

/// Whether every directory above `path` is a real directory: nothing is written or removed through a link.
fn parents_are_dirs(root: &Path, path: &str) -> bool {
    let mut current = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        current.push(part);
        if !std::fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir()) {
            return false;
        }
    }
    true
}

fn make_parents(root: &Path, path: &str) -> Result<()> {
    let mut current = root.to_path_buf();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(m) if m.is_dir() => continue,
            Ok(_) => std::fs::remove_file(&current)?,
            Err(_) => {}
        }
        std::fs::create_dir(&current)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_doubles_up_to_a_cap_and_stays_within_its_half() {
        for (failures, full) in [(0, 1), (1, 2), (3, 8), (9, 300), (40, 300)] {
            let full = Duration::from_secs(full);
            assert_eq!(backoff(failures, 0), full / 2, "{failures}");
            for random in [1, 12_345, u64::MAX] {
                let pause = backoff(failures, random);
                assert!(pause >= full / 2 && pause <= full, "{failures}: {pause:?}");
            }
        }
    }

    #[test]
    fn a_heartbeat_tells_a_cancelled_job_from_a_revoked_runner() {
        let refused = |code, reason: &str| {
            Err(JigError::new(code, "no").with_details(json!({"reason": reason})))
        };
        assert!(matches!(beat(Ok(json!({"cancel": false}))), Beat::Keep));
        assert!(matches!(beat(Ok(json!({"cancel": true}))), Beat::Cancel));
        let lost = refused(ErrorCode::Gone, "lease_lost");
        assert!(matches!(beat(lost), Beat::Cancel));
        let gone = refused(ErrorCode::Forbidden, "runner_revoked");
        assert!(matches!(beat(gone), Beat::Revoked(_)));
        let offline = Err(JigError::new(ErrorCode::Io, "sin red"));
        assert!(matches!(beat(offline), Beat::Keep));
    }

    #[test]
    fn jobs_without_a_sandbox_need_the_owners_word() {
        let mut limits = Limits {
            tasks: true,
            ..Limits::default()
        };
        assert_eq!(limits.check().is_ok(), job::sandbox_available());
        limits.tasks_unconfined = true;
        assert!(limits.check().is_ok());
        assert!(Limits::default().check().is_ok());
    }

    #[test]
    fn only_a_revocation_stops_the_runner() {
        let with = |reason: &str| {
            JigError::new(ErrorCode::Forbidden, "no").with_details(json!({"reason": reason}))
        };
        assert!(revoked(&with("runner_revoked")) && revoked(&with("login_revoked")));
        assert!(!revoked(&with("scope")));
        assert!(!revoked(&JigError::new(ErrorCode::Io, "sin red")));
    }
}
