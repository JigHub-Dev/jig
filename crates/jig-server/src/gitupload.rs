//! `git_bundle_put` and `git_bundle_apply`: the history of a repository on the caller's machine,
//! sent as a Git bundle in parts (the counterpart of the `git_bundle` download).
//!
//! The bundle is content somebody else wrote. It is opened in a temporary bare repository under the
//! home, by a `git` with no configuration of the machine, no hooks and no protocol, and what it
//! holds enters as an import (a project that does not exist) or as one `land` per commit.

use jig_fs::os::ExitStatusExt;
use jig_types::tr;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind::NotFound;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use jig_core::diff;
use jig_git::{
    CatFile, Header, ObjectFormat, Raw, git, git_err, init_args, object_format, run_git,
};
use jig_store::Store;
use jig_types::{ErrorCode, GitOrigin, Hash, JigError, Manifest, RelPath, Spellings, TxId};
use serde_json::{Value, json};

use crate::batch::{Group, Outcome};
use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::dossier::LandExtras;
use crate::gc::Pinned;
use crate::gitbridge::{
    MANIFEST_ENTRY_BYTES, capped_message, headers_in, not_entered, raws_of, safe_path,
};
use crate::gitcaps::{
    SCRATCH, attempt_file, check_refused, check_unpacked, note_attempt, settle_attempt, store_blob,
};
use crate::inline_land::{InlineFile, applied, check_sent_keeping};
use crate::landfilter::{ImportScreen, Warned, arriving_scan, check_deadline, look_inside};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::server::Server;
use crate::sources::GitSource;
use crate::uploads::Part;
use crate::util::{Args, Result};

/// The steps of an upload, what they pin, what was left out and the warnings.
type Walked = (Vec<Step>, Vec<Pinned>, Vec<Value>, Warned);

// For the tests of `gitcaps`.
#[cfg(test)]
pub(crate) use tests::{Fixture, apply_new, fixture, put_new};

/// Where the bundles of projects that do not exist yet wait. No project's name starts with a dot.
const NEW_UPLOADS: &str = ".new";
/// How many times `[intake] land_max_mb` all the pending uploads of new projects may hold. Each
/// identity has one of at most that size, so this is only a last backstop for the disk.
const NEW_BACKSTOP: u64 = 32;

fn refused(code: ErrorCode, reason: &str, message: impl Into<String>) -> JigError {
    JigError::new(code, message).with_details(json!({ "reason": reason }))
}

/// Whom a pending upload of a new project is counted for: over the network the key of the copy caps
/// (the person behind the token, else its `sub`), as the first characters of its hash.
pub(crate) fn uploader(args: &Args<'_>) -> String {
    let caller = &args.0["caller"];
    let key = caller["upload"]
        .as_str()
        .or_else(|| caller["id"].as_str())
        .unwrap_or("local");
    Hash::of(key.as_bytes()).to_hex()[..32].to_string()
}

fn new_upload_name(owner: &str, name: &str, hash: &Hash) -> String {
    format!("{owner}.{name}.{}", hash.to_hex())
}

/// The most new projects one identity may have an upload waiting for.
pub(crate) const NEW_PENDING_MAX: usize = 4;

// lang:begin
pub(crate) fn too_many_pending(projects: &[String], kept: &str) -> JigError {
    JigError::new(
        ErrorCode::Conflict,
        tr!(es: "ya tienes {} subidas pendientes de proyectos nuevos ({}): termina alguna o espera a que caduque ({kept})", en: "you already have {} pending uploads of new projects ({}): finish one or wait for it to expire ({kept})", projects.len(),
            projects.join(", ")),
    )
    .with_details(json!({"reason": "upload_pending", "project": projects.first(),
                         "projects": projects, "max": NEW_PENDING_MAX}))
}

/// Refuses an upload of one new project more than [`NEW_PENDING_MAX`]. One for a project already
/// pending under another hash is what the caller is now sending again, so the first part
/// (`restarts`) takes its place.
fn admit_new(dir: &Path, owner: &str, name: &str, file: &str, restarts: bool) -> Result<()> {
    let prefix = format!("{owner}.");
    let mine = format!("{file}.part");
    let mut others = std::collections::BTreeSet::new();
    let mut pending = false;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let found = entry.file_name().to_string_lossy().into_owned();
        if found == file || found == mine {
            pending = true;
            continue;
        }
        let Some(rest) = found.strip_prefix(&prefix) else {
            continue;
        };
        let rest = rest.strip_suffix(".part").unwrap_or(rest);
        let other = rest.rsplit_once('.').map_or(rest, |(project, _)| project);
        if other != name {
            others.insert(other.to_string());
            continue;
        }
        pending = true;
        if restarts {
            std::fs::remove_file(entry.path())?;
        }
    }
    if !pending && others.len() >= NEW_PENDING_MAX {
        let others: Vec<String> = others.into_iter().collect();
        return Err(too_many_pending(
            &others,
            &tr!(es: "una hora", en: "one hour"),
        ));
    }
    Ok(())
}
// lang:end

/// `git` in `dir` over content somebody else wrote.
fn sealed(dir: Option<&Path>) -> Command {
    let mut cmd = git(dir);
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "transfer.fsckObjects=true",
        ]);
    cmd
}

// lang:begin
/// Refuses at its first part a bundle whose whole `size` is over `max`.
fn check_size(args: &Args<'_>, max: u64) -> Result<()> {
    match args.opt_u64("size")? {
        Some(size) if size > max => Err(JigError::invalid(tr!(es: "lo que se sube pesa {size} bytes y el máximo por subida es {max} ([intake] land_max_mb de jigd.toml): no se ha subido nada", en: "what is uploaded is {size} bytes and the maximum per upload is {max} ([intake] land_max_mb in jigd.toml): nothing was uploaded"))
        .with_details(json!({"reason": "land_too_large", "size": size, "max": max}))),
        _ => Ok(()),
    }
}
// lang:end

/// A folder of jig's own under `<home>/git-bundle`, removed when it is dropped, for the bare
/// repository of one upload. The ones a server that stopped left behind go after an hour.
fn scratch(home: &Path) -> Result<tempfile::TempDir> {
    let root = home.join(SCRATCH);
    std::fs::create_dir_all(&root)?;
    for entry in std::fs::read_dir(&root)?.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600));
        if old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    tempfile::tempdir_in(&root).map_err(|e| JigError::from(e).server_path(&root))
}

/// Makes `repo` the bare repository that takes `bundle`, of the object format the bundle says.
fn init_for(repo: &Path, bundle: &Path) -> Result<()> {
    let mut init = sealed(None);
    init_args(&mut init, bundle_format(bundle)?, true);
    init.arg("--template=").arg(repo);
    run_git(init, "init")?;
    Ok(())
}

/// The object format the header of `bundle` names; a header without it is of a SHA-1 one.
fn bundle_format(bundle: &Path) -> Result<ObjectFormat> {
    let mut head = Vec::new();
    std::fs::File::open(bundle)?
        .take(4096)
        .read_to_end(&mut head)?;
    Ok(head
        .split(|b| *b == b'\n')
        // The capabilities come before the first object name.
        .take_while(|line| line.starts_with(b"#") || line.starts_with(b"@"))
        .find_map(|line| line.strip_prefix(b"@object-format="))
        .and_then(|name| ObjectFormat::from_name(std::str::from_utf8(name).ok()?))
        .unwrap_or_default())
}

