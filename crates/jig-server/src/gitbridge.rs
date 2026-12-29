//! The bridge from Git into jig (phase 1 of the enterprise plan, second half).
//!
//! * `git_import`: a new project whose `@N` are the commits of a branch of a Git repository, in
//!   order (first parents only: a merge enters as one change with the tree the merge produced).
//!   Motive = commit message, date = commit date, author = the Git author, or the agent, model, task,
//!   person and reversion that the `Jig-*` trailers of a mirror commit name. Every change keeps the
//!   author, committer and message of its commit in `dossier.git`, so the outgoing mirror writes the
//!   same commits back (same SHAs along a linear history).
//! * `git_mirror` / `git_push`: what `git-remote-jig` asks of the server. The mirror the server keeps in
//!   `<project dir>/git-mirror/<project>.git` is what `git fetch jig::<project>` reads; `git push` replays
//!   the commits the client has beyond the trunk as ordinary `land`s from a folder of its own, so
//!   they go through union, `check` and the verifier like anyone else's change.
//!
//! Git holds only the modes 100644, 100755 and 120000 and no empty directories: an import has
//! neither more nor less, and a push only touches the paths its commits mention, so the empty
//! directories and exact permissions jig keeps stay where they are.

use jig_types::tr;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use jig_git::{
    CatFile, Header, IDENT_EMAIL_MAX, IDENT_NAME_MAX, LOG_FORMAT, MAX_TOKEN_BYTES, MirrorOpts,
    ObjectFormat, Parsed, Raw, git, git_err, init_args, parse_message, read_raws, run_git,
    stream_commits,
};
use jig_store::Store;
use jig_types::{
    Author, Change, ChangeOp, Dossier, Entry, EntryKind, ErrorCode, GitOrigin, Hash, JigError,
    Manifest, RelPath, Spellings, TxId, TxKind, TxRecord,
    limits::{self, Truncated},
};
use serde_json::{Value, json};

use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::gitcaps::{check_trees, store_blob};
use crate::landfilter::{ImportScreen, arriving_scan, check_deadline};
use crate::project::Project;
use crate::usage::TreeCaps;
use crate::util::{Args, Result};

/// The most bytes of the `jig.toml` of a branch that an import reads for its filter.
const MAX_CONFIG_BYTES: u64 = 1 << 20;
/// The most bytes of all the commit messages of one `git_push`, which are held until it ends.
const MAX_PUSH_MESSAGE_BYTES: usize = 64 << 20;
/// About what one entry adds to a manifest besides its path.
pub(crate) const MANIFEST_ENTRY_BYTES: u64 = 140;

/// How `git_push` runs `git` in a directory: as it is for the local socket, isolated for the network.
type GitIn<'a> = &'a dyn Fn(Option<&Path>) -> std::process::Command;

// ---- messages and identities ----

/// The name in a Git identity (`Name <email> 123 +0000`); the e-mail when the name is empty.
fn ident_name(ident: &str) -> String {
    let name = ident.split(" <").next().unwrap_or("").trim();
    if !name.is_empty() && !name.starts_with('<') {
        return name.to_string();
    }
    ident
        .split_once('<')
        .and_then(|(_, r)| r.split_once('>'))
        .map(|(mail, _)| mail.to_string())
        .unwrap_or_else(|| "git".into())
}

/// Seconds since the epoch in a Git identity.
pub(crate) fn ident_seconds(ident: &str) -> u64 {
    let mut parts = ident.rsplit(' ');
    let _tz = parts.next();
    parts.next().and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// `text` cut to `max` characters, noting in `cuts` that it was.
fn capped(field: &str, text: String, max: usize, cuts: &mut Vec<Truncated>) -> String {
    let kept = limits::cut(&text, max);
    if kept.len() == text.len() {
        return text;
    }
    cuts.push(Truncated {
        field: field.into(),
        length: text.chars().count() as u64,
    });
    kept.to_string()
}

/// What a commit message says, with its short fields cut to their limits, and which were.
pub(crate) fn capped_message(message: &str) -> (Parsed, Vec<Truncated>) {
    let mut p = parse_message(message);
    let mut cuts = Vec::new();
    p.motive = capped("motive", p.motive, limits::REASON_MAX, &mut cuts);
    p.task = capped("task", p.task, limits::TASK_MAX, &mut cuts);
    p.agent = p.agent.map(|agent| {
        let kept = limits::cut_agent(&agent);
        if kept != agent {
            cuts.push(Truncated {
                field: "agent".into(),
                length: agent.chars().count() as u64,
            });
        }
        // Cut before it is judged: a name that was already the daemon's stays refused.
        if crate::caller::names_the_daemon(&agent) {
            agent
        } else {
            kept
        }
    });
    p.model = p
        .model
        .map(|v| capped("model", v, limits::LABEL_MAX, &mut cuts));
    p.human = p
        .human
        .map(|v| capped("human", v, limits::PERSON_MAX, &mut cuts));
    p.merged_by = p
        .merged_by
        .map(|v| capped("merged_by", v, limits::PERSON_MAX, &mut cuts));
    (p, cuts)
}

/// Who the commit of `origin` says made it, within the limits of a change.
pub(crate) fn claimed(origin: &GitOrigin) -> jig_types::Claimed {
    let (p, _) = capped_message(&origin.message);
    let author = match origin.author.rfind('>') {
        Some(end) => &origin.author[..=end],
        None => &origin.author,
    };
    jig_types::Claimed {
        author: limits::cut(author, limits::PERSON_MAX).to_string(),
        agent: p.agent,
        model: p.model,
        human: p.human,
    }
}

/// The fields of a change that are cut because `origin` has them over their limit.
pub(crate) fn truncations(origin: &GitOrigin) -> Vec<Truncated> {
    let (p, mut cuts) = capped_message(&origin.message);
    if p.agent.is_none_or(|a| crate::caller::names_the_daemon(&a)) {
        // The person is then the Git author, and the model is not recorded.
        cuts.retain(|c| c.field != "human" && c.field != "model");
        capped(
            "human",
            ident_name(&origin.author),
            limits::PERSON_MAX,
            &mut cuts,
        );
    }
    cuts
}

/// The author of a change that came from a Git commit; `default` for any other change.
pub(crate) fn author_for(dossier: &Dossier, default: Author) -> Author {
    let Some(origin) = &dossier.git else {
        return default;
    };
    let (p, _) = capped_message(&origin.message);
    // Judged on what is kept: cutting it short may leave the daemon's name.
    match p.agent.filter(|a| !crate::caller::names_the_daemon(a)) {
        Some(agent) => Author {
            agent,
            model: p.model,
            human: p.human,
            // Whoever pushed a commit wrote its trailers: the responsible it names is only declared.
            responsible: p.responsible.map(|id| jig_types::Responsible {
                kind: p
                    .responsible_kind
                    .as_deref()
                    .and_then(jig_types::ResponsibleKind::parse)
                    .unwrap_or(jig_types::ResponsibleKind::Person),
                id,
                display: None,
                verified: false,
            }),
        },
        None => Author {
            agent: "git".into(),
            model: None,
            human: Some(limits::cut(&ident_name(&origin.author), limits::PERSON_MAX).to_string()),
            responsible: None,
        },
    }
}

/// Who entered the change a Git commit carries, when its message says so (`Jig-Merged-By`): what a
/// mirror writes and an import restores (P3 §3.1).
pub(crate) fn merged_by_of(dossier: &Dossier) -> Option<String> {
    let origin = dossier.git.as_ref()?;
    capped_message(&origin.message).0.merged_by
}

// lang:begin
/// The `git` object of a `land` request, when it carries one.
pub(crate) fn origin_arg(args: &Args<'_>) -> Result<Option<GitOrigin>> {
    let Some(v) = args.0.get("git").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| JigError::invalid(tr!(es: "'git' sin '{k}'", en: "'git' without '{k}'")))
    };
    Ok(Some(GitOrigin {
        commit: text("commit")?,
        author: text("author")?,
        committer: text("committer")?,
        message: text("message")?,
        merged: Vec::new(),
        claimed: None,
    }))
}

