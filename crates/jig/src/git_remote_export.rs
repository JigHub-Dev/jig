// lang:file
//! `jig git export` of a project of another machine's server: its history comes in pieces
//! (`git_bundle`) and this machine's `git` writes the repository `jigd` would have written.
//! The server sends SHA-1 names: for a repository with SHA-256 ones this machine's `git` writes
//! the commits again (see [`to_sha256`], which `git-remote-jig` uses too).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use base64::Engine;
use jig_git::{ObjectFormat, in_repo};
use jig_types::{Hash, RelPath};
use serde_json::{Value, json};

use crate::git_cmd::{bare_repo, format_of, git};
use crate::term::{self, err};
use crate::{App, EXIT_OTHER, EXIT_RETRY, Fail, render, render_verify, style};
use jig_types::{msg, tr};

const MAIN: &str = "refs/heads/main";

fn not_exported() -> String {
    style::bad(msg!(es: "No exportado", en: "Not exported").get())
}

/// Why the export stopped.
enum Stop {
    /// The server said no.
    Server(Fail),
    /// Said here, with the exit code.
    Here(String, u8),
}

impl From<String> for Stop {
    fn from(message: String) -> Stop {
        Stop::Here(message, EXIT_OTHER)
    }
}

/// The longest one piece is asked for while the server says it is busy.
pub(crate) const PATIENCE: Duration = Duration::from_secs(1800);

/// Asks until the answer is not "come back later", waiting what the server says.
pub(crate) fn patient(
    mut ask: impl FnMut() -> Result<Value, Fail>,
    mut wait: impl FnMut(&str, Duration),
) -> Result<Value, Fail> {
    let mut waited = Duration::ZERO;
    loop {
        match ask() {
            Err(Fail::Server { error, response }) if waited < PATIENCE => {
                let Some(after) = error["details"]["retry_after_s"].as_u64() else {
                    return Err(Fail::Server { error, response });
                };
                let pause = Duration::from_secs(after.clamp(1, 120));
                wait(
                    error["message"]
                        .as_str()
                        .unwrap_or(msg!(es: "ocupado", en: "busy").get()),
                    pause,
                );
                waited += pause;
            }
            other => return other,
        }
    }
}

/// A `git` in the bare repository `dir`, whatever repository the environment points at.
fn plumbing(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    in_repo(&mut cmd, dir);
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Brings `main` of the SHA-256 bare repository `dest`, made if it is not there, up to that of the
/// SHA-1 one `source`, and answers its head. `fast-export` of the one goes into `fast-import` of the
/// other: the same commits, so they get the names the server gives its own SHA-256 mirror. Only
/// what is new is written; a `source` that was made again is converted from the start.
pub(crate) fn to_sha256(source: &Path, dest: &Path) -> Result<String, String> {
    let lock = dest.with_extension("lock");
    let said = |e: std::io::Error| format!("{}: {e}", lock.display());
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(said)?;
    }
    let held = std::fs::File::create(&lock).map_err(said)?;
    // Two at once would not agree on what each has written.
    if !jig_fs::lock_exclusive_within(&held, PATIENCE).map_err(said)? {
        return Err(msg!(es: "otro git está convirtiendo este espejo: repite la orden", en: "another git is converting this mirror: run the command again").get().into());
    }
    convert(source, dest).or_else(|_| {
        let _ = std::fs::remove_dir_all(dest);
        convert(source, dest)
    })
}

