//! The outgoing Git mirror (phase 1 of the enterprise plan): one Git commit per trunk change.
//!
//! `jig git export <dir>` writes (or extends) a Git repository in `<dir>` whose branch `main` holds
//! one commit per `@N`, in order, with the tree of that state. It speaks `git fast-import` (a
//! standard stream, no Git library), so it is fast and needs only the `git` binary.
//!
//! * Incremental: the tip commit of `main` carries a `Jig-Tx: @N` trailer; a new run appends only
//!   `@N+1..` (after checking that the commit's `Jig-Manifest` is the manifest of `@N`).
//! * Faithful: a change that came from a Git commit (`jig git import --history`, a push through
//!   `git-remote-jig`) carries that commit's author, committer and message in its card
//!   (`dossier.git`) and the mirror writes them back verbatim, so the commit keeps its SHA.
//! * Deterministic: the commit data depends only on the trunk record (author, dates, message, tree),
//!   never on the clock or the machine, so exporting from scratch always gives the same SHAs.
//! * Git has no empty directories and only the modes 100644, 100755 and 120000: empty directories
//!   and finer permission bits do not exist in the mirror (jig keeps them; see `jig export`).
//! * A repository that exists keeps its object format (SHA-1 or SHA-256). A new one takes that of
//!   the remote it is pushed to, else SHA-1.

// lang:begin

use crate::format::in_repo;
use crate::format::{ObjectFormat, init_args, remote_format};
use crate::stop::check_stop;
use jig_types::tr;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use jig_store::Store;
use jig_types::{Entry, EntryKind, ErrorCode, JigError, Manifest, Result, TxId, TxKind, TxRecord};
use serde_json::{Value, json};

/// The fixed committer of every mirror commit.
const COMMITTER: &str = "jig <jig@jig.invalid>";
/// The branch the mirror lives on.
const BRANCH: &str = "refs/heads/main";

/// What the caller asks of one mirror run.
pub struct MirrorOpts<'a> {
    /// The last change to export.
    pub upto: TxId,
    /// A Git remote (name or URL) to push `main` to afterwards.
    pub push: Option<&'a str>,
    /// Markers to write as Git references: `(reference, @N)`, for the ones at or before `upto`.
    pub marks: &'a [(String, u64)],
}

pub fn git_err(what: &str, detail: &str) -> JigError {
    JigError::new(ErrorCode::Io, format!("git {what}: {}", detail.trim()))
}

/// What is added to what a killed `git` said, which is often nothing: a limit of its own says no
/// more than the signal.
fn killed(status: &std::process::ExitStatus) -> String {
    let signal = jig_fs::os::ExitStatusExt::signal(status);
    signal.map_or_else(String::new, |n| format!(" (git died of signal {n})"))
}

/// The packs and indexes `git` had half written in the bare repository `dir`.
fn half_written(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir.join("objects/pack"))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if ["tmp_pack_", "tmp_idx_", "tmp_rev_"]
            .iter()
            .any(|start| name.starts_with(start))
        {
            found.push(entry.path());
        }
    }
    Ok(found)
}

/// `e` marked with the paths `cmd` was run on, which git may quote back.
pub fn on_command(mut e: JigError, cmd: &Command) -> JigError {
    let dir = cmd.get_current_dir().into_iter();
    let args = cmd.get_args().map(Path::new);
    for path in dir.chain(args).filter(|p| p.is_absolute()) {
        e = e.server_path(path);
    }
    e
}

/// A `git` invocation that ignores any repository the environment points at.
pub fn git(dir: Option<&Path>) -> Command {
    let mut cmd = Command::new(git_binary());
    if let Some(dir) = dir {
        in_repo(&mut cmd, dir);
    }
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    crate::confine::limit(&mut cmd);
    cmd
}

/// `git` from the PATH of the server, or Apple's, when the server was started with a bare PATH.
fn git_binary() -> &'static str {
    static BIN: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        for candidate in [
            "git",
            "/usr/bin/git",
            "/opt/homebrew/bin/git",
            "/usr/local/bin/git",
        ] {
            if Command::new(candidate)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                return candidate;
            }
        }
        "git"
    })
}