// lang:begin
/// Adds the objects of `bundle` to `repo` and answers its one reference: `(name, commit)`.
fn unbundle(repo: &Path, bundle: &Path, deadline: Instant) -> Result<(String, String)> {
    let bad = |why: &str| {
        refused(
            ErrorCode::InvalidArgument,
            "bad_bundle",
            tr!(es: "el bundle no se puede abrir: {why}", en: "the bundle cannot be opened: {why}"),
        )
    };
    // Under the home, so that it goes with the repository also when the server is killed.
    let said =
        tempfile::NamedTempFile::new_in(repo).map_err(|e| JigError::from(e).server_path(repo))?;
    let mut cmd = sealed(Some(repo));
    cmd.args(["bundle", "unbundle"])
        .arg(bundle)
        .stdout(Stdio::piped())
        .stderr(said.reopen()?);
    let mut child = cmd.spawn().map_err(|e| {
        git_err(
            "bundle",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Err(e) = check_deadline(Some(deadline)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        let mut why = std::fs::read_to_string(said.path()).unwrap_or_default();
        if let Some(signal) = status.signal() {
            why.push_str(&format!(" (git died of signal {signal})"));
        }
        return Err(bad(why.trim()).server_path(repo));
    }
    let mut heads = String::new();
    if let Some(out) = child.stdout.take() {
        out.take(4096).read_to_string(&mut heads)?;
    }
    let mut lines = heads.lines();
    let (Some(head), None) = (lines.next(), lines.next()) else {
        return Err(bad(
            &tr!(es: "tiene que traer exactamente una referencia", en: "it has to carry exactly one reference"),
        ));
    };
    let Some((sha, name)) = head.split_once(' ') else {
        return Err(bad(
            &tr!(es: "no dice qué referencia trae", en: "it does not say which reference it carries"),
        ));
    };
    let mut peel = sealed(Some(repo));
    peel.args(["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")]);
    let sha = run_git(peel, "rev-parse").map_err(|_| {
        bad(&tr!(es: "su referencia no es una confirmación", en: "its reference is not a commit"))
    })?;
    Ok((name.to_string(), sha.trim().to_string()))
}
// lang:end

/// How many of the files an upload left out its answer names.
pub(crate) const EXCLUDED_LISTED: usize = 1000;

/// Puts the uploaded bundle at `dest`, a piece at a time, and whether it is whole there.
fn fetch_bundle(
    waiting: &Path,
    project: Option<&Project>,
    hash: &Hash,
    dest: &Path,
) -> Result<bool> {
    match std::fs::copy(waiting, dest) {
        Ok(_) => {}
        Err(e) if e.kind() == NotFound => match project {
            // Uploaded again after it was stored as a content.
            Some(p) if p.store.blobs().contains(hash) => {
                p.store.blobs().copy_to(hash, dest)?;
            }
            _ => return Ok(false),
        },
        Err(e) => return Err(e.into()),
    }
    Ok(Hash::of_reader(std::fs::File::open(dest)?)? == *hash)
}

/// The files the security rules block that some commit of `range` adds or changes, merged branches
/// included: each with the newest commit that does.
fn secrets_of(repo: &Path, range: &str) -> Result<Vec<(String, String)>> {
    let mut log = sealed(Some(repo));
    log.args([
        "log",
        "-z",
        "-m",
        "--root",
        "--no-renames",
        "--diff-filter=ACMRT",
        "--name-only",
        "--format=%x01%H",
        range,
        "--",
    ]);
    let out = run_git(log, "log")?;
    // The shared filter says what a secret is.
    let mut screen = ImportScreen::new(&Default::default(), false);
    screen.secrets = true;
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut commit = "";
    for token in out.split('\0') {
        let token = token.strip_prefix('\n').unwrap_or(token);
        if let Some(sha) = token
            .strip_prefix('\u{1}')
            .filter(|s| s.len() >= 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            commit = sha;
        } else if RelPath::new(token).is_ok_and(|p| screen.blocks(&p)) && seen.insert(token) {
            found.push((token.to_string(), commit.to_string()));
        }
    }
    Ok(found)
}

/// Adds to the `excluded` of an import the secrets only a merged branch had.
fn name_secrets(response: &mut Value, secrets: Vec<(String, String)>) {
    let mut list = response["excluded"].as_array().cloned().unwrap_or_default();
    let mut more = 0;
    for (path, commit) in secrets {
        if list.iter().any(|f| f["path"] == path.as_str()) {
            continue;
        }
        more += 1;
        list.push(
            json!({"path": path, "commit": commit, "why": crate::landfilter::said(crate::landfilter::SECRET),
                         "exposed_in_git": true}),
        );
    }
    if more > 0 {
        response["excluded_count"] = json!(response["excluded_count"].as_u64().unwrap_or(0) + more);
        response["excluded"] = json!(list);
    }
}

/// A [`Source`] that remembers what it put in the store, to remove what does not enter.
pub(crate) struct Tracked<'a> {
    inner: &'a mut dyn Source,
    stored: HashSet<Hash>,
}

impl<'a> Tracked<'a> {
    pub(crate) fn new(inner: &'a mut dyn Source) -> Self {
        Tracked {
            inner,
            stored: HashSet::new(),
        }
    }

    /// Removes the stored contents nothing refers to. After an upload that entered, only those no
    /// commit of it took (`used`); after a refused one, all of them. Call it with their pins dropped.
    pub(crate) fn forget(mut self, project: &Project, used: Option<&HashSet<Hash>>) {
        if let Some(used) = used {
            self.stored.retain(|hash| !used.contains(hash));
        }
        if let Err(e) = project.sweep(&self.stored) {
            eprintln!(
                "jigd: {}: {} contenidos de una subida quedan sin borrar ({})",
                project.name,
                self.stored.len(),
                e.message
            );
        }
    }
}

impl Source for Tracked<'_> {
    fn changes(&mut self, commit: &Header, max: usize) -> Result<Vec<Raw>> {
        self.inner.changes(commit, max)
    }

    fn content(&mut self, oid: &str) -> Result<(Hash, u64)> {
        let found = self.inner.content(oid)?;
        self.stored.insert(found.0);
        Ok(found)
    }

    fn leaves_out_secrets(&self) -> bool {
        self.inner.leaves_out_secrets()
    }

    fn config_of(&mut self, head: &Header) -> Result<Option<ProjectConfig>> {
        self.inner.config_of(head)
    }
}

/// The contents the steps of an upload bring into the trunk.
pub(crate) fn hashes_of(steps: &[Step]) -> impl Iterator<Item = Hash> + '_ {
    (steps.iter())
        .flat_map(|s| s.files.iter())
        .filter_map(|f| f.content.as_ref().map(|c| c.hash))
}

/// The commits of an upload, checked and with their contents in the store.
pub(crate) struct Step {
    commit: Header,
    pub(crate) files: Vec<InlineFile>,
    /// Commits a merge brought in, as the uploader says.
    pub(crate) merged: Vec<String>,
}

/// Where `check_steps` reads what each commit changes and the contents of its files.
pub(crate) trait Source {
    /// What `commit` changes over the one before it; called once per commit, in order.
    fn changes(&mut self, commit: &Header, max: usize) -> Result<Vec<Raw>>;
    /// Stores the content of the Git object `oid`: its hash and its size.
    fn content(&mut self, oid: &str) -> Result<(Hash, u64)>;
    /// The `jig.toml` of the tree of `head`: the default without one, `None` when it cannot be read.
    fn config_of(&mut self, head: &Header) -> Result<Option<ProjectConfig>>;
    /// Whether a file the security rules block is left out, unread, instead of refusing the upload.
    fn leaves_out_secrets(&self) -> bool {
        false
    }
}

/// The commits of a bundle, unpacked in a repository of the server.
struct Bundled<'a> {
    store: &'a Store,
    repo: &'a Path,
    prev: String,
    cat: CatFile,
}

impl Source for Bundled<'_> {
    fn changes(&mut self, commit: &Header, max: usize) -> Result<Vec<Raw>> {
        let mut cmd = sealed(Some(self.repo));
        cmd.args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            &self.prev,
            &commit.sha,
        ]);
        let raws = raws_of(cmd, max)?;
        self.prev.clone_from(&commit.sha);
        Ok(raws)
    }

    fn content(&mut self, oid: &str) -> Result<(Hash, u64)> {
        store_blob(self.store, &mut self.cat, oid, self.repo)
    }

    fn config_of(&mut self, head: &Header) -> Result<Option<ProjectConfig>> {
        let repo = self.repo;
        Ok(crate::gitbridge::config_at(
            &|| sealed(Some(repo)),
            &head.sha,
        ))
    }
}

impl Server {
    /// `git_bundle_put(project, hash, offset, data, last, new?)`: one part of a bundle. For a
    /// project that exists it is a `blob_put`.
    pub(crate) fn git_bundle_put(&self, args: &Args<'_>) -> Result<Value> {
        self.refuse_disk_full()?;
        if !args.flag("new") {
            let project = self.project(args.str("project")?)?;
            check_size(args, project.land_max.load(Ordering::Relaxed))?;
            return self.blob_part(args, "git_bundle_put");
        }
        let name = args.str("project")?;
        let part = Part::of(args)?;
        let max = self.intake.land_max();
        if let Err(e) = self
            .refuse_existing(name)
            .and_then(|()| check_size(args, max))
            .and_then(|()| part.check_max(max))
        {
            self.drop_new_upload(args);
            return Err(e);
        }
        let owner = uploader(args);
        let dir = self.home.join("uploads").join(NEW_UPLOADS);
        let file = new_upload_name(&owner, name, &part.hash);
        let restarts = args.u64("offset")? == 0;
        let admit = || admit_new(&dir, &owner, name, &file, restarts);
        let backstop = max.saturating_mul(NEW_BACKSTOP);
        // No project to charge: each identity has one, of at most `max` bytes.
        part.write(&self.home, &dir, &file, backstop, &admit, &|_| Ok(()))
    }

    /// Frees the place of the upload of a new project that this request names.
    fn drop_new_upload(&self, args: &Args<'_>) {
        let (Ok(name), Ok(hash)) = (args.str("project"), args.str("hash")) else {
            return;
        };
        let (Ok(()), Ok(hash)) = (jig_store::validate_name(name), Hash::from_hex(hash)) else {
            return;
        };
        let dir = self.home.join("uploads").join(NEW_UPLOADS);
        let file = new_upload_name(&uploader(args), name, &hash);
        let _ = std::fs::remove_file(dir.join(format!("{file}.part")));
        let _ = std::fs::remove_file(dir.join(file));
    }

