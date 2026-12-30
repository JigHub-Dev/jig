// lang:file
//! `jig main`: the main folder of a project, the person's own, which jig keeps up to date and never
//! deletes.

use std::path::{Path, PathBuf};

use jig_types::{msg, tr};
use serde_json::{Value, json};

use crate::{App, EXIT_USAGE, absolute, err, link, newcomer, render, style, term};

/// `path` as the server takes it: absolute, without links where it (or its parent) exists.
pub(crate) fn real_path(path: &str) -> PathBuf {
    let abs = absolute(path);
    if let Ok(real) = jig_fs::canonicalize(&abs) {
        return real;
    }
    let parent = abs.parent().and_then(|p| jig_fs::canonicalize(p).ok());
    match (parent, abs.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => abs,
    }
}

impl App {
    /// `jig main [<dir>] | --follow on|off | --forget`.
    pub(crate) fn main_cmd(&self, dir: Option<&str>, follow: Option<bool>, forget: bool) -> u8 {
        if self.client.remote.is_some() {
            let word = style::bad(msg!(es: "No hecho", en: "Not done").get());
            let why = msg!(es: "jig main trabaja con carpetas de este equipo: clona antes el proyecto con jig clone", en: "jig main works on folders of this computer: clone the project first with jig clone").get();
            err(&style::head(word, why));
            return EXIT_USAGE;
        }
        let project = match self.project() {
            Ok(p) => p,
            Err(code) => return code,
        };
        let asked = |args: Value| self.request("main_folder", args);
        if let Some(follow) = follow {
            let r = asked(json!({"project": project, "follow": follow}));
            return self.finish(r, |v| info_text(&project, v));
        }
        if let Some(dir) = dir {
            return self.adopt_main(&project, &real_path(dir));
        }
        if !forget && self.cli.project.is_none() {
            let r = asked(json!({"project": project}));
            return self.finish(r, |v| info_text(&project, v));
        }
        let now = match asked(json!({"project": project})) {
            Ok(r) => r,
            Err(fail) => return self.report(fail),
        };
        let main = &now["result"]["main"];
        if !forget {
            // With `--project` and no main folder yet, the current directory becomes it.
            if main.is_null() {
                return self.adopt_main(&project, &real_path("."));
            }
            return self.finish(Ok(now), |v| info_text(&project, v));
        }
        if main.is_null() && !self.cli.json {
            let word = style::bad(msg!(es: "Sin carpeta principal", en: "No main folder").get());
            err(&style::head(word, &term::line(&project)));
            return EXIT_USAGE;
        }
        let path = term::line(main["path"].as_str().unwrap_or(""));
        let r = asked(json!({"project": project, "forget": true}));
        self.finish(r, |_| forgotten_text(&project, &path))
    }

    fn adopt_main(&self, project: &str, dir: &Path) -> u8 {
        let r = self.request("main_folder", json!({"project": project, "dir": dir}));
        if r.is_ok() {
            newcomer::remember_source(&self.client.home, dir, project);
        }
        self.finish(r, |v| adopted_text(project, v))
    }
}