/// Runs a `git diff-tree -z` and reads its changes as they come (see [`read_raws`]).
pub(crate) fn raws_of(mut cmd: std::process::Command, max_changes: usize) -> Result<Vec<Raw>> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| {
        git_err(
            "diff-tree",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    let raws = read_raws(child.stdout.take().expect("stdout was piped"), max_changes);
    if raws.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let raws = raws?;
    if !status.success() {
        return Err(git_err(
            "diff-tree",
            &tr!(es: "git no pudo leer el árbol", en: "git could not read the tree"),
        ));
    }
    Ok(raws)
}
// lang:end

/// What an import already stored of its source.
#[derive(Default)]
struct Contents {
    /// Git object name to the stored blob and its size.
    stored: HashMap<String, (Hash, u64)>,
    /// How the source spells the files it has at this point of its history.
    names: Spellings,
}

/// Stores the content of a Git object of the source: its hash and its size.
pub(crate) type Fetch<'f> = dyn FnMut(&str) -> Result<(Hash, u64)> + 'f;

// lang:begin
/// The error of one commit of an import, with its details.
fn in_commit(sha: &str, id: TxId, e: JigError) -> JigError {
    let short = &sha[..12.min(sha.len())];
    JigError::new(
        e.code,
        tr!(es: "confirmación {short} ({id}): {}", en: "commit {short} ({id}): {}", e.message),
    )
    .with_server_paths(&e)
    .with_details(e.details)
}

/// Applies the raw changes of one commit to `manifest`, reading new contents from `contents`; returns the
/// paths whose entry changed, with what they held before. Gitlinks (submodules) are not files and
/// are skipped (their paths come back in `skipped`).
#[allow(clippy::too_many_arguments)]
fn apply_raw(
    store: &Store,
    contents: &mut Contents,
    fetch: &mut Fetch<'_>,
    manifest: &mut Manifest,
    raws: &[Raw],
    skipped: &mut Vec<String>,
    screen: &mut ImportScreen,
    caps: TreeCaps,
) -> Result<Vec<Change>> {
    let mut before: BTreeMap<RelPath, Option<Entry>> = BTreeMap::new();
    let mut touch = |m: &Manifest, path: &RelPath| {
        before
            .entry(path.clone())
            .or_insert_with(|| m.get(path).copied());
    };
    // Deletions first: a file may become a directory (or the other way round) in one commit.
    for raw in raws.iter().filter(|r| r.status == b'D') {
        check_deadline(screen.deadline)?;
        let path = RelPath::new(&raw.path)?;
        touch(manifest, &path);
        manifest.entries.remove(&path);
        contents.names.remove(&raw.path);
    }
    for raw in raws.iter().filter(|r| r.status != b'D') {
        check_deadline(screen.deadline)?;
        let path = safe_path(&raw.path)?;
        touch(manifest, &path);
        if screen.blocks(&path) {
            // A version jig already has stays as it is.
            if manifest.get(&path).is_some() {
                screen.keep(path.as_str());
            } else {
                contents.names.remove(&raw.path);
            }
            continue;
        }
        let executable = match raw.new_mode.as_str() {
            "100644" => false,
            "100755" => true,
            "120000" => false,
            "160000" => {
                manifest.entries.remove(&path);
                contents.names.remove(&raw.path);
                // Only the first few are told.
                if skipped.len() < 10 {
                    skipped.push(raw.path.clone());
                }
                continue;
            }
            other => {
                return Err(JigError::invalid(
                    tr!(es: "{}: modo Git {other} no soportado", en: "{}: Git mode {other} not supported", raw.path),
                ));
            }
        };
        contents.names.add(&raw.path)?;
        let (hash, size) = match contents.stored.get(&raw.new_sha) {
            Some(known) => *known,
            None => {
                let known = fetch(&raw.new_sha)?;
                contents.stored.insert(raw.new_sha.clone(), known);
                known
            }
        };
        let kind = if raw.new_mode == "120000" {
            EntryKind::Symlink
        } else {
            EntryKind::File { executable }
        };
        manifest.insert(
            path,
            Entry {
                mode: None,
                kind,
                hash,
                size,
            },
        );
        // Deletions went first, so the tree only grows from here.
        caps.check_commit(manifest.len() as u64)?;
    }
    let touched: Vec<RelPath> = before.keys().cloned().collect();
    screen.sweep(store, manifest, &touched)?;
    // Of an upload, what jig has is only deleted when Git deletes it.
    if screen.secrets {
        let deleted: HashSet<&str> = (raws.iter())
            .filter(|r| r.status == b'D')
            .map(|r| r.path.as_str())
            .collect();
        for (path, old) in &before {
            if let Some(old) = old
                && manifest.get(path).is_none()
                && !deleted.contains(path.as_str())
                && screen.why(path.as_str()).is_some()
            {
                manifest.insert(path.clone(), *old);
                screen.keep(path.as_str());
            }
        }
    }
    Ok(before
        .into_iter()
        .filter_map(|(path, old)| {
            let new = manifest.get(&path).copied();
            let op = match (old, new) {
                (None, Some(to)) => ChangeOp::Add(to),
                (Some(from), None) => ChangeOp::Delete(from),
                (Some(from), Some(to)) if from != to => ChangeOp::Modify { from, to },
                _ => return None,
            };
            Some(Change { path, op })
        })
        .collect())
}

fn resolve_commit(repo: &Path, branch: Option<&str>) -> Result<(String, String)> {
    let candidates: Vec<&str> = match branch {
        Some(b) => vec![b],
        None => vec!["main", "master", "HEAD"],
    };
    for name in &candidates {
        let mut cmd = git(Some(repo));
        cmd.args(["rev-parse", "-q", "--verify", &format!("{name}^{{commit}}")]);
        if let Ok(out) = cmd.output()
            && out.status.success()
        {
            return Ok((
                name.to_string(),
                String::from_utf8_lossy(&out.stdout).trim().to_string(),
            ));
        }
    }
    Err(JigError::not_found(match branch {
        Some(b) => tr!(es: "la rama {b} no existe en {}", en: "branch {b} does not exist in {}", repo.display()),
        None => tr!(es: "{} no tiene main, master ni HEAD con confirmaciones", en: "{} has no main, master or HEAD with commits", repo.display()),
    })
    .server_path(repo))
}
// lang:end

/// For each merge on the first-parent line of `tip`, the commits it brought in (those reachable from
/// its other parents and not from anything before it), oldest first.
fn merged_commits(repo: &Path, tip: &str) -> Result<HashMap<String, Vec<String>>> {
    let mut cmd = git(Some(repo));
    cmd.args([
        "rev-list",
        "--parents",
        "--topo-order",
        "--reverse",
        tip,
        "--",
    ]);
    let out = run_git(cmd, "rev-list")?;
    let mut parents: HashMap<&str, (usize, Vec<&str>)> = HashMap::new();
    for (position, line) in out.lines().enumerate() {
        let mut shas = line.split_whitespace();
        if let Some(sha) = shas.next() {
            parents.insert(sha, (position, shas.collect()));
        }
    }
    let mut line = Vec::new();
    let mut next = Some(tip);
    while let Some((sha, (_, up))) = next.and_then(|s| parents.get_key_value(s)) {
        line.push(*sha);
        next = up.first().copied();
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut merged = HashMap::new();
    for sha in line.into_iter().rev() {
        seen.insert(sha);
        let mut stack: Vec<&str> = parents[sha].1.iter().skip(1).copied().collect();
        let mut brought: Vec<(usize, &str)> = Vec::new();
        while let Some(other) = stack.pop() {
            let Some((position, up)) = parents.get(other) else {
                continue;
            };
            if seen.insert(other) {
                brought.push((*position, other));
                stack.extend(up.iter().copied());
            }
        }
        if !brought.is_empty() {
            brought.sort_unstable();
            let shas = brought.into_iter().map(|(_, s)| s.to_string()).collect();
            merged.insert(sha.to_string(), shas);
        }
    }
    Ok(merged)
}

/// What an import found along the way.
struct Report {
    commits: u64,
    checked: u64,
    mismatched: Vec<u64>,
    skipped: Vec<String>,
}

// lang:begin
/// Builds `@1..` of the staged project `store` from the first-parent history of `branch` in `repo`
/// (or, without `history`, a single `@1` with the tip's tree). Returns the response of the request.
#[allow(clippy::too_many_arguments)]
pub(crate) fn import_history(
    store: &Store,
    repo: &Path,
    branch: Option<&str>,
    history: bool,
    deadline: Instant,
    progress: &dyn Fn(u64, u64),
    widens_filter: bool,
    max_bytes: u64,
    caps: TreeCaps,
    secrets_out: bool,
) -> Result<Value> {
    let started = Instant::now();
    if !repo.is_absolute() {
        return Err(JigError::invalid(
            tr!(es: "el repositorio debe ser una ruta absoluta", en: "the repository must be an absolute path"),
        ));
    }
    let (branch, tip_sha) = resolve_commit(repo, branch)?;
    // How many `@N` there will be, so that `import_status` can say how far along it is.
    let total: u64 = if history {
        let mut count = git(Some(repo));
        count.args(["rev-list", "--count", "--first-parent", &tip_sha, "--"]);
        run_git(count, "rev-list")?.trim().parse().unwrap_or(0)
    } else {
        1
    };
    progress(0, total);
    // Before anything writes its trees out.
    check_trees(&|| git(Some(repo)), &tip_sha, history, caps, deadline)?;
    let mut merged = if history {
        merged_commits(repo, &tip_sha)?
    } else {
        HashMap::new()
    };
    let mut log = git(Some(repo));
    if history {
        log.args([
            "log",
            "--first-parent",
            "--reverse",
            "--diff-merges=first-parent",
            "--root",
            "--raw",
            "--no-renames",
            "--no-abbrev",
            "--no-mailmap",
            "--no-textconv",
            "-z",
            "--date=raw",
            LOG_FORMAT,
            &tip_sha,
        ]);
    } else {
        // One change: the tip commit's header, then its tree against the empty tree.
        log.args([
            "log",
            "-1",
            "--no-mailmap",
            "-z",
            "--date=raw",
            LOG_FORMAT,
            &tip_sha,
            "--",
        ]);
    }
    log.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = log.spawn().map_err(|e| {
        git_err(
            "log",
            &tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"),
        )
    })?;
    let stderr = child.stderr.take();
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut cat = CatFile::open(repo)?;
    // What the history expands to is cut while it is read, before it is held or stored.
    cat.limit(max_bytes);
    let spill = repo.to_path_buf();
    let mut fetch = |sha: &str| store_blob(store, &mut cat, sha, &spill);
    // The exceptions are the ones of the branch's tip.
    let config = config_at(&|| git(Some(repo)), &tip_sha);
    // A new project has no brakes of its own: only what its `jig.toml` blocks stays out. An
    // upload as a bundle (`secrets_out`) leaves every secret name out, as before.
    let scan = arriving_scan(config.as_ref());
    let blocks = [scan.env, scan.keys].contains(&jig_core::review::Action::Block);
    let settings = config.unwrap_or_default().land;
    let mut screen = ImportScreen::new(&settings, widens_filter);
    screen.deadline = Some(deadline);
    screen.secrets = secrets_out || blocks;
    screen.arriving = Some(scan.clone());
    screen.scan = (!secrets_out).then_some(scan);
    screen.versioned = true;
    let mut build = Build::new(store, screen, caps);
    let mut each = |header: Header, raws: Vec<Raw>| -> Result<()> {
        check_deadline(Some(deadline))?;
        let raws = if history {
            raws
        } else {
            // Snapshot: the full tree of the commit, as additions.
            let mut tree = git(Some(repo));
            tree.args([
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--root",
                ObjectFormat::of_id(&header.sha).empty_tree(),
                &header.sha,
            ]);
            raws_of(tree, caps.max_changes())?
        };
        let how = How {
            branch: (!history).then_some(branch.as_str()),
            uploader: None,
            merged: merged.remove(&header.sha).unwrap_or_default(),
        };
        build.commit(header, raws, how, &mut fetch)?;
        progress(build.commits(), total);
        Ok(())
    };
    let streamed = stream_commits(stdout, caps.max_changes(), &mut each);
    let status = child.wait()?;
    let stderr_text = stderr_reader.join().unwrap_or_default();
    streamed?;
    if !status.success() {
        return Err(jig_git::on_command(git_err("log", &stderr_text), &log));
    }
    if build.commits() == 0 {
        return Err(JigError::invalid(tr!(es: "{} no tiene confirmaciones en {branch}", en: "{} has no commits on {branch}", repo.display()))
        .server_path(repo));
    }
    build.finish(&branch, history, started)
}
// lang:end

/// The `jig.toml` of the commit `sha`: the default without one, `None` when it cannot be read.
pub(crate) fn config_at(
    repo: &dyn Fn() -> std::process::Command,
    sha: &str,
) -> Option<ProjectConfig> {
    let blob = format!("{sha}:{CONFIG_FILE}");
    let mut size = repo();
    size.args(["cat-file", "-s", &blob]);
    let Ok(size) = run_git(size, "cat-file") else {
        return Some(ProjectConfig::default());
    };
    if !(size.trim().parse::<u64>()).is_ok_and(|n| n <= MAX_CONFIG_BYTES) {
        return None;
    }
    let mut show = repo();
    show.args(["cat-file", "blob", &blob]);
    let out = show.output().ok().filter(|o| o.status.success())?;
    toml::from_str(&String::from_utf8_lossy(&out.stdout)).ok()
}

/// How one commit becomes a change.
pub(crate) struct How<'h> {
    /// The branch whose tip is taken alone, without history; `None` when the history is kept.
    pub(crate) branch: Option<&'h str>,
    /// Who the change is by, when the message of the commit is not to be believed about it.
    pub(crate) uploader: Option<&'h Author>,
    pub(crate) merged: Vec<String>,
}

/// `@1..` of a staged project, built one commit at a time.
pub(crate) struct Build<'a> {
    store: &'a Store,
    contents: Contents,
    manifest: Manifest,
    report: Report,
    screen: ImportScreen,
    caps: TreeCaps,
    /// The entries all the commits so far changed.
    changed: u64,
    head: String,
    tip_manifest_hash: Hash,
    parent: TxId,
    /// Contents read into the store, and those some commit took.
    fetched: HashSet<Hash>,
    used: HashSet<Hash>,
}

