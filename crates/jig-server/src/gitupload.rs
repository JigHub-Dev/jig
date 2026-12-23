//! `git_bundle_put` and `git_bundle_apply`: the history of a repository on the caller's machine,
//! sent as a Git bundle in parts (the counterpart of the `git_bundle` download).
//!
//! The bundle is content somebody else wrote. It is opened in a temporary bare repository under the
//! home, by a `git` with no configuration of the machine, no hooks and no protocol, and what it
//! holds enters as an import (a project that does not exist) or as one `land` per commit.

use std::collections::HashMap;
use std::io::ErrorKind::NotFound;
use std::io::Read;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use jig_core::diff;
use jig_git::{CatFile, Header, Raw, git, git_err, run_git};
use jig_store::Store;
use jig_types::{ErrorCode, GitOrigin, Hash, JigError, Manifest, Spellings, TxId};
use serde_json::{Value, json};

use crate::dossier::LandExtras;
use crate::gc::Pinned;
use crate::gitbridge::{
    EMPTY_TREE, MANIFEST_ENTRY_BYTES, capped_message, headers_in, not_entered, raws_of, safe_path,
};
use crate::gitcaps::{
    SCRATCH, attempt_file, check_refused, check_unpacked, note_attempt, settle_attempt, store_blob,
};
use crate::inline_land::{InlineFile, check_sent, edited};
use crate::landfilter::{ImportScreen, check_deadline};
use crate::ledger::{self, LedgerEntry};
use crate::project::Project;
use crate::server::Server;
use crate::sources::GitSource;
use crate::uploads::Part;
use crate::util::{Args, Result};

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

/// One pending upload of a new project per identity: refuses while `owner` has one for another
/// project. One for the same project under another hash is what the caller is now sending again, so
/// the first part (`restarts`) takes its place.
fn admit_new(dir: &Path, owner: &str, name: &str, file: &str, restarts: bool) -> Result<()> {
    let prefix = format!("{owner}.");
    let mine = format!("{file}.part");
    for entry in std::fs::read_dir(dir)?.flatten() {
        let found = entry.file_name().to_string_lossy().into_owned();
        if found == file || found == mine {
            continue;
        }
        let Some(rest) = found.strip_prefix(&prefix) else {
            continue;
        };
        let rest = rest.strip_suffix(".part").unwrap_or(rest);
        let other = rest.rsplit_once('.').map_or(rest, |(project, _)| project);
        if other == name && restarts {
            std::fs::remove_file(entry.path())?;
            continue;
        }
        return Err(JigError::new(
            ErrorCode::Conflict,
            format!(
                "ya tienes una subida pendiente de un proyecto nuevo ({other}): aplícala o espera a que caduque (una hora)"
            ),
        )
        .with_details(json!({"reason": "upload_pending", "project": other})));
    }
    Ok(())
}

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

/// Refuses at its first part a bundle whose whole `size` is over `max`.
fn check_size(args: &Args<'_>, max: u64) -> Result<()> {
    match args.opt_u64("size")? {
        Some(size) if size > max => Err(JigError::invalid(format!(
            "lo que se sube pesa {size} bytes y el máximo por subida es {max} ([intake] land_max_mb de jigd.toml): no se ha subido nada"
        ))
        .with_details(json!({"reason": "land_too_large", "size": size, "max": max}))),
        _ => Ok(()),
    }
}

/// A bare repository of jig's own under `<home>/git-bundle`, removed when it is dropped. The ones a
/// server that stopped left behind go after an hour.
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
    let repo = tempfile::tempdir_in(&root).map_err(|e| JigError::from(e).server_path(&root))?;
    let mut init = sealed(None);
    init.args(["init", "-q", "--bare", "--template="])
        .arg(repo.path());
    run_git(init, "init")?;
    Ok(repo)
}

/// Adds the objects of `bundle` to `repo` and answers its one reference: `(name, commit)`.
fn unbundle(repo: &Path, bundle: &Path, deadline: Instant) -> Result<(String, String)> {
    let bad = |why: &str| {
        refused(
            ErrorCode::InvalidArgument,
            "bad_bundle",
            format!("el bundle no se puede abrir: {why}"),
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
    let mut child = cmd
        .spawn()
        .map_err(|e| git_err("bundle", &format!("no se pudo ejecutar git ({e})")))?;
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
        return Err(bad("tiene que traer exactamente una referencia"));
    };
    let Some((sha, name)) = head.split_once(' ') else {
        return Err(bad("no dice qué referencia trae"));
    };
    let mut peel = sealed(Some(repo));
    peel.args(["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")]);
    let sha =
        run_git(peel, "rev-parse").map_err(|_| bad("su referencia no es una confirmación"))?;
    Ok((name.to_string(), sha.trim().to_string()))
}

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
}

