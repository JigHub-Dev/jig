// lang:file
//! `git-remote-jig`: the Git remote helper for URLs `jig::<project>`.
//!
//! Git starts it as `git-remote-jig <remote> <jig::project>` and talks to it on stdin/stdout (see
//! `git help gitremote-helpers`). It is this same binary under another name (a symlink called
//! `git-remote-jig`), so it needs nothing else installed.
//!
//! * `list`: asks `jigd` to bring its bare Git mirror of the trunk up to date (`git_mirror`) and
//!   advertises its `main`. The mirror has SHA-1 names: for a repository with SHA-256 ones it is
//!   first written again with those (`to_sha256`, kept in the home and brought up to date).
//! * `fetch`: `git fetch` from that mirror into the repository Git is working in; the mirror is
//!   deterministic, so what comes back is the same commits every time and fetches are incremental.
//! * `push`: only `main`, only fast-forwards over the head `list` showed. `jigd` replays the new
//!   commits as `land`s (`git_push`); a refusal travels back as the reason Git prints.

use crate::Fail;
use crate::git_remote_export::{patient, to_sha256};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use jig_git::ObjectFormat;
use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::discover::{default_home, explicit_home};
use jig_types::{msg, tr};

const MAIN: &str = "refs/heads/main";

struct Helper {
    client: Client,
    project: String,
    /// What `list` showed: the mirror's path and head.
    mirror: Option<(PathBuf, String)>,
    /// Git asked to be told the object format of the references.
    tell_format: bool,
}

/// The object format of the repository Git is working in; SHA-1 outside of one.
fn local_format() -> ObjectFormat {
    let mut cmd = Command::new("git");
    cmd.stdin(Stdio::null());
    jig_git::object_format(cmd).unwrap_or_default()
}

fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn complain(text: &str) {
    crate::err(
        &tr!(es: "git-remote-jig: {}\n", en: "git-remote-jig: {}\n", crate::term::line(text)),
    );
}

/// The line about the last pushed commit that entered untested; empty when all of them were checked.
fn push_unchecked(r: &Value) -> String {
    r["entered"]
        .as_array()
        .into_iter()
        .flatten()
        .rfind(|c| c["checked"] == false)
        .map(|c| crate::render::unchecked_line(c).trim_end().to_string())
        .unwrap_or_default()
}