fn convert(source: &Path, dest: &Path) -> Result<String, String> {
    bare_repo(dest, ObjectFormat::Sha256)?;
    // Which commit of each side is which, kept so that the next time only the new ones go.
    let marks = |name: &str| (dest.join(name), dest.join(format!("{name}.new")));
    let ((from, new_from), (to, new_to)) = (marks("jig-marks-from"), marks("jig-marks-to"));
    let known = from.is_file() && to.is_file();
    let failed = |what: &str, why: &str| tr!(es: "no se pudo pasar el espejo a SHA-256 (git {what}): {why}", en: "the mirror could not be turned into SHA-256 (git {what}): {why}");
    let mut export = plumbing(source);
    export
        .args(["fast-export", "--reencode=no", "--use-done-feature"])
        .arg(format!("--export-marks={}", new_from.display()))
        .stderr(Stdio::null());
    let mut import = plumbing(dest);
    // As the mirror: where `core.ignorecase` is set, a rename that only changes case would be lost.
    import
        .args(["-c", "core.ignorecase=false", "fast-import", "--quiet"])
        .args(["--done", "--force"])
        .arg(format!("--export-marks={}", new_to.display()));
    if known {
        export.arg(format!("--import-marks={}", from.display()));
        import.arg(format!("--import-marks={}", to.display()));
    }
    export.arg(MAIN);
    let mut writing = export
        .spawn()
        .map_err(|e| failed("fast-export", &e.to_string()))?;
    import.stdin(writing.stdout.take().expect("stdout was piped"));
    let imported = import.output();
    // Its end of the pipe goes with it: an import that stopped early must not leave the export
    // waiting.
    drop(import);
    let exported = writing
        .wait()
        .map_err(|e| failed("fast-export", &e.to_string()))?;
    let imported = imported.map_err(|e| failed("fast-import", &e.to_string()))?;
    if !imported.status.success() {
        let why = String::from_utf8_lossy(&imported.stderr);
        return Err(failed("fast-import", why.trim()));
    }
    if !exported.success() {
        return Err(failed("fast-export", &exported.to_string()));
    }
    for (new, kept) in [(&new_from, &from), (&new_to, &to)] {
        std::fs::rename(new, kept).map_err(|e| format!("{}: {e}", kept.display()))?;
    }
    let count = |dir: &Path| git(dir, &["rev-list", "--count", MAIN]);
    if count(source)? != count(dest)? {
        return Err(failed("rev-list", msg!(es: "no quedaron las mismas confirmaciones", en: "it did not end with the same commits").get()));
    }
    git(
        dest,
        &["rev-parse", "--verify", &format!("{MAIN}^{{commit}}")],
    )
}

/// The repository at the destination, as it was found.
struct Found {
    exists: bool,
    bare: bool,
    /// The changes its `main` holds, and its commit.
    done: u64,
    head: Option<String>,
}