    // lang:begin
    pub(crate) fn refuse_existing(&self, name: &str) -> Result<()> {
        jig_store::validate_name(name)?;
        if self.project(name).is_ok() {
            return Err(refused(
                ErrorCode::Conflict,
                "project_exists",
                tr!(es: "el proyecto {name} ya existe: súbelo sin 'new'", en: "project {name} already exists: upload it without 'new'"),
            ));
        }
        Ok(())
    }
    // lang:end

    /// `git_bundle_apply(project, hash, new?, allow_mass_delete?)`. A refusal frees the place of the
    /// upload of a new project; a server that is busy, fails or stops keeps it to be applied again.
    pub(crate) fn git_bundle_apply(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let note = match (args.str("project"), args.str("hash")) {
            (Ok(project), Ok(hash)) => Some(attempt_file(&self.home, project, hash)),
            _ => None,
        };
        let ttl = self.intake.refused_upload_s;
        let _running = crate::writer::Writer::current().running().enter();
        let outcome = match note.as_deref().map(|note| check_refused(note, ttl)) {
            Some(Err(refusal)) => Err(refusal),
            _ => {
                let outcome = self.git_capped(|| self.apply_bundle(request_id, args));
                if let Some(note) = &note {
                    settle_attempt(note, &outcome);
                }
                outcome
            }
        };
        // The upload leaves as soon as it ends, well or not; a busy server has not looked at it yet.
        if outcome
            .as_ref()
            .map_or_else(|e| e.code != ErrorCode::Busy, |_| true)
        {
            match args.flag("new") {
                true => self.drop_new_upload(args),
                false => self.drop_upload(args),
            }
        }
        outcome
    }

    /// Removes the bundle of a project that exists, whole or in parts.
    fn drop_upload(&self, args: &Args<'_>) {
        let (Ok(name), Ok(hash)) = (args.str("project"), args.str("hash")) else {
            return;
        };
        let (Ok(project), Ok(hash)) = (self.project(name), Hash::from_hex(hash)) else {
            return;
        };
        let dir = crate::uploads::directory(&self.home, &project);
        let _ = std::fs::remove_file(dir.join(format!("{}.part", hash.to_hex())));
        let _ = std::fs::remove_file(dir.join(hash.to_hex()));
    }

    // lang:begin
    fn apply_bundle(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let hash = Hash::from_hex(args.str("hash")?)?;
        let new = args.flag("new");
        // The same request again, from a client that stopped waiting for the first one: the request
        // lock made it wait, and it gets what that one did. A new project has its own record.
        let asked = json!({"project": name, "hash": hash.to_hex()});
        if !new
            && !request_id.is_empty()
            && let Some(entry) = ledger::lookup(&self.home, request_id)?
            && entry.check.as_ref() == Some(&asked)
        {
            return Ok(entry.response);
        }
        if new {
            if !request_id.is_empty()
                && let Some(replayed) = self.replay_import(request_id, name)?
            {
                return Ok(replayed);
            }
            self.refuse_existing(name)?;
        }
        let _slot = self.applies.enter(&uploader(args), &self.intake)?;
        note_attempt(
            &attempt_file(&self.home, name, args.str("hash")?),
            self.intake.refused_upload_s,
        )?;
        let unknown = || {
            refused(
                ErrorCode::NotFound,
                "unknown_bundle",
                tr!(es: "el servidor no tiene ese bundle entero: súbelo con git_bundle_put", en: "the server does not have that bundle whole: upload it with git_bundle_put"),
            )
        };
        let project = match new {
            true => None,
            false => Some(self.project(name)?),
        };
        let waiting = match &project {
            None => self
                .home
                .join("uploads")
                .join(NEW_UPLOADS)
                .join(new_upload_name(&uploader(args), name, &hash)),
            Some(p) => crate::uploads::directory(&self.home, p).join(hash.to_hex()),
        };
        let deadline = Instant::now() + Duration::from_secs(self.intake.import_timeout_s);
        let repo = scratch(&self.home)?;
        let bundle = repo.path().join("upload.bundle");
        if !fetch_bundle(&waiting, project.as_deref(), &hash, &bundle)? {
            return Err(unknown());
        }
        init_for(repo.path(), &bundle)?;
        let response = match &project {
            None => self.import_bundle(request_id, args, repo.path(), &bundle, deadline)?,
            Some(p) => {
                let response = self.append_bundle(args, p, repo.path(), &bundle, deadline)?;
                if !request_id.is_empty() {
                    let entry = LedgerEntry {
                        op: "git_bundle_apply".into(),
                        response: response.clone(),
                        check: Some(asked),
                    };
                    ledger::store(&self.home, request_id, &entry, true)?;
                }
                response
            }
        };
        // After an interruption it is still there to be applied again.
        let _ = std::fs::remove_file(&waiting);
        Ok(response)
    }

    /// A project that does not exist: the history becomes `@1..@N`, with everything an import does.
    fn import_bundle(
        &self,
        request_id: &str,
        args: &Args<'_>,
        repo: &Path,
        bundle: &Path,
        deadline: Instant,
    ) -> Result<Value> {
        let name = args.str("project")?;
        let (reference, sha) = unbundle(repo, bundle, deadline)?;
        std::fs::remove_file(bundle)?;
        // The quota asked for, else the default one: the exact one is enforced while it is read.
        let quota = args.0["quota_bytes"]
            .as_u64()
            .filter(|n| *n > 0)
            .or_else(|| self.default_quota(args));
        let import_max = self.intake.import_max();
        check_unpacked(
            &|| sealed(Some(repo)),
            &sha,
            &self.intake,
            quota.map_or(import_max, |q| q.min(import_max)),
            deadline,
        )?;
        let secrets = secrets_of(repo, &sha)?;
        let branch = reference.strip_prefix("refs/heads/").unwrap_or("main");
        let full = format!("refs/heads/{branch}");
        for command in [
            ["update-ref", full.as_str(), sha.as_str()],
            ["symbolic-ref", "HEAD", full.as_str()],
        ] {
            let mut cmd = sealed(Some(repo));
            cmd.args(command);
            run_git(cmd, command[0])?;
        }
        let mut given = args.0.clone();
        given["branch"] = json!(branch);
        given["history"] = json!(true);
        given["secrets_out"] = json!(true);
        let source = GitSource::Dir(repo.to_path_buf());
        self.imports.begin(name)?;
        let outcome = self
            .git_import_run(request_id, &Args(&given), &source)
            .map_err(|mut e| {
                e.message = e.message.replace(
                    &repo.display().to_string(),
                    &tr!(es: "el repositorio subido", en: "the uploaded repository"),
                );
                e
            });
        self.imports.finish(name, &outcome);
        let mut response = outcome?;
        name_secrets(&mut response, secrets);
        Ok(response)
    }