impl Server {
    /// `git_bundle_put(project, hash, offset, data, last, new?)`: one part of a bundle. For a
    /// project that exists it is a `blob_put`.
    pub(crate) fn git_bundle_put(&self, args: &Args<'_>) -> Result<Value> {
        if !args.flag("new") {
            let project = self.project(args.str("project")?)?;
            check_size(args, project.land_max.load(Ordering::Relaxed))?;
            return self.blob_put(args);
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

    pub(crate) fn refuse_existing(&self, name: &str) -> Result<()> {
        jig_store::validate_name(name)?;
        if self.project(name).is_ok() {
            return Err(refused(
                ErrorCode::Conflict,
                "project_exists",
                format!("el proyecto {name} ya existe: súbelo sin 'new'"),
            ));
        }
        Ok(())
    }

    /// `git_bundle_apply(project, hash, new?, allow_mass_delete?)`. A refusal frees the place of the
    /// upload of a new project; a server that is busy, fails or stops keeps it to be applied again.
    pub(crate) fn git_bundle_apply(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let note = match (args.str("project"), args.str("hash")) {
            (Ok(project), Ok(hash)) => Some(attempt_file(&self.home, project, hash)),
            _ => None,
        };
        let ttl = self.intake.refused_upload_s;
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
        if let Err(e) = &outcome
            && args.flag("new")
            && !matches!(e.code, ErrorCode::Busy | ErrorCode::Io)
        {
            self.drop_new_upload(args);
        }
        outcome
    }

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
                "el servidor no tiene ese bundle entero: súbelo con git_bundle_put",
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
        let source = GitSource::Dir(repo.to_path_buf());
        self.imports.begin(name)?;
        let outcome = self
            .git_import_run(request_id, &Args(&given), &source)
            .map_err(|mut e| {
                e.message = e
                    .message
                    .replace(&repo.display().to_string(), "el repositorio subido");
                e
            });
        self.imports.finish(name, &outcome);
        outcome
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
            let (mirror, head, _) = project.mirror_sync()?;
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
                    format!(
                        "lo subido no es un avance directo del tronco (llega a @{}): trae el tronco con git fetch jig::{}, combina y vuelve a subir, o súbelo a un proyecto que no exista",
                        tip.0, project.name
                    ),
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
            return Err(JigError::invalid(format!(
                "se suben {count} confirmaciones y a un proyecto que ya existe entran como mucho {max} por vez ([intake] push_commits de jigd.toml): sube por partes"
            ))
            .with_details(json!({"reason": "too_many_commits", "max": max, "count": count})));
        }
        check_unpacked(
            &|| sealed(Some(repo)),
            &range,
            &self.intake,
            self.intake.import_max().min(project.quota_left()?),
            deadline,
        )?;
        let commits = headers_in(sealed(Some(repo)), &range, false)?;
        // `_pinned` keeps `gc` off the contents until the lands name them.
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
            prev: base.clone().unwrap_or_else(|| EMPTY_TREE.to_string()),
            cat,
        };
        let (steps, _pinned, excluded) = self.check_steps(
            args,
            project,
            names,
            commits,
            pristine,
            deadline,
            &mut source,
        )?;
        // The caps of the token are asked of the whole upload, for the same reason as the rest.
        let changes: Vec<usize> = (steps.iter())
            .filter(|s| !s.files.is_empty())
            .map(|s| s.files.len())
            .collect();
        crate::identity_caps::check(project.base_name(), &changes)?;
        // The same for the paths: no upload stops halfway at one its token may not change.
        crate::writer::Writer::current()
            .admit_paths(steps.iter().flat_map(|s| s.files.iter().map(|f| &f.path)))?;
        let mut response = self.land_bundle(args, project, tip, &sha, steps, deadline, false)?;
        if !excluded.is_empty() {
            response["excluded_count"] = json!(excluded.len());
            response["excluded"] = json!(&excluded[..excluded.len().min(EXCLUDED_LISTED)]);
        }
        Ok(response)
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
    ) -> Result<(Vec<Step>, Vec<Pinned>, Vec<Value>)> {
        let _gate = project.ext.gate.enter();
        let (_, mut tree, cfg) = project.tip_state()?;
        let store = &project.store;
        let caps = project.tree_caps;
        let mut stored: HashMap<String, (Hash, u64)> = HashMap::new();
        let mut pinned = Vec::new();
        let mut changed = 0u64;
        let mut steps = Vec::new();
        let mut screen = leave_out.then(|| {
            let mut screen = ImportScreen::new(&cfg.land, project.widens_filter());
            screen.deadline = Some(deadline);
            screen
        });
        let mut excluded = Vec::new();
        let mut listed = std::collections::HashSet::new();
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
                    return Err(wrap(JigError::invalid(format!(
                        "{}: modo Git {} no soportado",
                        raw.path, raw.new_mode
                    ))));
                }
                if source.leaves_out_secrets() && jig_scan::is_blocked_path(&path) {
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
                            "why": why, "exposed_in_git": true, "kept_by_filter": kept}));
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
                files.push(InlineFile::stored(path, hash, size, &raw.new_mode));
            }
            let mut next = None;
            if !files.is_empty() {
                let mut after = edited(store, &tree, &files).map_err(wrap)?;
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
                self.check_commit_of(args, project, &cfg, &tree, &next, &files, &commit)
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
        Ok((steps, pinned, excluded))
    }

    #[allow(clippy::too_many_arguments)]
    fn check_commit_of(
        &self,
        args: &Args<'_>,
        project: &Project,
        cfg: &crate::config::ProjectConfig,
        old: &Manifest,
        next: &Manifest,
        files: &[InlineFile],
        commit: &Header,
    ) -> Result<()> {
        check_sent(project, next, files)?;
        next.check_new_names(old)?;
        let mine = diff(old, next);
        crate::landfilter::screen(&project.store, &cfg.land, project.widens_filter(), &mine)?;
        project.check_land_size(old, &mine)?;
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
                "toca algo que pide la aprobación de una persona y una subida de historia no puede esperarla: entra ese cambio con jig land",
            ));
        }
        Ok(())
    }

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
        let mut at = tip.0;
        let mut entered: Vec<Value> = Vec::new();
        for Step {
            commit,
            files,
            merged,
        } in steps
        {
            if files.is_empty() {
                entered.push(json!({"commit": commit.sha, "tx": null, "skipped": "sin cambios"}));
                continue;
            }
            let done = entered.iter().filter(|e| !e["tx"].is_null()).count();
            let wrap = |e: JigError| not_entered(&commit.sha, done, e);
            check_deadline(Some(deadline)).map_err(wrap)?;
            let parsed = capped_message(&commit.message).0;
            let motive = match parsed.motive.is_empty() {
                true => "(sin mensaje)".to_string(),
                false => parsed.motive,
            };
            let extras = LandExtras {
                git: Some(GitOrigin {
                    merged,
                    commit: commit.sha.clone(),
                    author: commit.author.clone(),
                    committer: commit.committer.clone(),
                    message: commit.message.clone(),
                }),
                record_task: Some("subida desde git".into()),
                keep_author,
                ..LandExtras::default()
            };
            // The same commit over the same change: sent again, it does not enter twice.
            let id = format!("gitbundle-{}-{}-{at}", project.name, commit.sha);
            let r = self
                .land_without_folder(&id, args, project, &files, Some(at), extras, &motive)
                .map_err(wrap)?;
            if r["pending"] == true {
                return Err(wrap(refused(
                    ErrorCode::Conflict,
                    "needs_approval",
                    "queda pendiente de la aprobación de una persona (jig approvals)",
                )));
            }
            match r["tx"].as_u64() {
                Some(tx) => {
                    at = tx;
                    entered.push(json!({"commit": commit.sha, "tx": tx}));
                }
                None => entered
                    .push(json!({"commit": commit.sha, "tx": null, "skipped": "sin cambios"})),
            }
        }
        let tx = project.store.tip().0;
        Ok(
            json!({"project": project.name, "tx": tx, "commits": entered.len(), "head": head,
                  "up_to_date": false, "entered": entered}),
        )
    }
}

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

    #[test]
    fn a_refused_commit_leaves_the_trunk_as_it_was_and_an_empty_project_takes_a_history() {
        let fx = fixture();
        fx.ok("project_create", json!({"project": "p"}));
        fx.commit("a.txt", "uno\n");
        fx.commit(".env", "X=1\n");
        let refused = fx.upload("p", "main", false);
        assert_eq!(refused["error"]["code"], "BlockedPath", "{refused}");
        assert_eq!(fx.tip("p"), 1);

        fx.git(&["reset", "-q", "--hard", "HEAD~1"]);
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
    fn each_identity_has_one_pending_upload_of_a_new_project() {
        let fx = fixture();
        assert_eq!(put_new(&fx, "ana", "p", b"uno", false)["ok"], true);
        let second = put_new(&fx, "ana", "q", b"dos", true);
        assert_eq!(
            second["error"]["details"]["reason"], "upload_pending",
            "{second}"
        );
        // Another identity is not held back, and the same project may be sent again.
        assert_eq!(put_new(&fx, "eva", "q", b"dos", true)["ok"], true);
        assert_eq!(put_new(&fx, "ana", "p", b"otra vez", true)["ok"], true);
        let still = put_new(&fx, "ana", "q", b"dos", true);
        assert_eq!(
            still["error"]["details"]["reason"], "upload_pending",
            "{still}"
        );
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
