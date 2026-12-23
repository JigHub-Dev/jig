//! `jig git export` of a project of another machine's server: its history comes in pieces
//! (`git_bundle`) and this machine's `git` writes the repository `jigd` would have written.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use jig_types::{Hash, RelPath};
use serde_json::{Value, json};

use crate::git_cmd::git;
use crate::term::{self, err};
use crate::{App, EXIT_OTHER, EXIT_RETRY, Fail, render, render_verify};

const MAIN: &str = "refs/heads/main";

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
const PATIENCE: Duration = Duration::from_secs(1800);

/// Asks until the answer is not "come back later", waiting what the server says.
fn patient(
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
                wait(error["message"].as_str().unwrap_or("ocupado"), pause);
                waited += pause;
            }
            other => return other,
        }
    }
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
            return Err(format!(
                "{} no está vacío y no es un repositorio Git: usa una carpeta nueva",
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
                err(&format!("jig git export: {}\n", term::line(&message)));
                code
            }
            Err(Stop::Server(Fail::Server { error, response })) => {
                let reason = error["details"]["reason"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let why = match reason.as_str() {
                    "private_paths" | "private_content" => reason.as_str(),
                    "access" | "scope" => "sin acceso",
                    _ => return self.report(Fail::Server { error, response }),
                };
                let code = render::error(&error).1;
                if self.cli.json {
                    term::out(&format!("{response}\n"));
                } else {
                    err(&format!(
                        "jig git export: rechazado ({why}): {}\n",
                        term::line(error["message"].as_str().unwrap_or(""))
                    ));
                    for path in error["details"]["paths"].as_array().into_iter().flatten() {
                        err(&format!("  {}\n", term::line(path.as_str().unwrap_or(""))));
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
                    Stop::from(format!(
                        "contra un servidor remoto el cambio se da por número (@N), no {t}"
                    ))
                })
            })
            .transpose()?;
        if push.is_some_and(|r| r.starts_with('-')) {
            return Err("el remoto no puede empezar por '-'".to_string().into());
        }
        let found = look(dest)?;
        // A busy server is waited for, and the same piece is asked again: what arrived stays.
        let ask = |args: Value| -> Result<Value, Stop> {
            let reply = patient(
                || self.request("git_bundle", args.clone()),
                |why, wait| {
                    err(&format!("jig git export: {}\n", term::line(why)));
                    std::thread::sleep(wait);
                },
            )
            .map_err(Stop::Server)?;
            Ok(reply["result"].clone())
        };
        let first = ask(json!({"project": project, "base": found.done}))?;
        let tip = first["tip"].as_u64().unwrap_or(0);
        let target = wanted.unwrap_or(tip);
        if target == 0 || target > tip {
            return Err(format!("@{target} no existe; el tronco llega a @{tip}").into());
        }
        if found.done > 0 && first["base_commit"].as_str() != found.head.as_deref() {
            return Err(format!(
                "la rama main de {} no es un espejo de este proyecto (no coincide con el tronco)",
                dest.display()
            )
            .into());
        }
        if found.done > target {
            return Err(format!(
                "el espejo ya llega a @{}, más allá de @{target}: un espejo solo avanza (usa una carpeta nueva)",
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
                    .map_err(|e| format!("un trozo de la descarga no se entiende: {e}"))?;
                let stuck = got.is_empty();
                bytes.extend(got);
                if piece["eof"] == true || stuck {
                    break;
                }
                piece = ask(json!({
                    "project": project, "base": found.done, "tip": tip, "offset": bytes.len(),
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
                "la descarga llegó incompleta o cambiada: repite la orden".to_string(),
                EXIT_RETRY,
            ));
        }

        let last = first["head_commit"].as_str().unwrap_or("");
        let at = |n: u64| {
            git(
                dest,
                &["rev-parse", "--verify", &format!("{last}~{}", tip - n)],
            )
        };
        let bare = found.bare;
        let had_dir = dest.exists();
        // A repository that could not be written whole is not left behind.
        let written = (|| -> Result<String, Stop> {
            if !found.exists {
                std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
                git(dest, &["init", "-q"])?;
                git(dest, &["symbolic-ref", "HEAD", MAIN])?;
            }
            if size > 0 {
                let git_dir = PathBuf::from(git(dest, &["rev-parse", "--absolute-git-dir"])?);
                let file = git_dir.join("jig-download.bundle");
                std::fs::write(&file, &bytes).map_err(|e| format!("{}: {e}", file.display()))?;
                let fetched = git(dest, &["fetch", "-q", &file.to_string_lossy(), MAIN]);
                let _ = std::fs::remove_file(&file);
                fetched?;
            }
            let head = at(target)?;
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
            Ok(head)
        })();
        let head = match written {
            Ok(head) => head,
            Err(stop) => {
                if !found.exists {
                    let _ = if had_dir {
                        std::fs::remove_dir_all(dest.join(".git"))
                    } else {
                        std::fs::remove_dir_all(dest)
                    };
                }
                return Err(stop);
            }
        };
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