pub fn run_git(mut cmd: Command, what: &str) -> Result<String> {
    let out = cmd.output().map_err(|e| {
        git_err(
            what,
            &tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"),
        )
    })?;
    if !out.status.success() {
        let said = git_err(
            what,
            &format!(
                "{}{}{}",
                String::from_utf8_lossy(&out.stderr),
                String::from_utf8_lossy(&out.stdout),
                killed(&out.status)
            ),
        );
        return Err(on_command(said, &cmd));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The Git view of an entry: mode and content hash. Everything else jig stores is invisible to Git.
/// `None` for empty directories, which Git cannot hold.
fn git_view(entry: &Entry) -> Option<(&'static str, jig_types::Hash)> {
    let mode = match entry.kind {
        EntryKind::File {
            executable: true, ..
        } => "100755",
        EntryKind::File { .. } => "100644",
        EntryKind::Symlink => "120000",
        EntryKind::Dir => return None,
    };
    Some((mode, entry.hash))
}

/// Quotes a path the way `git fast-import` wants when it holds a line feed or starts with `"`.
fn quote_path(path: &str) -> String {
    if !path.contains('\n') && !path.starts_with('"') {
        return path.to_string();
    }
    let mut out = String::from("\"");
    for b in path.bytes() {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b if !(0x20..0x7f).contains(&b) => out.push_str(&format!("\\{b:03o}")),
            b => out.push(b as char),
        }
    }
    out.push('"');
    out
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn slug(s: &str) -> String {
    let slug: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    if slug.is_empty() {
        "agent".into()
    } else {
        slug
    }
}

/// `Name <email>` of the author: the person when there is one, else the agent; the e-mail is derived
/// from agent and model so different agents stay different authors.
fn author_ident(r: &TxRecord) -> String {
    let who = r.author.human.as_deref().filter(|h| !h.trim().is_empty());
    let name: String = who
        .unwrap_or(&r.author.agent)
        .chars()
        .filter(|c| !matches!(c, '<' | '>' | '\n' | '\r'))
        .collect();
    let name = name.trim();
    let name = if name.is_empty() { "jig" } else { name };
    let mut email = slug(&r.author.agent);
    if let Some(model) = r.author.model.as_deref().filter(|m| !m.trim().is_empty()) {
        email.push('+');
        email.push_str(&slug(model));
    }
    format!("{name} <{email}@jig.invalid>")
}

/// The author, committer and message the mirror writes for a change.
pub struct CommitHead {
    pub author: String,
    pub committer: String,
    pub message: String,
}

/// What [`export`] writes about `r` besides its tree.
pub fn commit_head(r: &TxRecord) -> CommitHead {
    // One line each: a line break would start another fast-import command.
    let line = |s: &str| s.replace(['\n', '\r'], " ");
    match &r.dossier.git {
        Some(origin) => CommitHead {
            author: line(&origin.author),
            committer: line(&origin.committer),
            message: origin.message.clone(),
        },
        None => {
            let ts = r.time_unix_ms / 1000;
            CommitHead {
                author: format!("{} {ts} +0000", author_ident(r)),
                committer: format!("{COMMITTER} {ts} +0000"),
                message: commit_message(r),
            }
        }
    }
}

// lang:end

// Stored in the mirror's commits: never translated.
/// The commit message of a change: the motive, then the `Jig-*` trailers.
pub fn commit_message(r: &TxRecord) -> String {
    let motive = r.motive.trim();
    let mut msg = String::new();
    msg.push_str(if motive.is_empty() {
        "(sin motivo)"
    } else {
        motive
    });
    msg.push_str("\n\n");
    msg.push_str(&format!("Jig-Tx: {}\n", r.id));
    let task = one_line(&r.task);
    if !task.is_empty() {
        msg.push_str(&format!("Jig-Task: {task}\n"));
    }
    msg.push_str(&format!("Jig-Agent: {}\n", one_line(&r.author.agent)));
    if let Some(m) = r
        .author
        .model
        .as_deref()
        .map(one_line)
        .filter(|m| !m.is_empty())
    {
        msg.push_str(&format!("Jig-Model: {m}\n"));
    }
    if let Some(h) = r
        .author
        .human
        .as_deref()
        .map(one_line)
        .filter(|h| !h.is_empty())
    {
        msg.push_str(&format!("Jig-Human: {h}\n"));
    }
    if let Some(who) = &r.author.responsible
        && !one_line(&who.id).is_empty()
    {
        msg.push_str(&format!("Jig-Responsible: {}\n", one_line(&who.id)));
        if who.kind == jig_types::ResponsibleKind::Org {
            msg.push_str("Jig-Responsible-Kind: org\n");
        }
        if who.verified {
            msg.push_str("Jig-Responsible-Verified: yes\n");
        }
    }
    if let Some(by) = r
        .dossier
        .evidence
        .as_ref()
        .and_then(|e| e.merged_by.as_deref())
        .map(one_line)
        .filter(|b| !b.is_empty())
    {
        msg.push_str(&format!("Jig-Merged-By: {by}\n"));
    }
    msg.push_str(&format!("Jig-Manifest: {}\n", r.manifest));
    if let TxKind::Revert { of } = r.kind {
        msg.push_str(&format!("Jig-Reverts: {of}\n"));
    }
    msg
}

// lang:begin

/// The value of the last `key: value` trailer line of a commit message.
fn trailer<'a>(message: &'a str, key: &str) -> Option<&'a str> {
    message
        .lines()
        .rev()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(": ")))
        .map(str::trim)
}

