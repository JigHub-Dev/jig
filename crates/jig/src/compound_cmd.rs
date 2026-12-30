// lang:file
//! What one command does where it took several: `jig diff` and `jig resolve` of several paths,
//! `jig land --release`, `jig release <folder>` and `jig log <folder>`. Only the client: each step
//! is a request the server already answers.

use std::path::Path;

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::cli::{Cli, Command};
use crate::discover::{FolderInfo, find_folder};
use crate::{
    App, EXIT_RETRY, EXIT_USAGE, Fail, err, json_error, link, newcomer, out, refusal, render,
    render_verify, style, term,
};

/// `jig release <folder>` is `jig release` run in that folder: when it is found on this disk it
/// takes the place of `here`, so that its server and its protections are the ones that count.
/// Who asks is told from where the command runs, never from the folder it names.
pub(crate) fn release_target(
    cli: &mut Cli,
    here: Option<FolderInfo>,
) -> Result<Option<FolderInfo>, String> {
    let Command::Release {
        folder: Some(named),
    } = &cli.command
    else {
        return Ok(here);
    };
    let me = cli
        .agent
        .clone()
        .or_else(|| here.as_ref().and_then(|f| f.agent.clone()))
        .or_else(|| std::env::var("JIG_AGENT").ok())
        .filter(|a| !a.trim().is_empty())
        .or_else(newcomer::default_person)
        .ok_or_else(|| {
            msg!(es: "para soltar una carpeta por su nombre di quién eres (JIG_AGENT o --agent), o ejecuta jig release dentro de ella", en: "to release a folder by name, say who you are (JIG_AGENT or --agent), or run jig release inside it")
                .get()
                .to_string()
        })?;
    let real = |p: &Path| jig_fs::canonicalize(p).ok();
    let at = Path::new(named);
    let target = if named.contains('/') || named == "." || at.join(".jig/folder.json").is_file() {
        // The folder itself: a directory inside one does not name it.
        let root = real(at);
        let found = root.as_deref().and_then(find_folder);
        match found.filter(|f| real(&f.root) == root) {
            Some(f) => Some(f),
            None => {
                return Err(
                    tr!(es: "{} no es una carpeta de trabajo de jig", en: "{} is not a jig work folder",
                        term::line(named)
                    ),
                );
            }
        }
    } else {
        // The id of a folder next to this one.
        here.as_ref().and_then(|h| {
            let next = h.root.parent()?.join(named);
            find_folder(&next).filter(|f| f.folder == *named && f.root == next)
        })
    };
    cli.agent = Some(me);
    match target {
        Some(f) => {
            cli.command = Command::Release {
                folder: Some(f.folder.clone()),
            };
            Ok(Some(f))
        }
        None => {
            if cli.project.is_none() {
                cli.project = named.rsplit_once('-').map(|(p, _)| p.to_string());
            }
            Ok(here)
        }
    }
}

impl App {
    /// `jig release <folder>`: only a folder of the caller, or of a sub-agent of it.
    pub(crate) fn release_named(&self, folder: &str) -> u8 {
        let me = self.cli.agent.clone().unwrap_or_default();
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let listed = match self.request("folders", json!({"project": project})) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let card = listed["result"]["folders"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|c| c["folder"] == folder);
        let refused = |reason: &str, message: String| {
            if self.cli.json {
                json_error("InvalidArgument", &message, json!({"reason": reason}));
            } else {
                err(&refusal(message.trim_end_matches('.')));
            }
            EXIT_USAGE
        };
        let Some(card) = card else {
            return refused(
                "no_folder",
                tr!(es: "No hay ninguna carpeta {} en el proyecto {} (jig folders las lista).", en: "There is no folder {} in project {} (jig folders lists them).",
                    term::line(folder),
                    term::line(&project)
                ),
            );
        };
        if card["main"] == true {
            return refused(
                "main_folder",
                msg!(es: "la carpeta principal no se suelta; jig main --forget la separa de jig sin borrar nada", en: "the main folder is not released; jig main --forget detaches it from jig without deleting anything").get().to_string(),
            );
        }
        if card["state"] == "free" {
            let nothing = json!({"ok": true, "result": {"folder": folder, "already": true}});
            return self.finish(Ok(nothing), render::release);
        }
        let owner = card["agent"].as_str().unwrap_or("");
        let mine = owner == me
            || owner
                .strip_prefix(&me)
                .is_some_and(|sub| sub.starts_with('/'));
        if !mine {
            return refused(
                "not_owner",
                tr!(es: "La carpeta {} no es tuya (es de {}, tú eres {}): no se toca.", en: "Folder {} is not yours (it belongs to {}, you are {}): it is left alone.",
                    term::line(folder),
                    term::line(if owner.is_empty() { "?" } else { owner }),
                    term::line(&me)
                ),
            );
        }
        let owner = Some(owner.to_string());
        self.show_released(self.release_request(&json!(folder), &owner))
    }