fn look(dest: &Path) -> Result<Found, Stop> {
    let work = dest.join(".git").exists();
    let bare = !work && dest.join("HEAD").is_file() && dest.join("objects").is_dir();
    if !work && !bare {
        let used = match std::fs::read_dir(dest) {
            Ok(mut entries) => entries.next().is_some(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(format!("{}: {e}", dest.display()).into()),
        };
        if used {
            return Err(tr!(es: "{} no está vacío y no es un repositorio Git: usa una carpeta nueva", en: "{} is not empty and is not a Git repository: use a new folder",
                dest.display()
            )
            .into());
        }
        return Ok(Found {
            exists: false,
            bare: false,
            done: 0,
            head: None,
        });
    }
    let head = git(
        dest,
        &["rev-parse", "-q", "--verify", "refs/heads/main^{commit}"],
    )
    .ok();
    let done = match &head {
        Some(sha) => git(dest, &["rev-list", "--count", sha])?
            .parse()
            .unwrap_or(0),
        None => 0,
    };
    Ok(Found {
        exists: true,
        bare,
        done,
        head,
    })
}

/// Brings the SHA-1 history of the bundle `file` into the SHA-256 repository `dest`; its head there.
/// The work is done in the folder `work`, which it removes.
fn fetch_turned(dest: &Path, file: &Path, work: &Path) -> Result<String, String> {
    let _ = std::fs::remove_dir_all(work);
    let head = fetch_turned_in(dest, file, work);
    let _ = std::fs::remove_dir_all(work);
    head
}

fn fetch_turned_in(dest: &Path, file: &Path, work: &Path) -> Result<String, String> {
    let (old, new) = (work.join("sha1.git"), work.join("sha256.git"));
    bare_repo(&old, ObjectFormat::Sha1)?;
    let spec = format!("{MAIN}:{MAIN}");
    git(&old, &["fetch", "-q", &file.to_string_lossy(), &spec])?;
    let head = to_sha256(&old, &new)?;
    git(dest, &["fetch", "-q", &new.to_string_lossy(), MAIN])?;
    Ok(head)
}

impl App {
    pub(crate) fn remote_git_export(
        &self,
        project: &str,
        tx: Option<&str>,
        dest: &Path,
        push: Option<&str>,
    ) -> u8 {
        match self.download_history(project, tx, dest, push) {
            Ok(result) => self.finish(
                Ok(json!({"ok": true, "result": result})),
                render_verify::git_export,
            ),
            Err(Stop::Here(message, code)) => {
                err(&style::head(not_exported(), &term::line(&message)));
                code
            }
            Err(Stop::Server(Fail::Server { error, response })) => {
                let reason = error["details"]["reason"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let why = match reason.as_str() {
                    "private_paths" | "private_content" => reason.as_str(),
                    "access" | "scope" => msg!(es: "sin acceso", en: "no access").get(),
                    _ => return self.report(Fail::Server { error, response }),
                };
                let code = render::error(&error).1;
                if self.cli.json {
                    term::out(&format!("{response}\n"));
                } else {
                    err(&style::head(
                        not_exported(),
                        &tr!(es: "rechazado ({why}): {}", en: "rejected ({why}): {}",
                            term::line(error["message"].as_str().unwrap_or(""))
                        ),
                    ));
                    for path in error["details"]["paths"].as_array().into_iter().flatten() {
                        err(&style::plain(&term::line(path.as_str().unwrap_or(""))));
                    }
                }
                code
            }
            Err(Stop::Server(fail)) => self.report(fail),
        }
    }

    fn download_history(
        &self,
        project: &str,
        tx: Option<&str>,
        dest: &Path,
        push: Option<&str>,
    ) -> Result<Value, Stop> {
        let wanted = tx
            .map(|t| {
                t.trim_start_matches('@').parse::<u64>().map_err(|_| {
                    Stop::from(tr!(es: "contra un servidor remoto el cambio se da por número (@N), no {t}", en: "against a remote server a change is given by number (@N), not {t}"
                    ))
                })
            })
            .transpose()?;
        if push.is_some_and(|r| r.starts_with('-')) {
            return Err(msg!(es: "el remoto no puede empezar por '-'", en: "the remote cannot start with '-'").get().to_string().into());
        }
        let found = look(dest)?;
        // A busy server is waited for, and the same piece is asked again: what arrived stays.
        let ask = |args: Value| -> Result<Value, Stop> {
            let reply = patient(
                || self.request("git_bundle", args.clone()),
                |why, wait| {
                    let word = msg!(es: "Esperando", en: "Waiting").get();
                    err(&style::head(style::good(word), &term::line(why)));
                    std::thread::sleep(wait);
                },
            )
            .map_err(Stop::Server)?;
            Ok(reply["result"].clone())
        };
        // A repository keeps its object format; a new one takes that of where it will be pushed.
        let format = match (found.exists, push) {
            (true, _) => jig_git::object_format(plumbing(dest)).map_err(|e| e.message)?,
            (false, Some(remote)) => format_of(remote)?,
            (false, None) => ObjectFormat::Sha1,
        };
        // What has SHA-256 names is written here from the whole history.
        let turned = format == ObjectFormat::Sha256;
        let base = if turned { 0 } else { found.done };
        let first = ask(json!({"project": project, "base": base}))?;
        let tip = first["tip"].as_u64().unwrap_or(0);
        let target = wanted.unwrap_or(tip);
        if target == 0 || target > tip {
            return Err(tr!(es: "@{target} no existe; el tronco llega a @{tip}", en: "@{target} does not exist; the trunk reaches @{tip}").into());
        }
        let foreign = || -> Stop {
            let message = tr!(es: "la rama main de {} no es un espejo de este proyecto (no coincide con el tronco)", en: "the main branch of {} is not a mirror of this project (it does not match the trunk)",
                dest.display()
            );
            if self.cli.json {
                crate::json_error(
                    "Conflict",
                    &tr!(es: "jig git export: {message}", en: "jig git export: {message}"),
                    json!({"reason": "not_a_mirror"}),
                );
            }
            message.into()
        };
        if !turned && found.done > 0 && first["base_commit"].as_str() != found.head.as_deref() {
            return Err(foreign());
        }
        if found.done > target {
            return Err(tr!(es: "el espejo ya llega a @{}, más allá de @{target}: un espejo solo avanza (usa una carpeta nueva)", en: "the mirror already reaches @{}, past @{target}: a mirror only moves forward (use a new folder)",
                found.done
            )
            .into());
        }

        let size = first["size"].as_u64().unwrap_or(0);
        let mut bytes = Vec::new();
        let mut piece = first.clone();
        if size > 0 {
            loop {
                let content = piece["content_base64"].as_str().unwrap_or("");
                let got = base64::engine::general_purpose::STANDARD
                    .decode(content)
                    .map_err(|e| tr!(es: "un trozo de la descarga no se entiende: {e}", en: "a piece of the download cannot be read: {e}"))?;
                let stuck = got.is_empty();
                bytes.extend(got);
                if piece["eof"] == true || stuck {
                    break;
                }
                piece = ask(json!({
                    "project": project, "base": base, "tip": tip, "offset": bytes.len(),
                }))?;
                if piece["hash"] != first["hash"] {
                    break;
                }
            }
        }
        if size > 0
            && (bytes.len() as u64 != size
                || Some(Hash::of(&bytes).to_hex().as_str()) != first["hash"].as_str())
        {
            return Err(Stop::Here(
                msg!(es: "la descarga llegó incompleta o cambiada: repite la orden", en: "the download arrived incomplete or changed: run the command again").get().to_string(),
                EXIT_RETRY,
            ));
        }

        let bare = found.bare;
        if !found.exists {
            std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            let mut init = Command::new("git");
            in_repo(&mut init, dest);
            jig_git::init_args(&mut init, format, false);
            init.arg(".")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE");
            jig_git::run_git(init, "init").map_err(|e| e.message)?;
            git(dest, &["symbolic-ref", "HEAD", MAIN])?;
        }
        let mut last = first["head_commit"].as_str().unwrap_or("").to_string();
        if size > 0 {
            let git_dir = PathBuf::from(git(dest, &["rev-parse", "--absolute-git-dir"])?);
            let file = git_dir.join("jig-download.bundle");
            std::fs::write(&file, &bytes).map_err(|e| format!("{}: {e}", file.display()))?;
            let fetched = match turned {
                false => git(dest, &["fetch", "-q", &file.to_string_lossy(), MAIN]).map(|_| ()),
                true => {
                    fetch_turned(dest, &file, &git_dir.join("jig-convert")).map(|head| last = head)
                }
            };
            let _ = std::fs::remove_file(&file);
            fetched?;
        }
        let at = |n: u64| {
            git(
                dest,
                &["rev-parse", "--verify", &format!("{last}~{}", tip - n)],
            )
        };
        let head = at(target)?;
        if turned && found.done > 0 && found.head.as_deref() != Some(at(found.done)?.as_str()) {
            return Err(foreign());
        }
        if found.done < target {
            if !bare {
                // The checkout would put two such names into one file.
                let listed = git(dest, &["ls-tree", "-r", "-z", "--name-only", &head])?;
                let paths: Vec<RelPath> = listed
                    .split('\0')
                    .filter_map(|p| RelPath::new(p).ok())
                    .collect();
                let pairs = jig_types::same_key_pairs(paths.iter());
                if let Some((a, b)) =
                    jig_fs::merged_by_disk(dest, pairs).map_err(|e| e.to_string())?
                {
                    return Err(jig_types::merged_on_disk(a, b).message.into());
                }
            }
            git(dest, &["update-ref", MAIN, &head])?;
            if !bare {
                git(dest, &["reset", "-q", "--hard", MAIN])?;
            }
        }
        let mut tagged = Vec::new();
        for tag in first["tags"].as_array().into_iter().flatten() {
            let (Some(name), Some(n)) = (tag["ref"].as_str(), tag["tx"].as_u64()) else {
                continue;
            };
            if name.starts_with("refs/tags/") && (1..=target).contains(&n) {
                git(dest, &["update-ref", name, &at(n)?])?;
                tagged.push(name.to_string());
            }
        }
        if let Some(remote) = push {
            git(
                dest,
                &["push", "-q", "--", remote, &format!("{MAIN}:{MAIN}")],
            )?;
        }
        Ok(json!({
            "project": project,
            "dest": dest,
            "from_tx": found.done,
            "tx": target,
            "commits": target - found.done,
            "head": head,
            "bare": bare,
            "pushed": push,
            "markers": tagged,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_server_is_waited_for_and_asked_again() {
        let busy = || Fail::Server {
            error: json!({"code": "Busy", "message": "ocupado", "details": {"retry_after_s": 7}}),
            response: Value::Null,
        };
        let mut answers = vec![Ok(json!({"ok": true})), Err(busy()), Err(busy())];
        let mut waits = Vec::new();
        let reply = patient(|| answers.pop().unwrap(), |_, d| waits.push(d.as_secs()));
        assert!(reply.is_ok());
        assert_eq!(waits, [7, 7]);
    }
}