impl<'a> Build<'a> {
    pub(crate) fn new(store: &'a Store, screen: ImportScreen, caps: TreeCaps) -> Build<'a> {
        Build {
            fetched: Default::default(),
            used: Default::default(),
            store,
            contents: Contents::default(),
            manifest: Manifest::new(),
            report: Report {
                commits: 0,
                checked: 0,
                mismatched: Vec::new(),
                skipped: Vec::new(),
            },
            screen,
            caps,
            changed: 0,
            head: String::new(),
            tip_manifest_hash: Hash::of(b""),
            parent: TxId(0),
        }
    }

    pub(crate) fn commits(&self) -> u64 {
        self.report.commits
    }

    /// Appends the change of the commit `header`, which differs from the one before in `raws`.
    pub(crate) fn commit(
        &mut self,
        header: Header,
        raws: Vec<Raw>,
        how: How<'_>,
        fetch: &mut Fetch<'_>,
    ) -> Result<()> {
        let store = self.store;
        let history = how.branch.is_none();
        let id = self.parent.next();
        self.screen.commit = how.uploader.map(|_| header.sha.clone());
        let fetched = &mut self.fetched;
        let mut fetch = |sha: &str| {
            let found = fetch(sha)?;
            fetched.insert(found.0);
            Ok(found)
        };
        let changes = apply_raw(
            store,
            &mut self.contents,
            &mut fetch,
            &mut self.manifest,
            &raws,
            &mut self.report.skipped,
            &mut self.screen,
            self.caps,
        )
        .and_then(|changes| {
            // What Git says changed, also what the filter then leaves out.
            self.changed = self.changed.saturating_add(raws.len() as u64);
            self.caps.check_total(self.changed)?;
            Ok(changes)
        })
        .map_err(|e| in_commit(&header.sha, id, e))?;
        // Charged to the quota, like the contents: a long history is mostly manifests.
        let hash = store
            .put_manifest_charged(&self.manifest)
            .map_err(|e| in_commit(&header.sha, id, e))?;
        let mut cuts = Vec::new();
        let parsed = match how.branch {
            None => capped_message(&header.message).0,
            Some(branch) => {
                let motive = format!(
                    "importación desde git ({branch} @ {}): {}",
                    &header.sha[..12.min(header.sha.len())],
                    header.message.lines().next().unwrap_or("").trim()
                );
                Parsed {
                    motive: capped("motive", motive, limits::REASON_MAX, &mut cuts),
                    ..Parsed::default()
                }
            }
        };
        if let Some(recorded) = &parsed.manifest {
            self.report.checked += 1;
            if *recorded != hash.to_hex() {
                self.report.mismatched.push(id.0);
            }
        }
        let kind = match parsed.reverts {
            _ if id.0 == 1 => TxKind::Import,
            Some(of) if how.uploader.is_none() && of < id.0 && of > 0 => {
                TxKind::Revert { of: TxId(of) }
            }
            _ => TxKind::Land,
        };
        let mut origin = GitOrigin {
            claimed: None,
            commit: header.sha.clone(),
            author: header.author.clone(),
            committer: header.committer.clone(),
            message: header.message.clone(),
            merged: how.merged,
        };
        if history {
            cuts = truncations(&origin);
        }
        for (field, length) in [
            ("message", header.message_length),
            ("git_author", header.author_length),
            ("git_committer", header.committer_length),
        ] {
            if let Some(length) = length {
                cuts.push(Truncated {
                    field: field.into(),
                    length,
                });
            }
        }
        let author = match how.uploader {
            Some(uploader) => {
                origin.claimed = Some(claimed(&origin));
                uploader.clone()
            }
            None => {
                let mut author = author_for(
                    &Dossier {
                        git: Some(origin.clone()),
                        ..Dossier::default()
                    },
                    Author {
                        agent: "git".into(),
                        model: None,
                        human: None,
                        responsible: None,
                    },
                );
                // An import is an administrator's act: it restores what a mirror wrote, verified
                // flag included.
                if history
                    && parsed.responsible_verified
                    && let Some(r) = author.responsible.as_mut()
                {
                    r.verified = true;
                }
                author
            }
        };
        let motive = if parsed.motive.is_empty() {
            "(sin mensaje)".to_string()
        } else {
            parsed.motive
        };
        store.check_new_names(&self.manifest, self.parent)?;
        let record = TxRecord {
            by_verifier: false,
            id,
            parent: self.parent,
            manifest: hash,
            changes,
            kind,
            motive,
            task: match how.uploader {
                Some(_) => "subida desde git".into(),
                None => parsed.task,
            },
            author,
            folder: None,
            time_unix_ms: ident_seconds(&header.committer) * 1000,
            dossier: {
                let mut d = Dossier {
                    snapshot_of: (!history).then(|| header.sha.clone()),
                    git: history.then_some(origin),
                    truncated: cuts,
                    ..Dossier::default()
                };
                if how.uploader.is_none()
                    && let Some(by) = merged_by_of(&d)
                {
                    d.evidence.get_or_insert_with(Default::default).merged_by = Some(by);
                }
                d
            },
        };
        store.append_unsynced(&record)?;
        for change in &record.changes {
            if let ChangeOp::Add(e) | ChangeOp::Modify { to: e, .. } = &change.op {
                self.used.insert(e.hash);
            }
        }
        self.parent = id;
        self.report.commits += 1;
        self.head = header.sha;
        self.tip_manifest_hash = hash;
        Ok(())
    }

    /// Checks the tip and makes it durable. The response of the request.
    pub(crate) fn finish(self, branch: &str, history: bool, started: Instant) -> Result<Value> {
        let Build {
            store,
            manifest,
            report,
            screen,
            head,
            tip_manifest_hash,
            fetched,
            used,
            ..
        } = self;
        ProjectConfig::from_manifest(store, &manifest)?.validate()?;
        store.sync_blobs()?;
        store.sync_log()?;
        // What was read to be screened and no commit took does not stay in the new project. After
        // the flush, which asks for every content written.
        for hash in fetched.difference(&used) {
            let _ = std::fs::remove_file(store.blobs().get_path(hash));
        }
        store.blobs().forget_usage();
        let mut response = json!({
            "tx": report.commits,
            "commits": report.commits,
            "files": manifest.len(),
            "manifest": tip_manifest_hash,
            "branch": branch,
            "head": head,
            "history": history,
            "manifest_checked": report.checked,
            "manifest_mismatch": report.mismatched.iter().take(10).collect::<Vec<_>>(),
            "manifest_mismatch_count": report.mismatched.len(),
            "submodules_skipped": report.skipped.iter().take(10).collect::<Vec<_>>(),
            "excluded_count": screen.report().0,
            "excluded": screen.report().1,
            "kept_by_filter": screen.kept(),
            "ms": started.elapsed().as_millis() as u64,
        });
        screen.warned.tell(&mut response);
        Ok(response)
    }
}

// ---- the mirror for `git-remote-jig` ----

impl Project {
    /// Where the mirrors of the project's trunks and their bundles live: inside the store, counted
    /// against its quota and gone with it.
    pub(crate) fn mirrors(&self) -> PathBuf {
        self.store.root_dir().join("git-mirror")
    }