    /// A project that exists: fast-forward only. Every commit is checked before the first one
    /// enters, so that a refusal leaves the trunk as it was.
    fn append_bundle(
        &self,
        args: &Args<'_>,
        project: &Project,
        repo: &Path,
        bundle: &Path,
        deadline: Instant,
    ) -> Result<Value> {
        project.ensure_open()?;
        let tip = project.store.tip();
        let (_, manifest, _) = project.tip_state()?;
        let origin = project.store.record(tip)?.dossier.git.map(|g| g.commit);
        // A project created empty takes a whole history.
        let pristine = tip.0 == 1 && manifest.is_empty() && origin.is_none();
        // What the server's mirror holds, for a bundle that starts from it.
        let mirrored = if pristine {
            None
        } else {
            let (mirror, head, _) = project.mirror_sync_as(object_format(sealed(Some(repo)))?)?;
            let info = repo.join("objects").join("info");
            std::fs::create_dir_all(&info)?;
            std::fs::write(
                info.join("alternates"),
                format!("{}\n", mirror.join("objects").display()),
            )?;
            let mut cmd = sealed(Some(repo));
            cmd.args(["update-ref", "refs/heads/jig-base", &head]);
            run_git(cmd, "update-ref")?;
            Some(head)
        };
        let (_, sha) = unbundle(repo, bundle, deadline)?;
        let base = if pristine {
            None
        } else {
            let follows = |base: &String| {
                let mut cmd = sealed(Some(repo));
                cmd.args(["merge-base", "--is-ancestor", base, &sha]);
                cmd.output().is_ok_and(|o| o.status.success())
            };
            let Some(base) = [origin, mirrored].into_iter().flatten().find(follows) else {
                return Err(refused(
                    ErrorCode::Conflict,
                    "non_fast_forward",
                    tr!(es: "lo subido no es un avance directo del tronco (llega a @{}): trae el tronco con git fetch jig::{}, combina y vuelve a subir, o súbelo a un proyecto que no exista", en: "what you uploaded is not a direct advance of the trunk (it is at @{}): bring the trunk with git fetch jig::{}, combine and upload again, or upload it to a project that does not exist", tip.0, project.name),
                ));
            };
            Some(base)
        };
        if base.as_deref() == Some(sha.as_str()) {
            return Ok(json!({"project": project.name, "tx": tip.0, "commits": 0,
                             "head": sha, "up_to_date": true, "entered": []}));
        }
        let range = match &base {
            Some(base) => format!("{base}..{sha}"),
            None => sha.clone(),
        };
        let mut count = sealed(Some(repo));
        count.args(["rev-list", "--count", "--first-parent", &range, "--"]);
        let count: u64 = run_git(count, "rev-list")?.trim().parse().unwrap_or(0);
        // An empty project takes the history as the upload that creates one does.
        let max = project.tree_caps.push_commits;
        if count > max && !pristine {
            return Err(JigError::invalid(tr!(es: "se suben {count} confirmaciones y a un proyecto que ya existe entran como mucho {max} por vez ([intake] push_commits de jigd.toml): sube por partes", en: "{count} commits are uploaded and a project that already exists takes at most {max} at a time ([intake] push_commits in jigd.toml): upload in parts"))
            .with_details(json!({"reason": "too_many_commits", "max": max, "count": count})));
        }
        check_unpacked(
            &|| sealed(Some(repo)),
            &range,
            &self.intake,
            self.intake.import_max().min(project.quota_left()?),
            deadline,
        )?;
        // The secrets of every commit, also the ones only a merged branch had, to name them.
        let mut secrets = secrets_of(repo, &range)?;
        // Those `[scan]` takes from this client are not left out.
        if args.flag("takes_secrets") {
            let cfg = project.tip_state()?.2;
            let scan = jig_core::review::effective_scan(cfg.scan.as_ref());
            secrets.retain(|(path, _)| crate::landfilter::keeps_name(&scan, path));
        }
        let commits = headers_in(sealed(Some(repo)), &range, false)?;
        let mut given = args.0.clone();
        if pristine {
            given["allow_mass_delete"] = json!(true);
        }
        let args = &Args(&given);
        // How the history spells the files it has, from the commit it follows on.
        let mut names = Spellings::default();
        if let Some(base) = &base {
            let mut cmd = sealed(Some(repo));
            cmd.args(["ls-tree", "-r", "-z", "--name-only", base]);
            for path in run_git(cmd, "ls-tree")?
                .split('\0')
                .filter(|p| !p.is_empty())
            {
                names.add(path)?;
            }
        }
        let mut cat = CatFile::open_with(sealed(Some(repo)))?;
        cat.limit(self.intake.import_max().min(project.quota_left()?));
        let mut source = Bundled {
            store: &project.store,
            repo,
            prev: (base.clone())
                .unwrap_or_else(|| ObjectFormat::of_id(&sha).empty_tree().to_string()),
            cat,
        };
        let mut tracked = Tracked::new(&mut source);
        let mut used = HashSet::new();
        let outcome = (|| -> Result<Value> {
            // `_pinned` keeps `gc` off the contents until the lands name them.
            let (steps, _pinned, excluded, warned) = self.check_steps(
                args,
                project,
                names,
                commits,
                pristine,
                deadline,
                &mut tracked,
            )?;
            used.extend(hashes_of(&steps));
            // The caps of the token are asked of the whole upload, for the same reason as the rest.
            let changes: Vec<usize> = (steps.iter())
                .filter(|s| !s.files.is_empty())
                .map(|s| s.files.len())
                .collect();
            crate::identity_caps::check(project.base_name(), &changes)?;
            // The same for the paths: no upload stops halfway at one its token may not change.
            crate::writer::Writer::current()
                .admit_paths(steps.iter().flat_map(|s| s.files.iter().map(|f| &f.path)))?;
            let mut response =
                self.land_bundle(args, project, tip, &sha, steps, deadline, false)?;
            if !excluded.is_empty() {
                response["excluded_count"] = json!(excluded.len());
                response["excluded"] = json!(&excluded[..excluded.len().min(EXCLUDED_LISTED)]);
            }
            warned.tell(&mut response);
            name_secrets(&mut response, secrets);
            Ok(response)
        })();
        tracked.forget(project, outcome.is_ok().then_some(&used));
        outcome
    }