/// One line of a reason, safe for the `error <ref> <why>` reply.
fn one_line(text: &str) -> String {
    crate::term::line(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

impl Helper {
    fn call(&self, op: &str, args: Value) -> Result<Value, String> {
        let reply = patient(
            || {
                let response = (self.client.call(&new_request_id(), op, args.clone()))
                    .map_err(|u| Fail::Down(tr!(es: "no se pudo hablar con jigd: {}", en: "could not talk to jigd: {}", u.0)))?;
                if response["ok"] == true {
                    return Ok(response);
                }
                Err(Fail::Server {
                    error: response["error"].clone(),
                    response,
                })
            },
            |_, pause| {
                crate::err(msg!(es: "el servidor está ocupado: se vuelve a pedir\n", en: "the server is busy: asking again\n").get());
                std::thread::sleep(pause);
            },
        );
        match reply {
            Ok(response) => Ok(response["result"].clone()),
            Err(Fail::Server { error, .. }) => Err(error["message"]
                .as_str()
                .unwrap_or(
                    msg!(es: "error desconocido de jigd", en: "unknown error from jigd").get(),
                )
                .to_string()),
            Err(Fail::Down(why)) => Err(why),
        }
    }

    fn mirror(&mut self) -> Result<(PathBuf, String), String> {
        let r = self.call("git_mirror", json!({"project": self.project, "sync": true}))?;
        let path = PathBuf::from(
            r["path"]
                .as_str()
                .ok_or(msg!(es: "jigd no dijo dónde está el espejo", en: "jigd did not say where the mirror is").get())?,
        );
        let head = r["head_commit"].as_str().unwrap_or("").to_string();
        let (path, head) = match local_format() {
            ObjectFormat::Sha1 => (path, head),
            ObjectFormat::Sha256 => {
                let mut key = DefaultHasher::new();
                self.project.hash(&mut key);
                let turned = (self.client.home.join("git-remote"))
                    .join(format!("{:016x}-sha256.git", key.finish()));
                let head = to_sha256(&path, &turned)?;
                (turned, head)
            }
        };
        self.mirror = Some((path.clone(), head.clone()));
        Ok((path, head))
    }

    fn list(&mut self) -> Result<(), String> {
        let (_, head) = self.mirror()?;
        let format = match self.tell_format {
            true => format!(":object-format {}\n", ObjectFormat::of_id(&head).name()),
            false => String::new(),
        };
        say(&format!("{format}{head} {MAIN}\n@{MAIN} HEAD\n\n"));
        Ok(())
    }

    fn fetch(&mut self) -> Result<(), String> {
        let (path, _) = match &self.mirror {
            Some(m) => m.clone(),
            None => self.mirror()?,
        };
        let out = Command::new("git")
            .args(["fetch", "-q", "--no-tags", "--no-write-fetch-head"])
            .arg(&path)
            .arg(MAIN)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"))?;
        if !out.status.success() {
            return Err(
                tr!(es: "git fetch del espejo falló: {}", en: "git fetch of the mirror failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            );
        }
        Ok(())
    }

    fn git_line(args: &[&str]) -> Result<String, String> {
        let out = Command::new("git")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| tr!(es: "no se pudo ejecutar git ({e})", en: "could not run git ({e})"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Pushes one refspec; the reply line for Git.
    fn push_one(&mut self, spec: &str) -> String {
        let spec = spec.trim_start_matches('+');
        let Some((src, dst)) = spec.split_once(':') else {
            return tr!(es: "error {spec} refspec ilegible", en: "error {spec} unreadable refspec");
        };
        if dst != MAIN {
            return tr!(es: "error {dst} un proyecto de jig solo tiene la rama main (git push <remoto> <rama>:main)", en: "error {dst} a jig project only has the main branch (git push <remote> <branch>:main)"
            );
        }
        if src.is_empty() {
            return tr!(es: "error {dst} main no se puede borrar", en: "error {dst} main cannot be deleted");
        }
        let prepared = (|| -> Result<(String, String, String), String> {
            let sha = Self::git_line(&["rev-parse", "--verify", &format!("{src}^{{commit}}")])?;
            let gitdir = Self::git_line(&["rev-parse", "--absolute-git-dir"])?;
            let base = match &self.mirror {
                Some((_, head)) => head.clone(),
                None => self.mirror()?.1,
            };
            Ok((sha, gitdir, base))
        })();
        let (sha, gitdir, base) = match prepared {
            Ok(p) => p,
            Err(e) => return tr!(es: "error {dst} {}", en: "error {dst} {}", one_line(&e)),
        };
        match self.call(
            "git_push",
            json!({"project": self.project, "gitdir": gitdir, "sha": sha, "base": base}),
        ) {
            Ok(r) => {
                let n = r["commits"].as_u64().unwrap_or(0);
                if n == 0 {
                    complain(msg!(es: "nada que empujar: el tronco ya tiene esa confirmación", en: "nothing to push: the trunk already has that commit").get());
                } else {
                    complain(
                        &tr!(es: "{n} confirmaciones entraron al tronco (ahora @{})", en: "{n} commits landed in the trunk (now @{})",
                            r["tx"]
                        ),
                    );
                }
                let unchecked = push_unchecked(&r);
                if !unchecked.is_empty() {
                    complain(&unchecked);
                }
                if r["same_head"] == false {
                    complain(
                        msg!(es: "aviso: el tronco guardó una versión distinta de la que empujaste (unión con otros cambios o confirmaciones sin cambios); haz git fetch", en: "warning: the trunk kept a version different from the one you pushed (merged with other changes, or commits without changes); run git fetch").get(),
                    );
                }
                if let Some(head) = r["head"].as_str() {
                    self.mirror = self.mirror.take().map(|(p, _)| (p, head.to_string()));
                }
                format!("ok {dst}")
            }
            Err(e) => {
                complain(&e);
                tr!(es: "error {dst} {}", en: "error {dst} {}", one_line(&e))
            }
        }
    }
}

/// Runs the helper; `args` are Git's (`<remote> <url>`). The exit code of the process.
pub fn run(args: &[String]) -> u8 {
    let Some(url) = args.get(1).or(args.first()) else {
        complain(msg!(es: "uso: git-remote-jig <remoto> jig::<proyecto>", en: "usage: git-remote-jig <remote> jig::<project>").get());
        return 2;
    };
    let project = url
        .trim_start_matches("jig::")
        .trim_start_matches("jig://")
        .trim_matches('/')
        .to_string();
    if project.is_empty() {
        complain(
            msg!(es: "la URL debe ser jig::<proyecto>", en: "the URL must be jig::<project>").get(),
        );
        return 2;
    }
    let Some(home) = explicit_home(None).or_else(|| default_home(None)) else {
        complain(
            msg!(es: "no se pudo determinar JIG_HOME", en: "could not determine JIG_HOME").get(),
        );
        return 2;
    };
    let mut helper = Helper {
        client: Client {
            socket: jig_fs::socket_path(&home),
            home,
            autostart: !std::env::var_os("JIG_NO_AUTOSTART").is_some_and(|v| !v.is_empty()),
            remote: None,
            upstream: None,
        },
        project,
        mirror: None,
        tell_format: false,
    };
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    while let Some(Ok(line)) = lines.next() {
        let line = line.trim_end().to_string();
        if line.is_empty() {
            continue;
        }
        let (cmd, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match cmd {
            "capabilities" => say("fetch\npush\noption\nobject-format\n\n"),
            "option" if rest.split(' ').next() == Some("object-format") => {
                helper.tell_format = true;
                say("ok\n");
            }
            "option" => say("unsupported\n"),
            "list" => {
                if let Err(e) = helper.list() {
                    complain(&e);
                    return 1;
                }
            }
            "fetch" => {
                // A batch: `fetch <sha> <ref>` lines up to a blank line; one fetch serves them all.
                let _ = rest;
                for l in lines.by_ref() {
                    match l {
                        Ok(l) if l.trim().is_empty() => break,
                        Ok(_) => {}
                        Err(_) => return 1,
                    }
                }
                if let Err(e) = helper.fetch() {
                    complain(&e);
                    return 1;
                }
                say("\n");
            }
            "push" => {
                let mut specs = vec![rest.to_string()];
                for l in lines.by_ref() {
                    match l {
                        Ok(l) if l.trim().is_empty() => break,
                        Ok(l) => {
                            if let Some(spec) = l.strip_prefix("push ") {
                                specs.push(spec.to_string());
                            }
                        }
                        Err(_) => return 1,
                    }
                }
                let mut reply = String::new();
                for spec in &specs {
                    let line = helper.push_one(spec);
                    reply.push_str(&line);
                    reply.push('\n');
                }
                reply.push('\n');
                say(&reply);
            }
            other => {
                complain(
                    &tr!(es: "orden desconocida de git: {other}", en: "unknown git command: {other}"),
                );
                say("unsupported\n");
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_push_says_which_commit_entered_untested() {
        let r = json!({"entered": [
            {"commit": "a", "tx": 4, "checked": false, "check_skipped": "host_only"},
            {"commit": "b", "tx": null, "skipped": "sin cambios"},
        ]});
        assert_eq!(
            push_unchecked(&r),
            "Entró @4 sin probar: este servidor no ejecuta pruebas; las corre un runner."
        );
        assert_eq!(
            push_unchecked(&json!({"entered": [{"tx": 4, "checked": true}]})),
            ""
        );
    }
}