    pub(crate) fn mirror_dir(&self) -> PathBuf {
        self.mirror_dir_as(ObjectFormat::Sha1)
    }

    /// The mirror for repositories of `format`: what has SHA-256 names is apart, and is only made
    /// when such a repository pushes or pulls.
    pub(crate) fn mirror_dir_as(&self, format: ObjectFormat) -> PathBuf {
        let name = format!("{}.git", self.name);
        match format {
            ObjectFormat::Sha1 => self.mirrors().join(name),
            ObjectFormat::Sha256 => self.mirrors().join(format.name()).join(name),
        }
    }

    // lang:begin
    /// Brings the server's bare mirror of the trunk up to date: `(path, head sha, tip)`.
    pub(crate) fn mirror_sync(&self) -> Result<(PathBuf, String, u64)> {
        self.mirror_sync_as(ObjectFormat::Sha1)
    }

    /// [`Project::mirror_sync`] of the mirror whose commits have names of `format`.
    pub(crate) fn mirror_sync_as(&self, format: ObjectFormat) -> Result<(PathBuf, String, u64)> {
        let dir = self.mirror_dir_as(format);
        let tip = self.store.tip();
        if tip.0 == 0 {
            return Err(JigError::invalid(
                tr!(es: "el proyecto no tiene cambios que mostrar", en: "the project has no changes to show"),
            ));
        }
        let opts = MirrorOpts {
            upto: tip,
            push: None,
            marks: &[],
        };
        let run = || {
            // `export_to` makes SHA-1 ones, and keeps the format of one that is there.
            if format != ObjectFormat::Sha1 && !dir.join("HEAD").is_file() {
                let mut init = git(None);
                init_args(&mut init, format, true);
                init.arg(&dir);
                run_git(init, "init")?;
                let mut head = git(Some(&dir));
                head.args(["symbolic-ref", "HEAD", "refs/heads/main"]);
                run_git(head, "symbolic-ref")?;
            }
            jig_git::export_to(&self.store, &dir, &opts, true)
        };
        let out = match run() {
            Err(e) if e.code == ErrorCode::Conflict && dir.exists() => {
                // A cache that no longer matches the trunk is only a cache: rebuild it.
                std::fs::remove_dir_all(&dir)?;
                run()?
            }
            other => other?,
        };
        let head = out["head"].as_str().unwrap_or_default().to_string();
        // What the project says of its mirror is of the SHA-1 one.
        if format == ObjectFormat::Sha1 {
            self.mirror_note(&head, tip.0);
        }
        Ok((dir, head, tip.0))
    }

