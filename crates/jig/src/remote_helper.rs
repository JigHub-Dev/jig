//! `git-remote-jig`: the Git remote helper for URLs `jig::<project>`.
//!
//! Git starts it as `git-remote-jig <remote> <jig::project>` and talks to it on stdin/stdout (see
//! `git help gitremote-helpers`). It is this same binary under another name (a symlink called
//! `git-remote-jig`), so it needs nothing else installed.
//!
//! * `list`: asks `jigd` to bring its bare Git mirror of the trunk up to date (`git_mirror`) and
//!   advertises its `main`.
//! * `fetch`: `git fetch` from that mirror into the repository Git is working in; the mirror is
//!   deterministic, so what comes back is the same commits every time and fetches are incremental.
//! * `push`: only `main`, only fast-forwards over the head `list` showed. `jigd` replays the new
//!   commits as `land`s (`git_push`); a refusal travels back as the reason Git prints.

use crate::git_remote_export::PATIENCE;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::{Client, new_request_id};
use crate::discover::{default_home, explicit_home};

const MAIN: &str = "refs/heads/main";

struct Helper {
    client: Client,
    project: String,
    /// What `list` showed: the mirror's path and head.
    mirror: Option<(PathBuf, String)>,
}

fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

fn complain(text: &str) {
    crate::err(&format!("git-remote-jig: {}\n", crate::term::line(text)));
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

/// Asks again while the answer says to come back: a busy server is waited for, as `git export`
/// waits for it.
fn waiting(
    mut ask: impl FnMut() -> Result<Value, String>,
    mut wait: impl FnMut(Duration),
) -> Result<Value, String> {
    let mut waited = Duration::ZERO;
    loop {
        let response = ask()?;
        match response["error"]["details"]["retry_after_s"].as_u64() {
            Some(after) if waited < PATIENCE => {
                let pause = Duration::from_secs(after.clamp(1, 120));
                crate::err("el servidor está ocupado: se vuelve a pedir\n");
                wait(pause);
                waited += pause;
            }
            _ => return Ok(response),
        }
    }
}

impl Helper {
    fn call(&self, op: &str, args: Value) -> Result<Value, String> {
        let response = waiting(
            || {
                self.client
                    .call(&new_request_id(), op, args.clone())
                    .map_err(|u| format!("no se pudo hablar con jigd: {}", u.0))
            },
            std::thread::sleep,
        )?;
        if response["ok"] == true {
            Ok(response["result"].clone())
        } else {
            Err(response["error"]["message"]
                .as_str()
                .unwrap_or("error desconocido de jigd")
                .to_string())
        }
    }

    fn mirror(&mut self) -> Result<(PathBuf, String), String> {
        let r = self.call("git_mirror", json!({"project": self.project, "sync": true}))?;
        let path = PathBuf::from(
            r["path"]
                .as_str()
                .ok_or("jigd no dijo dónde está el espejo")?,
        );
        let head = r["head_commit"].as_str().unwrap_or("").to_string();
        self.mirror = Some((path.clone(), head.clone()));
        Ok((path, head))
    }

    fn list(&mut self) -> Result<(), String> {
        let (_, head) = self.mirror()?;
        say(&format!("{head} {MAIN}\n@{MAIN} HEAD\n\n"));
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
            .map_err(|e| format!("no se pudo ejecutar git ({e})"))?;
        if !out.status.success() {
            return Err(format!(
                "git fetch del espejo falló: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    fn git_line(args: &[&str]) -> Result<String, String> {
        let out = Command::new("git")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("no se pudo ejecutar git ({e})"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Pushes one refspec; the reply line for Git.
    fn push_one(&mut self, spec: &str) -> String {
        let spec = spec.trim_start_matches('+');
        let Some((src, dst)) = spec.split_once(':') else {
            return format!("error {spec} refspec ilegible");
        };
        if dst != MAIN {
            return format!(
                "error {dst} un proyecto de jig solo tiene la rama main (git push <remoto> <rama>:main)"
            );
        }
        if src.is_empty() {
            return format!("error {dst} main no se puede borrar");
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
            Err(e) => return format!("error {dst} {}", one_line(&e)),
        };
        match self.call(
            "git_push",
            json!({"project": self.project, "gitdir": gitdir, "sha": sha, "base": base}),
        ) {
            Ok(r) => {
                let n = r["commits"].as_u64().unwrap_or(0);
                if n == 0 {
                    complain("nada que empujar: el tronco ya tiene esa confirmación");
                } else {
                    complain(&format!(
                        "{n} confirmaciones entraron al tronco (ahora @{})",
                        r["tx"]
                    ));
                }
                let unchecked = push_unchecked(&r);
                if !unchecked.is_empty() {
                    complain(&unchecked);
                }
                if r["same_head"] == false {
                    complain(
                        "aviso: el tronco guardó una versión distinta de la que empujaste (unión con otros cambios o confirmaciones sin cambios); haz git fetch",
                    );
                }
                if let Some(head) = r["head"].as_str() {
                    self.mirror = self.mirror.take().map(|(p, _)| (p, head.to_string()));
                }
                format!("ok {dst}")
            }
            Err(e) => {
                complain(&e);
                format!("error {dst} {}", one_line(&e))
            }
        }
    }
}

/// Runs the helper; `args` are Git's (`<remote> <url>`). The exit code of the process.
pub fn run(args: &[String]) -> u8 {
    let Some(url) = args.get(1).or(args.first()) else {
        complain("uso: git-remote-jig <remoto> jig::<proyecto>");
        return 2;
    };
    let project = url
        .trim_start_matches("jig::")
        .trim_start_matches("jig://")
        .trim_matches('/')
        .to_string();
    if project.is_empty() {
        complain("la URL debe ser jig::<proyecto>");
        return 2;
    }
    let Some(home) = explicit_home(None).or_else(|| default_home(None)) else {
        complain("no se pudo determinar JIG_HOME");
        return 2;
    };
    let mut helper = Helper {
        client: Client {
            socket: jig_fs::socket_path(&home),
            home,
            autostart: !std::env::var_os("JIG_NO_AUTOSTART").is_some_and(|v| !v.is_empty()),
            remote: None,
        },
        project,
        mirror: None,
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
            "capabilities" => say("fetch\npush\n\n"),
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
                complain(&format!("orden desconocida de git: {other}"));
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
    fn a_busy_server_is_asked_again_until_it_answers() {
        let busy = json!({"ok": false, "error": {"code": "Busy",
            "details": {"reason": "bundle_busy", "retry_after_s": 5}}});
        let mut replies = vec![json!({"ok": true}), busy.clone(), busy.clone()];
        let mut waited = Vec::new();
        let answer = waiting(|| Ok(replies.pop().unwrap()), |pause| waited.push(pause));
        assert_eq!(answer.unwrap()["ok"], true);
        assert_eq!(waited, [Duration::from_secs(5); 2]);
        // And not for ever.
        let answer = waiting(|| Ok(busy.clone()), |_| {});
        assert_eq!(answer.unwrap()["error"]["code"], "Busy");
    }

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