    /// Asks of each commit what a `land` would refuse, taking its changes and contents from
    /// `source`. With `leave_out`, what an import would not take stays out of each commit and is
    /// listed instead. `names` is how the files the history follows on are spelled.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_steps(
        &self,
        args: &Args<'_>,
        project: &Project,
        mut names: Spellings,
        commits: Vec<Header>,
        leave_out: bool,
        deadline: Instant,
        source: &mut dyn Source,
    ) -> Result<Walked> {
        let _gate = project.ext.gate.enter();
        let (tip, mut tree, cfg) = project.tip_state()?;
        // The first upload into an empty project makes it, as an import does.
        let versioned = tip.0 == 1 && tree.is_empty();
        let store = &project.store;
        let caps = project.tree_caps;
        let mut stored: HashMap<String, (Hash, u64)> = HashMap::new();
        let mut pinned = Vec::new();
        let mut changed = 0u64;
        let mut steps = Vec::new();
        let mut screen = leave_out.then(|| {
            let mut screen = ImportScreen::new(&cfg.land, project.widens_filter());
            screen.deadline = Some(deadline);
            screen.versioned = versioned;
            screen
        });
        let mut excluded = Vec::new();
        let mut listed = std::collections::HashSet::new();
        // Secret names enter only from a client that says it sends what `[scan]` does not block.
        let secret_scan = args
            .flag("takes_secrets")
            .then(|| jig_core::review::effective_scan(cfg.scan.as_ref()));
        let mut watched = Watched::of(&tree);
        // A destination without a `jig.toml` also takes the brakes of the one that arrives.
        let own_rules = tree.get(&jig_types::RelPath::new(CONFIG_FILE)?).is_some();
        let arriving = match commits.last() {
            Some(head) if !own_rules => Some(arriving_scan(source.config_of(head)?.as_ref())),
            _ => None,
        };
        let public = arriving.is_some() && project.is_public_project()?;
        let mut warned = Warned::default();
        for commit in commits {
            check_deadline(Some(deadline))?;
            let wrap = |e: JigError| not_entered(&commit.sha, 0, e);
            let raws = source.changes(&commit, caps.max_changes()).map_err(wrap)?;
            changed = changed.saturating_add(raws.len() as u64);
            caps.check_total(changed).map_err(wrap)?;
            let mut files = Vec::new();
            // Deletions first: one commit may change how a name is spelled.
            for raw in raws.iter().filter(|r| r.status == b'D') {
                names.remove(&raw.path);
            }
            for raw in raws.iter().filter(|r| r.status != b'D') {
                if raw.new_mode == "160000" {
                    names.remove(&raw.path);
                } else {
                    names.add(&raw.path).map_err(wrap)?;
                }
            }
            for raw in &raws {
                let path = safe_path(&raw.path).map_err(wrap)?;
                // A submodule holds no entry.
                if raw.status == b'D' || raw.new_mode == "160000" {
                    if tree.get(&path).is_some() {
                        files.push(InlineFile::deleted(path));
                    }
                    continue;
                }
                if !matches!(raw.new_mode.as_str(), "100644" | "100755" | "120000") {
                    return Err(wrap(JigError::invalid(
                        tr!(es: "{}: modo Git {} no soportado", en: "{}: Git mode {} not supported", raw.path, raw.new_mode),
                    )));
                }
                if jig_scan::is_blocked_path(&path)
                    && ((secret_scan.as_ref())
                        .is_none_or(|scan| crate::landfilter::keeps_name(scan, path.as_str()))
                        || (arriving.as_ref())
                            .is_some_and(|scan| crate::landfilter::keeps_name(scan, path.as_str())))
                {
                    // A version jig already has stays as it is.
                    let kept = tree.get(&path).is_some();
                    if !kept {
                        names.remove(&raw.path);
                    }
                    if listed.insert(path.clone()) {
                        let why = match kept {
                            true => crate::landfilter::KEPT_SECRET,
                            false => crate::landfilter::SECRET,
                        };
                        excluded.push(json!({"path": path.as_str(), "commit": commit.sha,
                            "why": crate::landfilter::said(why), "exposed_in_git": true, "kept_by_filter": kept}));
                    }
                    continue;
                }
                let (hash, size) = match stored.get(&raw.new_sha) {
                    Some(known) => *known,
                    None => {
                        let (hash, size) = source.content(&raw.new_sha).map_err(wrap)?;
                        // Kept from `gc` until the upload ends.
                        pinned.push(project.pin([hash]));
                        stored.insert(raw.new_sha.clone(), (hash, size));
                        (hash, size)
                    }
                };
                let link = raw.new_mode == "120000";
                // Making a project, a link jig does not take is left out and named, as by an import.
                // Later it refuses the upload.
                if link && versioned && screen.is_some() {
                    let most = jig_scan::MAX_LINK + 1;
                    let target = store.blobs().read_range(&hash, 0, most);
                    if !jig_scan::link_stays_inside(&path, &target.map_err(wrap)?) {
                        names.remove(&raw.path);
                        if listed.insert(path.clone()) {
                            excluded.push(json!({"path": path.as_str(), "commit": commit.sha,
                                "why": crate::landfilter::LEFT_LINK.get(), "exposed_in_git": false,
                                "kept_by_filter": false}));
                        }
                        continue;
                    }
                }
                let looked = match &arriving {
                    Some(scan) => {
                        look_inside(store, scan, public, &path, link, &hash).map_err(wrap)?
                    }
                    None => Default::default(),
                };
                if let Some(why) = looked.why {
                    // The version jig has stays.
                    let kept = tree.get(&path).is_some();
                    if !kept {
                        names.remove(&raw.path);
                    }
                    if listed.insert(path.clone()) {
                        excluded.push(json!({"path": path.as_str(), "commit": commit.sha,
                            "why": crate::landfilter::said(&why), "exposed_in_git": true, "kept_by_filter": kept}));
                    }
                    continue;
                }
                warned.add(looked.warnings);
                files.push(InlineFile {
                    versioned,
                    ..InlineFile::stored(path, hash, size, &raw.new_mode)
                });
            }
            let mut next = None;
            if !files.is_empty() {
                let mut after = applied(store, &tree, &files).map_err(wrap)?;
                Watched::check_clashes(&after, &files).map_err(wrap)?;
                if let Some(screen) = screen.as_mut() {
                    let sent: Vec<_> = (files.iter())
                        .filter_map(|f| after.get(&f.path).map(|e| (f.path.clone(), e.size)))
                        .collect();
                    let paths: Vec<_> = sent.iter().map(|(path, _)| path.clone()).collect();
                    screen.sweep(store, &mut after, &paths).map_err(wrap)?;
                    for (path, size) in sent {
                        if after.get(&path).is_some() {
                            continue;
                        }
                        files.retain(|f| f.path != path);
                        let mut kept = false;
                        if let Some(old) = tree.get(&path) {
                            // Of an upload, what jig has stays; of a bundle it is deleted.
                            if source.leaves_out_secrets() {
                                after.insert(path.clone(), *old);
                                kept = true;
                            } else {
                                files.push(InlineFile::deleted(path.clone()));
                            }
                        }
                        if listed.insert(path.clone()) {
                            excluded.push(json!({"path": path.as_str(), "size": size,
                                "commit": commit.sha, "why": screen.why(path.as_str()),
                                "exposed_in_git": false, "kept_by_filter": kept}));
                        }
                    }
                }
                next = (!files.is_empty()).then_some(after);
            }
            if let Some(next) = next {
                self.check_commit_of(
                    args,
                    project,
                    &cfg,
                    &mut watched,
                    &tree,
                    &next,
                    &files,
                    &commit,
                )
                .map_err(wrap)?;
                // About what the manifest of this tree takes on disk.
                let manifest_bytes: u64 = next
                    .entries
                    .keys()
                    .map(|p| p.as_str().len() as u64 + MANIFEST_ENTRY_BYTES)
                    .sum();
                caps.check_commit(next.len() as u64)
                    .and_then(|()| store.check_new_tree(&next))
                    .and_then(|()| project.check_quota_with(manifest_bytes))
                    .map_err(wrap)?;
                tree = next.into();
            }
            steps.push(Step {
                commit,
                files,
                merged: Vec::new(),
            });
        }
        store.sync_blobs()?;
        Ok((steps, pinned, excluded, warned))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_commit_of(
        &self,
        args: &Args<'_>,
        project: &Project,
        cfg: &crate::config::ProjectConfig,
        watched: &mut Watched,
        old: &Manifest,
        next: &Manifest,
        files: &[InlineFile],
        commit: &Header,
    ) -> Result<()> {
        check_sent_keeping(project, next, files, &mut watched.rules)?;
        let mine = diff(old, next);
        watched.check_names(old, next, &mine)?;
        crate::landfilter::screen(&project.store, &cfg.land, project.widens_filter(), &mine)?;
        check_land_size(project, old, &mine)?;
        crate::land::guard_mass_delete(
            &mine,
            old.len(),
            &cfg.land,
            args.flag("allow_mass_delete"),
        )?;
        let motive = capped_message(&commit.message).0.motive;
        let reasons = project.hold_reasons(old, next, &mine, None, &motive)?;
        if !reasons.is_empty() {
            return Err(refused(
                ErrorCode::Conflict,
                "needs_approval",
                tr!(es: "toca algo que pide la aprobación de una persona y una subida de historia no puede esperarla: entra ese cambio con jig land", en: "it touches something that needs a person’s approval and a history upload cannot wait for it: land that change with jig land"),
            ).with_next("jig land"));
        }
        Ok(())
    }
    // lang:end

    /// One `land` per commit, each joined from the change before it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn land_bundle(
        &self,
        args: &Args<'_>,
        project: &Project,
        tip: TxId,
        head: &str,
        steps: Vec<Step>,
        deadline: Instant,
        keep_author: bool,
    ) -> Result<Value> {
        // Every commit is made ready first; then all enter at once, or none does.
        let changing = steps.iter().filter(|s| !s.files.is_empty()).count();
        // Many at once go one at a time, not as jobs that each hold whole trees.
        if changing > 1 && self.enters_without_gate(project)? {
            return self.land_chain(args, project, tip, head, &steps, deadline, keep_author);
        }
        let mut group = Group {
            id: (changing > 1).then(crate::batch::next_group),
            ..Group::default()
        };
        // Each commit, with its place among the lands if it changes something.
        let mut queued: Vec<(String, Option<usize>)> = Vec::new();
        for Step {
            commit,
            files,
            merged,
        } in steps
        {
            if files.is_empty() {
                queued.push((commit.sha, None));
                continue;
            }
            let wrap = |e: JigError| not_entered(&commit.sha, 0, e);
            check_deadline(Some(deadline)).map_err(wrap)?;
            crate::writer::Writer::current()
                .check_token()
                .map_err(wrap)?;
            let (extras, motive) = step_extras(&commit, merged, keep_author);
            let place = group.jobs.len();
            // The same commit over the same change: sent again, it does not enter twice.
            let at = tip.0 + place as u64;
            let id = format!("gitbundle-{}-{}-{at}", project.name, commit.sha);
            self.land_without_folder(
                &id,
                args,
                project,
                &files,
                Some(tip.0),
                extras,
                &motive,
                Some(&mut group),
            )
            .map_err(wrap)?;
            queued.push((commit.sha, Some(place)));
        }
        let Group { id, jobs, pins } = group;
        let outcomes: Vec<Result<Outcome>> = match id {
            Some(_) => project.submit_group(jobs),
            None => jobs
                .into_iter()
                .map(|(job, inbox)| project.submit(job, &inbox))
                .collect(),
        };
        drop(pins);
        // The culprit's error says more than the «try again» of the rest of its group.
        let mut failure: Option<(usize, JigError)> = None;
        for (place, outcome) in outcomes.iter().enumerate() {
            if let Err(e) = outcome
                && failure
                    .as_ref()
                    .is_none_or(|(_, f)| f.code == ErrorCode::Busy)
            {
                failure = Some((place, e.clone()));
            }
        }
        if let Some((place, e)) = failure {
            let sha = queued
                .iter()
                .find(|(_, at)| *at == Some(place))
                .map_or(head, |(sha, _)| sha.as_str());
            // The trunk moved under the upload.
            if e.details["reason"] == "file_conflict" {
                return Err(crate::history::non_fast_forward(project.store.tip()));
            }
            return Err(not_entered(sha, 0, e));
        }
        let entered: Vec<Value> = queued
            .into_iter()
            .map(|(sha, at)| {
                let tx = at.and_then(|at| match &outcomes[at] {
                    Ok(Outcome::Landed(landed)) => landed.response["tx"].as_u64(),
                    _ => None,
                });
                match tx {
                    Some(tx) => json!({"commit": sha, "tx": tx}),
                    None => json!({"commit": sha, "tx": null, "skipped": "sin cambios"}),
                }
            })
            .collect();
        let tx = project.store.tip().0;
        Ok(
            json!({"project": project.name, "tx": tx, "commits": entered.len(), "head": head,
                  "up_to_date": false, "entered": entered}),
        )
    }
}