    /// `git_push(project, gitdir, sha, base)`: the commits `base..sha` of the client's repository
    /// enter the trunk as one `land` each (see the module docs). `base` is the head the client saw.
    pub fn git_push(&self, gitdir: &str, sha: &str, base: &str) -> Result<Value> {
        let repo = Path::new(gitdir);
        if !repo.is_absolute() {
            return Err(JigError::invalid(
                tr!(es: "gitdir debe ser una ruta absoluta", en: "gitdir must be an absolute path"),
            ));
        }
        self.push_commits(repo, sha, base, &git, u64::MAX)
    }

    /// `git_push` asked over the network: `gitdir` is content somebody else wrote. It must be inside
    /// `[intake] import_roots` and pass the checks of `sources`, and it is only read, as a source of
    /// objects of a repository of jig's own.
    pub(crate) fn git_push_from_network(
        &self,
        intake: &crate::usage::Intake,
        gitdir: &str,
        sha: &str,
        base: &str,
    ) -> Result<Value> {
        // Object names only: no reference of the foreign repository is looked up.
        for (name, value) in [("sha", sha), ("base", base)] {
            if !matches!(value.len(), 40 | 64) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(JigError::invalid(
                    tr!(es: "{name} es el SHA entero de una confirmación (40 o 64 caracteres)", en: "{name} is the whole SHA of a commit (40 or 64 characters)"),
                ));
            }
        }
        let outside = crate::sources::borrow_objects(intake, gitdir)?;
        // The lower of `import_max_mb` and what is left of the quota, cut while the contents are read.
        let max_bytes = intake.import_max().min(self.quota_left()?);
        self.push_commits(
            outside.path(),
            sha,
            base,
            &|dir| outside.git(dir),
            max_bytes,
        )
    }

