// lang:file
//! `jig git pull` and `jig git mirror set|off|status|run`: the commands that reach a Git remote.
//!
//! The network is used by this process, with the person's own `git` and credentials; `jigd` only
//! reads and writes repositories on this disk. The mirror setting lives in this home and not in
//! `jig.toml`: a change that landed must never be able to say where the code is pushed to.

use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use jig_git::in_repo;
use jig_git::{ObjectFormat, init_args};
use serde_json::{Value, json};

use crate::push_cmd::{Scan, env_named, taken_by, warnings_said};
use crate::term::{self, err, out};
use crate::trust_cmd::confirm;
use crate::{App, EXIT_OTHER, EXIT_UNTRUSTED, EXIT_USAGE, Fail, style};
use jig_types::{lang::Text, msg, tr};

/// The remote of the cached repository that the mirror pushes to.
const MIRROR_REMOTE: &str = "jig-mirror";
/// The one `set` uses to ask Git where a URL leads, without touching the enabled one.
const CHECK_REMOTE: &str = "jig-check";

/// The person's `git` in `dir`: never a command-running protocol, never a prompt that would hang.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Process::new("git");
    in_repo(&mut cmd, dir);
    let out = cmd
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The same commit as `commit` over `parent`: its tree, author, committer and message.
fn recommit(dir: &Path, commit: &str, parent: &str) -> Result<String, String> {
    let raw = |format: &str| {
        git(
            dir,
            &["log", "-1", "--no-mailmap", "--date=raw", format, commit],
        )
    };
    let who = raw("--format=%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd")?;
    let who: Vec<&str> = who.split('\0').collect();
    let [an, ae, ad, cn, ce, cd] = who[..] else {
        return Err(
            tr!(es: "no se pudo leer la confirmación {commit}", en: "could not read commit {commit}"),
        );
    };
    let mut read = Process::new("git");
    in_repo(&mut read, dir);
    let object = read
        .args(["cat-file", "commit", commit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    // The message is what follows the first blank line, byte for byte.
    let bytes = object.stdout;
    let start = bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| tr!(es: "no se pudo leer la confirmación {commit}", en: "could not read commit {commit}"))?;
    let mut write = Process::new("git");
    in_repo(&mut write, dir);
    let mut child = write
        .args(["commit-tree", &format!("{commit}^{{tree}}"), "-p", parent])
        .envs([
            ("GIT_AUTHOR_NAME", an),
            ("GIT_AUTHOR_EMAIL", ae),
            ("GIT_AUTHOR_DATE", ad),
            ("GIT_COMMITTER_NAME", cn),
            ("GIT_COMMITTER_EMAIL", ce),
            ("GIT_COMMITTER_DATE", cd),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write as _;
        stdin
            .write_all(&bytes[start + 2..])
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `dir` as a bare repository, made of `format` if it is not there. One that is keeps its own.
pub(crate) fn bare_repo(dir: &Path, format: ObjectFormat) -> Result<(), String> {
    if dir.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut init = Process::new("git");
    in_repo(&mut init, dir);
    init_args(&mut init, format, true);
    let out = init
        .arg(".")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| tr!(es: "no se pudo ejecutar git ({e}); ¿está instalado?", en: "could not run git ({e}); is it installed?"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    Ok(())
}

/// The object format of the repository at `remote`.
pub(crate) fn format_of(remote: &str) -> Result<ObjectFormat, String> {
    let make = |dir: Option<&Path>| {
        let mut cmd = Process::new("git");
        if let Some(dir) = dir {
            in_repo(&mut cmd, dir);
        }
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https")
            .stdin(Stdio::null());
        cmd
    };
    jig_git::remote_format(&make, remote).map_err(|e| e.message)
}

/// The remote as Git will be given it: a local path made absolute, or a URL.
fn remote_url(arg: &str) -> Result<String, String> {
    if arg.starts_with('-') || arg.contains("::") {
        return Err(msg!(es: "el remoto no puede empezar por «-» ni usar un helper «::»", en: "the remote cannot start with “-” or use a “::” helper").get().into());
    }
    if let Ok(path) = jig_fs::canonicalize(arg) {
        return Ok(path.to_string_lossy().into_owned());
    }
    if arg.contains(':') {
        return Ok(arg.to_string());
    }
    Err(
        tr!(es: "{arg}: da la URL o la ruta del repositorio (en un clon tuyo: git remote get-url {arg})", en: "{arg}: give the URL or path of the repository (in a clone of yours: git remote get-url {arg})"
        ),
    )
}

/// `text` without the user and password of any URL in it.
fn redact(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'')
            .unwrap_or(tail.len());
        match tail[..end].rfind('@') {
            Some(i) => {
                out.push_str("***");
                rest = &tail[i..];
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

/// The bytes of content of one `git_bundle_put`.
const UPLOAD_PART: usize = 2 * 1024 * 1024;

/// What to send of `repo`: its reference and commit.
fn upload_tip(repo: &Path, branch: Option<&str>) -> Result<(String, String), String> {
    if git(repo, &["rev-parse", "--is-shallow-repository"])? == "true" {
        return Err(
            msg!(es: "es un clon superficial: trae su historia entera (git fetch --unshallow)", en: "this is a shallow clone: fetch its whole history (git fetch --unshallow)").get().into(),
        );
    }
    let name = match branch {
        Some(b) => format!("refs/heads/{b}"),
        None => git(repo, &["symbolic-ref", "-q", "HEAD"]).unwrap_or_else(|_| "HEAD".into()),
    };
    let sha = git(
        repo,
        &["rev-parse", "--verify", &format!("{name}^{{commit}}")],
    )?;
    Ok((name, sha))
}

/// The first line of a Git LFS pointer, as a pattern for `git grep`.
const LFS_POINTER: &str = "^version https://git-lfs\\.github\\.com/spec/v1$";

/// A pointer is smaller than this (the LFS specification).
const LFS_POINTER_MAX: u64 = 1024;

/// What of the tree of `sha` an upload does not carry: its submodules, and the contents Git LFS
/// keeps apart. Empty when it has neither.
fn not_carried(repo: &Path, sha: &str) -> Result<String, String> {
    let tree = git(repo, &["ls-tree", "-r", "-l", "-z", sha])?;
    let mut submodules = Vec::new();
    let mut declared = None;
    let mut small = BTreeSet::new();
    for entry in tree.split('\0') {
        let Some((what, path)) = entry.split_once('\t') else {
            continue;
        };
        if what.starts_with("160000 ") {
            submodules.push(path);
        } else if path == ".gitmodules" {
            declared = Some(path);
        }
        let size = what.split_whitespace().nth(3).and_then(|n| n.parse().ok());
        if size.is_some_and(|n: u64| n < LFS_POINTER_MAX) {
            small.insert(path);
        }
    }
    if submodules.is_empty() {
        submodules.extend(declared);
    }
    // `git grep` fails when nothing matches.
    let grep = |pattern: &str, within: &[&str]| -> Vec<String> {
        let mut args = vec!["grep", "-G", "-z", "-l", "-I", "-e", pattern, sha, "--"];
        args.extend(within);
        let found = git(repo, &args).unwrap_or_default();
        (found.split('\0'))
            .filter_map(|f| f.strip_prefix(sha)?.strip_prefix(':'))
            .map(str::to_string)
            .collect()
    };
    let mut pointers = grep(LFS_POINTER, &[]);
    pointers.retain(|p| small.contains(p.as_str()));
    let mut text = String::new();
    if !submodules.is_empty() {
        text.push_str(&tr!(es: "AVISO: los submódulos no se suben (ni su contenido ni a qué confirmación apuntan): {}\n", en: "WARNING: submodules are not uploaded (neither their content nor the commit they point at): {}\n",
            some_of(&submodules)
        ));
    }
    if !pointers.is_empty() {
        text.push_str(&tr!(es: "AVISO: de los archivos de Git LFS llega solo el puntero, no el contenido: {}\n", en: "WARNING: of Git LFS files only the pointer arrives, not the content: {}\n",
            some_of(&pointers)
        ));
    } else {
        let attributes = grep("filter=lfs", &[":(glob)**/.gitattributes"]);
        if !attributes.is_empty() {
            text.push_str(&tr!(es: "AVISO: se usa Git LFS; de lo que guarde en LFS llega solo el puntero, no el contenido: {}\n", en: "WARNING: Git LFS is in use; of what it keeps only the pointer arrives, not the content: {}\n",
                some_of(&attributes)
            ));
        }
    }
    Ok(text)
}

/// The first paths of a list, and how many more there are.
fn some_of<S: AsRef<str>>(paths: &[S]) -> String {
    let shown: Vec<String> = (paths.iter().take(20))
        .map(|p| term::line(p.as_ref()))
        .collect();
    let more = match paths.len() - shown.len() {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    format!("{}{more}", shown.join(", "))
}

/// The bundle of `name`, without what `have` already holds when `name` follows it.
fn bundle_of(repo: &Path, name: &str, have: Option<&str>) -> Result<Vec<u8>, String> {
    use jig_fs::os::DirBuilderExt as _;
    let range = match have {
        Some(h) if git(repo, &["merge-base", "--is-ancestor", h, name]).is_ok() => {
            format!("{h}..{name}")
        }
        _ => name.to_string(),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("jig-upload-{}-{nanos}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join("upload.bundle");
    // One thread: the same history gives the same bytes, so a cut upload is the same one again.
    let made = git(
        repo,
        &[
            "-c",
            "pack.threads=1",
            "bundle",
            "create",
            "-q",
            &file.to_string_lossy(),
            &range,
        ],
    )
    .and_then(|_| std::fs::read(&file).map_err(|e| e.to_string()));
    let _ = std::fs::remove_dir_all(&dir);
    made
}

/// How many commits one request of `jig git upload --dry-run` asks about.
pub(crate) const ASKED: usize = 2000;

/// The exit code of a `Conflict` (`render::error`): what a refused upload ends with.
const EXIT_CONFLICT: u8 = 3;

/// How many commits of the first-parent line of `sha` are not in `base`.
fn count_after(repo: &Path, base: Option<&str>, sha: &str) -> Result<u64, String> {
    let range = base.map_or_else(|| sha.to_string(), |b| format!("{b}..{sha}"));
    git(
        repo,
        &["rev-list", "--count", "--first-parent", &range, "--"],
    )?
    .parse()
    .map_err(|_| {
        msg!(es: "git no contó las confirmaciones", en: "git did not count the commits")
            .get()
            .to_string()
    })
}

/// How many file versions one request of the preview describes, at most.
const PREVIEWED: usize = 500;

/// What the descriptions of one such request add up to, at most: a server may take no more than
/// 3 MiB of request.
const PREVIEWED_BYTES: usize = 2 * 1024 * 1024 + 512 * 1024;

/// The bytes of a file the content rules look at.
const HEAD_BYTES: usize = 4096;

/// Adds to `r["excluded"]` what only the history here knows: the secrets Git has held.
fn mark_exposed(r: &mut Value, secrets: &[(String, String)]) {
    if secrets.is_empty() {
        return;
    }
    let mut kept = r["kept_by_filter"].as_array().cloned().unwrap_or_default();
    let mut left = r["excluded"].as_array().cloned().unwrap_or_default();
    for (path, commit) in secrets {
        if let Some(entry) = kept.iter_mut().find(|f| f["path"] == path.as_str()) {
            entry["commit"] = json!(commit);
            entry["exposed_in_git"] = json!(true);
            continue;
        }
        let entry = match left.iter_mut().position(|f| f["path"] == path.as_str()) {
            Some(at) => &mut left[at],
            None => {
                left.push(
                    json!({"path": path, "why": msg!(es: "lo bloquean las reglas de seguridad (secretos)", en: "blocked by the security rules (secrets)").get()}),
                );
                let at = left.len() - 1;
                &mut left[at]
            }
        };
        entry["commit"] = json!(commit);
        entry["exposed_in_git"] = json!(true);
    }
    r["excluded_count"] = json!(left.len());
    r["excluded"] = Value::Array(left);
    if !kept.is_empty() {
        r["kept_by_filter"] = Value::Array(kept);
    }
}

/// The files left out and the ones jig keeps as they were, one a line, and the keys to change.
fn left_out(r: &Value, said: &str) -> String {
    let short = |f: &Value| {
        let commit = f["commit"].as_str().unwrap_or("");
        term::line(&commit[..12.min(commit.len())])
    };
    let list = |key: &str| -> Vec<&Value> { r[key].as_array().into_iter().flatten().collect() };
    let (kept, left) = (list("kept_by_filter"), list("excluded"));
    let mut text = String::new();
    if !kept.is_empty() {
        text.push_str(&tr!(es: "  {} archivo(s) que jig ya tiene {said} sin actualizar (jig conserva su versión):\n", en: "  {} file(s) jig already has {said} not updated (jig keeps its version):\n",
            kept.len()
        ));
    }
    for f in &kept {
        text.push_str(&format!(
            "    {}: {}\n",
            term::line(f["path"].as_str().unwrap_or("")),
            term::line(f["why"].as_str().unwrap_or("")),
        ));
    }
    if !left.is_empty() {
        text.push_str(&tr!(es: "  {} archivo(s) {said} fuera (solo entra código fuente):\n", en: "  {} file(s) {said} out (only source code goes in):\n",
            left.len()
        ));
    }
    for f in &left {
        let size = f["size"]
            .as_u64()
            .map(|n| tr!(es: "{n} bytes, ", en: "{n} bytes, "));
        text.push_str(
            &tr!(es: "    {} ({}confirmación {}): {}\n", en: "    {} ({}commit {}): {}\n",
                term::line(f["path"].as_str().unwrap_or("")),
                size.unwrap_or_default(),
                short(f),
                term::line(f["why"].as_str().unwrap_or("")),
            ),
        );
    }
    let exposed: Vec<&&Value> = (kept.iter().chain(&left))
        .filter(|f| f["exposed_in_git"] == true)
        .collect();
    for f in &exposed {
        text.push_str(&tr!(es: "AVISO: esa clave ya estuvo en git, cámbiala: {} (primera confirmación {}).\n", en: "WARNING: that key was in git before, change it: {} (first commit {}).\n",
            term::line(f["path"].as_str().unwrap_or("")),
            short(f),
        ));
    }
    if !exposed.is_empty() {
        text.push_str("  ");
        text.push_str(msg!(es: "Los .env (clase env) y los archivos de clave (clase keys) se quedan fuera por [scan] env o keys = \"block\" o porque el servidor no los admite. Para que vayan: en el jig.toml del destino (en un proyecto nuevo, en el de lo que subes), [scan] env = \"block\", keys = \"block\" y un [[scan.allow]] por ruta (class, path, reason); lo que [scan] no diga queda apagado.\n", en: ".env files (class env) and key files (class keys) are left out because of [scan] env or keys = \"block\", or because the server does not take them. To send them: in the jig.toml of the destination (in a new project, the one in what you upload), [scan] env = \"block\", keys = \"block\" and one [[scan.allow]] per path (class, path, reason); what [scan] does not say stays off.\n").get().trim_end());
        text.push('\n');
    }
    text
}

/// What `jig git upload --dry-run` says.
fn compared(r: &Value) -> String {
    let project = term::line(r["project"].as_str().unwrap_or(""));
    let commits = r["commits"].as_u64().unwrap_or(0);
    let word = msg!(es: "Ensayo", en: "Dry run").get();
    if r["project_exists"] == false {
        return style::head(
            style::good(word),
            &tr!(es: "{project} no existe: subirlo lo crearía con {commits} confirmaciones. No se ha subido nada", en: "{project} does not exist: uploading would create it with {commits} commits. Nothing was uploaded"),
        ) + &left_out(r, msg!(es: "quedarían", en: "would be left").get());
    }
    let stopped = r["refused"].as_array();
    let mut text = if stopped.is_some() {
        style::head(
            style::bad(word),
            msg!(es: "la subida se rechazaría. No se ha subido nada", en: "the upload would be rejected. Nothing was uploaded").get(),
        )
    } else if r["would_upload"] == true {
        style::head(
            style::good(word),
            msg!(es: "la subida entraría. No se ha subido nada", en: "the upload would go in. Nothing was uploaded").get(),
        )
    } else {
        style::head(
            style::bad(word),
            msg!(es: "la subida se rechazaría: trae antes los cambios de jig a Git. No se ha subido nada", en: "the upload would be rejected: bring the jig changes into Git first. Nothing was uploaded").get(),
        )
    };
    match r["base"]["commit"].as_str() {
        Some(base) => text.push_str(&style::plain(&tr!(
            es: "base común: {} (@{}). El tronco de {project} llega a @{}", en: "common base: {} (@{}). The trunk of {project} reaches @{}",
            &base[..12.min(base.len())],
            r["base"]["tx"],
            r["tx"]
        ))),
        None => text.push_str(&style::plain(&tr!(
            es: "sin confirmación común con {project}, que llega a @{}", en: "no commit in common with {project}, which reaches @{}",
            r["tx"]
        ))),
    }
    text.push_str(&style::plain(&tr!(es: "confirmaciones que faltan en jig: {commits}", en: "commits jig is missing: {commits}")));
    let only = r["jig_only"]["count"].as_u64().unwrap_or(0);
    text.push_str(&style::plain(&tr!(es: "cambios de jig que Git no tiene: {only}", en: "jig changes Git does not have: {only}")));
    for c in r["jig_only"]["changes"].as_array().into_iter().flatten() {
        let motive = c["motive"].as_str().unwrap_or("");
        text.push_str(&style::plain(&format!(
            "  @{} {}",
            c["tx"],
            term::line(motive.lines().next().unwrap_or(""))
        )));
    }
    text.push_str(&left_out(
        r,
        msg!(es: "quedarían", en: "would be left").get(),
    ));
    for f in stopped.into_iter().flatten() {
        text.push_str(&style::plain(
            &tr!(es: "no entra: {}: {}", en: "does not go in: {}: {}",
                term::line(f["path"].as_str().unwrap_or("")),
                term::line(f["why"].as_str().unwrap_or("")),
            ),
        ));
    }
    text
}

/// What `jig git upload` says of the server's answer.
fn uploaded(r: &Value) -> String {
    let project = term::line(r["project"].as_str().unwrap_or(""));
    if r["up_to_date"] == true {
        return style::head(
            style::good(msg!(es: "Al día", en: "Up to date").get()),
            &tr!(es: "{project} ya tiene esa historia (@{})", en: "{project} already has that history (@{})", r["tx"]),
        );
    }
    let mut text = style::head(
        style::good(msg!(es: "Historia subida", en: "History uploaded").get()),
        &tr!(es: "a {project}: {} confirmaciones; el tronco llega a @{}", en: "to {project}: {} commits; the trunk reaches @{}",
            r["commits"], r["tx"]
        ),
    );
    text.push_str(&left_out(r, msg!(es: "quedaron", en: "were left").get()));
    text
}

/// Whether the server takes a history converted here, with its secrets left out.
fn offers_history(ping: &Value) -> bool {
    (ping["result"]["capabilities"].as_array())
        .is_some_and(|c| c.iter().any(|c| c == "history_upload"))
}

/// The cap of the server a history file of `size` bytes is over; `None` also when it does not say.
fn over_cap(ping: &Value, size: u64) -> Option<u64> {
    let max = ping["limits"]["land_max_bytes"].as_u64()?;
    (size > max).then_some(max)
}

/// Whether the preview `answer` says the server takes `path`; `seen` whether it got all of it.
fn taken_there(answer: &Value, path: &str, seen: bool) -> bool {
    let left =
        |key: &str| (answer[key].as_array().into_iter().flatten()).any(|f| f["path"] == path);
    answer["excluded"].is_array()
        && !left("excluded")
        && !left("kept_by_filter")
        && (seen || answer["looks_inside"] != true)
}

/// Whether the tree of `sha` by itself has no two names that are one.
fn one_tree_clean(tree: &[(String, String, String)], sha: &str) -> bool {
    let files: Vec<(String, String, bool, String)> = (tree.iter())
        .filter(|(mode, ..)| mode != "160000")
        .map(|(_, oid, path)| (path.clone(), oid.clone(), false, sha.to_string()))
        .collect();
    let found = crate::git_history::clash(&files, |_| Ok::<bool, ()>(true));
    matches!(found, Ok(None))
}

/// Said at the end of an upload that entered.
fn warn_twins(code: u8, files: &[(String, String, bool, String)], taken: &BTreeSet<String>) {
    if code != 0 {
        return;
    }
    let twins = crate::git_history::twins(files);
    for (path, secret) in twins.into_iter().filter(|(_, s)| !taken.contains(*s)) {
        err(
            &tr!(es: "AVISO: {} se ha subido y es idéntico a {}, que se quedó fuera: revisa si lleva esa clave.\n", en: "WARNING: {} was uploaded and is identical to {}, which was left out: check whether it holds that key.\n",
                term::line(path),
                term::line(secret)
            ),
        );
    }
}

/// The `.env` and key files that go in with an upload, by name and never by content: nothing stops
/// them in a project that does not say so, and nobody must learn of it later. Empty without any.
fn entering_text<'a>(paths: impl IntoIterator<Item = &'a str>, dry_run: bool) -> String {
    let names: BTreeSet<String> = paths.into_iter().map(term::line).collect();
    if names.is_empty() {
        return String::new();
    }
    let more = match names.len().saturating_sub(20) {
        0 => String::new(),
        n => tr!(es: " y {n} más", en: " and {n} more"),
    };
    let shown: Vec<&str> = names.iter().take(20).map(String::as_str).collect();
    let verb = if dry_run {
        msg!(es: "ENTRARÍAN", en: "WOULD ENTER").get()
    } else {
        msg!(es: "ENTRARON", en: "ENTERED").get()
    };
    tr!(es: "Aviso: {verb} en el proyecto, con su contenido: {}{more}. Este proyecto no frena esos nombres. Para que no entren: sácalos de la historia de Git, o pon en su jig.toml [scan] env = \"block\", keys = \"block\". Lo que ya entró queda en la historia: cambia esas claves.\n", en: "Warning: these {verb} the project, with their content: {}{more}. This project does not stop those names. To keep them out: remove them from the Git history, or put [scan] env = \"block\", keys = \"block\" in its jig.toml. What already got in stays in the history: change those keys.\n",
        shown.join(", ")
    )
}

/// The secrets of `all` that stay here.
fn unsent(all: &[(String, String)], taken: &BTreeSet<String>) -> Vec<(String, String)> {
    (all.iter())
        .filter(|(path, _)| !taken.contains(path))
        .cloned()
        .collect()
}

/// The most contents one upload of history holds on a server that does not say: every one before
/// it could be set (`[intake] history_objects_max`).
const ROOM_OBJECTS: u64 = 200_000;

/// The same, of a server whose `ping` answered `ping`.
fn objects_cap(ping: &Value) -> u64 {
    let said = ping["limits"]["history_objects_max"].as_u64();
    said.unwrap_or(ROOM_OBJECTS)
}

/// The bytes `whole` that wait as they are, when they are over what the server holds for one upload;
/// `None` also when it does not say.
fn over_room(ping: &Value, whole: u64) -> Option<u64> {
    let max = ping["limits"]["import_max_bytes"].as_u64()?;
    (whole > max).then_some(max)
}

/// The exit of a `QuotaExceeded`.
const EXIT_NO_SPACE: u8 = 13;

/// The server's definitive answer for an operation it does not have; any other error is one.
/// Why an upload stopped: already said to the person, or a failure still to be judged.
pub(crate) enum Stop {
    Said(u8),
    Failed(Fail),
}

/// Whether the server no longer has part of what was uploaded: it takes away what was under way when
/// it revokes a token, so sending what is missing again is all it takes.
pub(crate) fn upload_dropped(fail: &Fail) -> bool {
    matches!(fail, Fail::Server { error, .. }
        if matches!(error["details"]["reason"].as_str(), Some("unknown_blob" | "offset")))
}

fn unknown_op(error: &Value) -> bool {
    // A server that answers without the reason speaks only Spanish.
    let spanish = msg!(es: "operación desconocida", en: "unknown operation").es;
    error["details"]["reason"] == "unknown_op"
        || error["message"]
            .as_str()
            .is_some_and(|m| m.starts_with(spanish))
}

/// The secrets of a history, one a line.
fn secret_list(secrets: &[(String, String)]) -> String {
    (secrets.iter())
        .map(|(path, commit)| {
            tr!(es: "  {} (confirmación {}): lo bloquean las reglas de seguridad (secretos)", en: "  {} (commit {}): blocked by the security rules (secrets)",
                term::line(path),
                term::line(&commit[..12.min(commit.len())]),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Why what holds `secrets` goes nowhere without `--include-secrets`.
fn unfiltered(secrets: &[(String, String)]) -> String {
    tr!(es: "el servidor no admite la subida filtrada; esto subiría secretos. No se ha enviado nada.\n{}\nPara enviarlos igualmente: --include-secrets", en: "the server does not support filtered uploads; this would upload secrets. Nothing was sent.\n{}\nTo send them anyway: --include-secrets",
        secret_list(secrets)
    )
}

/// What an upload says when jig has changes the Git history does not.
const PULL_FIRST: Text = msg!(
    es: "trae antes los cambios de jig a Git",
    en: "bring the jig changes into Git first",
);

/// The repository `repo` names: a folder of this machine, or a URL cloned here.
fn opened(repo: &str) -> Result<(PathBuf, Option<Cloned>), String> {
    match jig_fs::canonicalize(repo) {
        Ok(dir) => Ok((dir, None)),
        Err(_) => {
            let clone = remote_url(repo).and_then(|url| clone_of(&url))?;
            Ok((clone.0.clone(), Some(clone)))
        }
    }
}

/// What `jig git import` says of the server's answer.
fn imported(r: &Value) -> String {
    crate::style::before_next(
        crate::render_verify::git_import(r),
        &left_out(r, msg!(es: "quedaron", en: "were left").get()),
    )
}

/// What an upload would leave out: `excluded` and `kept_by_filter`.
/// What the server would leave out, what jig would keep, and the secrets it takes.
type Previewed = (Vec<Value>, Vec<Value>, BTreeSet<String>);

/// A bare clone this command made of a remote repository, removed when it ends.
struct Cloned(PathBuf);

impl Drop for Cloned {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clone_of(url: &str) -> Result<Cloned, String> {
    use jig_fs::os::DirBuilderExt as _;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("jig-import-{}-{nanos}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let clone = Cloned(dir);
    git(&clone.0, &["clone", "-q", "--bare", "--", url, "."])?;
    Ok(clone)
}

/// The branch to import and its commit: the one asked for, else `main`, `master` or `HEAD`.
fn import_tip(dir: &Path, branch: Option<&str>) -> Result<(String, String), String> {
    let candidates = branch.map_or_else(|| vec!["main", "master", "HEAD"], |b| vec![b]);
    for name in candidates {
        let commit = format!("{name}^{{commit}}");
        if let Ok(sha) = git(
            dir,
            &["rev-parse", "-q", "--verify", "--end-of-options", &commit],
        ) {
            return Ok((name.to_string(), sha));
        }
    }
    Err(match branch {
        Some(b) => tr!(es: "la rama {b} no existe en el repositorio", en: "branch {b} does not exist in the repository"),
        None => msg!(es: "el repositorio no tiene main, master ni HEAD con confirmaciones", en: "the repository has no main, master or HEAD with commits").get().into(),
    })
}

/// What `jig git pull` says of the server's answer.
fn pulled(r: &Value) -> String {
    let base = r["base"]["commit"].as_str().unwrap_or("");
    let base = &base[..12.min(base.len())];
    let mut text = String::new();
    let entries = if r["dry_run"] == true {
        &r["would_enter"]
    } else {
        &r["entered"]
    };
    let count = r["commits"].as_u64().unwrap_or(0);
    if count == 0 {
        let ahead = r["ahead"].as_u64().unwrap_or(0);
        text.push_str(&style::head(
            style::good(msg!(es: "Nada nuevo", en: "Nothing new").get()),
            &tr!(es: "en el remoto (base {base})", en: "in the remote (base {base})"),
        ));
        if ahead > 0 {
            text.push_str(&style::plain(&tr!(es: "jig tiene {ahead} cambios que el remoto no tiene", en: "jig has {ahead} changes the remote does not have"
            )));
        }
        return text;
    }
    if r["dry_run"] == true {
        text.push_str(&style::head(
            style::good(msg!(es: "Ensayo", en: "Dry run").get()),
            &tr!(es: "entrarían {count} confirmaciones sobre {base}", en: "{count} commits would go in on top of {base}"),
        ));
    } else {
        text.push_str(&style::head(
            style::good(msg!(es: "Traído", en: "Pulled").get()),
            &tr!(es: "{count} confirmaciones procesadas; el tronco llega a @{}", en: "{count} commits processed; the trunk reaches @{}",
                r["tx"]
            ),
        ));
    }
    for c in entries.as_array().into_iter().flatten() {
        let sha = c["commit"].as_str().unwrap_or("");
        let sha = &sha[..12.min(sha.len())];
        let what = match (&c["subject"], c["tx"].as_u64()) {
            (Value::String(s), _) => {
                format!("{} ({})", s, c["author"].as_str().unwrap_or("?"))
            }
            (_, Some(tx)) => format!("@{tx}"),
            _ => msg!(es: "ya estaba en jig", en: "already in jig")
                .get()
                .into(),
        };
        text.push_str(&format!("  {sha} {}\n", term::line(&what)));
    }
    let merges = r["merges"].as_u64().unwrap_or(0);
    if merges > 0 {
        text.push_str(&style::detail(&tr!(es: "{merges} fusiones aplanadas: cada una es un solo cambio con el árbol que produjo", en: "{merges} merges flattened: each one is a single change with the tree it produced"
        )));
    }
    text
}

impl App {
    pub(crate) fn git_refuse(&self, message: &str) -> u8 {
        let message = redact(message);
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": false, "error": {"code": "Invalid", "message": message}})
            ));
        } else {
            let word = msg!(es: "No hecho", en: "Not done").get();
            err(&style::head(style::bad(word), message.trim_end()));
        }
        EXIT_OTHER
    }

    fn git_say(&self, result: Value, text: &str) -> u8 {
        if self.cli.json {
            out(&format!("{}\n", json!({"ok": true, "result": result})));
        } else {
            out(&format!("{}\n", text.trim_end()));
        }
        0
    }

    /// The project of a command that needs this machine's own server.
    fn git_project(&self) -> Result<String, u8> {
        if self.client.remote.is_some() {
            return Err(self.git_refuse(
                msg!(es: "esta orden se ejecuta en la máquina del servidor, no contra uno remoto", en: "this command runs on the server’s machine, not against a remote one").get(),
            ));
        }
        self.project()
    }

    /// `jig git upload`: works against a local or a remote server, with this machine's `git`.
    pub(crate) fn run_git_upload(
        &self,
        repo: &str,
        branch: Option<&str>,
        allow_mass_delete: bool,
        include_secrets: bool,
    ) -> u8 {
        let folder = self.folder.as_ref().map(|f| f.project.clone());
        let Some(project) = self.cli.project.clone().or(folder) else {
            err(msg!(es: "uso: jig git upload [--branch <rama>] <repositorio local> --project <nombre>\n", en: "usage: jig git upload [--branch <branch>] <local repository> --project <name>\n").get());
            return EXIT_USAGE;
        };
        if let Err(e) = Process::new("git").arg("--version").output()
            && e.kind() == std::io::ErrorKind::NotFound
        {
            return self.git_refuse(msg!(es: "necesitas git instalado para subir un repositorio git: instálalo (en macOS, xcode-select --install; en Linux, el paquete git) y repite la orden", en: "you need git installed to upload a git repository: install it (on macOS, xcode-select --install; on Linux, the git package) and run the command again").get());
        }
        let local = jig_fs::canonicalize(repo)
            .map_err(|e| format!("{repo}: {e}"))
            .and_then(|dir| upload_tip(&dir, branch).map(|tip| (dir, tip)));
        let (dir, (name, sha)) = match local {
            Ok(l) => l,
            Err(e) => return self.git_refuse(&e),
        };
        let code = self.upload_from(
            &project,
            &dir,
            &name,
            &sha,
            allow_mass_delete,
            include_secrets,
        );
        // Said after the answer, and apart from it: what is on the standard output stays as it is.
        if code == 0 {
            match not_carried(&dir, &sha) {
                Ok(said) => err(&said),
                Err(e) => err(&format!("{}\n", term::line(&e))),
            }
        }
        code
    }

    /// `jig git upload` of the commit `sha` (the reference `name`) of the repository `dir`.
    fn upload_from(
        &self,
        project: &str,
        dir: &Path,
        name: &str,
        sha: &str,
        allow_mass_delete: bool,
        include_secrets: bool,
    ) -> u8 {
        if self.cli.dry_run {
            return self.compare_upload(project, dir, sha, include_secrets);
        }
        if let Some(code) = self.history_upload(project, dir, sha, allow_mass_delete) {
            return code;
        }
        // A bundle carries the history as it is: nothing leaves a secret out of it.
        let secrets = match crate::git_history::secrets(dir, sha) {
            Ok(secrets) => secrets,
            Err(e) => return self.git_refuse(&e),
        };
        // A bundle that goes, goes with every one of them.
        let entering: Vec<String> = secrets.iter().map(|(path, _)| path.clone()).collect();
        // Those the destination's `[scan]` takes go as they are.
        let secrets = self.not_taken(project, secrets);
        if !secrets.is_empty() {
            if !include_secrets {
                return self.git_refuse(&unfiltered(&secrets));
            }
            err(
                &tr!(es: "AVISO: se envían secretos:\n{}\n", en: "WARNING: secrets are being sent:\n{}\n",
                    secret_list(&secrets)
                ),
            );
        }
        let (new, head) =
            match self.mirror_in_turn("git_mirror", json!({"project": project, "sync": true})) {
                Ok(r) => (
                    false,
                    r["result"]["head_commit"].as_str().map(str::to_string),
                ),
                Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => (true, None),
                Err(fail) => return self.report(fail),
            };
        if head.as_deref() == Some(sha) {
            let same = json!({"project": project, "commits": 0, "up_to_date": true, "head": sha});
            return self.git_say(same, &already_at(project));
        }
        let bytes = match bundle_of(dir, name, head.as_deref()) {
            Ok(b) => b,
            Err(e) => return self.git_refuse(
                &tr!(es: "no se pudo hacer el bundle: {e}", en: "could not make the bundle: {e}"),
            ),
        };
        let hash = jig_types::Hash::of(&bytes).to_hex();
        let mut offset = 0;
        loop {
            let to = bytes.len().min(offset + UPLOAD_PART);
            let part = json!({"project": project, "hash": hash, "offset": offset, "new": new,
                "size": bytes.len(),
                "data": STANDARD.encode(&bytes[offset..to]), "last": to == bytes.len()});
            match self.request("git_bundle_put", part) {
                Ok(r) if r["result"]["stored"] == true => break,
                Ok(_) if to < bytes.len() => offset = to,
                Ok(_) => return self.git_refuse(msg!(es: "el servidor no guardó el bundle entero", en: "the server did not keep the whole bundle").get()),
                Err(fail) => return self.report(fail),
            }
        }
        let apply = json!({"project": project, "hash": hash, "new": new,
            "allow_mass_delete": allow_mass_delete, "takes_secrets": true});
        let response = retry_while_busy(
            || self.request("git_bundle_apply", apply.clone()),
            |response| {
                matches!(response, Err(Fail::Server { error, .. })
                    if error["details"]["reason"] == "apply_busy")
            },
            |pause| {
                err(
                    &tr!(es: "esperando turno: el servidor está aplicando otra subida; reintento en {} s\n", en: "waiting for a turn: the server is applying another upload; retrying in {} s\n",
                        pause.as_secs()
                    ),
                );
                std::thread::sleep(pause);
            },
        );
        let warnings = (response.as_ref().ok())
            .and_then(|r| r["result"]["warnings"].as_array().cloned())
            .unwrap_or_default();
        let response = response.map(|mut r| {
            if !entering.is_empty() {
                r["result"]["secrets_entered"] = json!(entering);
            }
            r
        });
        let sent = response.is_ok();
        let code = self.finish(response, uploaded);
        err(&warnings_said(&warnings));
        if sent {
            err(&entering_text(entering.iter().map(String::as_str), false));
        }
        code
    }

    /// `jig git upload` with the Git run here (`history_upload`). `None` leaves it to the bundle:
    /// an older server, or a history the trunk cannot be followed from by first parents.
    fn history_upload(
        &self,
        project: &str,
        dir: &Path,
        sha: &str,
        allow_mass_delete: bool,
    ) -> Option<u8> {
        let ping = match self.request("ping", json!({})) {
            Ok(ping) => ping,
            Err(fail) => return Some(self.report(fail)),
        };
        if !offers_history(&ping) {
            return None;
        }
        let ancestors = match git(
            dir,
            &["--no-replace-objects", "rev-list", "--topo-order", sha],
        ) {
            Ok(list) => list,
            Err(e) => return Some(self.git_refuse(&e)),
        };
        let ancestors: Vec<&str> = ancestors.lines().collect();
        let mut found = Value::Null;
        let mut new = false;
        for asked in ancestors.chunks(ASKED) {
            let args = json!({"project": project, "commits": asked});
            match self.request("history_base", args) {
                Ok(r) => found = r["result"].clone(),
                Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => {
                    new = true;
                    found = json!({"pristine": true});
                }
                Err(Fail::Server { error, .. }) if unknown_op(&error) => return None,
                Err(fail) => return Some(self.report(fail)),
            }
            if !found["base"].is_null() || found["pristine"] == true {
                break;
            }
        }
        let base = found["base"]["commit"].as_str();
        if base == Some(sha) {
            let same = json!({"project": project, "commits": 0, "up_to_date": true,
                              "head": sha, "tx": found["tx"]});
            return Some(self.git_say(same, &already_at(project)));
        }
        if found["pristine"] != true {
            // A base only the server's mirror knows (commits jig wrote) goes as a bundle.
            base?;
            // What jig has over the base is not in these commits: nothing is sent.
            if found["base"]["tx"] != found["tx"] {
                let error = json!({"code": "Conflict",
                "details": {"reason": "non_fast_forward"},
                "message": tr!(
                    es: "la subida se rechaza: jig llega a @{} y Git parte de @{}; {}. No se ha enviado nada.",
                    en: "the upload is rejected: jig reaches @{} and Git starts from @{}; {}. Nothing was sent.",
                    found["tx"], found["base"]["tx"], PULL_FIRST.get()
                )});
                let response = json!({"ok": false, "error": error});
                return Some(self.report(Fail::Server { error, response }));
            }
        }
        if found["pristine"] == true
            && let Err(code) = self.fits(dir, sha, false, &ping["result"])
        {
            return Some(code);
        }
        let mut history = match crate::git_history::convert(dir, base, sha, false) {
            Ok(history) => history?,
            Err(e) => return Some(self.git_refuse(&e)),
        };
        if found["pristine"] == true
            && let Err(code) =
                self.check_history(project, new, dir, sha, &history, &ping["result"], false)
        {
            return Some(code);
        }
        let secrets = match crate::git_history::secrets(dir, sha) {
            Ok(secrets) => secrets,
            Err(e) => return Some(self.git_refuse(&e)),
        };
        let taken = match self.taken_secrets(project, new, dir, &mut history, &secrets) {
            Ok(taken) => taken,
            Err(code) => return Some(code),
        };
        let file = history.file.as_bytes();
        let hash = jig_types::Hash::of(file).to_hex();
        let lots = crate::upload_pack::lots_of(&ping["result"]);
        let apply = json!({"project": project, "hash": hash, "new": new, "takes_secrets": true,
            "allow_mass_delete": allow_mass_delete, "agent": self.agent_id(),
            "model": self.declared_model(), "human": self.declared_human(),
            "responsible": self.declared_responsible(),
            "responsible_kind": self.declared_responsible_kind()});
        let response =
            match self.upload_and_apply(project, new, dir, &history, (&hash, file), lots, &apply) {
                Err(Stop::Said(code)) => return Some(code),
                Err(Stop::Failed(fail)) => Err(fail),
                Ok(r) => Ok(r),
            };
        let mut warnings = Vec::new();
        let response = response.map(|mut r| {
            mark_exposed(&mut r["result"], &unsent(&secrets, &taken));
            warnings = self.went_with(project, &taken, &mut r["result"]);
            if !taken.is_empty() {
                r["result"]["secrets_entered"] = json!(taken);
            }
            r
        });
        let sent = response.is_ok();
        let code = self.finish(response, uploaded);
        err(&warnings_said(&warnings));
        if sent {
            err(&entering_text(taken.iter().map(String::as_str), false));
        }
        warn_twins(code, &history.files, &taken);
        Some(code)
    }

    /// `op`, asked again while the server says to come back (`git_mirror` loads one at a time).
    pub(crate) fn mirror_in_turn(&self, op: &str, args: Value) -> Result<Value, Fail> {
        crate::git_remote_export::patient(
            || self.request(op, args.clone()),
            |why, pause| {
                let word = msg!(es: "Esperando", en: "Waiting").get();
                err(&style::head(style::good(word), &crate::term::line(why)));
                std::thread::sleep(pause);
            },
        )
    }

    /// `history_apply`, asked again while the server is applying another upload, or still this one.
    fn apply_in_turn(&self, apply: &Value) -> Result<Value, Fail> {
        retry_while_busy(
            || self.request("history_apply", apply.clone()),
            |response| {
                matches!(response, Err(Fail::Server { error, .. })
                    if error["details"]["reason"] == "apply_busy")
            },
            |pause| {
                err(
                    &tr!(es: "esperando turno: el servidor está aplicando otra subida; reintento en {} s\n", en: "waiting for a turn: the server is applying another upload; retrying in {} s\n",
                        pause.as_secs()
                    ),
                );
                std::thread::sleep(pause);
            },
        )
    }

    /// `jig git import` with the Git run here: a new project from a repository of this machine or
    /// from a URL it clones. `None` leaves it to the server: an older one.
    pub(crate) fn git_import_here(
        &self,
        project: &str,
        repo: &str,
        branch: Option<&str>,
        history: bool,
        include_secrets: bool,
    ) -> Option<u8> {
        let ping = match self.request("ping", json!({})) {
            Ok(ping) => ping,
            Err(fail) => return Some(self.report(fail)),
        };
        if offers_history(&ping) {
            return Some(self.import_from(project, repo, branch, history, &ping["result"]));
        }
        // The server reads the repository itself and leaves no secret out: it is read here first.
        let found = opened(repo).and_then(|(dir, _cloned)| {
            let (_, sha) = import_tip(&dir, branch)?;
            crate::git_history::secrets(&dir, &sha)
        });
        match found {
            Ok(secrets) if secrets.is_empty() => None,
            Ok(secrets) if include_secrets => {
                err(&tr!(es: "AVISO: se envían secretos:\n{}\n", en: "WARNING: secrets are being sent:\n{}\n",
                    secret_list(&secrets)
                ));
                None
            }
            Ok(secrets) => Some(self.git_refuse(&unfiltered(&secrets))),
            Err(_) if include_secrets => None,
            Err(e) => Some(self.git_refuse(&tr!(es: "el servidor no admite la subida filtrada y el repositorio no se puede revisar aquí ({e}). No se ha enviado nada.", en: "the server does not support filtered uploads and the repository cannot be checked here ({e}). Nothing was sent."
            ))),
        }
    }

    fn import_from(
        &self,
        project: &str,
        repo: &str,
        branch: Option<&str>,
        history: bool,
        ping: &Value,
    ) -> u8 {
        let (dir, _cloned) = match opened(repo) {
            Ok(found) => found,
            Err(e) => return self.git_refuse(&e),
        };
        let (name, sha) = match import_tip(&dir, branch) {
            Ok(tip) => tip,
            Err(e) => return self.git_refuse(&e),
        };
        let shallow = git(&dir, &["rev-parse", "--is-shallow-repository"]);
        if history && shallow.is_ok_and(|s| s == "true") {
            return self.git_refuse(
                msg!(es: "es un clon superficial: trae su historia entera (git fetch --unshallow)", en: "this is a shallow clone: fetch its whole history (git fetch --unshallow)").get(),
            );
        }
        if let Err(code) = self.fits(&dir, &sha, !history, ping) {
            return code;
        }
        let mut converted = match crate::git_history::convert(&dir, None, &sha, !history) {
            Ok(Some(converted)) => converted,
            Ok(None) => return self.git_refuse(msg!(es: "no se pudo leer la historia del repositorio", en: "could not read the history of the repository").get()),
            Err(e) => return self.git_refuse(&e),
        };
        if let Err(code) = self.check_history(project, true, &dir, &sha, &converted, ping, !history)
        {
            return code;
        }
        let secrets = match crate::git_history::secrets(&dir, &sha) {
            Ok(secrets) => secrets,
            Err(e) => return self.git_refuse(&e),
        };
        let lots = crate::upload_pack::lots_of(ping);
        let taken = match self.taken_secrets(project, true, &dir, &mut converted, &secrets) {
            Ok(taken) => taken,
            Err(code) => return code,
        };
        let file = converted.file.as_bytes();
        let hash = jig_types::Hash::of(file).to_hex();
        let apply = json!({"project": project, "hash": hash, "new": true, "takes_secrets": true,
            "branch": name, "alone": !history, "agent": self.agent_id(),
            "model": self.declared_model(), "human": self.declared_human(),
            "responsible": self.declared_responsible(),
            "responsible_kind": self.declared_responsible_kind()});
        let mut warnings = Vec::new();
        let sent =
            self.upload_and_apply(project, true, &dir, &converted, (&hash, file), lots, &apply);
        let response = match sent {
            Err(Stop::Said(code)) => return code,
            Err(Stop::Failed(fail)) => Err(fail),
            Ok(mut r) => {
                mark_exposed(&mut r["result"], &unsent(&secrets, &taken));
                warnings = self.went_with(project, &taken, &mut r["result"]);
                Ok(r)
            }
        };
        let code = self.finish(response, imported);
        err(&warnings_said(&warnings));
        warn_twins(code, &converted.files, &taken);
        code
    }

    /// Refuses, before it is converted, a new history with more objects than one upload holds:
    /// otherwise it is found out after all of them have been sent.
    fn fits(&self, dir: &Path, sha: &str, alone: bool, ping: &Value) -> Result<(), u8> {
        let cap = objects_cap(ping);
        // The history file is one more.
        let max = cap.saturating_sub(1);
        let count = match crate::git_history::more_objects_than(dir, sha, alone, max) {
            Ok(None) => return Ok(()),
            Ok(Some(count)) => count,
            Err(e) => return Err(self.git_refuse(&e)),
        };
        let what = tr!(es: "la historia trae {count} objetos de Git y una subida admite {cap}. No se ha enviado nada.", en: "the history has {count} Git objects and one upload holds {cap}. Nothing was sent.");
        let todo = if alone {
            msg!(es: "ni el último estado cabe en una subida: quita del repositorio lo que no haga falta", en: "not even the latest state fits in one upload: take out of the repository what is not needed").get()
        } else {
            msg!(es: "trae el último estado sin historia (jig git import sin --history) y deja la historia en Git", en: "bring the latest state without history (jig git import without --history) and leave the history in Git").get()
        };
        let details = json!({"reason": "too_large", "objects": count, "max_files": cap});
        // As the server's own refusal of it ends (`InvalidArgument`).
        Err(self.not_uploaded("InvalidArgument", &what, todo, details, EXIT_USAGE))
    }

    /// Refuses a new history, converted, for what the server would only refuse once it has it all:
    /// a history file over its cap, more than it holds for one upload or two names that are one.
    #[allow(clippy::too_many_arguments)]
    fn check_history(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        sha: &str,
        history: &crate::git_history::History,
        ping: &Value,
        alone: bool,
    ) -> Result<(), u8> {
        let without = msg!(es: "trae el último estado sin historia (jig git import sin --history) y deja la historia en Git", en: "bring the latest state without history (jig git import without --history) and leave the history in Git").get();
        let size = history.file.len() as u64;
        if let Some(max) = over_cap(ping, size) {
            let what = tr!(es: "el archivo de historia pesa {size} bytes y este servidor admite {max} en un contenido ([intake] land_max_mb de jigd.toml). No se ha subido nada.", en: "the history file is {size} bytes and this server takes {max} in one content ([intake] land_max_mb in jigd.toml). Nothing was uploaded.");
            let todo = if alone {
                msg!(es: "ni el último estado cabe en una subida: quita del repositorio lo que no haga falta", en: "not even the latest state fits in one upload: take out of the repository what is not needed").get()
            } else {
                without
            };
            let details = json!({"reason": "land_too_large", "bytes": size, "max": max});
            // As the server's own refusal of it ends.
            return Err(self.not_uploaded("InvalidArgument", &what, todo, details, EXIT_USAGE));
        }
        // What surely takes that much room there; the files go compressed, so how much they take is
        // not known here. A project that exists may already hold some of it: only of a new one.
        let whole = history.whole + size;
        if let Some(max) = over_room(ping, whole).filter(|_| new) {
            let what = tr!(es: "solo los árboles, las confirmaciones y el archivo de historia ocupan {whole} bytes y este servidor admite {max} en una subida ([intake] import_max_mb de jigd.toml). No se ha subido nada.", en: "the trees, the commits and the history file alone take {whole} bytes and this server holds {max} for one upload ([intake] import_max_mb in jigd.toml). Nothing was uploaded.");
            let todo = if alone {
                msg!(es: "ni el último estado cabe en una subida: quita del repositorio lo que no haga falta", en: "not even the latest state fits in one upload: take out of the repository what is not needed").get()
            } else {
                without
            };
            let details = json!({"reason": "upload_too_large", "bytes": whole, "max": max});
            return Err(self.not_uploaded("QuotaExceeded", &what, todo, details, EXIT_NO_SPACE));
        }
        let found = crate::git_history::clash(&history.files, |file| {
            self.kept_there(project, new, dir, sha, file)
        })?;
        let Some(found) = found else {
            return Ok(());
        };
        let commit: String = found.commit.chars().take(12).collect();
        let [a, b] = &found.paths;
        let what = if found.unicode {
            tr!(es: "en el commit {commit} de Git, {a:?} y {b:?} son la misma ruta para jig (solo cambia la normalización Unicode) y el servidor lo rechaza. No se ha subido nada.", en: "in Git commit {commit}, {a:?} and {b:?} are the same path for jig (only the Unicode normalization differs) and the server refuses it. Nothing was uploaded.")
        } else {
            tr!(es: "en el commit {commit} de Git, {a:?} y {b:?} son el mismo nombre en algunos discos y el servidor lo rechaza. No se ha subido nada.", en: "in Git commit {commit}, {a:?} and {b:?} are the same name on some disks and the server refuses it. Nothing was uploaded.")
        };
        let clean = || crate::git_history::listed(dir, sha).map(|tree| one_tree_clean(&tree, sha));
        let todo = if alone {
            msg!(es: "renombra o borra uno en Git, haz commit y repite", en: "rename or delete one in Git, commit and try again").get()
        } else if clean().map_err(|e| self.git_refuse(&e))? {
            without
        } else {
            msg!(es: "renombra o borra uno en Git, haz commit y trae el último estado sin historia (jig git import sin --history)", en: "rename or delete one in Git, commit and bring the latest state without history (jig git import without --history)").get()
        };
        let mut details = json!({"paths": found.paths, "commit": found.commit});
        if found.unicode {
            details["reason"] = json!("unicode_normalization");
        }
        Err(self.not_uploaded("CaseCollision", &what, todo, details, EXIT_OTHER))
    }

    /// Whether the server takes this version of a file, asked of its own preview with the rules the
    /// history had there. `false` also when that cannot be told: then nothing is refused here.
    fn kept_there(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        tip: &str,
        (path, oid, link, commit): &(String, String, bool, String),
    ) -> Result<bool, u8> {
        // The preview does not follow a link as the upload does.
        if *link {
            return Ok(false);
        }
        let said = |e: String| self.git_refuse(&e);
        let mut cat = crate::git_history::reader(dir).map_err(said)?;
        let mut whole = true;
        let mut entry = |path: &str, oid: &str, all: usize| -> Result<Value, u8> {
            let mut bytes = cat
                .read_object(oid, "blob")
                .map_err(|e| self.git_refuse(&e.message))?;
            let size = bytes.len();
            if size > all {
                bytes.truncate(HEAD_BYTES);
                whole = false;
            }
            Ok(
                json!({"path": path, "size": size, "link": false, "commit": commit,
                "deleted": false, "head": STANDARD.encode(&bytes)}),
            )
        };
        let mut files = Vec::new();
        for (mode, rules, at) in crate::git_history::listed(dir, commit).map_err(said)? {
            let name = at.rsplit('/').next().unwrap_or(&at);
            // In a new project `.gitignore` does not count.
            if name != ".gitignore"
                && jig_scan::RULE_FILES.contains(&name)
                && mode.starts_with("100")
            {
                files.push(entry(&at, &rules, usize::MAX)?);
            }
        }
        files.push(entry(path, oid, PREVIEWED_BYTES / 2)?);
        // The `jig.toml` of the tip, last: the upload goes by it.
        let settings = crate::git_history::listed(dir, tip).map_err(said)?;
        if let Some((_, oid, at)) = settings.iter().find(|(_, _, at)| at == "jig.toml") {
            files.push(entry(at, oid, usize::MAX)?);
        }
        let args = json!({"project": project, "new": new, "hashes": [], "files": files,
            "takes_secrets": true});
        let reply = self
            .request("history_missing", args)
            .map_err(|fail| self.report(fail))?;
        Ok(taken_there(&reply["result"], path, whole))
    }

    /// Says why a new history is not uploaded and what to do.
    fn not_uploaded(&self, code: &str, what: &str, todo: &str, details: Value, exit: u8) -> u8 {
        if self.cli.json {
            let error =
                json!({"code": code, "message": format!("{what} {todo}"), "details": details});
            out(&format!("{}\n", json!({"ok": false, "error": error})));
        } else {
            let word = style::bad(msg!(es: "No se sube", en: "Not uploaded").get());
            err(&format!("{}{}", style::head(word, what), style::next(todo)));
        }
        exit
    }

    /// [`App::put_missing`] and `history_apply`. An upload the server dropped meanwhile (a revocation
    /// takes away what was under way) is sent again from what it still has, once.
    #[allow(clippy::too_many_arguments)]
    fn upload_and_apply(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        history: &crate::git_history::History,
        file: (&str, &[u8]),
        lots: Option<crate::upload_pack::Lots>,
        apply: &Value,
    ) -> Result<Value, Stop> {
        let mut again = true;
        loop {
            let sent = self
                .put_missing(project, new, dir, history, file, lots)
                .and_then(|()| self.apply_in_turn(apply).map_err(Stop::Failed));
            match sent {
                Err(Stop::Failed(fail)) if again && upload_dropped(&fail) => again = false,
                other => return other,
            }
        }
    }

    /// Uploads the objects of `dir` and the history file that the server does not have yet, so a
    /// cut upload goes on where it was: in lots when the server takes them (`lots`; for a `new`
    /// project, only one that says so), else one content after another.
    fn put_missing(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        history: &crate::git_history::History,
        (file_hash, file): (&str, &[u8]),
        lots: Option<crate::upload_pack::Lots>,
    ) -> Result<(), Stop> {
        let mut hashes: Vec<&str> = history.objects.keys().map(String::as_str).collect();
        hashes.push(file_hash);
        let mut missing = std::collections::HashSet::new();
        for asked in hashes.chunks(ASKED) {
            let args = json!({"project": project, "new": new, "hashes": asked});
            let reply = self
                .request("history_missing", args)
                .map_err(Stop::Failed)?;
            let absent = reply["result"]["missing"].as_array();
            missing.extend(
                (absent.into_iter().flatten())
                    .filter_map(Value::as_str)
                    .map(str::to_string),
            );
        }
        if let Some(lots) = lots.filter(|l| !new || l.creating) {
            let file = (file_hash, file);
            return self.put_lots(project, new, dir, history, file, &missing, lots.max);
        }
        let max = lots.map_or(usize::MAX, |l| l.max);
        let mut cat =
            crate::git_history::reader(dir).map_err(|e| Stop::Said(self.git_refuse(&e)))?;
        for hash in hashes.into_iter().filter(|h| missing.contains(*h)) {
            let read;
            let bytes = match history.objects.get(hash) {
                Some((oid, kind)) => {
                    read = cat
                        .read_object(oid, kind)
                        .map_err(|e| Stop::Said(self.git_refuse(&e.message)))?;
                    &read[..]
                }
                None => file,
            };
            self.put_parts(project, new, hash, bytes, max)
                .map_err(Stop::Failed)?;
        }
        Ok(())
    }

    /// One content by `history_put`, in parts whose requests stay within `max`.
    pub(crate) fn put_parts(
        &self,
        project: &str,
        new: bool,
        hash: &str,
        bytes: &[u8],
        max: usize,
    ) -> Result<(), Fail> {
        let size = UPLOAD_PART.min(max.saturating_sub(1024) / 4 * 3).max(1);
        let mut offset = 0;
        loop {
            let to = bytes.len().min(offset + size);
            let part = json!({"project": project, "new": new, "hash": hash,
                "offset": offset, "data": STANDARD.encode(&bytes[offset..to]),
                "last": to == bytes.len()});
            let put = self.request("history_put", part)?;
            if put["result"]["stored"] == true || to == bytes.len() {
                return Ok(());
            }
            offset = to;
        }
    }

    /// `jig git upload --dry-run`: the common base of the repository and the trunk, and what each
    /// side has beyond it. Nothing is uploaded.
    fn compare_upload(&self, project: &str, dir: &Path, sha: &str, include_secrets: bool) -> u8 {
        // Read here first: a dry run names the secrets whatever the server says.
        let secrets = match crate::git_history::secrets(dir, sha) {
            Ok(secrets) => secrets,
            Err(e) => return self.git_refuse(&e),
        };
        let ping = self.request("ping", json!({}));
        let able = ping.as_ref().is_ok_and(offers_history);
        if !able && !secrets.is_empty() && !include_secrets {
            let mut answer = json!({"project": project, "head": sha, "would_upload": false,
                "excluded": []});
            mark_exposed(&mut answer, &secrets);
            return match ping {
                // The code of the refusal the upload itself would end with.
                Ok(_) => {
                    self.git_say(answer, &unfiltered(&secrets));
                    EXIT_OTHER
                }
                Err(fail) => {
                    err(&format!("{}\n", secret_list(&secrets)));
                    self.report(fail)
                }
            };
        }
        let failed = |fail: Fail| {
            if !secrets.is_empty() {
                err(
                    &tr!(es: "Secretos en la historia:\n{}\n", en: "Secrets in the history:\n{}\n",
                        secret_list(&secrets)
                    ),
                );
            }
            self.report(fail)
        };
        let ancestors = match git(dir, &["rev-list", "--topo-order", sha]) {
            Ok(list) => list,
            Err(e) => return self.git_refuse(&e),
        };
        let ancestors: Vec<&str> = ancestors.lines().collect();
        let mut found = None;
        // Newest first: the first request that finds a commit the trunk knows has the base.
        let mut asked_of = match able {
            true => "history_base",
            false => "git_mirror",
        };
        let mut chunks = ancestors.chunks(ASKED);
        let mut next = chunks.next();
        while let Some(asked) = next {
            let args = match asked_of {
                "history_base" => json!({"project": project, "commits": asked}),
                _ => json!({"project": project, "known_of": asked}),
            };
            match self.mirror_in_turn(asked_of, args) {
                Ok(r) => found = Some(r["result"].clone()),
                Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => break,
                Err(fail) => return failed(fail),
            }
            if found.as_ref().is_some_and(|r| !r["base"].is_null()) {
                break;
            }
            next = chunks.next();
            // A base only the server's mirror knows (commits jig wrote): it is asked there.
            if next.is_none()
                && asked_of == "history_base"
                && found.as_ref().is_some_and(|r| r["pristine"] != true)
            {
                asked_of = "git_mirror";
                chunks = ancestors.chunks(ASKED);
                next = chunks.next();
            }
        }
        if found.as_ref().is_some_and(|r| r["pristine"].is_null()) {
            return self.git_refuse(
                msg!(es: "este servidor es demasiado antiguo para comparar sin subir nada: actualízalo (la subida sin --dry-run va por el camino antiguo)", en: "this server is too old to compare without uploading anything: update it (the upload without --dry-run takes the old path)").get(),
            );
        }
        let base = found.as_ref().and_then(|r| r["base"]["commit"].as_str());
        let commits = match count_after(dir, base, sha) {
            Ok(n) => n,
            Err(e) => return self.git_refuse(&e),
        };
        let mut answer = found.as_ref().map_or_else(
            || {
                json!({"project": project, "project_exists": false, "head": sha, "base": null,
                    "tx": 0, "commits": commits, "jig_only": {"count": 0, "changes": []},
                    "would_upload": true})
            },
            |r| {
                // As `append_bundle` asks: the history follows the tip, or the project is empty.
                let would = r["pristine"] == true
                    || r["base"]["tx"] == r["tx"]
                    || r["base"]["commit"] == sha;
                json!({"project": project, "project_exists": true, "head": sha, "base": r["base"],
                    "tx": r["tx"], "commits": commits, "jig_only": r["jig_only"],
                    "would_upload": would})
            },
        );
        // What the upload would send as a bundle: what `[scan]` there does not take stops it.
        let mut bundled = !able || asked_of == "git_mirror";
        let mut taken = BTreeSet::new();
        // As `history_upload`: nothing is converted when this history would be refused.
        if able && answer["would_upload"] == true {
            // A dry run ends as the upload would.
            let pristine = found.as_ref().is_none_or(|r| r["pristine"] == true);
            let first = (ping.as_ref().ok().filter(|_| pristine)).map(|ping| &ping["result"]);
            if let Some(said) = first
                && let Err(code) = self.fits(dir, sha, false, said)
            {
                return code;
            }
            match self.preview_upload(project, dir, base, sha, found.is_none(), first) {
                Ok(Some(((left, kept, lets), stopped))) => {
                    taken = lets;
                    answer["excluded"] = Value::Array(left);
                    answer["kept_by_filter"] = Value::Array(kept);
                    if !stopped.is_empty() {
                        answer["refused"] = Value::Array(stopped);
                        answer["would_upload"] = json!(false);
                    }
                }
                Ok(None) => bundled |= base != Some(sha),
                Err(code) => return code,
            }
        }
        mark_exposed(&mut answer, &unsent(&secrets, &taken));
        if bundled {
            taken.extend(
                (secrets.iter().map(|(path, _)| path.clone())).filter(|path| {
                    self.not_taken(project, vec![(path.clone(), String::new())])
                        .is_empty()
                }),
            );
            mark_exposed(&mut answer, &unsent(&secrets, &taken));
        }
        let refused = bundled && !unsent(&secrets, &taken).is_empty() && !include_secrets;
        if refused {
            answer["would_upload"] = json!(false);
        }
        let would = answer["would_upload"] == true;
        let text = match refused {
            true => style::head(
                style::bad(msg!(es: "No se subiría", en: "Would not upload").get()),
                &unfiltered(&secrets),
            ),
            false => compared(&answer),
        };
        let refused = refused || answer["refused"].is_array();
        // What the upload would take in by name, said before it does.
        let entering: Vec<&str> = (secrets.iter())
            .map(|(path, _)| path.as_str())
            .filter(|path| would && !refused && (include_secrets || taken.contains(*path)))
            .collect();
        if !entering.is_empty() {
            answer["secrets_entered"] = json!(entering);
        }
        self.git_say(answer, &text);
        err(&entering_text(entering, true));
        // A dry run ends as the upload would, so a script can trust it.
        match (refused, would) {
            (true, _) => EXIT_OTHER,
            (false, false) => EXIT_CONFLICT,
            (false, true) => 0,
        }
    }

    /// The warnings of an upload to `project`: the server's and those of the secrets that went
    /// with it, added to its answer.
    fn went_with(&self, project: &str, taken: &BTreeSet<String>, r: &mut Value) -> Vec<Value> {
        let mut all = r["warnings"].as_array().cloned().unwrap_or_default();
        if taken.is_empty() {
            return all;
        }
        let Ok(reply) = self.request("project_info", json!({"project": project})) else {
            return all;
        };
        let info = &reply["result"];
        let warnings = Scan::of(&info["scan"]).warnings(
            taken.iter().map(String::as_str),
            crate::push_cmd::said_public(info),
        );
        if !warnings.is_empty() {
            all.extend(warnings);
            r["warnings"] = Value::Array(all.clone());
        }
        all
    }

    /// Of the `secrets` of a bundle, those the `[scan]` of `project` does not take by name.
    fn not_taken(&self, project: &str, secrets: Vec<(String, String)>) -> Vec<(String, String)> {
        if secrets.is_empty() {
            return secrets;
        }
        let (env, keys) = taken_by(self, project, false);
        (secrets.into_iter())
            .filter(|(path, _)| !if env_named(path) { env } else { keys })
            .collect()
    }

    /// The secrets of `history` the server takes, and their contents added to what goes: those its
    /// preview does not leave out by name. None when it says nothing.
    fn taken_secrets(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        history: &mut crate::git_history::History,
        secrets: &[(String, String)],
    ) -> Result<BTreeSet<String>, u8> {
        if secrets.is_empty() {
            return Ok(BTreeSet::new());
        }
        let (_, _, taken) = self.previewed(project, dir, history, new)?;
        history
            .send_secrets(dir, &taken)
            .map_err(|e| self.git_refuse(&e))?;
        Ok(taken)
    }

    /// What the upload of `base..sha` would leave out, asked before anything is uploaded.
    fn preview_upload(
        &self,
        project: &str,
        dir: &Path,
        base: Option<&str>,
        sha: &str,
        new: bool,
        // What the server says of itself, for a history that is the first of its project.
        first: Option<&Value>,
    ) -> Result<Option<(Previewed, Vec<Value>)>, u8> {
        let history =
            crate::git_history::convert(dir, base, sha, false).map_err(|e| self.git_refuse(&e))?;
        let Some(history) = history else {
            return Ok(None);
        };
        if let Some(ping) = first {
            self.check_history(project, new, dir, sha, &history, ping, false)?;
        }
        let (mut found, mut stopped, looks_inside) =
            self.previewed_with(project, dir, &history, new, false)?;
        // Some rule looks inside files: they are sent whole, so that the same look is taken.
        if looks_inside {
            (found, stopped, _) = self.previewed_with(project, dir, &history, new, true)?;
        }
        Ok(Some((found, stopped)))
    }

    /// What the server says of the files of `history`; nothing of a secret goes to it.
    fn previewed(
        &self,
        project: &str,
        dir: &Path,
        history: &crate::git_history::History,
        new: bool,
    ) -> Result<Previewed, u8> {
        Ok(self.previewed_with(project, dir, history, new, false)?.0)
    }

    /// [`Self::previewed`], with the files `whole` or only their beginning; also what the upload
    /// would be refused for and whether some rule there looks inside files.
    fn previewed_with(
        &self,
        project: &str,
        dir: &Path,
        history: &crate::git_history::History,
        new: bool,
        whole: bool,
    ) -> Result<(Previewed, Vec<Value>, bool), u8> {
        let mut cat = crate::git_history::reader(dir).map_err(|e| self.git_refuse(&e))?;
        let mut rules = Vec::new();
        let mut others = Vec::new();
        for (path, oid, link, commit) in &history.files {
            // Of a secret not even its beginning is sent.
            let deleted = oid.is_empty();
            let (size, head) = if deleted || crate::git_history::is_secret(path) {
                (0, Vec::new())
            } else {
                let mut bytes = cat
                    .read_object(oid, "blob")
                    .map_err(|e| self.git_refuse(&e.message))?;
                let size = bytes.len();
                let name = path.rsplit('/').next().unwrap_or(path);
                let rule = jig_scan::RULE_FILES.contains(&name) || path == "jig.toml";
                // One too large to fit in a request goes by its beginning even so.
                if !rule && !(whole && size <= PREVIEWED_BYTES / 2) {
                    bytes.truncate(HEAD_BYTES);
                }
                (size, bytes)
            };
            let name = path.rsplit('/').next().unwrap_or(path);
            let entry = json!({"path": path, "size": size, "link": link, "commit": commit,
                "deleted": deleted, "head": STANDARD.encode(&head)});
            if jig_scan::RULE_FILES.contains(&name) || path == "jig.toml" {
                rules.push(entry);
            } else {
                others.push(entry);
            }
        }
        let mut left: Vec<Value> = Vec::new();
        let mut kept: Vec<Value> = Vec::new();
        let mut listed = std::collections::HashSet::new();
        // The versions of one path go together: the server follows them in order.
        others.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        // Every request carries the rule files. Many versions of a big one would not fit: then
        // the latest of each path stands for them.
        let size = |v: &Value| v.to_string().len() + 1;
        let mut fixed: usize = rules.iter().map(size).sum();
        if fixed > PREVIEWED_BYTES / 2 {
            let mut seen = std::collections::HashSet::new();
            let mut latest: Vec<Value> = (rules.into_iter().rev())
                .filter(|r| seen.insert(r["path"].to_string()))
                .collect();
            latest.reverse();
            rules = latest;
            fixed = rules.iter().map(size).sum();
        }
        let mut batches: Vec<&[Value]> = Vec::new();
        let (mut from, mut bytes) = (0, fixed);
        for (at, other) in others.iter().enumerate() {
            let more = size(other);
            if at > from && (at - from == PREVIEWED || bytes + more > PREVIEWED_BYTES) {
                batches.push(&others[from..at]);
                (from, bytes) = (at, fixed);
            }
            bytes += more;
        }
        batches.push(&others[from..]);
        let mut answered = true;
        let (mut stopped, mut looks_inside) = (Vec::new(), false);
        for batch in batches {
            // Every request carries the rule files: they decide about the others.
            let files: Vec<&Value> = rules.iter().chain(batch).collect();
            let args = json!({"project": project, "new": new, "hashes": [], "files": files,
                "takes_secrets": true});
            let reply = self
                .request("history_missing", args)
                .map_err(|fail| self.report(fail))?;
            answered &= reply["result"]["excluded"].is_array();
            looks_inside |= reply["result"]["looks_inside"] == true;
            for f in reply["result"]["refused"].as_array().into_iter().flatten() {
                if !stopped.contains(f) {
                    stopped.push(f.clone());
                }
            }
            for (key, into) in [("excluded", &mut left), ("kept_by_filter", &mut kept)] {
                for f in reply["result"][key].as_array().into_iter().flatten() {
                    if listed.insert(f["path"].to_string()) {
                        into.push(f.clone());
                    }
                }
            }
        }
        let held: std::collections::HashSet<&str> = (left.iter().chain(&kept))
            .filter(|f| f["exposed_in_git"] == true)
            .filter_map(|f| f["path"].as_str())
            .collect();
        let taken = (history.files.iter())
            .filter(|(path, oid, ..)| {
                answered
                    && !oid.is_empty()
                    && crate::git_history::is_secret(path)
                    && !held.contains(path.as_str())
            })
            .map(|(path, ..)| path.clone())
            .collect();
        Ok(((left, kept, taken), stopped, looks_inside))
    }

    pub(crate) fn run_git_pull(&self, remote: &str, branch: Option<&str>) -> u8 {
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let fetched = (|| -> Result<(PathBuf, String), String> {
            let url = remote_url(remote)?;
            let mut key = DefaultHasher::new();
            url.hash(&mut key);
            // A cache of the remote's own format: git does not fetch between the two.
            let format = format_of(&url)?;
            let kind = match format {
                ObjectFormat::Sha1 => String::new(),
                ObjectFormat::Sha256 => format!("-{}", format.name()),
            };
            let cache = self
                .client
                .home
                .join("git-pull")
                .join(&project)
                .join(format!("{:016x}{kind}.git", key.finish()));
            bare_repo(&cache, format)?;
            let source = match branch {
                Some(b) => format!("refs/heads/{b}"),
                None => "HEAD".into(),
            };
            // The `+` only moves this cache's own reference.
            let spec = format!("+{source}:refs/jig/pull");
            git(&cache, &["fetch", "-q", "--no-tags", "--", &url, &spec])?;
            let sha = git(&cache, &["rev-parse", "--verify", "refs/jig/pull^{commit}"])?;
            Ok((cache, sha))
        })();
        let (cache, sha) = match fetched {
            Ok(f) => f,
            Err(e) => return self.git_refuse(&tr!(es: "no se pudo traer del remoto: {e}", en: "could not fetch from the remote: {e}")),
        };
        let response = self.request(
            "git_push",
            json!({"project": project, "trunk": jig_types::trunk::PRINCIPAL, "gitdir": cache, "sha": sha, "pull": true, "dry_run": self.cli.dry_run}),
        );
        self.finish(response, pulled)
    }

    fn mirror_files(&self, project: &str) -> (PathBuf, PathBuf) {
        let dir = self.client.home.join("mirror-push");
        (
            dir.join(format!("{project}.json")),
            dir.join(format!("{project}.git")),
        )
    }

    /// Where the code is sent is a person's decision, as `jig verify --accept-rules` is: only at a
    /// terminal, never an agent, a hook, `--json` or a pipe, and no flag skips the question. There
    /// is no way in over the network: the setting is this home's.
    pub(crate) fn run_mirror_set(
        &self,
        remote: &str,
        when: Option<&str>,
        branch: Option<&str>,
    ) -> u8 {
        if !self.can_ask() {
            let word = msg!(es: "No permitido", en: "Not allowed").get();
            let why = msg!(es: "a qué repositorio se envía el código lo decide una persona, no un agente", en: "a person decides which repository the code is sent to, not an agent").get();
            let ask = msg!(es: "pídele que corra en su terminal interactiva «jig git mirror set <remoto>» (sin JIG_AGENT ni --json)", en: "ask them to run “jig git mirror set <remote>” in their interactive terminal (without JIG_AGENT or --json)").get();
            err(&(style::head(style::bad(word), why) + &style::next(ask)));
            return EXIT_UNTRUSTED;
        }
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let when = when.unwrap_or("green");
        if !matches!(when, "land" | "green") {
            let word = msg!(es: "Opción no válida", en: "Invalid option").get();
            let why = msg!(es: "--when es land o green", en: "--when is land or green").get();
            err(&style::head(style::bad(word), why));
            return EXIT_USAGE;
        }
        let branch = branch.unwrap_or("main");
        let (config, repo) = self.mirror_files(&project);
        let checked = (|| -> Result<(String, String), String> {
            let url = remote_url(remote)?;
            bare_repo(&repo, ObjectFormat::Sha1)?;
            git(
                &repo,
                &["check-ref-format", &format!("refs/heads/{branch}")],
            )
            .map_err(
                |_| tr!(es: "{branch}: no es un nombre de rama", en: "{branch}: not a branch name"),
            )?;
            // Absent unless an earlier run was interrupted.
            let _ = git(&repo, &["remote", "remove", CHECK_REMOTE]);
            git(&repo, &["remote", "add", "--", CHECK_REMOTE, &url])?;
            // What the person's `insteadOf` and `pushInsteadOf` make of it.
            let target = git(
                &repo,
                &["remote", "get-url", "--push", "--all", CHECK_REMOTE],
            );
            git(&repo, &["remote", "remove", CHECK_REMOTE])?;
            Ok((url, target?))
        })();
        let (url, target) = match checked {
            Ok(c) => c,
            Err(e) => return self.git_refuse(&e),
        };
        let shown = redact(&target);
        if !confirm(
            &tr!(es: "El proyecto {project} se empujará a:\n  {}\n  rama {branch}, {}.\n¿Encender el espejo? [s/N] ", en: "Project {project} will be pushed to:\n  {}\n  branch {branch}, {}.\nTurn the mirror on? [y/N] ",
                term::line(&shown),
                when_text(when)
            ),
        ) {
            let word = msg!(es: "Sin cambios", en: "Unchanged").get();
            let why = msg!(es: "no se cambió nada", en: "nothing was changed").get();
            err(&style::head(style::bad(word), why));
            return EXIT_UNTRUSTED;
        }
        let saved = (|| -> Result<(), String> {
            // The cache may be further than what the new setting pushes: it only moves forward.
            std::fs::remove_dir_all(&repo).map_err(|e| e.to_string())?;
            bare_repo(&repo, ObjectFormat::Sha1)?;
            git(&repo, &["remote", "add", "--", MIRROR_REMOTE, &url])?;
            let value = json!({"remote": url, "target": target, "branch": branch, "when": when});
            write_private(&config, &value)
        })();
        if let Err(e) = saved {
            return self.git_refuse(&e);
        }
        self.git_say(
            json!({"enabled": true, "target": shown, "branch": branch, "when": when}),
            &(mirror_head(
                &tr!(es: "{project} → {shown} (rama {branch}, {})", en: "{project} → {shown} (branch {branch}, {})",
                    when_text(when)
                ),
            ) + &style::detail(msg!(es: "nunca fuerza", en: "it never forces").get())
                + &style::next("jig git mirror run")),
        )
    }

    pub(crate) fn run_mirror_off(&self) -> u8 {
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let (config, _) = self.mirror_files(&project);
        match std::fs::remove_file(&config) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return self.git_refuse(&e.to_string()),
        }
        self.git_say(
            json!({"enabled": false}),
            &mirror_off(&tr!(es: "en {project}; el repositorio remoto no se ha tocado", en: "in {project}; the remote repository was not touched")),
        )
    }

    pub(crate) fn run_mirror_status(&self) -> u8 {
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let (config, _) = self.mirror_files(&project);
        let Some(c) = read_config(&config) else {
            return self.git_say(
                json!({"enabled": false}),
                &mirror_off(&tr!(es: "en {project}", en: "in {project}")),
            );
        };
        let target = redact(c["target"].as_str().unwrap_or(""));
        let branch = c["branch"].as_str().unwrap_or("main");
        let when = c["when"].as_str().unwrap_or("green");
        let last = match c["last_tx"].as_u64() {
            Some(tx) => tr!(es: "último empujado: @{tx}", en: "last pushed: @{tx}"),
            None => msg!(es: "todavía no se ha empujado nada", en: "nothing has been pushed yet")
                .get()
                .into(),
        };
        self.git_say(
            json!({"enabled": true, "target": target, "branch": branch, "when": when, "last_tx": c["last_tx"]}),
            &(mirror_head(
                &tr!(es: "{project} → {target} (rama {branch}, {})", en: "{project} → {target} (branch {branch}, {})",
                    when_text(when)
                ),
            ) + &style::plain(&last)),
        )
    }

    pub(crate) fn run_mirror_run(&self) -> u8 {
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let (config, repo) = self.mirror_files(&project);
        let Some(mut c) = read_config(&config) else {
            return self.git_say(
                json!({"enabled": false, "pushed": false}),
                &mirror_off(&tr!(es: "en {project}: no se empuja nada", en: "in {project}: nothing is pushed")),
            );
        };
        let (Some(target), Some(branch), Some(when)) = (
            c["target"].as_str().map(str::to_string),
            c["branch"].as_str().map(str::to_string),
            c["when"].as_str().map(str::to_string),
        ) else {
            return self
                .git_refuse(msg!(es: "la configuración del espejo está incompleta: vuelve a usar set", en: "the mirror configuration is incomplete: use set again").get());
        };
        // Until something was pushed there, the cache is not yet the mirror of that destination:
        // it is made of the destination's format. One that was pushed from keeps its own.
        if c["last_tx"].is_null()
            && let Err(e) = like_destination(&repo, &target, c["remote"].as_str())
        {
            return self.git_refuse(&e);
        }
        let now = git(
            &repo,
            &["remote", "get-url", "--push", "--all", MIRROR_REMOTE],
        );
        if now.as_deref() != Ok(target.as_str()) {
            return self.git_refuse(
                msg!(es: "el destino del espejo ya no es el que se confirmó (¿cambió insteadOf en tu git?): vuelve a usar jig git mirror set", en: "the mirror destination is no longer the confirmed one (did insteadOf change in your git?): use jig git mirror set again").get(),
            );
        }
        // The server writes the commits, with its rules about private paths and secrets; no `push`.
        let exported = self.request(
            "git_export",
            json!({"project": project, "trunk": jig_types::trunk::PRINCIPAL, "tx": null, "dest": repo, "green": when == "green", "level": null, "push": null, "markers": null, "include_private": false, "skip_export_scan": false}),
        );
        let result = match exported {
            Ok(response) => response["result"].clone(),
            Err(Fail::Server { error, .. })
                if matches!(
                    error["details"]["reason"].as_str(),
                    Some("green_missing" | "full_green_missing")
                ) =>
            {
                return self.git_say(
                    json!({"enabled": true, "pushed": false}),
                    &style::head(
                        style::good(msg!(es: "Nada que empujar", en: "Nothing to push").get()),
                        msg!(es: "todavía no hay verde", en: "there is no green yet").get(),
                    ),
                );
            }
            Err(fail) => return self.report(fail),
        };
        let (Some(head), Some(tx)) = (result["head"].as_str(), result["tx"].as_u64()) else {
            return self.git_refuse(msg!(es: "jigd no dijo qué confirmación empujar", en: "jigd did not say which commit to push").get());
        };
        let (head, tx) = match self.over_remote(&project, &repo, &branch, &c, head, tx) {
            Ok(pushing) => pushing,
            Err(e) => return self.git_refuse(&e),
        };
        // Asked of the remote every time: it may have been rewound or recreated.
        let spec = format!("{head}:refs/heads/{branch}");
        let pushed = git(
            &repo,
            &["push", "-q", "--no-follow-tags", MIRROR_REMOTE, &spec],
        );
        if let Err(e) = pushed {
            return self.git_refuse(&tr!(es: "el espejo no entró y no se fuerza: {e}\nSi el remoto tiene confirmaciones que jig no conoce, tráelas con jig git pull <remoto>.", en: "the mirror was not updated and is not forced: {e}\nIf the remote has commits jig does not know, bring them in with jig git pull <remote>."
            ));
        }
        c["last_tx"] = json!(tx);
        c["last_head"] = json!(head);
        if let Err(e) = write_private(&config, &c) {
            return self.git_refuse(&e);
        }
        self.git_say(
            json!({"enabled": true, "pushed": true, "tx": tx, "head": head}),
            &style::head(
                style::good(msg!(es: "Espejo al día", en: "Mirror up to date").get()),
                &tr!(es: "@{tx} en {}", en: "@{tx} at {}", redact(&target)),
            ),
        )
    }
}

impl App {
    /// What to push, and the `@N` it is, so that the remote only advances. Usually `head`, the mirror's commit of `@tx`.
    /// A merge or a signed commit that was pulled has another SHA in the mirror: then, when the
    /// remote's head is a state jig has, with the very same tree, what follows it in jig is written
    /// again on top of the remote's commit.
    fn over_remote(
        &self,
        project: &str,
        repo: &Path,
        branch: &str,
        config: &Value,
        head: &str,
        tx: u64,
    ) -> Result<(String, u64), String> {
        let spec = format!("+refs/heads/{branch}:refs/jig/remote");
        if git(repo, &["fetch", "-q", "--no-tags", MIRROR_REMOTE, &spec]).is_err() {
            // No such branch yet, or unreachable: the push says which.
            return Ok((head.to_string(), tx));
        }
        let theirs = git(repo, &["rev-parse", "--verify", "refs/jig/remote^{commit}"])?;
        if git(repo, &["merge-base", "--is-ancestor", &theirs, head]).is_ok() {
            return Ok((head.to_string(), tx));
        }
        let unknown = || {
            msg!(es: "el espejo no entró y no se fuerza: el remoto tiene confirmaciones que jig no conoce. Tráelas con jig git pull <remoto>.", en: "the mirror was not updated and is not forced: the remote has commits jig does not know. Bring them in with jig git pull <remote>.").get().to_string()
        };
        // What the last run pushed, else what the server recognizes.
        let known = if config["last_head"] == theirs.as_str() {
            config["last_tx"].as_u64()
        } else {
            let asked = self.request(
                "git_push",
                json!({"project": project, "trunk": jig_types::trunk::PRINCIPAL, "gitdir": repo, "sha": theirs, "pull": true, "dry_run": true}),
            );
            match asked {
                Ok(r) if r["result"]["base"]["commit"] == theirs.as_str() => {
                    r["result"]["base"]["tx"].as_u64()
                }
                _ => None,
            }
        };
        let known = known.ok_or_else(unknown)?;
        if known >= tx {
            // The remote already has this state; pushing its own head changes nothing.
            return Ok((theirs, known));
        }
        let base = format!("{head}~{}", tx - known);
        let tree = |commit: &str| git(repo, &["rev-parse", &format!("{commit}^{{tree}}")]);
        if tree(&theirs)? != tree(&base)? {
            return Err(unknown());
        }
        let pending = git(repo, &["rev-list", "--reverse", &format!("{base}..{head}")])?;
        let top = pending
            .lines()
            .try_fold(theirs, |parent, commit| recommit(repo, commit, &parent))?;
        Ok((top, tx))
    }
}

/// Makes the mirror's cache `repo` of the object format of `target`, when it is of the other.
fn like_destination(repo: &Path, target: &str, remote: Option<&str>) -> Result<(), String> {
    let Some(remote) = remote else {
        return Ok(());
    };
    let wanted = format_of(target)?;
    let mut ask = Process::new("git");
    in_repo(&mut ask, repo);
    if jig_git::object_format(ask).map_err(|e| e.message)? == wanted {
        return Ok(());
    }
    std::fs::remove_dir_all(repo).map_err(|e| format!("{}: {e}", repo.display()))?;
    bare_repo(repo, wanted)?;
    git(repo, &["remote", "add", "--", MIRROR_REMOTE, remote])?;
    Ok(())
}

fn mirror_head(rest: &str) -> String {
    style::head(
        style::good(msg!(es: "Espejo encendido", en: "Mirror on").get()),
        rest,
    )
}

fn mirror_off(rest: &str) -> String {
    style::head(
        style::good(msg!(es: "Espejo apagado", en: "Mirror off").get()),
        rest,
    )
}

fn already_at(project: &str) -> String {
    style::head(
        style::good(msg!(es: "Al día", en: "Up to date").get()),
        &tr!(es: "{project} ya está en esa confirmación", en: "{project} is already at that commit"),
    )
}

fn when_text(when: &str) -> &'static str {
    match when {
        "land" => {
            msg!(es: "hasta el último cambio que entró", en: "up to the latest change that landed")
                .get()
        }
        _ => msg!(es: "solo hasta el último verde", en: "only up to the latest green").get(),
    }
}

fn read_config(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes the setting for its owner only: a URL may carry a token.
fn write_private(path: &Path, value: &Value) -> Result<(), String> {
    use jig_fs::os::OpenOptionsExt as _;
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut f| f.write_all(value.to_string().as_bytes()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The most an upload waits, all the pauses together, for the server to have room for it.
const BUSY_WAIT: Duration = Duration::from_secs(900);

/// `call` until `busy` no longer says so of its answer, with pauses that double up to half a
/// minute; after [`BUSY_WAIT`] the last answer stands.
fn retry_while_busy<T>(
    mut call: impl FnMut() -> T,
    busy: impl Fn(&T) -> bool,
    mut wait: impl FnMut(Duration),
) -> T {
    let mut waited = Duration::ZERO;
    let mut pause = Duration::from_secs(1);
    loop {
        let answer = call();
        if !busy(&answer) || waited + pause > BUSY_WAIT {
            return answer;
        }
        wait(pause);
        waited += pause;
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::{objects_cap, over_cap, over_room, redact, remote_url, taken_there};
    use serde_json::json;

    #[test]
    fn credentials_in_a_url_are_never_shown() {
        assert_eq!(
            redact("https://ana:secreto@example.com/r.git"),
            "https://***@example.com/r.git"
        );
        assert_eq!(
            redact("fatal: 'https://t@h/x' no"),
            "fatal: 'https://***@h/x' no"
        );
        assert_eq!(redact("git@example.com:o/r.git"), "git@example.com:o/r.git");
        assert!(remote_url("--upload-pack=x").is_err());
        assert!(remote_url("ext::sh -c x").is_err());
        assert!(remote_url("origin").is_err());
    }

    #[test]
    fn a_server_that_does_not_say_refuses_nothing_here() {
        let ping = json!({"limits": {"land_max_bytes": 10}});
        assert_eq!(over_cap(&ping, 11), Some(10));
        assert_eq!(over_cap(&ping, 10), None);
        assert_eq!(over_cap(&json!({"capabilities": []}), u64::MAX), None);

        let ping = json!({"limits": {"history_objects_max": 7, "import_max_bytes": 10}});
        assert_eq!(objects_cap(&ping), 7);
        assert_eq!(over_room(&ping, 11), Some(10));
        assert_eq!(over_room(&ping, 10), None);
        // Every server before these were said held 200,000 objects.
        let old = json!({"limits": {"land_max_bytes": 10}});
        assert_eq!(objects_cap(&old), 200_000);
        assert_eq!(over_room(&old, u64::MAX), None);

        let answer = json!({"excluded": [{"path": "bin"}], "kept_by_filter": [{"path": "old"}]});
        assert!(taken_there(&answer, "a", true));
        assert!(!taken_there(&answer, "bin", true));
        assert!(!taken_there(&answer, "old", true));
        // Without a preview it cannot be told, nor of a file a rule would read and did not get.
        assert!(!taken_there(&json!({"missing": []}), "a", true));
        assert!(taken_there(&answer, "a", false));
        let looks = json!({"excluded": [], "looks_inside": true});
        assert!(!taken_there(&looks, "a", false));
    }

    #[test]
    fn a_busy_upload_is_tried_again_until_it_enters() {
        let mut answers = ["busy", "busy", "done"].into_iter();
        let mut pauses = Vec::new();
        let answer = super::retry_while_busy(
            || answers.next().unwrap(),
            |a| *a == "busy",
            |p| pauses.push(p.as_secs()),
        );
        assert_eq!((answer, pauses), ("done", vec![1, 2]));
    }

    #[test]
    fn a_server_that_stays_busy_is_given_up_on() {
        let mut waited = std::time::Duration::ZERO;
        let answer = super::retry_while_busy(|| "busy", |_| true, |p| waited += p);
        assert_eq!(answer, "busy");
        assert!(waited <= super::BUSY_WAIT && waited.as_secs() > 600);
    }
}