    pub(crate) fn release_request(
        &self,
        folder: &Value,
        agent: &Option<String>,
    ) -> Result<Value, Fail> {
        self.request(
            "release",
            json!({"folder": folder, "agent": agent, "discard": self.cli.discard}),
        )
    }

    /// The links of `jig start --link` that pointed to a folder that has just been released.
    fn drop_links(&self, released: &Result<Value, Fail>) -> Vec<std::path::PathBuf> {
        match released {
            Ok(v) if v["result"]["already"] != true => v["result"]["folder"]
                .as_str()
                .map(|id| link::drop_to(&self.client.home, id))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn show_released(&self, released: Result<Value, Fail>) -> u8 {
        let gone = self.drop_links(&released);
        let code = self.finish(released, render::release);
        if link::for_people() && !self.cli.json {
            for one in gone {
                out(&style::detail(
                    &tr!(es: "enlace {} quitado", en: "link {} removed",
                        term::line(&one.to_string_lossy())
                    ),
                ));
            }
        }
        code
    }

    /// `jig land --release`, after a `land` that entered. The release is the plain one: with
    /// anything still not landed it refuses, and the exit code is its own.
    pub(crate) fn release_landed(
        &self,
        landed: Value,
        folder: &Value,
        agent: &Option<String>,
    ) -> u8 {
        let released = self.release_request(folder, agent);
        if !self.cli.json {
            // The folder is let go right after: there is nothing left to bring into it.
            let mut landed = landed;
            if let Some(result) = landed["result"].as_object_mut() {
                result.remove("base_tx");
            }
            self.finish(Ok(landed), |r| {
                let mut text = render_verify::land(r);
                // Its last line asks to release: that is what comes next.
                let asks = render::land_next(r);
                if text.ends_with(&asks) {
                    text.truncate(text.len() - asks.len());
                }
                text
            });
            return self.show_released(released);
        }
        // One answer: what became of the folder goes inside the `land`'s.
        self.drop_links(&released);
        let (said, code) = match released {
            Ok(mut r) => (r["result"].take(), 0),
            Err(fail) => {
                let (error, code) = as_error(fail);
                (json!({"error": error}), code)
            }
        };
        let mut landed = landed;
        // As in the text: what it asks to do next is what has just been tried.
        if let Some(result) = landed["result"].as_object_mut() {
            result.remove("next_step");
        }
        landed["result"]["release"] = said;
        out(&format!("{landed}\n"));
        code
    }

    /// `jig resolve <path>...`: one after another. One that fails does not stop the others, and
    /// what was closed and what was not is said.
    pub(crate) fn resolve(
        &self,
        paths: &[String],
        take: &str,
        folder: &Value,
        agent: &Option<String>,
    ) -> u8 {
        // A conflict is only told while it is open: asked before closing it, to say afterwards
        // what became of each name, or of a file one side deleted.
        let conflicts = (take != "edited")
            .then(|| {
                let args = json!({"folder": folder, "agent": agent, "no_photo": true});
                self.request("status", args).ok()
            })
            .flatten()
            .map(|status| status["result"]["conflicts"].clone());
        let named = |path: &str| {
            conflicts
                .as_ref()
                .and_then(|c| render::open_conflict(c, path))
        };
        let ask = |path: &str| {
            self.request(
                "resolve",
                json!({"folder": folder, "agent": agent, "path": path, "take": take}),
            )
        };
        if let [path] = paths {
            let clash = named(path);
            return self.finish(ask(path), |r| render::resolve(r, clash.as_ref()));
        }
        let (mut done, mut results) = (Vec::new(), Vec::new());
        let (mut left, mut errors) = (Vec::new(), Vec::new());
        let mut open: Option<Vec<String>> = None;
        // What is still open and what to do is said once, after the last one.
        let mut last: Option<Value> = None;
        let mut code = 0;
        for (at, path) in paths.iter().enumerate() {
            let clash = named(path);
            // A clash about names holds two paths, and closing one closes both.
            if clash.as_ref().is_some_and(render::is_name_clash)
                && open.as_ref().is_some_and(|open| !open.contains(path))
            {
                done.push(path.as_str());
                continue;
            }
            match ask(path) {
                Ok(r) => {
                    let conflicts = r["result"]["conflicts"].as_array().into_iter().flatten();
                    open = Some(
                        conflicts
                            .filter_map(|c| c["path"].as_str().map(str::to_string))
                            .collect(),
                    );
                    done.push(path.as_str());
                    if self.cli.json {
                        results.push(r["result"].clone());
                    } else {
                        self.finish(Ok(r.clone()), |r| render::resolved(r, clash.as_ref()));
                        last = Some(r);
                    }
                }
                Err(fail) => {
                    // With no server to talk to, the rest would fail the same way.
                    let down = matches!(fail, Fail::Down(_));
                    let failed = if self.cli.json {
                        let (error, failed) = as_error(fail);
                        errors.push(json!({"path": path, "error": error}));
                        failed
                    } else {
                        self.report(fail)
                    };
                    if code == 0 {
                        code = failed;
                    }
                    if down {
                        left.extend(paths[at..].iter().map(String::as_str));
                        break;
                    }
                    left.push(path.as_str());
                }
            }
        }
        if self.cli.json {
            let answer = json!({"ok": left.is_empty(), "result": {"done": done, "results": results, "not_done": left, "errors": errors}});
            out(&format!("{answer}\n"));
            return code;
        }
        if !left.is_empty() {
            let list = |paths: &[&str]| match paths {
                [] => "-".to_string(),
                _ => term::line(&paths.join(", ")),
            };
            let word = style::bad(msg!(es: "Sin resolver", en: "Not resolved").get());
            let done = tr!(es: "resueltos: {}", en: "resolved: {}", list(&done));
            err(&(style::head(word, &list(&left)) + &style::plain(&done)));
        }
        if let Some(r) = last {
            self.finish(Ok(r), render::after_resolved);
        }
        code
    }

    /// A server from before `jig log <folder>` answers it with nothing, which reads as "no
    /// history": says so in the answer of `log <path>`. It is told apart with what every server
    /// already answers: what holds files has history.
    pub(crate) fn warn_folder_log(&self, project: &str, path: &str, answer: &mut Value) {
        let listed = answer["result"]["records"].as_array();
        if listed.is_none_or(|r| !r.is_empty()) || !self.skips_folders(project, path) {
            return;
        }
        let message = tr!(es: "ese servidor todavía no sabe buscar la historia de una carpeta: si {} es una, que aquí no salga nada no quiere decir que no tenga historia", en: "that server cannot search the history of a folder yet: if {} is one, nothing listed here does not mean it has no history",
            term::line(path)
        );
        let next = msg!(es: "pide un archivo concreto: jig log <archivo> (jig tree los lista)", en: "ask for one file: jig log <file> (jig tree lists them)").get();
        answer["result"]["warnings"] =
            json!([{"code": "no_folder_log", "message": message, "next": next}]);
    }

    fn skips_folders(&self, project: &str, path: &str) -> bool {
        // `None` when it was not answered: nothing is said of a server that did not.
        let no_history = |path: &str| {
            let args = json!({"project": project, "path": path, "limit": 1});
            let r = self.request("log", args).ok()?;
            r["result"]["records"].as_array().map(Vec::is_empty)
        };
        // With history of its own, it was the other filters that left nothing.
        if no_history(path) != Some(true) {
            return false;
        }
        let holds_files = |e: &Value| e["kind"] != "dir" || e["files"].as_u64() != Some(0);
        match self.request("tree", json!({"project": project, "path": path})) {
            Ok(r) => {
                (r["result"]["entries"].as_array()).is_some_and(|all| all.iter().any(holds_files))
            }
            // Gone, or never there: another folder tells what this server does.
            Err(Fail::Server { error, .. }) if error["code"] == "NotFound" => {
                let root = self.request("tree", json!({"project": project})).ok();
                let other = root.as_ref().and_then(|r| {
                    let all = r["result"]["entries"].as_array()?;
                    let dir = all.iter().find(|e| e["kind"] == "dir" && holds_files(e))?;
                    dir["name"].as_str()
                });
                other.is_some_and(|dir| no_history(dir) == Some(true))
            }
            // A file.
            Err(_) => false,
        }
    }

    /// `jig diff` and `jig show @N --diff` of the paths asked: each is asked on its own, of the
    /// same state, and they are shown as one diff.
    pub(crate) fn diff_paths(
        &self,
        op: &str,
        mut args: Value,
        paths: &[String],
        all: bool,
        stat: bool,
    ) -> u8 {
        if paths.len() <= 1 {
            args["path"] = json!(paths.first());
            return self.run_diff(op, args, all, stat);
        }
        let at = if op == "show" {
            "/result/diff"
        } else {
            "/result"
        };
        args["stat"] = json!(stat);
        args["all"] = json!(all);
        let op = if op == "diff" && args["diff"] == true {
            "approval"
        } else {
            op
        };
        let mut whole: Option<Value> = None;
        for path in paths {
            args["path"] = json!(path);
            let mut from = 0u64;
            loop {
                if all {
                    args["from"] = json!(from);
                }
                let response = match self.request(op, args.clone()) {
                    Ok(r) => r,
                    Err(fail) => return self.report(fail),
                };
                let page = response.pointer(at).cloned().unwrap_or_default();
                if let Some(snapshot) = page["snapshot"].as_str() {
                    args["snapshot"] = json!(snapshot);
                }
                if let Some(tx) = args["tx"]
                    .as_str()
                    .and_then(|tx| pinned(tx, &page["label"]))
                {
                    args["tx"] = json!(tx);
                }
                match whole.as_mut() {
                    None => whole = Some(response),
                    Some(whole) => {
                        if let Some(into) = whole.pointer_mut(at) {
                            merge(into, &page);
                        }
                    }
                }
                match page["next"].as_u64() {
                    Some(next) if all && next > from => from = next,
                    _ => break,
                }
            }
        }
        let Some(mut whole) = whole else {
            return 0;
        };
        if let Some(diff) = whole.pointer_mut(at) {
            settle(diff);
            // A program reads the list; the header of the text names them.
            if self.cli.json {
                diff["path"] = Value::Null;
                diff["paths"] = json!(paths);
            } else {
                diff["path"] = json!(term::line(&paths.join(", ")));
            }
        }
        self.finish(Ok(whole), render::diff)
    }
}

/// The warnings of an answer, as text.
pub(crate) fn warnings(r: &Value) -> String {
    let mut text = String::new();
    for w in r["warnings"].as_array().into_iter().flatten() {
        let said = |key: &str| w[key].as_str().unwrap_or("").to_string();
        text.push_str(&style::plain(
            &tr!(es: "aviso: {}", en: "notice: {}", said("message")),
        ));
        text.push_str(&style::next(&said("next")));
    }
    text
}

fn as_error(fail: Fail) -> (Value, u8) {
    match fail {
        Fail::Server { error, .. } => {
            let code = render::error(&error).1;
            (error, code)
        }
        Fail::Down(message) => (
            json!({"code": "Unavailable", "message": message}),
            EXIT_RETRY,
        ),
    }
}

/// The `tx` to ask the next path with, so that a marker or an open range means the same for all.
/// A trunk written before the `@` is left as it is: the number alone would read another trunk.
fn pinned(tx: &str, label: &Value) -> Option<String> {
    if tx
        .split("..")
        .any(|part| !part.starts_with('@') && part.contains('@'))
    {
        return None;
    }
    match label["kind"].as_str()? {
        "tx" => Some(format!("@{}", label["tx"].as_u64()?)),
        "range" => Some(format!(
            "@{}..@{}",
            label["from"].as_u64()?,
            label["to"].as_u64()?
        )),
        _ => None,
    }
}

/// Adds the rows of `page` to `into`; a file two paths cover is listed once.
fn merge(into: &mut Value, page: &Value) {
    let has_text = |f: &Value| !f["diff"].is_null() || !f["hunks"].is_null();
    let hidden = into["hidden"].as_u64().unwrap_or(0) + page["hidden"].as_u64().unwrap_or(0);
    into["hidden"] = json!(hidden);
    if page["rename_limited"] == true {
        into["rename_limited"] = json!(true);
    }
    let Some(files) = into["files"].as_array_mut() else {
        return;
    };
    for f in page["files"].as_array().into_iter().flatten() {
        match files.iter_mut().find(|have| have["path"] == f["path"]) {
            Some(have) => {
                if !has_text(have) && has_text(f) {
                    *have = f.clone();
                }
            }
            None => files.push(f.clone()),
        }
    }
}

/// Puts the totals of the merged rows where those of the first path were.
fn settle(diff: &mut Value) {
    let Some(files) = diff["files"].as_array_mut() else {
        return;
    };
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let sum = |key: &str| {
        files
            .iter()
            .filter_map(|f| f[key].as_u64())
            .fold(0, u64::saturating_add)
    };
    let (added, removed) = (sum("added"), sum("removed"));
    let count = files.len();
    // Rows left without their text by the cap.
    let cut = files
        .iter()
        .filter(|f| {
            f["diff"].is_null()
                && f["hunks"].is_null()
                && f["note"].is_null()
                && f["op"] != "rename"
        })
        .count();
    let hidden = if diff["hidden"].as_u64().unwrap_or(0) > 0 {
        cut
    } else {
        0
    };
    diff["matching"] = json!(count);
    diff["hidden"] = json!(hidden);
    diff["shown"] = json!(count - hidden);
    diff["next"] = Value::Null;
    if diff.get("added").is_some() {
        diff["added"] = json!(added);
        diff["removed"] = json!(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_two_paths_cover_counts_once() {
        let row = |path: &str, added: u64| json!({"path": path, "op": "modify", "added": added, "removed": 1, "diff": "x"});
        let mut whole = json!({"matching": 2, "added": 5, "removed": 2, "hidden": 0, "files": [row("src/b", 2), row("src/c", 3)]});
        merge(
            &mut whole,
            &json!({"hidden": 0, "files": [row("a", 1), row("src/b", 2)]}),
        );
        settle(&mut whole);
        assert_eq!(whole["matching"], 3);
        assert_eq!((&whole["added"], &whole["removed"]), (&json!(6), &json!(3)));
        assert_eq!(whole["files"][0]["path"], "a");
    }

    #[test]
    fn a_marker_is_asked_again_as_its_number_and_a_trunk_is_kept() {
        let label = json!({"kind": "tx", "tx": 7});
        assert_eq!(pinned("@verde", &label).as_deref(), Some("@7"));
        assert_eq!(pinned("v1@verde", &label), None);
        let range = json!({"kind": "range", "from": 1, "to": 9});
        assert_eq!(pinned("@1..", &range).as_deref(), Some("@1..@9"));
    }
}