    fn push_commits(
        &self,
        repo: &Path,
        sha: &str,
        base: &str,
        git_in: GitIn<'_>,
        max_bytes: u64,
    ) -> Result<Value> {
        // The head the client saw is of the mirror of its own repository's format.
        let format = ObjectFormat::of_id(base);
        let (_, head, tip) = self.mirror_sync_as(format)?;
        if head != base {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el tronco avanzó (ahora llega a @{tip}): trae los cambios con git fetch, combínalos (git rebase o git merge) y vuelve a empujar", en: "the trunk moved (it is now at @{tip}): bring the changes with git fetch, combine them (git rebase or git merge) and push again"),
            )
            .with_details(json!({"reason": "stale", "tip": tip, "head": head})));
        }
        let sha = {
            let mut cmd = git_in(Some(repo));
            cmd.args(["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")]);
            run_git(cmd, "rev-parse")?.trim().to_string()
        };
        if sha == base {
            return Ok(json!({"commits": 0, "tx": tip, "head": head, "entered": []}));
        }
        let has = |what: &str| {
            let mut cmd = git_in(Some(repo));
            cmd.args(["cat-file", "-e", &format!("{what}^{{commit}}")]);
            cmd.output().is_ok_and(|o| o.status.success())
        };
        let nff = |why: &str| {
            JigError::new(
                ErrorCode::Conflict,
                tr!(es: "{why}: trae el tronco con git fetch y vuelve a empujar", en: "{why}: bring the trunk with git fetch and push again"),
            )
            .with_details(json!({"reason": "non_fast_forward"}))
        };
        if !has(base) {
            return Err(nff(
                &tr!(es: "tu repositorio no tiene el último estado del tronco", en: "your repository does not have the latest state of the trunk"),
            ));
        }
        let mut anc = git_in(Some(repo));
        anc.args(["merge-base", "--is-ancestor", base, &sha]);
        if !anc.output().is_ok_and(|o| o.status.success()) {
            return Err(nff(
                &tr!(es: "no es un avance directo del tronco (non-fast-forward)", en: "it is not a direct advance of the trunk (non-fast-forward)"),
            ));
        }
        // Counted before their messages are read.
        let mut count = git_in(Some(repo));
        count.args([
            "rev-list",
            "--count",
            "--first-parent",
            &format!("{base}..{sha}"),
            "--",
        ]);
        let count: u64 = run_git(count, "rev-list")?.trim().parse().unwrap_or(0);
        let max = self.tree_caps.push_commits;
        if count > max {
            return Err(JigError::invalid(tr!(es: "el push trae {count} confirmaciones y el máximo por push es {max} ([intake] push_commits de jigd.toml): empuja por partes", en: "the push brings {count} commits and the maximum per push is {max} ([intake] push_commits in jigd.toml): push in parts"))
            .with_details(json!({"reason": "too_many_commits", "max": max, "count": count})));
        }
        // Before anything writes their trees out.
        check_trees(
            &|| git_in(Some(repo)),
            &format!("{base}..{sha}"),
            true,
            self.tree_caps,
            Instant::now() + Duration::from_secs(3600),
        )?;
        // The commits to enter, oldest first, with the changes from the previous one.
        let mut log = git_in(Some(repo));
        log.args([
            "log",
            "--first-parent",
            "--reverse",
            "--no-patch",
            "--no-mailmap",
            "-z",
            "--date=raw",
            LOG_FORMAT,
            &format!("{base}..{sha}"),
        ]);
        let commits = push_headers(log, false)?;
        if commits.is_empty() {
            return Err(nff(
                &tr!(es: "no hay confirmaciones nuevas en la historia de primer padre", en: "there are no new commits in the first-parent history"),
            ));
        }
        crate::identity_caps::check(self.base_name(), &vec![0; commits.len()])?;
        // A task of its own: two pushes at once must never share a folder.
        let task = format!(
            "push desde git ({} → {})",
            &base[..12.min(base.len())],
            &sha[..12.min(sha.len())]
        );
        let entered =
            self.replay_in_scratch(&task, repo, base, tip, &commits, git_in, max_bytes)?;
        let (_, head, tip) = self.mirror_sync_as(format)?;
        let mut response = json!({
            "commits": entered.len(),
            "tx": tip,
            "head": head,
            "same_head": head == sha,
        });
        crate::batch::carry_check(&mut response, &entered);
        response["entered"] = Value::Array(entered);
        Ok(response)
    }
    // lang:end

    /// Replays `commits` over `base` (the trunk at `@tip`) from a folder of its own, one `land` each.
    #[allow(clippy::too_many_arguments)]
    fn replay_in_scratch(
        &self,
        task: &str,
        repo: &Path,
        base: &str,
        tip: u64,
        commits: &[Header],
        git_in: GitIn<'_>,
        max_bytes: u64,
    ) -> Result<Vec<Value>> {
        let started = self.start_marked(task, Some("git-push"), None, None, None, true)?;
        let folder = started["folder"].as_str().unwrap_or_default().to_string();
        let root = PathBuf::from(started["path"].as_str().unwrap_or_default());
        // Each commit writes whole files: over a trunk that moved since it was compared, they could
        // undo what just entered.
        let result = if started["base_tx"].as_u64().is_some_and(|b| b != tip) {
            Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el tronco avanzó mientras se preparaba la entrada: vuelve a intentarlo", en: "the trunk moved while the landing was being prepared: try again"),
            )
            .with_details(json!({"reason": "stale", "tip": started["base_tx"]})))
        } else {
            self.replay_commits(repo, &folder, &root, base, commits, git_in, max_bytes)
        };
        if let Err(e) = self.release_scratch(&folder, Some("git-push")) {
            eprintln!("jig: no se pudo soltar {folder} del push: {}", e.message);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn replay_commits(
        &self,
        repo: &Path,
        folder: &str,
        root: &Path,
        base: &str,
        commits: &[Header],
        git_in: GitIn<'_>,
        max_bytes: u64,
    ) -> Result<Vec<Value>> {
        let mut cat = CatFile::open_with(git_in(Some(repo)))?;
        // All the commits of the push together.
        cat.limit(max_bytes);
        let mut prev = base.to_string();
        let mut entered = Vec::new();
        // How many entries the tree of each commit holds, and how many all of them change.
        let tip_manifest = self.tip_state()?.1;
        let mut held = tip_manifest.len() as u64;
        let mut changed = 0u64;
        // About what the manifest of each commit's tree takes on disk.
        let mut manifest_bytes = tip_manifest.canonical_bytes().len() as u64;
        for (i, c) in commits.iter().enumerate() {
            let mut cmd = git_in(Some(repo));
            cmd.args([
                "diff-tree",
                "-r",
                "-z",
                "--no-renames",
                "--no-abbrev",
                &prev,
                &c.sha,
            ]);
            let raws = raws_of(cmd, self.tree_caps.max_changes())
                .map_err(|e| not_entered(&c.sha, entered.len(), e))?;
            prev = c.sha.clone();
            // A submodule (160000) holds no entry on either side.
            let holds = |mode: &str| mode != "000000" && mode != "160000";
            for raw in &raws {
                let entry = raw.path.len() as u64 + MANIFEST_ENTRY_BYTES;
                match (holds(&raw.old_mode), holds(&raw.new_mode)) {
                    (false, true) => {
                        held = held.saturating_add(1);
                        manifest_bytes = manifest_bytes.saturating_add(entry);
                    }
                    (true, false) => {
                        held = held.saturating_sub(1);
                        manifest_bytes = manifest_bytes.saturating_sub(entry);
                    }
                    _ => {}
                }
            }
            changed = changed.saturating_add(raws.len() as u64);
            let caps = self.tree_caps;
            caps.check_commit(held)
                .and_then(|()| caps.check_total(changed))
                // A land lets a change of deletions into a full project; a history of them
                // must not fill the disk with manifests.
                .and_then(|()| self.check_quota_with(manifest_bytes))
                .map_err(|e| not_entered(&c.sha, entered.len(), e))?;
            let record = self.cards_dir().join(format!("{folder}.rename"));
            write_into_folder(root, &record, &mut cat, &raws)?;
            // The scan of the folder would drop an ignored file without a word.
            let written = raws
                .iter()
                .filter(|r| r.status != b'D' && r.new_mode != "160000")
                .map(|r| RelPath::new(&r.path))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            // What the trunk already holds is versioned: the folder sees it.
            let written: Vec<_> = (written.into_iter())
                .filter(|path| !tip_manifest.entries.contains_key(path))
                .collect();
            let ignored = jig_scan::ignored_by_rule_files(root, &written)
                .map_err(|e| not_entered(&c.sha, entered.len(), e))?;
            if !ignored.is_empty() {
                let paths: Vec<&str> = ignored.iter().map(RelPath::as_str).collect();
                return Err(JigError::invalid(tr!(es: "la confirmación {} no entró: {} lo cubre un archivo de ignorar del proyecto. Quítalo de la confirmación (git rm --cached) o quita la regla (las {} anteriores sí entraron)", en: "commit {} did not land: an ignore file of the project covers {}. Remove it from the commit (git rm --cached) or remove the rule (the {} before it did land)", &c.sha[..12.min(c.sha.len())],
                    paths.join(", "),
                    entered.len()))
                .with_details(json!({"reason": "ignored_path", "paths": paths})));
            }
            let parsed = capped_message(&c.message).0;
            let motive = if parsed.motive.is_empty() {
                "(sin mensaje)".to_string()
            } else {
                parsed.motive
            };
            self.dossier.set_extras(
                folder,
                crate::dossier::LandExtras {
                    notes: None,
                    links: Vec::new(),
                    notes_file: None,
                    git: Some(GitOrigin {
                        claimed: None,
                        merged: Vec::new(),
                        commit: c.sha.clone(),
                        author: c.author.clone(),
                        committer: c.committer.clone(),
                        message: c.message.clone(),
                    }),
                    ..Default::default()
                },
            );
            let request_id = format!(
                "gitpush-{}-{i}-{}",
                &c.sha[..12.min(c.sha.len())],
                crate::util::now_ms()
            );
            let landed = self.land(&request_id, folder, Some("git-push"), &motive, false, false);
            self.dossier.clear_extras(folder);
            let short = &c.sha[..12.min(c.sha.len())];
            let done = entered.len();
            let wrap = |e: JigError| not_entered(short, done, e);
            let r = landed.map_err(wrap)?;
            if r["pending"] == true {
                return Err(wrap(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "queda pendiente de aprobación de una persona (jig approvals); el push no puede esperar", en: "it is waiting for a person’s approval (jig approvals); the push cannot wait"),
                )));
            }
            if r["nothing_to_land"] == true {
                entered.push(json!({"commit": c.sha, "tx": null, "skipped": "sin cambios"}));
            } else {
                let mut item = json!({"commit": c.sha, "tx": r["tx"]});
                crate::batch::carry_check(&mut item, std::slice::from_ref(&r));
                entered.push(item);
            }
        }
        Ok(entered)
    }
}