/// Writes the fast-import commands of one change: deletions first (a file may become a directory),
/// then every path whose Git view changed.
fn write_commit<W: Write>(
    out: &mut W,
    store: &Store,
    record: &TxRecord,
    prev: &Manifest,
    cur: &Manifest,
    from: Option<&str>,
) -> Result<()> {
    writeln!(out, "commit {BRANCH}")?;
    let CommitHead {
        author,
        committer,
        message,
    } = commit_head(record);
    writeln!(out, "author {author}")?;
    writeln!(out, "committer {committer}")?;
    writeln!(out, "data {}", message.len())?;
    out.write_all(message.as_bytes())?;
    out.write_all(b"\n")?;
    if let Some(sha) = from {
        writeln!(out, "from {sha}")?;
    }
    // Deletions first (a file may become a directory); empty directories do not exist for Git.
    for (path, old) in &prev.entries {
        if git_view(old).is_some() && cur.entries.get(path).and_then(git_view).is_none() {
            writeln!(out, "D {}", quote_path(path.as_str()))?;
        }
    }
    for (path, entry) in &cur.entries {
        let Some(view) = git_view(entry) else {
            continue;
        };
        if prev.entries.get(path).and_then(git_view) == Some(view) {
            continue;
        }
        let bytes = store.read(&entry.hash)?;
        writeln!(out, "M {} inline {}", view.0, quote_path(path.as_str()))?;
        writeln!(out, "data {}", bytes.len())?;
        out.write_all(&bytes)?;
        out.write_all(b"\n")?;
    }
    out.write_all(b"\n")?;
    Ok(())
}