/// What a commit of a history says of its `@N`: the card and the motive.
fn step_extras(commit: &Header, merged: Vec<String>, keep_author: bool) -> (LandExtras, String) {
    let parsed = capped_message(&commit.message).0;
    let motive = match parsed.motive.is_empty() {
        true => "(sin mensaje)".to_string(),
        false => parsed.motive,
    };
    let mut origin = GitOrigin {
        merged,
        commit: commit.sha.clone(),
        author: commit.author.clone(),
        committer: commit.committer.clone(),
        message: commit.message.clone(),
        claimed: None,
    };
    // Whose author is who uploads: what Git says of it is kept as said.
    if keep_author {
        origin.claimed = Some(crate::gitbridge::claimed(&origin));
    }
    let extras = LandExtras {
        git: Some(origin),
        record_task: Some("subida desde git".into()),
        keep_author,
        ..LandExtras::default()
    };
    (extras, motive)
}

#[path = "history_land.rs"]
mod chain;
use chain::{Watched, check_land_size};

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    pub(crate) struct Fixture {
        pub(crate) server: Server,
        pub(crate) repo: tempfile::TempDir,
        _home: tempfile::TempDir,
        _work: tempfile::TempDir,
    }

    /// The scratch repository takes the format the bundle names, and so does the mirror a later
    /// upload is compared with.
    #[test]
    fn a_sha256_bundle_makes_a_project_and_goes_on_top_of_it() {
        let fx = fixture();
        std::fs::remove_dir_all(fx.repo.path().join(".git")).unwrap();
        fx.git(&["init", "-q", "-b", "main", "--object-format=sha256"]);
        let first = fx.commit("a.txt", "uno\n");
        assert_eq!(first.len(), 64);
        fx.upload("p", "main", true);
        let second = fx.commit("a.txt", "dos\n");
        fx.upload("p", "main", false);
        let shown = |tx: u64| fx.ok("show", json!({"project": "p", "tx": tx}));
        assert_eq!(shown(1)["origin_commit"], json!(first));
        assert_eq!(shown(2)["origin_commit"], json!(second));
    }

    /// A server that only hosts, and an empty repository of the caller.
    pub(crate) fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open_with(
            home.path(),
            work.path(),
            crate::policy::ServerPolicy {
                host_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        let repo = tempfile::tempdir().unwrap();
        let fx = Fixture {
            server,
            repo,
            _home: home,
            _work: work,
        };
        fx.git(&["init", "-q", "-b", "main"]);
        fx
    }

    impl Fixture {
        /// Stops the server and opens another one on the same home, as a restarted `jigd` does.
        pub(crate) fn restart(&mut self) {
            let spare = tempfile::tempdir().unwrap();
            let policy = || crate::policy::ServerPolicy {
                host_only: true,
                ..Default::default()
            };
            // The old one lets go of the home lock only when it is dropped.
            drop(std::mem::replace(
                &mut self.server,
                Server::open_with(spare.path(), self._work.path(), policy()).unwrap(),
            ));
            self.server =
                Server::open_with(self._home.path(), self._work.path(), policy()).unwrap();
        }

        pub(crate) fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(self.repo.path())
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Ana")
                .env("GIT_AUTHOR_EMAIL", "ana@example.com")
                .env("GIT_COMMITTER_NAME", "Ana")
                .env("GIT_COMMITTER_EMAIL", "ana@example.com")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        }

        fn commit(&self, path: &str, text: &str) -> String {
            std::fs::write(self.repo.path().join(path), text).unwrap();
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", path]);
            self.git(&["rev-parse", "HEAD"])
        }

        pub(crate) fn call(&self, op: &str, args: Value) -> Value {
            self.server
                .handle_value(json!({"id": "", "op": op, "args": args}))
        }

        pub(crate) fn ok(&self, op: &str, args: Value) -> Value {
            let reply = self.call(op, args);
            assert_eq!(reply["ok"], true, "{op}: {reply}");
            reply["result"].clone()
        }

        /// Bundles `range`, uploads it in two parts and applies it.
        pub(crate) fn upload(&self, project: &str, range: &str, new: bool) -> Value {
            let out = tempfile::tempdir().unwrap();
            let file = out.path().join("b");
            self.git(&["bundle", "create", "-q", file.to_str().unwrap(), range]);
            let bytes = std::fs::read(file).unwrap();
            let hash = Hash::of(&bytes).to_hex();
            let half = bytes.len() / 2;
            for (from, to) in [(0, half), (half, bytes.len())] {
                self.ok(
                    "git_bundle_put",
                    json!({"project": project, "hash": hash, "offset": from, "new": new,
                           "data": STANDARD.encode(&bytes[from..to]), "last": to == bytes.len()}),
                );
            }
            self.call(
                "git_bundle_apply",
                json!({"project": project, "hash": hash, "new": new}),
            )
        }

        pub(crate) fn tip(&self, project: &str) -> u64 {
            self.server.project(project).unwrap().store.tip().0
        }
    }

    /// Contents of `texts` that the server still holds: in a project's store or waiting in `uploads/`.
    fn left(fx: &Fixture, project: &str, texts: &[&str]) -> Vec<String> {
        let store = &fx.server.project(project).ok();
        let mut found: Vec<String> = texts
            .iter()
            .filter(|t| {
                store
                    .as_ref()
                    .is_some_and(|p| p.store.blobs().contains(&Hash::of(t.as_bytes())))
            })
            .map(|t| format!("blob {t:?}"))
            .collect();
        let mut dirs = vec![fx._home.path().join("uploads")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match entry.path().is_dir() {
                    true => dirs.push(entry.path()),
                    false => found.push(format!("upload {}", entry.path().display())),
                }
            }
        }
        found
    }

    fn write(fx: &Fixture, path: &str, text: &str) {
        std::fs::write(fx.repo.path().join(path), text).unwrap();
        fx.git(&["add", "-f", path]);
    }

    fn save(fx: &Fixture, message: &str) {
        fx.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }

    const ENV: &str = "KEY=invented-old\n";
    const PEM: &str = "invented-private-key\n";

    /// Uploads `main` and answers the change it is at, with no secret in the store.
    fn taken(fx: &Fixture, project: &str, new: bool) -> (u64, String) {
        let reply = fx.upload(project, "main", new);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(left(fx, project, &[ENV, PEM]), Vec::<String>::new());
        assert_eq!(held(fx, project), 0, "the bundle stays");
        (
            reply["result"]["tx"].as_u64().unwrap(),
            reply["result"]["excluded"].to_string(),
        )
    }

    /// The files of bundles the server holds for `project`.
    fn held(fx: &Fixture, project: &str) -> usize {
        fn count(dir: &std::path::Path) -> usize {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return 0;
            };
            entries
                .flatten()
                .map(|e| match e.path().is_dir() {
                    true => count(&e.path()),
                    false => 1,
                })
                .sum()
        }
        let p = fx.server.project(project).unwrap();
        count(&crate::uploads::directory(&fx.server.home, &p))
    }

    #[test]
    fn secrets_stay_out_and_the_upload_goes_on_to_the_same_change_every_time() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, ".env", ENV);
        write(&fx, "app.py", "print(1)\n");
        save(&fx, "uno");
        fx.git(&["rm", "-q", ".env"]);
        save(&fx, "dos");
        write(&fx, "server.pem", PEM);
        write(&fx, "more.py", "y\n");
        save(&fx, "tres");
        let (tx, named) = taken(&fx, "p", false);
        assert!(
            named.contains(".env") && named.contains("server.pem"),
            "{named}"
        );
        assert_eq!(taken(&fx, "p", false).0, tx, "sent again");
        write(&fx, "app.py", "print(2)\n");
        save(&fx, "cuatro");
        assert_eq!(taken(&fx, "p", false).0, tx + 1, "on top of it");
        assert_eq!(taken(&fx, "p", false).0, tx + 1);
    }

    #[test]
    fn a_commit_that_only_changes_a_secret_enters_nothing_and_later_ones_follow() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, "app.py", "print(1)\n");
        save(&fx, "uno");
        let (tx, _) = taken(&fx, "p", false);
        write(&fx, ".env", ENV);
        save(&fx, "only the secret");
        assert_eq!(taken(&fx, "p", false).0, tx);
        assert_eq!(taken(&fx, "p", false).0, tx);
        write(&fx, "app.py", "print(2)\n");
        save(&fx, "tres");
        assert_eq!(taken(&fx, "p", false).0, tx + 1);
    }

    #[test]
    fn a_secret_deleted_or_renamed_later_does_not_stop_the_upload() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, ".env", ENV);
        write(&fx, "server.pem", PEM);
        write(&fx, "app.py", "print(1)\n");
        save(&fx, "uno");
        let (tx, _) = taken(&fx, "p", false);
        fx.git(&["rm", "-q", "server.pem"]);
        save(&fx, "deleted");
        assert_eq!(taken(&fx, "p", false).0, tx);
        fx.git(&["mv", ".env", ".env.production"]);
        save(&fx, "renamed");
        let (same, named) = taken(&fx, "p", false);
        assert_eq!(same, tx);
        assert!(named.contains(".env.production"), "{named}");
    }

    #[test]
    fn a_secret_born_and_deleted_on_a_merged_branch_is_named_and_the_merge_enters() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, "app.py", "print(1)\n");
        save(&fx, "uno");
        fx.git(&["checkout", "-q", "-b", "side"]);
        write(&fx, ".env", ENV);
        save(&fx, "born");
        fx.git(&["rm", "-q", ".env"]);
        save(&fx, "gone");
        fx.git(&["checkout", "-q", "main"]);
        write(&fx, "more.py", "y\n");
        save(&fx, "dos");
        fx.git(&["merge", "-q", "--no-ff", "side", "-m", "join"]);
        let (tx, named) = taken(&fx, "p", false);
        assert!(named.contains(".env"), "{named}");
        assert_eq!(taken(&fx, "p", false).0, tx);
    }

    #[test]
    fn what_an_upload_stored_before_it_was_refused_is_removed() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, "base.txt", "base\n");
        save(&fx, "uno");
        assert_eq!(fx.upload("p", "main", false)["ok"], true);
        write(&fx, ".gitignore", "private.txt\n");
        write(&fx, "good.txt", "invented-good\n");
        save(&fx, "dos");
        write(&fx, "private.txt", "invented-ignored\n");
        save(&fx, "tres");
        let reply = fx.upload("p", "main", false);
        assert_eq!(
            reply["error"]["details"]["paths"][0], "private.txt",
            "{reply}"
        );
        let texts = ["invented-good\n", "invented-ignored\n"];
        assert_eq!(left(&fx, "p", &texts), Vec::<String>::new());
    }

    #[test]
    fn the_upload_after_a_refused_one_enters_at_once() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, "base.txt", "base\n");
        save(&fx, "uno");
        assert_eq!(fx.upload("p", "main", false)["ok"], true);
        let base = fx.git(&["rev-parse", "HEAD"]);
        write(&fx, ".gitignore", "private.txt\n");
        write(&fx, "good.txt", "invented-good\n");
        save(&fx, "dos");
        write(&fx, "private.txt", "invented-ignored\n");
        save(&fx, "tres");
        assert_eq!(fx.upload("p", "main", false)["ok"], false);
        // The same content again, without what was refused.
        fx.git(&["reset", "-q", "--hard", base.trim()]);
        write(&fx, "good.txt", "invented-good\n");
        save(&fx, "cuatro");
        let reply = fx.upload("p", "main", false);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            left(&fx, "p", &["invented-good\n"]),
            ["blob \"invented-good\\n\""]
        );
    }

    #[test]
    fn what_a_first_upload_leaves_out_is_not_kept() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        write(&fx, ".gitignore", "private.txt\n");
        write(&fx, "private.txt", "invented-ignored\n");
        save(&fx, "uno");
        write(&fx, ".jigignore", "local.txt\n");
        write(&fx, "local.txt", "invented-local\n");
        save(&fx, "dos");
        let reply = fx.upload("p", "main", false);
        // Git versions `private.txt` whatever `.gitignore` says; `.jigignore` is jig's own.
        assert_eq!(reply["result"]["excluded_count"], 1, "{reply}");
        assert_eq!(
            reply["result"]["excluded"][0]["path"], "local.txt",
            "{reply}"
        );
        assert_eq!(left(&fx, "p", &["invented-local\n"]), Vec::<String>::new());
        assert_eq!(
            left(&fx, "p", &["invented-ignored\n"]),
            ["blob \"invented-ignored\\n\""]
        );
    }

    #[test]
    fn a_new_project_from_a_bundle_takes_no_secret_and_names_it() {
        let fx = fixture();
        write(&fx, ".env", ENV);
        write(&fx, "app.py", "print(1)\n");
        save(&fx, "uno");
        fx.git(&["checkout", "-q", "-b", "side"]);
        write(&fx, "server.pem", PEM);
        save(&fx, "born");
        fx.git(&["rm", "-q", "server.pem"]);
        save(&fx, "gone");
        fx.git(&["checkout", "-q", "main"]);
        fx.git(&["merge", "-q", "--no-ff", "side", "-m", "join"]);
        let reply = fx.upload("q", "main", true);
        assert_eq!(reply["ok"], true, "{reply}");
        let named = reply["result"]["excluded"].to_string();
        assert!(
            named.contains(".env") && named.contains("server.pem"),
            "{reply}"
        );
        assert_eq!(left(&fx, "q", &[ENV, PEM]), Vec::<String>::new());
    }

    #[test]
    fn a_history_makes_a_project_and_later_commits_append_to_it() {
        let fx = fixture();
        fx.commit("a.txt", "uno\n");
        fx.commit("b.txt", "dos\n");
        let head = fx.commit("a.txt", "tres\n");
        let made = fx.upload("p", "main", true);
        assert_eq!(made["result"]["tx"], 3, "{made}");

        fx.commit("c.txt", "c\n");
        fx.commit("d.txt", "d\n");
        let added = fx.upload("p", &format!("{head}..main"), false);
        assert_eq!(added["result"]["tx"], 5, "{added}");
        let again = fx.upload("p", "main", false);
        assert_eq!(again["result"]["up_to_date"], true, "{again}");

        let taken = fx.call(
            "git_bundle_put",
            json!({"project": "p", "hash": Hash::of(b"x").to_hex(), "offset": 0, "new": true,
                   "data": STANDARD.encode(b"x"), "last": true}),
        );
        assert_eq!(
            taken["error"]["details"]["reason"], "project_exists",
            "{taken}"
        );

        fx.git(&["checkout", "-q", "--orphan", "otra"]);
        fx.commit("z.txt", "z\n");
        let apart = fx.upload("p", "otra", false);
        assert_eq!(
            apart["error"]["details"]["reason"], "non_fast_forward",
            "{apart}"
        );
        assert_eq!(fx.tip("p"), 5);
    }

    /// Another change that enters `path` while a history is about to be written.
    fn land_before_the_commit(path: &'static str) {
        crate::batch::tests::BEFORE_COMMIT.set(Some(Box::new(move |p: &Project| {
            let (tip, before) = p.store.tip_manifest_shared().unwrap();
            let mut next = (*before).clone();
            let entry = jig_types::Entry {
                kind: jig_types::EntryKind::File { executable: false },
                hash: p.store.put_bytes(b"ajeno\n").unwrap(),
                size: 6,
                mode: None,
            };
            next.entries.insert(RelPath::new(path).unwrap(), entry);
            let record = crate::batch::tests::record(&p.store, tip.0 + 1, &before, &next);
            p.store.append_all(std::slice::from_ref(&record)).unwrap();
        })));
    }

    #[test]
    fn the_trees_of_a_history_are_kept_as_what_each_one_changes() {
        let fx = fixture();
        for n in 0..300 {
            write(&fx, &format!("f{n}.txt"), "igual\n");
        }
        save(&fx, "muchos");
        for n in 0..120 {
            fx.commit("f7.txt", &format!("{n}\n"));
        }
        assert_eq!(fx.upload("p", "main", true)["ok"], true);
        let project = fx.server.project("p").unwrap();
        assert_eq!(fx.tip("p"), 121);
        let head = fx.git(&["rev-parse", "HEAD"]);
        for n in 0..120 {
            fx.commit("f8.txt", &format!("{n}\n"));
        }
        let added = fx.upload("p", &format!("{}..main", head.trim()), false);
        assert_eq!(added["result"]["commits"], 120, "{added}");
        // Each tree is a record over the one before, naming the one file it changes; a chain that
        // fills up starts again with a whole one.
        let store = &project.store;
        let mut whole = 0;
        for tx in 122..=fx.tip("p") {
            let manifest = store.record(TxId(tx)).unwrap().manifest;
            let (contents, base) = store.blobs().manifest_refs(&manifest).unwrap().unwrap();
            match base {
                Some(base) => {
                    assert_eq!(base, store.record(TxId(tx - 1)).unwrap().manifest, "@{tx}");
                    assert_eq!(contents.len(), 1, "@{tx}");
                }
                None => whole += 1,
            }
            // Every tree reads back.
            let tree = store.manifest(TxId(tx)).unwrap();
            assert_eq!(tree.entries.len(), 300, "@{tx}");
        }
        assert!(whole <= 1, "{whole} whole manifests");
    }

    #[test]
    fn a_history_enters_over_what_landed_meanwhile_unless_it_wrote_the_same_path() {
        let fx = fixture();
        fx.commit("a.txt", "a\n");
        assert_eq!(fx.upload("p", "main", true)["ok"], true);
        let tip = fx.tip("p");
        let head = fx.git(&["rev-parse", "HEAD"]);
        fx.commit("b.txt", "b\n");
        fx.commit("c.txt", "c\n");
        land_before_the_commit("otro.txt");
        let added = fx.upload("p", &format!("{}..main", head.trim()), false);
        assert_eq!(added["result"]["tx"], tip + 3, "{added}");
        assert_eq!(added["result"]["entered"][0]["tx"], tip + 2, "{added}");

        // A project of its own: what entered on top is in the tree of the first one now.
        assert_eq!(fx.upload("q", "main", true)["ok"], true);
        let tip = fx.tip("q");
        let head = fx.git(&["rev-parse", "HEAD"]);
        fx.commit("d.txt", "d\n");
        fx.commit("e.txt", "e\n");
        land_before_the_commit("e.txt");
        let refused = fx.upload("q", &format!("{}..main", head.trim()), false);
        assert_eq!(
            refused["error"]["details"]["reason"], "non_fast_forward",
            "{refused}"
        );
        assert_eq!(fx.tip("q"), tip + 1);
    }

    #[test]
    fn an_empty_project_takes_a_history_without_its_secrets_and_what_comes_on_top() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        fx.commit("a.txt", "uno\n");
        fx.commit(".env", "X=1\n");
        let taken = fx.upload("p", "main", false);
        assert_eq!(taken["result"]["tx"], 2, "{taken}");
        assert_eq!(taken["result"]["excluded"][0]["path"], ".env", "{taken}");

        fx.commit("b.txt", "dos\n");
        let added = fx.upload("p", "main", false);
        assert_eq!(added["result"]["tx"], 3, "{added}");
    }

    /// A whole upload of `bytes` for the new project `project`, as the network would say `who` it is.
    pub(crate) fn put_new(
        fx: &Fixture,
        who: &str,
        project: &str,
        bytes: &[u8],
        last: bool,
    ) -> Value {
        let args = json!({"project": project, "hash": Hash::of(bytes).to_hex(), "offset": 0,
                          "new": true, "data": STANDARD.encode(bytes), "last": last});
        fx.server
            .handle_value(json!({"id": "", "op": "git_bundle_put", "args": args,
                                      "caller": {"id": "agente", "upload": who}}))
    }

    pub(crate) fn apply_new(fx: &Fixture, who: &str, project: &str, bytes: &[u8]) -> Value {
        let args = json!({"project": project, "hash": Hash::of(bytes).to_hex(), "new": true});
        fx.server
            .handle_value(json!({"id": "", "op": "git_bundle_apply", "args": args,
                                      "caller": {"id": "agente", "upload": who}}))
    }

    #[test]
    fn each_identity_has_a_few_pending_uploads_of_new_projects() {
        let fx = fixture();
        for name in ["p", "q", "r", "s"] {
            let sent = put_new(&fx, "ana", name, name.as_bytes(), true);
            assert_eq!(sent["ok"], true, "{name}: {sent}");
        }
        let fifth = put_new(&fx, "ana", "t", b"cinco", true);
        assert_eq!(
            fifth["error"]["details"]["reason"], "upload_pending",
            "{fifth}"
        );
        // Another identity is not held back, and a project already pending may be sent again.
        assert_eq!(put_new(&fx, "eva", "t", b"cinco", true)["ok"], true);
        assert_eq!(put_new(&fx, "ana", "p", b"otra vez", true)["ok"], true);
    }

    #[test]
    fn a_refused_or_expired_upload_frees_its_place() {
        let fx = fixture();
        put_new(&fx, "ana", "p", b"no soy un bundle", true);
        let refused = apply_new(&fx, "ana", "p", b"no soy un bundle");
        assert_eq!(
            refused["error"]["details"]["reason"], "bad_bundle",
            "{refused}"
        );
        assert_eq!(put_new(&fx, "ana", "q", b"dos", true)["ok"], true);

        let dir = fx._home.path().join("uploads").join(NEW_UPLOADS);
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.path())
                .unwrap();
            file.set_modified(old).unwrap();
        }
        assert_eq!(put_new(&fx, "ana", "r", b"tres", true)["ok"], true);
    }

    #[test]
    fn an_applied_upload_frees_its_place_and_parts_have_a_cap() {
        let mut fx = fixture();
        fx.commit("a.txt", "uno\n");
        let made = fx.upload("p", "main", true);
        assert_eq!(made["result"]["tx"], 1, "{made}");
        let dir = fx._home.path().join("uploads").join(NEW_UPLOADS);
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);

        fx.server.intake.land_max_mb = 1;
        let big = put_new(&fx, "local", "q", &vec![0; (1 << 20) + 1], true);
        assert_eq!(big["error"]["details"]["reason"], "land_too_large", "{big}");
    }

    #[test]
    fn an_empty_project_takes_the_scan_rules_of_the_bundle_that_arrives() {
        let fx = fixture();
        // Split so that this file carries no token shape.
        let key = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
        write(
            &fx,
            "jig.toml",
            "[scan]\nenv = \"block\"\nkeys = \"block\"\n",
        );
        write(&fx, ".env", ENV);
        write(&fx, "id.pem", PEM);
        write(&fx, "k.txt", &format!("{key}\n"));
        save(&fx, "reglas");
        fx.ok("project_create", json!({"project": "vacio"}));
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("b");
        fx.git(&["bundle", "create", "-q", file.to_str().unwrap(), "main"]);
        let bytes = std::fs::read(file).unwrap();
        let hash = Hash::of(&bytes).to_hex();
        fx.ok(
            "git_bundle_put",
            json!({"project": "vacio", "hash": hash, "offset": 0, "new": false,
                   "data": STANDARD.encode(&bytes), "last": true}),
        );
        let reply = fx.ok(
            "git_bundle_apply",
            json!({"project": "vacio", "hash": hash, "new": false, "takes_secrets": true}),
        );
        assert!(!reply.to_string().contains(key), "{reply}");
        let (_, tree, _) = fx.server.project("vacio").unwrap().tip_state().unwrap();
        for path in [".env", "id.pem", "k.txt"] {
            let held = jig_types::RelPath::new(path).unwrap();
            assert!(tree.get(&held).is_none(), "{path} entered: {reply}");
            assert!(reply.to_string().contains(path), "{path}: {reply}");
        }
        let rules = jig_types::RelPath::new("jig.toml").unwrap();
        assert!(tree.get(&rules).is_some(), "{reply}");
    }

    #[test]
    fn a_preview_looks_inside_what_is_sent_whole_as_the_upload_does() {
        let fx = fixture();
        // Split so that this file carries no token shape.
        let key = concat!("ghp", "_0123456789abcdefghijABCDEFGHIJ012345");
        let file = |path: &str, text: &str| {
            json!({"path": path, "size": text.len(), "link": false, "commit": "c",
                   "deleted": false, "head": STANDARD.encode(text)})
        };
        let ask = |project: &str, new: bool| {
            let files = [
                file("jig.toml", "[scan]\nkeys = \"block\"\n"),
                file("k.txt", &format!("{key}\n")),
            ];
            fx.ok(
                "history_missing",
                json!({"project": project, "new": new, "hashes": [], "takes_secrets": true,
                       "files": files}),
            )
        };
        fx.ok("project_create", json!({"project": "vacio"}));
        for (project, new) in [("vacio", false), ("nuevo", true)] {
            let said = ask(project, new);
            assert_eq!(said["excluded"][0]["path"], "k.txt", "{said}");
            assert_eq!(said["looks_inside"], true, "{said}");
            assert!(!said.to_string().contains(key), "{said}");
        }
    }

    #[test]
    fn what_is_not_a_bundle_is_refused_and_makes_no_project() {
        let fx = fixture();
        let bytes = b"no soy un bundle";
        let hash = Hash::of(bytes).to_hex();
        fx.ok(
            "git_bundle_put",
            json!({"project": "p", "hash": hash, "offset": 0, "new": true,
                   "data": STANDARD.encode(bytes), "last": true}),
        );
        let reply = fx.call(
            "git_bundle_apply",
            json!({"project": "p", "hash": hash, "new": true}),
        );
        assert_eq!(reply["error"]["details"]["reason"], "bad_bundle", "{reply}");
        assert!(fx.server.project("p").is_err());
    }

    /// A client that stops waiting sends the same request again: it gets what the first one did.
    #[test]
    fn sending_an_apply_again_with_its_id_answers_what_the_first_one_did() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        fx.commit("a.txt", "uno\n");
        let out = tempfile::tempdir().unwrap();
        let file = out.path().join("b");
        fx.git(&["bundle", "create", "-q", file.to_str().unwrap(), "main"]);
        let bytes = std::fs::read(file).unwrap();
        let hash = Hash::of(&bytes).to_hex();
        fx.ok(
            "git_bundle_put",
            json!({"project": "p", "hash": hash, "offset": 0, "last": true,
                   "data": STANDARD.encode(&bytes)}),
        );
        let apply = || {
            fx.server
                .handle_value(json!({"id": "subida-1", "op": "git_bundle_apply",
                                          "args": {"project": "p", "hash": hash, "new": false}}))
        };
        let (first, meanwhile) = std::thread::scope(|s| {
            let other = s.spawn(apply);
            (apply(), other.join().unwrap())
        });
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(meanwhile["result"], first["result"], "{meanwhile}");
        let later = apply();
        assert_eq!(later["result"], first["result"], "{later}");
        assert_eq!(fx.tip("p"), 2);
    }
}