/// The commits of `range` along the first parents, oldest first, within the bounds of a push.
/// `cut_identity` keeps an over-long author or committer cut, for history nobody here can amend.
pub(crate) fn headers_in(
    mut log: std::process::Command,
    range: &str,
    cut_identity: bool,
) -> Result<Vec<Header>> {
    log.args([
        "log",
        "--first-parent",
        "--reverse",
        "--no-patch",
        "--no-mailmap",
        "-z",
        "--date=raw",
        LOG_FORMAT,
        range,
    ]);
    push_headers(log, cut_identity)
}

// lang:begin
/// The refusal of the commit `sha` of a push, after `done` of them entered.
pub(crate) fn not_entered(sha: &str, done: usize, e: JigError) -> JigError {
    let mut msg = tr!(es: "la confirmación {} no entró: {}", en: "commit {} did not land: {}", &sha[..12.min(sha.len())],
        e.message);
    if done > 0 {
        msg.push_str(&tr!(es: " (las {done} anteriores sí entraron)", en: " (the {done} before it did land)"));
    }
    JigError::new(e.code, msg)
        .with_server_paths(&e)
        .with_details(e.details)
}

/// Reads the headers of the commits of a push from `log` as they come. A message is never cut here:
/// its author can still amend it.
fn push_headers(mut log: std::process::Command, cut_identity: bool) -> Result<Vec<Header>> {
    log.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = log.spawn().map_err(|e| {
        git_err(
            "log",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    let mut commits = Vec::new();
    let mut held = 0usize;
    let stdout = child.stdout.take().expect("stdout was piped");
    // `--no-patch`: there are no changes to hold.
    let read = stream_commits(stdout, 0, |header, _| {
        let short = &header.sha[..12.min(header.sha.len())];
        if header.message_length.is_some() {
            return Err(JigError::invalid(tr!(es: "la confirmación {short} tiene un mensaje de más de {MAX_TOKEN_BYTES} bytes: acórtalo y vuelve a empujar", en: "commit {short} has a message of more than {MAX_TOKEN_BYTES} bytes: shorten it and push again"))
            .with_details(json!({"reason": "message_too_long", "max": MAX_TOKEN_BYTES})));
        }
        if !cut_identity && (header.author_length.is_some() || header.committer_length.is_some()) {
            return Err(JigError::invalid(tr!(es: "la confirmación {short} tiene un autor o confirmador de más de {IDENT_NAME_MAX} caracteres de nombre o {IDENT_EMAIL_MAX} de correo: acórtalo y vuelve a empujar", en: "commit {short} has an author or committer of more than {IDENT_NAME_MAX} characters of name or {IDENT_EMAIL_MAX} of email: shorten it and push again"))
            .with_details(json!({"reason": "identity_too_long"})));
        }
        held += header.message.len() + header.author.len() + header.committer.len();
        if held > MAX_PUSH_MESSAGE_BYTES {
            return Err(JigError::invalid(tr!(es: "los mensajes del push suman más de {MAX_PUSH_MESSAGE_BYTES} bytes: empuja por partes", en: "the messages of the push add up to more than {MAX_PUSH_MESSAGE_BYTES} bytes: push in parts"))
            .with_details(json!({"reason": "messages_too_long", "max": MAX_PUSH_MESSAGE_BYTES})));
        }
        commits.push(header);
        Ok(())
    });
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !status.success() {
        return Err(git_err(
            "log",
            &tr!(es: "git no pudo leer las confirmaciones del push", en: "git could not read the commits of the push"),
        ));
    }
    Ok(commits)
}

/// The path of a Git tree entry. Git's own tools refuse `..` and `.git`, but a hand-made tree can
/// hold them: a `.git` written to disk brings its own configuration and hooks, and `.jig` is jig's.
pub(crate) fn safe_path(raw: &str) -> Result<RelPath> {
    // Before the path is matched against any ignore rule.
    jig_types::check_path_bounds(raw)?;
    let path = RelPath::new(raw)?;
    jig_types::check_path_bounds(path.as_str())?;
    if path.reaches_reserved() {
        return Err(JigError::invalid(
            tr!(es: "{raw:?}: una ruta no puede pasar por .git ni por .jig, ni usar un nombre que jig reserva", en: "{raw:?}: a path cannot go through .git or .jig, or use a name jig reserves"),
        ));
    }
    Ok(path)
}
// lang:end

/// Whether every directory above `rel` is a real directory, so that nothing is reached through a link.
fn parents_are_dirs(root: &Path, rel: &str) -> bool {
    let Some((parents, _)) = rel.rsplit_once('/') else {
        return true;
    };
    let mut at = root.to_path_buf();
    parents.split('/').all(|part| {
        at.push(part);
        std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
    })
}

// lang:begin
/// Makes the directories above `rel`, from the root down. A file in the way gives way; a link is
/// refused, because what is under it is wherever it points.
fn make_parents(root: &Path, rel: &str) -> Result<()> {
    let Some((parents, _)) = rel.rsplit_once('/') else {
        return Ok(());
    };
    let mut at = root.to_path_buf();
    for part in parents.split('/') {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() => continue,
            Ok(m) if m.file_type().is_symlink() => {
                return Err(JigError::invalid(
                    tr!(es: "{rel:?}: pasa por un enlace simbólico", en: "{rel:?}: it goes through a symbolic link"),
                ));
            }
            Ok(_) => std::fs::remove_file(&at)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::create_dir(&at)?;
    }
    Ok(())
}
// lang:end

/// Writes the effect of one commit into the working folder: deletions (and the directories they
/// leave empty), then the new contents with the permissions Git can express.
fn write_into_folder(root: &Path, record: &Path, cat: &mut CatFile, raws: &[Raw]) -> Result<()> {
    use jig_fs::os::OsStrExt;
    use std::io::Write as _;
    // Every path is checked before the first write.
    for raw in raws {
        safe_path(&raw.path)?;
    }
    // Where the disk folds names, a directory that only changes spelling is renamed first.
    let folds = jig_fs::folds_names(root)?;
    let parents = |deleted: bool| -> std::collections::HashSet<String> {
        raws.iter()
            .filter(|r| (r.status == b'D') == deleted && r.new_mode != "160000")
            .flat_map(|r| {
                r.path
                    .match_indices('/')
                    .map(|(i, _)| r.path[..i].to_string())
            })
            .collect()
    };
    let written_dirs = parents(false);
    if folds {
        let names = jig_scan::Respelling {
            held_dirs: parents(true),
            held_files: raws
                .iter()
                .filter(|r| r.status == b'D')
                .map(|r| r.path.clone())
                .collect(),
            wanted: written_dirs.clone(),
            // What a command left ignored in it is nobody's; the rest still stops the push.
            discard: jig_scan::Discard::Ignored,
            record: Some(record.to_path_buf()),
        };
        jig_scan::respell(root, names, false)?;
    }
    let mut names = jig_fs::Names::default();
    for raw in raws.iter().filter(|r| r.status == b'D') {
        let rel = match folds {
            true => respelled(root, &raw.path, &written_dirs),
            false => raw.path.clone(),
        };
        if !parents_are_dirs(root, &rel) || names.aliased(root, &rel)?.is_some() {
            continue;
        }
        let path = root.join(&rel);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => std::fs::remove_file(&path)?,
            Err(_) => {}
        }
        // A directory Git cannot hold is gone once its last file is.
        let mut dir = path.parent().map(Path::to_path_buf);
        while let Some(d) = dir {
            if d == root || !d.starts_with(root) || std::fs::remove_dir(&d).is_err() {
                break;
            }
            dir = d.parent().map(Path::to_path_buf);
        }
    }
    // Listings are read once: see `verify_names` below.
    let mut names = jig_fs::Names::default();
    for raw in raws.iter().filter(|r| r.status != b'D') {
        if raw.new_mode == "160000" {
            continue;
        }
        // Never through, or over, an entry the disk takes this name for.
        names.check(root, &raw.path)?;
        // Before anything looks at the path: looking goes through a linked parent.
        make_parents(root, &raw.path)?;
        let path = root.join(&raw.path);
        let old_mode = std::fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| jig_fs::os::mode_of(&m) & 0o7777);
        // A path that was a directory (or a file) of another kind gives way.
        if let Ok(m) = std::fs::symlink_metadata(&path) {
            if m.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
        let bytes = cat.read(&raw.new_sha)?;
        if raw.new_mode == "120000" {
            let target = std::ffi::OsStr::from_bytes(&bytes);
            jig_fs::os::symlink(target, &path)?;
            continue;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?
            .write_all(&bytes)?;
        let exec = raw.new_mode == "100755";
        // Keep an exact mode jig already had when Git sees no difference (e.g. 0600 stays 0600).
        let mode = match old_mode {
            Some(m) if (m & 0o100 != 0) == exec => m,
            _ if exec => 0o755,
            _ => 0o644,
        };
        jig_fs::os::set_mode(&path, mode)?;
    }
    let written = raws
        .iter()
        .filter(|r| r.status != b'D' && r.new_mode != "160000");
    jig_fs::verify_names(root, written.map(|r| r.path.as_str()))?;
    Ok(())
}

/// The deleted path `path` under the spelling its directory has now.
fn respelled(root: &Path, path: &str, dirs: &std::collections::HashSet<String>) -> String {
    let mut ends: Vec<usize> = path.match_indices('/').map(|(i, _)| i).collect();
    ends.reverse();
    for end in ends {
        if dirs.contains(&path[..end]) {
            break;
        }
        let key = jig_types::name_key(&path[..end]);
        let found = dirs.iter().find(|d| jig_types::name_key(d) == key);
        if let Some(dir) = found.filter(|d| parents_are_dirs(root, &format!("{d}/x"))) {
            return format!("{dir}{}", &path[end..]);
        }
    }
    path.to_string()
}

mod pull;

#[cfg(test)]
mod tests;