/// Where `dir` stands: whether it is a bare repository, creating one when it is new or empty, of the
/// object format `format` says (asked only then).
fn open_or_init(
    dir: &Path,
    want_bare: bool,
    format: impl FnOnce() -> Result<ObjectFormat>,
) -> Result<bool> {
    if dir.join(".git").exists() {
        return Ok(false);
    }
    if dir.join("HEAD").is_file() && dir.join("objects").is_dir() {
        return Ok(true);
    }
    match std::fs::read_dir(dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(JigError::new(
                    ErrorCode::Conflict,
                    tr!(es: "{} no está vacío y no es un repositorio Git: usa una carpeta nueva", en: "{} is not empty and is not a Git repository: use a new folder",
                        dir.display()
                    ),
                )
                .server_path(dir));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    // Before anything is made: a repository made of the wrong format would stay so.
    let format = format()?;
    std::fs::create_dir_all(dir)?;
    let mut init = git(None);
    init_args(&mut init, format, want_bare);
    init.arg(dir);
    run_git(init, "init")?;
    let mut head = git(Some(dir));
    head.args(["symbolic-ref", "HEAD", BRANCH]);
    run_git(head, "symbolic-ref")?;
    Ok(want_bare)
}

fn branch_tip(dir: &Path) -> Option<String> {
    let mut cmd = git(Some(dir));
    cmd.args([
        "rev-parse",
        "-q",
        "--verify",
        &format!("{BRANCH}^{{commit}}"),
    ]);
    let out = cmd.output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Exports `@1..=opts.upto` of `store` to the Git repository at `dest` (see the module docs).
pub fn export(store: &Store, dest: &Path, opts: &MirrorOpts<'_>) -> Result<Value> {
    export_to(store, dest, opts, false)
}

/// Like [`export`]; `bare` makes a new repository bare (the server's own cache for `git-remote-jig`).
pub fn export_to(store: &Store, dest: &Path, opts: &MirrorOpts<'_>, bare: bool) -> Result<Value> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    if !dest.is_absolute() {
        return Err(JigError::invalid(
            tr!(es: "el destino del espejo debe ser una ruta absoluta", en: "the mirror destination must be an absolute path"),
        ));
    }
    if opts.push.is_some_and(|remote| remote.starts_with('-')) {
        return Err(JigError::invalid(
            tr!(es: "el remoto no puede empezar por '-'", en: "the remote cannot start with '-'"),
        ));
    }
    let upto = opts.upto;
    if upto.0 == 0 || upto > store.tip() {
        return Err(JigError::not_found(
            tr!(es: "la transacción {upto} no existe; el tronco llega a {}", en: "transaction {upto} does not exist; the trunk reaches {}",
                store.tip()
            ),
        ));
    }
    // Asked bare, `dest` is the server's own cache.
    let cache = bare;
    let bare = open_or_init(dest, bare, || match opts.push {
        Some(remote) => {
            let ask = |dir: Option<&Path>| {
                let mut cmd = git(dir);
                cmd.env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https");
                cmd
            };
            remote_format(&ask, remote)
        }
        None => Ok(ObjectFormat::Sha1),
    })?;
    if !bare {
        // The checkout at the end would put both into one file.
        let tree = store.manifest(upto)?;
        let pairs = jig_types::same_key_pairs(tree.entries.keys());
        if let Some((a, b)) = jig_fs::merged_by_disk(dest, pairs)? {
            return Err(jig_types::merged_on_disk(a, b));
        }
    }
    let mut tip_sha = branch_tip(dest);
    let mut done = TxId(0);
    if let Some(sha) = &tip_sha {
        let mut log = git(Some(dest));
        log.args(["log", "-1", "--format=%ct%n%B", sha]);
        let shown = run_git(log, "log")?;
        let (ct, message) = shown.split_once('\n').unwrap_or(("", ""));
        // The mirror is linear by construction: the number of commits is the number of changes.
        let mut count = git(Some(dest));
        count.args(["rev-list", "--count", sha]);
        let n: u64 = run_git(count, "rev-list")?.trim().parse().unwrap_or(0);
        let foreign = || {
            JigError::new(
                ErrorCode::Conflict,
                tr!(es: "la rama main de {} no es un espejo de este proyecto (no coincide con el tronco)", en: "the main branch of {} is not a mirror of this project (it does not match the trunk)",
                    dest.display()
                ),
            )
            .with_details(serde_json::json!({"reason": "not_a_mirror"}))
            .server_path(dest)
        };
        if n == 0 {
            return Err(foreign());
        }
        done = TxId(n);
        if done > store.tip() {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el espejo llega a {done} y el tronco solo a {}: es de otro proyecto", en: "the mirror reaches {done} and the trunk only {}: it belongs to another project",
                    store.tip()
                ),
            ));
        }
        let record = store.record(done)?;
        let matches = match &record.dossier.git {
            Some(origin) => message.trim_end() == origin.message.trim_end(),
            None => {
                trailer(message, "Jig-Tx").is_none_or(|t| t == format!("@{n}"))
                    && match trailer(message, "Jig-Manifest") {
                        Some(recorded) => recorded == record.manifest.to_hex(),
                        None => ct.trim() == (record.time_unix_ms / 1000).to_string(),
                    }
            }
        };
        if !matches {
            return Err(foreign());
        }
        if done > upto {
            return Err(JigError::new(
                ErrorCode::Conflict,
                tr!(es: "el espejo ya llega a {done}, más allá de {upto}: un espejo solo avanza (usa una carpeta nueva)", en: "the mirror already reaches {done}, past {upto}: a mirror only moves forward (use a new folder)"
                ),
            ));
        }
    }
    let from_tx = done;
    let mut added = 0u64;
    if done < upto {
        // Only this writes in the server's cache, one at a time (`ONE_AT_A_TIME`, and a home has
        // one server): what is half written there after it, and was not before, is this run's.
        let before = cache.then(|| half_written(dest).ok()).flatten();
        let mut cmd = git(Some(dest));
        // Where `core.ignorecase` is set (macOS), `fast-import` takes `D Readme` + `M README` for the
        // same entry and keeps the old name: a rename that only changes case would be lost.
        cmd.args(["-c", "core.ignorecase=false"])
            .args(["fast-import", "--quiet", "--done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            git_err(
                "fast-import",
                &tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"),
            )
        })?;
        let mut stderr = child.stderr.take();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(s) = stderr.as_mut() {
                let _ = s.read_to_string(&mut text);
            }
            text
        });
        let streamed = {
            let stdin = child.stdin.take().expect("stdin was piped");
            let mut out = BufWriter::with_capacity(1 << 20, stdin);
            let mut run = || -> Result<()> {
                let mut prev = store.manifest(done)?;
                let mut from = tip_sha.clone();
                for n in done.0 + 1..=upto.0 {
                    check_stop()?;
                    let record = store.record(TxId(n))?;
                    let cur = store.read_manifest(&record.manifest)?;
                    write_commit(&mut out, store, &record, &prev, &cur, from.as_deref())?;
                    from = None;
                    prev = cur;
                    added += 1;
                }
                out.write_all(b"done\n")?;
                out.flush()?;
                Ok(())
            };
            run()
            // `out` drops here: stdin closes, so fast-import ends.
        };
        let status = child.wait()?;
        let stderr_text = reader.join().unwrap_or_default();
        // A `git` that was killed leaves what it was writing, as big as what stopped it.
        if !status.success()
            && let Some(before) = &before
        {
            let left = half_written(dest).unwrap_or_default();
            for file in left.iter().filter(|file| !before.contains(file)) {
                let _ = std::fs::remove_file(file);
            }
        }
        // A stream cut on purpose makes `fast-import` fail: that is not what went wrong.
        check_stop()?;
        if !status.success() {
            let said = format!("{stderr_text}{}", killed(&status));
            return Err(git_err("fast-import", &said).server_path(dest));
        }
        streamed?;
        tip_sha = branch_tip(dest);
        if !bare {
            let mut reset = git(Some(dest));
            reset.args(["reset", "-q", "--hard", BRANCH]);
            run_git(reset, "reset")?;
        }
    }
    let tagged = apply_marks(dest, upto, opts.marks)?;
    let mut pushed = Value::Null;
    if let Some(remote) = opts.push {
        let mut push = git(Some(dest));
        // No `ext::` or other helper that runs a command.
        push.env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https");
        push.args(["push", "-q", "--", remote, &format!("{BRANCH}:{BRANCH}")]);
        run_git(push, "push")?;
        pushed = json!(remote);
    }
    Ok(json!({
        "tx": upto.0,
        "dest": dest,
        "from_tx": from_tx.0,
        "commits": added,
        "head": tip_sha,
        "bare": bare,
        "pushed": pushed,
        "markers": tagged,
    }))
}

