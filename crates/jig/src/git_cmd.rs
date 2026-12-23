//! `jig git pull` and `jig git mirror set|off|status|run`: the commands that reach a Git remote.
//!
//! The network is used by this process, with the person's own `git` and credentials; `jigd` only
//! reads and writes repositories on this disk. The mirror setting lives in this home and not in
//! `jig.toml`: a change that landed must never be able to say where the code is pushed to.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::term::{self, err, out};
use crate::trust_cmd::confirm;
use crate::{App, EXIT_OTHER, EXIT_UNTRUSTED, EXIT_USAGE, Fail};

/// The remote of the cached repository that the mirror pushes to.
const MIRROR_REMOTE: &str = "jig-mirror";
/// The one `set` uses to ask Git where a URL leads, without touching the enabled one.
const CHECK_REMOTE: &str = "jig-check";

/// The person's `git` in `dir`: never a command-running protocol, never a prompt that would hang.
pub(crate) fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Process::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "file:git:ssh:http:https")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("no se pudo ejecutar git ({e}); ¿está instalado?"))?;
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
        return Err(format!("no se pudo leer la confirmación {commit}"));
    };
    let object = Process::new("git")
        .arg("-C")
        .arg(dir)
        .args(["cat-file", "commit", commit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    // The message is what follows the first blank line, byte for byte.
    let bytes = object.stdout;
    let start = bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or_else(|| format!("no se pudo leer la confirmación {commit}"))?;
    let mut child = Process::new("git")
        .arg("-C")
        .arg(dir)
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

/// `dir` as a bare repository, made if it is not there.
fn bare_repo(dir: &Path) -> Result<(), String> {
    if dir.join("HEAD").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    git(dir, &["init", "-q", "--bare"])?;
    git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    Ok(())
}

/// The remote as Git will be given it: a local path made absolute, or a URL.
fn remote_url(arg: &str) -> Result<String, String> {
    if arg.starts_with('-') || arg.contains("::") {
        return Err("el remoto no puede empezar por «-» ni usar un helper «::»".into());
    }
    if let Ok(path) = std::fs::canonicalize(arg) {
        return Ok(path.to_string_lossy().into_owned());
    }
    if arg.contains(':') {
        return Ok(arg.to_string());
    }
    Err(format!(
        "{arg}: da la URL o la ruta del repositorio (en un clon tuyo: git remote get-url {arg})"
    ))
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
            "es un clon superficial: trae su historia entera (git fetch --unshallow)".into(),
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

/// The bundle of `name`, without what `have` already holds when `name` follows it.
fn bundle_of(repo: &Path, name: &str, have: Option<&str>) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::DirBuilderExt as _;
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
const ASKED: usize = 2000;

/// How many commits of the first-parent line of `sha` are not in `base`.
fn count_after(repo: &Path, base: Option<&str>, sha: &str) -> Result<u64, String> {
    let range = base.map_or_else(|| sha.to_string(), |b| format!("{b}..{sha}"));
    git(
        repo,
        &["rev-list", "--count", "--first-parent", &range, "--"],
    )?
    .parse()
    .map_err(|_| "git no contó las confirmaciones".to_string())
}

/// How many file versions one request of the preview describes.
const PREVIEWED: usize = 500;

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
                    json!({"path": path, "why": "lo bloquean las reglas de seguridad (secretos)"}),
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
        text.push_str(&format!(
            "{} archivo(s) que jig ya tiene {said} sin actualizar (jig conserva su versión):\n",
            kept.len()
        ));
    }
    for f in &kept {
        text.push_str(&format!(
            "  {}: {}\n",
            term::line(f["path"].as_str().unwrap_or("")),
            term::line(f["why"].as_str().unwrap_or("")),
        ));
    }
    if !left.is_empty() {
        text.push_str(&format!(
            "{} archivo(s) {said} fuera (solo entra código fuente):\n",
            left.len()
        ));
    }
    for f in &left {
        let size = f["size"].as_u64().map(|n| format!("{n} bytes, "));
        text.push_str(&format!(
            "  {} ({}confirmación {}): {}\n",
            term::line(f["path"].as_str().unwrap_or("")),
            size.unwrap_or_default(),
            short(f),
            term::line(f["why"].as_str().unwrap_or("")),
        ));
    }
    for f in kept
        .iter()
        .chain(&left)
        .filter(|f| f["exposed_in_git"] == true)
    {
        text.push_str(&format!(
            "AVISO: esa clave ya estuvo en git, cámbiala: {} (primera confirmación {}).\n",
            term::line(f["path"].as_str().unwrap_or("")),
            short(f),
        ));
    }
    text
}

/// What `jig git upload --dry-run` says.
fn compared(r: &Value) -> String {
    let project = term::line(r["project"].as_str().unwrap_or(""));
    let commits = r["commits"].as_u64().unwrap_or(0);
    if r["project_exists"] == false {
        return format!(
            "{}{project} no existe: subirlo lo crearía con {commits} confirmaciones. No se ha subido nada.",
            left_out(r, "quedarían")
        );
    }
    let mut text = match r["base"]["commit"].as_str() {
        Some(base) => format!(
            "Base común: {} (@{}). El tronco de {project} llega a @{}.\n",
            &base[..12.min(base.len())],
            r["base"]["tx"],
            r["tx"]
        ),
        None => format!(
            "Sin confirmación común con {project}, que llega a @{}.\n",
            r["tx"]
        ),
    };
    text.push_str(&format!("Confirmaciones que faltan en jig: {commits}.\n"));
    let only = r["jig_only"]["count"].as_u64().unwrap_or(0);
    text.push_str(&format!("Cambios de jig que Git no tiene: {only}.\n"));
    for c in r["jig_only"]["changes"].as_array().into_iter().flatten() {
        let motive = c["motive"].as_str().unwrap_or("");
        text.push_str(&format!(
            "  @{} {}\n",
            c["tx"],
            term::line(motive.lines().next().unwrap_or(""))
        ));
    }
    text.push_str(&left_out(r, "quedarían"));
    text.push_str(match r["would_upload"] == true {
        true => "La subida entraría. No se ha subido nada.",
        false => {
            "La subida se rechazaría: trae antes los cambios de jig a Git. No se ha subido nada."
        }
    });
    text
}

/// What `jig git upload` says of the server's answer.
fn uploaded(r: &Value) -> String {
    let project = term::line(r["project"].as_str().unwrap_or(""));
    if r["up_to_date"] == true {
        return format!("{project} ya tiene esa historia (@{}).\n", r["tx"]);
    }
    let mut text = format!(
        "Historia subida a {project}: {} confirmaciones; el tronco llega a @{}.\n",
        r["commits"], r["tx"]
    );
    text.push_str(&left_out(r, "quedaron"));
    text
}

/// What `jig git import` says of the server's answer.
fn imported(r: &Value) -> String {
    let mut text = crate::render_verify::git_import(r);
    text.push_str(&left_out(r, "quedaron"));
    text
}

/// A bare clone this command made of a remote repository, removed when it ends.
struct Cloned(PathBuf);

impl Drop for Cloned {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn clone_of(url: &str) -> Result<Cloned, String> {
    use std::os::unix::fs::DirBuilderExt as _;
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
        Some(b) => format!("la rama {b} no existe en el repositorio"),
        None => "el repositorio no tiene main, master ni HEAD con confirmaciones".into(),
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
        text.push_str(&format!("Nada nuevo en el remoto (base {base})."));
        if ahead > 0 {
            text.push_str(&format!(
                " jig tiene {ahead} cambios que el remoto no tiene."
            ));
        }
        text.push('\n');
        return text;
    }
    if r["dry_run"] == true {
        text.push_str(&format!("Entrarían {count} confirmaciones sobre {base}:\n"));
    } else {
        text.push_str(&format!(
            "{count} confirmaciones procesadas; el tronco llega a @{}:\n",
            r["tx"]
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
            _ => "ya estaba en jig".into(),
        };
        text.push_str(&format!("  {sha} {}\n", term::line(&what)));
    }
    let merges = r["merges"].as_u64().unwrap_or(0);
    if merges > 0 {
        text.push_str(&format!(
            "{merges} fusiones aplanadas: cada una es un solo cambio con el árbol que produjo.\n"
        ));
    }
    text
}

impl App {
    fn git_refuse(&self, message: &str) -> u8 {
        let message = redact(message);
        if self.cli.json {
            out(&format!(
                "{}\n",
                json!({"ok": false, "error": {"code": "Invalid", "message": message}})
            ));
        } else {
            err(&format!("{message}\n"));
        }
        EXIT_OTHER
    }

    fn git_say(&self, result: Value, text: &str) -> u8 {
        if self.cli.json {
            out(&format!("{}\n", json!({"ok": true, "result": result})));
        } else {
            out(&format!("{text}\n"));
        }
        0
    }

    /// The project of a command that needs this machine's own server.
    fn git_project(&self) -> Result<String, u8> {
        if self.client.remote.is_some() {
            return Err(self.git_refuse(
                "esta orden se ejecuta en la máquina del servidor, no contra uno remoto",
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
    ) -> u8 {
        let folder = self.folder.as_ref().map(|f| f.project.clone());
        let Some(project) = self.cli.project.clone().or(folder) else {
            err("uso: jig git upload [--branch <rama>] <repositorio local> --project <nombre>\n");
            return EXIT_USAGE;
        };
        let local = std::fs::canonicalize(repo)
            .map_err(|e| format!("{repo}: {e}"))
            .and_then(|dir| upload_tip(&dir, branch).map(|tip| (dir, tip)));
        let (dir, (name, sha)) = match local {
            Ok(l) => l,
            Err(e) => return self.git_refuse(&e),
        };
        if self.cli.dry_run {
            return self.compare_upload(&project, &dir, &sha);
        }
        if let Some(code) = self.history_upload(&project, &dir, &sha, allow_mass_delete) {
            return code;
        }
        let (new, head) =
            match self.request("git_mirror", json!({"project": project, "sync": true})) {
                Ok(r) => (
                    false,
                    r["result"]["head_commit"].as_str().map(str::to_string),
                ),
                Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => (true, None),
                Err(fail) => return self.report(fail),
            };
        if head.as_deref() == Some(sha.as_str()) {
            let same = json!({"project": project, "commits": 0, "up_to_date": true, "head": sha});
            return self.git_say(same, &format!("{project} ya está en esa confirmación."));
        }
        let bytes = match bundle_of(&dir, &name, head.as_deref()) {
            Ok(b) => b,
            Err(e) => return self.git_refuse(&format!("no se pudo hacer el bundle: {e}")),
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
                Ok(_) => return self.git_refuse("el servidor no guardó el bundle entero"),
                Err(fail) => return self.report(fail),
            }
        }
        let apply = json!({"project": project, "hash": hash, "new": new, "allow_mass_delete": allow_mass_delete});
        let response = retry_while_busy(
            || self.request("git_bundle_apply", apply.clone()),
            |response| {
                matches!(response, Err(Fail::Server { error, .. })
                    if error["details"]["reason"] == "apply_busy")
            },
            |pause| {
                err(&format!(
                    "el servidor está ocupado con otra subida: reintento en {} s\n",
                    pause.as_secs()
                ));
                std::thread::sleep(pause);
            },
        );
        self.finish(response, uploaded)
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
        let ping = self.request("ping", json!({})).ok()?;
        let able = ping["result"]["capabilities"].as_array()?;
        if !able.iter().any(|c| c == "history_upload") {
            return None;
        }
        let ancestors = git(
            dir,
            &["--no-replace-objects", "rev-list", "--topo-order", sha],
        )
        .ok()?;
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
                Err(_) => return None,
            }
            if !found["base"].is_null() || found["pristine"] == true {
                break;
            }
        }
        let base = found["base"]["commit"].as_str();
        if base == Some(sha) {
            let same = json!({"project": project, "commits": 0, "up_to_date": true,
                              "head": sha, "tx": found["tx"]});
            return Some(self.git_say(same, &format!("{project} ya está en esa confirmación.")));
        }
        // What jig has over the base is not in these commits.
        if found["pristine"] != true && (base.is_none() || found["base"]["tx"] != found["tx"]) {
            return None;
        }
        let history = match crate::git_history::convert(dir, base, sha, false) {
            Ok(history) => history?,
            Err(e) => return Some(self.git_refuse(&e)),
        };
        let secrets = match crate::git_history::secrets(dir, sha) {
            Ok(secrets) => secrets,
            Err(e) => return Some(self.git_refuse(&e)),
        };
        let file = history.file.into_bytes();
        let hash = jig_types::Hash::of(&file).to_hex();
        if let Err(code) = self.put_missing(project, new, dir, &history.objects, (&hash, &file)) {
            return Some(code);
        }
        let apply = json!({"project": project, "hash": hash, "new": new,
            "allow_mass_delete": allow_mass_delete, "agent": self.agent_id(),
            "model": self.declared_model(), "human": self.declared_human(),
            "responsible": self.declared_responsible(),
            "responsible_kind": self.declared_responsible_kind()});
        let response = retry_while_busy(
            || self.request("history_apply", apply.clone()),
            |response| {
                matches!(response, Err(Fail::Server { error, .. })
                    if error["details"]["reason"] == "apply_busy")
            },
            |pause| {
                err(&format!(
                    "el servidor está ocupado con otra subida: reintento en {} s\n",
                    pause.as_secs()
                ));
                std::thread::sleep(pause);
            },
        );
        let response = response.map(|mut r| {
            mark_exposed(&mut r["result"], &secrets);
            r
        });
        Some(self.finish(response, uploaded))
    }

    /// `jig git import` with the Git run here: a new project from a repository of this machine or
    /// from a URL it clones. `None` leaves it to the server: an older one.
    pub(crate) fn git_import_here(
        &self,
        project: &str,
        repo: &str,
        branch: Option<&str>,
        history: bool,
    ) -> Option<u8> {
        let ping = self.request("ping", json!({})).ok()?;
        let able = ping["result"]["capabilities"].as_array()?;
        if !able.iter().any(|c| c == "history_upload") {
            return None;
        }
        Some(self.import_from(project, repo, branch, history))
    }

    fn import_from(&self, project: &str, repo: &str, branch: Option<&str>, history: bool) -> u8 {
        let (dir, _cloned) = match std::fs::canonicalize(repo) {
            Ok(dir) => (dir, None),
            Err(_) => match remote_url(repo).and_then(|url| clone_of(&url)) {
                Ok(clone) => (clone.0.clone(), Some(clone)),
                Err(e) => return self.git_refuse(&e),
            },
        };
        let (name, sha) = match import_tip(&dir, branch) {
            Ok(tip) => tip,
            Err(e) => return self.git_refuse(&e),
        };
        let shallow = git(&dir, &["rev-parse", "--is-shallow-repository"]);
        if history && shallow.is_ok_and(|s| s == "true") {
            return self.git_refuse(
                "es un clon superficial: trae su historia entera (git fetch --unshallow)",
            );
        }
        let converted = match crate::git_history::convert(&dir, None, &sha, !history) {
            Ok(Some(converted)) => converted,
            Ok(None) => return self.git_refuse("no se pudo leer la historia del repositorio"),
            Err(e) => return self.git_refuse(&e),
        };
        let secrets = match crate::git_history::secrets(&dir, &sha) {
            Ok(secrets) => secrets,
            Err(e) => return self.git_refuse(&e),
        };
        let file = converted.file.into_bytes();
        let hash = jig_types::Hash::of(&file).to_hex();
        if let Err(code) = self.put_missing(project, true, &dir, &converted.objects, (&hash, &file))
        {
            return code;
        }
        let apply = json!({"project": project, "hash": hash, "new": true,
            "branch": name, "alone": !history, "agent": self.agent_id(),
            "model": self.declared_model(), "human": self.declared_human(),
            "responsible": self.declared_responsible(),
            "responsible_kind": self.declared_responsible_kind()});
        let response = self.request("history_apply", apply).map(|mut r| {
            mark_exposed(&mut r["result"], &secrets);
            r
        });
        self.finish(response, imported)
    }

    /// Uploads the objects of `dir` and the history file that the server does not have yet, so a
    /// cut upload goes on where it was.
    fn put_missing(
        &self,
        project: &str,
        new: bool,
        dir: &Path,
        objects: &HashMap<String, (String, &'static str)>,
        (file_hash, file): (&str, &[u8]),
    ) -> Result<(), u8> {
        let mut cat = crate::git_history::reader(dir).map_err(|e| self.git_refuse(&e))?;
        let mut hashes: Vec<&str> = objects.keys().map(String::as_str).collect();
        hashes.push(file_hash);
        for asked in hashes.chunks(ASKED) {
            let args = json!({"project": project, "new": new, "hashes": asked});
            let reply = self
                .request("history_missing", args)
                .map_err(|fail| self.report(fail))?;
            let missing = reply["result"]["missing"].as_array();
            for hash in missing.into_iter().flatten().filter_map(Value::as_str) {
                let read;
                let bytes = match objects.get(hash) {
                    Some((oid, kind)) => {
                        read = cat
                            .read_object(oid, kind)
                            .map_err(|e| self.git_refuse(&e.message))?;
                        &read[..]
                    }
                    None => file,
                };
                let mut offset = 0;
                loop {
                    let to = bytes.len().min(offset + UPLOAD_PART);
                    let part = json!({"project": project, "new": new, "hash": hash,
                        "offset": offset, "data": STANDARD.encode(&bytes[offset..to]),
                        "last": to == bytes.len()});
                    let put = self
                        .request("history_put", part)
                        .map_err(|fail| self.report(fail))?;
                    if put["result"]["stored"] == true || to == bytes.len() {
                        break;
                    }
                    offset = to;
                }
            }
        }
        Ok(())
    }

    /// `jig git upload --dry-run`: the common base of the repository and the trunk, and what each
    /// side has beyond it. Nothing is uploaded.
    fn compare_upload(&self, project: &str, dir: &Path, sha: &str) -> u8 {
        let able = self.request("ping", json!({})).is_ok_and(|r| {
            (r["result"]["capabilities"].as_array())
                .is_some_and(|c| c.iter().any(|c| c == "history_upload"))
        });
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
            match self.request(asked_of, args) {
                Ok(r) => found = Some(r["result"].clone()),
                Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => break,
                Err(fail) => return self.report(fail),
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
                "el servidor es de una versión anterior y no sabe comparar: actualízalo",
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
                let would = r["pristine"] == true || r["base"]["tx"] == r["tx"];
                json!({"project": project, "project_exists": true, "head": sha, "base": r["base"],
                    "tx": r["tx"], "commits": commits, "jig_only": r["jig_only"],
                    "would_upload": would})
            },
        );
        // As `history_upload`: nothing is converted when this history would be refused.
        if able && answer["would_upload"] == true {
            match self.preview_upload(project, dir, base, sha, found.is_none()) {
                Ok((left, kept)) => {
                    answer["excluded"] = Value::Array(left);
                    answer["kept_by_filter"] = Value::Array(kept);
                }
                Err(code) => return code,
            }
        }
        match crate::git_history::secrets(dir, sha) {
            Ok(secrets) => mark_exposed(&mut answer, &secrets),
            Err(e) => return self.git_refuse(&e),
        }
        let text = compared(&answer);
        self.git_say(answer, &text)
    }

    /// What the upload of `base..sha` would leave out, asked before anything is uploaded.
    fn preview_upload(
        &self,
        project: &str,
        dir: &Path,
        base: Option<&str>,
        sha: &str,
        new: bool,
    ) -> Result<(Vec<Value>, Vec<Value>), u8> {
        let history =
            crate::git_history::convert(dir, base, sha, false).map_err(|e| self.git_refuse(&e))?;
        let Some(history) = history else {
            return Ok((Vec::new(), Vec::new()));
        };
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
                if !rule {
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
        let batches = others.chunks(PREVIEWED);
        let none = others.is_empty().then_some(&[][..]);
        for batch in batches.chain(none) {
            // Every request carries the rule files: they decide about the others.
            let files: Vec<&Value> = rules.iter().chain(batch).collect();
            let args = json!({"project": project, "new": new, "hashes": [], "files": files});
            let reply = self
                .request("history_missing", args)
                .map_err(|fail| self.report(fail))?;
            for (key, into) in [("excluded", &mut left), ("kept_by_filter", &mut kept)] {
                for f in reply["result"][key].as_array().into_iter().flatten() {
                    if listed.insert(f["path"].to_string()) {
                        into.push(f.clone());
                    }
                }
            }
        }
        Ok((left, kept))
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
            let cache = self
                .client
                .home
                .join("git-pull")
                .join(&project)
                .join(format!("{:016x}.git", key.finish()));
            bare_repo(&cache)?;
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
            Err(e) => return self.git_refuse(&format!("no se pudo traer del remoto: {e}")),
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
            err(
                "jig: a qué repositorio se envía el código lo decide una persona, no un agente: pídele que corra en su terminal interactiva «jig git mirror set <remoto>» (sin JIG_AGENT ni --json)\n",
            );
            return EXIT_UNTRUSTED;
        }
        let project = match self.git_project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let when = when.unwrap_or("green");
        if !matches!(when, "land" | "green") {
            err("--when es land o green\n");
            return EXIT_USAGE;
        }
        let branch = branch.unwrap_or("main");
        let (config, repo) = self.mirror_files(&project);
        let checked = (|| -> Result<(String, String), String> {
            let url = remote_url(remote)?;
            bare_repo(&repo)?;
            git(
                &repo,
                &["check-ref-format", &format!("refs/heads/{branch}")],
            )
            .map_err(|_| format!("{branch}: no es un nombre de rama"))?;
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
        if !confirm(&format!(
            "El proyecto {project} se empujará a:\n  {}\n  rama {branch}, {}.\n¿Encender el espejo? [s/N] ",
            term::line(&shown),
            when_text(when)
        )) {
            err("No se cambió nada.\n");
            return EXIT_UNTRUSTED;
        }
        let saved = (|| -> Result<(), String> {
            // The cache may be further than what the new setting pushes: it only moves forward.
            std::fs::remove_dir_all(&repo).map_err(|e| e.to_string())?;
            bare_repo(&repo)?;
            git(&repo, &["remote", "add", "--", MIRROR_REMOTE, &url])?;
            let value = json!({"remote": url, "target": target, "branch": branch, "when": when});
            write_private(&config, &value)
        })();
        if let Err(e) = saved {
            return self.git_refuse(&e);
        }
        self.git_say(
            json!({"enabled": true, "target": shown, "branch": branch, "when": when}),
            &format!(
                "Espejo encendido: {project} → {shown} (rama {branch}, {}).\nLo empuja `jig git mirror run`; nunca fuerza.",
                when_text(when)
            ),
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
            &format!("Espejo apagado en {project}. El repositorio remoto no se ha tocado."),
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
                &format!("Espejo apagado en {project}."),
            );
        };
        let target = redact(c["target"].as_str().unwrap_or(""));
        let branch = c["branch"].as_str().unwrap_or("main");
        let when = c["when"].as_str().unwrap_or("green");
        let last = match c["last_tx"].as_u64() {
            Some(tx) => format!("Último empujado: @{tx}."),
            None => "Todavía no se ha empujado nada.".into(),
        };
        self.git_say(
            json!({"enabled": true, "target": target, "branch": branch, "when": when, "last_tx": c["last_tx"]}),
            &format!(
                "Espejo de {project} → {target} (rama {branch}, {}).\n{last}",
                when_text(when)
            ),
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
                &format!("Espejo apagado en {project}: no se empuja nada."),
            );
        };
        let (Some(target), Some(branch), Some(when)) = (
            c["target"].as_str().map(str::to_string),
            c["branch"].as_str().map(str::to_string),
            c["when"].as_str().map(str::to_string),
        ) else {
            return self
                .git_refuse("la configuración del espejo está incompleta: vuelve a usar set");
        };
        let now = git(
            &repo,
            &["remote", "get-url", "--push", "--all", MIRROR_REMOTE],
        );
        if now.as_deref() != Ok(target.as_str()) {
            return self.git_refuse(
                "el destino del espejo ya no es el que se confirmó (¿cambió insteadOf en tu git?): vuelve a usar jig git mirror set",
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
                    "Nada que empujar: todavía no hay verde.",
                );
            }
            Err(fail) => return self.report(fail),
        };
        let (Some(head), Some(tx)) = (result["head"].as_str(), result["tx"].as_u64()) else {
            return self.git_refuse("jigd no dijo qué confirmación empujar");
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
            return self.git_refuse(&format!(
                "el espejo no entró y no se fuerza: {e}\nSi el remoto tiene confirmaciones que jig no conoce, tráelas con jig git pull <remoto>."
            ));
        }
        c["last_tx"] = json!(tx);
        c["last_head"] = json!(head);
        if let Err(e) = write_private(&config, &c) {
            return self.git_refuse(&e);
        }
        self.git_say(
            json!({"enabled": true, "pushed": true, "tx": tx, "head": head}),
            &format!("Espejo al día: @{tx} en {}.", redact(&target)),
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
            "el espejo no entró y no se fuerza: el remoto tiene confirmaciones que jig no conoce. Tráelas con jig git pull <remoto>.".to_string()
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

fn when_text(when: &str) -> &'static str {
    match when {
        "land" => "hasta el último cambio que entró",
        _ => "solo hasta el último verde",
    }
}

fn read_config(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes the setting for its owner only: a URL may carry a token.
fn write_private(path: &Path, value: &Value) -> Result<(), String> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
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
    use super::{redact, remote_url};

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