fn number(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn listed(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(term::line)
        .collect()
}

/// The files with something not landed: a count, or an object with its `total`.
fn draft_count(main: &Value) -> u64 {
    let draft = &main["draft"];
    draft.as_u64().unwrap_or_else(|| number(&draft["total"]))
}

/// `a, b, c and 4 more`, of a list the server may have cut.
fn names_of(paths: &[String], total: u64) -> String {
    let mut out = paths.join(", ");
    let more = total.saturating_sub(paths.len() as u64);
    if more > 0 {
        out.push_str(&tr!(es: " y {more} más", en: " and {more} more"));
    }
    out
}

fn adopted_text(project: &str, r: &Value) -> String {
    let main = &r["main"];
    let path = term::line(main["path"].as_str().unwrap_or(""));
    let base = number(&main["base_tx"]);
    let project = term::line(project);
    let mut out = format!("{}\n", style::good(&path));
    if r["filled"] == true {
        out.push_str(&style::plain(&tr!(es: "carpeta principal de {project} · estaba vacía: se rellenó con @{base}", en: "main folder of {project} · it was empty: filled with @{base}")));
        out.push_str(&style::next(
            msg!(es: "edita ahí y luego jig land \"por qué\"", en: "edit there, then jig land \"why\"").get(),
        ));
        return out;
    }
    out.push_str(&style::plain(&tr!(es: "carpeta principal de {project} · se parece a @{base}", en: "main folder of {project} · closest to @{base}")));
    let draft = listed(&r["draft_paths"]);
    let total = draft_count(main).max(draft.len() as u64);
    out.push_str(&style::plain(&if total == 0 {
        msg!(es: "nada sin entrar", en: "nothing left to land")
            .get()
            .to_string()
    } else {
        tr!(es: "{} con algo sin entrar: {}", en: "{} with something not landed: {}",
            render::files(total),
            names_of(&draft, total)
        )
    }));
    let local = number(&r["local_only"]["count"]);
    if local > 0 {
        out.push_str(&style::plain(&tr!(es: "{} solo en esta máquina (no entran): {}", en: "{} only on this machine (they do not land): {}",
            render::files(local),
            names_of(&listed(&r["local_only"]["paths"]), local)
        )));
    }
    out.push_str(&style::detail(
        msg!(es: "no se cambió ningún archivo tuyo", en: "none of your files was changed").get(),
    ));
    let there = link::quoted(Path::new(&path));
    out.push_str(&style::next(&tr!(es: "cd {there} && jig status, y luego jig sync para traer lo nuevo", en: "cd {there} && jig status, then jig sync to bring what is new")));
    out
}

fn info_text(project: &str, r: &Value) -> String {
    let main = &r["main"];
    let project = term::line(project);
    if main.is_null() {
        let word = style::good(msg!(es: "Sin carpeta principal", en: "No main folder").get());
        return style::head(word, &project)
            + &style::next(&format!("jig main . --project {project}"));
    }
    let path = term::line(main["path"].as_str().unwrap_or(""));
    let (base, tip) = (number(&main["base_tx"]), number(&main["tip"]));
    let mut out = format!("{}\n", style::good(&path));
    out.push_str(&style::plain(&tr!(es: "carpeta principal de {project} · base @{base} · tronco @{tip}", en: "main folder of {project} · base @{base} · trunk @{tip}")));
    let total = draft_count(main);
    if total > 0 {
        out.push_str(&style::plain(
            &tr!(es: "{} con algo sin entrar", en: "{} with something not landed",
                render::files(total)
            ),
        ));
    }
    out.push_str(&style::plain(if main["follow"] == false {
        msg!(es: "no se pone al día sola (jig main --follow on)", en: "does not update itself (jig main --follow on)").get()
    } else {
        msg!(es: "se pone al día sola cuando no hay nada a medias", en: "updates itself when nothing is half done").get()
    }));
    if main["exists"] == false {
        let again = link::quoted(Path::new(&path));
        out.push_str(&style::plain(
            msg!(es: "la carpeta ya no está", en: "the folder is gone").get(),
        ));
        out.push_str(&style::next(&format!(
            "jig main {again} --project {project}"
        )));
    } else if number(&main["behind"]) > 0 {
        out.push_str(&style::next("jig sync"));
    }
    out
}

fn forgotten_text(project: &str, path: &str) -> String {
    let project = term::line(project);
    let word = style::good(msg!(es: "Separada", en: "Detached").get());
    style::head(
        word,
        &tr!(es: "{path} ya no es la carpeta principal de {project}", en: "{path} is no longer the main folder of {project}"),
    ) + &style::plain(msg!(es: "tus archivos siguen ahí: solo se quitó .jig/ y lo que puso el kit", en: "your files stay there: only .jig/ and what the kit put were removed").get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_adopted_folder_says_what_it_holds_and_that_nothing_changed() {
        let r = json!({
            "main": {"path": "/p/demo", "base_tx": 7, "draft": 3},
            "adopted": true, "filled": false,
            "local_only": {"count": 2, "paths": ["node_modules/x", "target/y"]},
            "draft_paths": ["a.txt"],
        });
        let text = adopted_text("demo", &r);
        for needle in [
            "@7",
            "a.txt y 2 más",
            "node_modules/x, target/y",
            "no se cambió",
            "jig status",
            "jig sync",
        ] {
            assert!(text.contains(needle), "{needle}: {text}");
        }
        let filled = adopted_text(
            "demo",
            &json!({"main": {"path": "/p/demo", "base_tx": 7}, "filled": true}),
        );
        assert!(
            filled.contains("se rellenó") && !filled.contains("jig sync"),
            "{filled}"
        );
    }

    #[test]
    fn a_project_without_a_main_folder_says_how_to_make_one() {
        let text = info_text("demo", &json!({"main": null}));
        assert!(text.contains("jig main . --project demo"), "{text}");
    }
}