/// Points each reference of `marks` at the commit of its `@N` (the mirror is linear: the commit
/// number `n` of `main` is `@n`). Returns the names written. Idempotent and deterministic.
fn apply_marks(dest: &Path, upto: TxId, marks: &[(String, u64)]) -> Result<Vec<String>> {
    let wanted: Vec<&(String, u64)> = marks
        .iter()
        .filter(|(_, tx)| (1..=upto.0).contains(tx))
        .collect();
    let Some(lowest) = wanted.iter().map(|(_, tx)| *tx).min() else {
        return Ok(Vec::new());
    };
    let mut list = git(Some(dest));
    list.args([
        "rev-list",
        "--first-parent",
        &format!("--max-count={}", upto.0 - lowest + 1),
        BRANCH,
    ]);
    let shas: Vec<String> = run_git(list, "rev-list")?
        .lines()
        .map(str::to_string)
        .collect();
    let mut script = String::new();
    let mut written = Vec::new();
    for (name, tx) in wanted {
        // `shas[0]` is `@upto`.
        let Some(sha) = shas.get((upto.0 - tx) as usize) else {
            continue;
        };
        script.push_str(&format!("update {name} {sha}\n"));
        written.push(name.clone());
    }
    let mut cmd = git(Some(dest));
    cmd.args(["update-ref", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        git_err(
            "update-ref",
            &tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"),
        )
    })?;
    child
        .stdin
        .take()
        .expect("stdin was piped")
        .write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(on_command(
            git_err("update-ref", &String::from_utf8_lossy(&out.stderr)),
            &cmd,
        ));
    }
    Ok(written)
}

// lang:end

#[cfg(test)]
mod tests;
