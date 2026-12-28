//! `jig remove` end to end: real `jig` and `jigd` with temporary homes and folders roots.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use jig_fs::os::UnixStream;
use serde_json::Value;
use tempfile::TempDir;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Env {
    home: TempDir,
    work: TempDir,
}

fn jigd_path() -> PathBuf {
    static BUILD: Once = Once::new();
    let jig = PathBuf::from(env!("CARGO_BIN_EXE_jig"));
    let dir = jig.parent().unwrap().to_path_buf();
    let jigd = dir.join("jigd");
    BUILD.call_once(|| {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let mut cmd = Command::new(cargo);
        cmd.args(["build", "-p", "jigd", "--bin", "jigd"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if dir.ends_with("release") {
            cmd.arg("--release");
        }
        assert!(cmd.status().unwrap().success(), "could not build jigd");
    });
    jigd
}

impl Env {
    /// A project `demo` with `files` as its first change.
    fn new(files: &[(&str, &str)]) -> Env {
        let env = Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
        };
        let src = tempfile::Builder::new().prefix("p").tempdir().unwrap();
        for (path, text) in files {
            write(src.path(), path, text);
        }
        env.ok(
            env.work.path(),
            &["import", src.path().to_str().unwrap(), "--project", "demo"],
        );
        env
    }

    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "agente-prueba")
            .env_remove("JIG_NO_AUTOSTART")
            .output()
            .unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let o = self.jig(cwd, args);
        assert_eq!(o.code, 0, "jig {args:?}: {}{}", o.stdout, o.stderr);
        o.stdout
    }

    /// `jig --project demo <args>`, outside any folder.
    fn demo(&self, args: &[&str]) -> Out {
        let mut all = vec!["--project", "demo"];
        all.extend_from_slice(args);
        self.jig(self.work.path(), &all)
    }

    fn start(&self, task: &str) -> PathBuf {
        let o = self.demo(&["--json", "start", task]);
        assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
        let reply: Value = serde_json::from_str(&o.stdout).unwrap();
        PathBuf::from(reply["result"]["path"].as_str().unwrap())
    }

    /// Lands a change in a folder of its own; `None` deletes the file. Its `@N`.
    fn change(&self, motive: &str, files: &[(&str, Option<&str>)]) -> u64 {
        let folder = self.start(motive);
        for (path, text) in files {
            match text {
                Some(text) => write(&folder, path, text),
                None => std::fs::remove_file(folder.join(path)).unwrap(),
            }
        }
        self.ok(&folder, &["land", motive]);
        self.ok(&folder, &["release"]);
        self.tip()
    }

    fn tip(&self) -> u64 {
        let o = self.demo(&["--json", "log", "-n", "1"]);
        let reply: Value = serde_json::from_str(&o.stdout).unwrap();
        reply["result"]["tip"].as_u64().unwrap()
    }

    /// Every work folder there is now.
    fn folders(&self) -> Vec<String> {
        let o = self.demo(&["--json", "folders"]);
        let reply: Value = serde_json::from_str(&o.stdout).unwrap();
        let list = reply["result"]["folders"].as_array().unwrap();
        list.iter().map(|f| f["folder"].to_string()).collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let Ok(mut s) = UnixStream::connect(self.home.path().join("jigd.sock")) else {
            return;
        };
        let mut line = String::new();
        if s.write_all(b"{\"id\":\"ping\",\"op\":\"ping\",\"args\":{}}\n")
            .is_ok()
            && BufReader::new(s).read_line(&mut line).is_ok()
            && let Ok(reply) = serde_json::from_str::<Value>(&line)
            && let Some(pid) = reply["result"]["pid"].as_u64()
        {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
    }
}

fn write(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap()
}

fn first(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

const LIST: &str = "pub fn list() {\n    query();\n}\n\n// filtros\n// uno\n// dos\n\npub fn count() {\n    one();\n}\n";
const UTIL: &str = "// util\nfn trim_all() {}\n\nfn upper() {}\n\nfn lower() {}\n\nfn title() {}\n\nfn snake() {}\n";
const TYPES: &str = "// Code generated by gen. DO NOT EDIT.\npub struct Notice;\n";

#[test]
fn an_old_change_is_taken_out_from_under_the_later_ones() {
    let env = Env::new(&[
        ("src/list.rs", LIST),
        ("src/util.rs", UTIL),
        ("src/types_gen.rs", TYPES),
        ("src/web.rs", "fn web() {}\n"),
    ]);
    // The feature: a new file, two places of the list, a helper, a migration and a generated file.
    let list = LIST
        .replace("    query();\n", "    query();\n    mark_all_read();\n")
        .replace("    one();\n", "    one();\n    badge();\n");
    let util = UTIL.replace("fn snake() {}\n", "fn snake() {}\n\nfn plural() {}\n");
    let types = TYPES.replace("Notice;\n", "Notice;\npub struct Batch;\n");
    let feature = env.change(
        "Marcar varios avisos",
        &[
            (
                "src/notify.rs",
                Some("pub fn notify_many() {\n    send_all();\n}\n"),
            ),
            ("src/list.rs", Some(&list)),
            ("src/util.rs", Some(&util)),
            ("src/types_gen.rs", Some(&types)),
            (
                "db/migrations/002_read.sql",
                Some("alter table notices add read_at int;\n"),
            ),
        ],
    );
    // Later work: rewrites one of those lines, uses a name, edits elsewhere and renames a file.
    let later = list
        .replace("    mark_all_read();\n", "    mark_all_read(today());\n")
        .replace("// dos\n", "// dos\n// tres\n");
    let texts = env.change(
        "Textos de avisos",
        &[
            ("src/list.rs", Some(&later)),
            ("src/web.rs", Some("fn web() {\n    notify_many();\n}\n")),
        ],
    );
    env.change(
        "Ordena utilidades",
        &[("src/util.rs", None), ("src/helpers.rs", Some(&util))],
    );
    let at = format!("@{feature}");

    // The report names what goes and what does not, and writes nothing.
    let before = env.folders();
    let report = env.demo(&["remove", &at]);
    assert_eq!(report.code, 0, "{}{}", report.stdout, report.stderr);
    let out = &report.stdout;
    println!("{out}");
    assert!(
        first(out).starts_with(&format!(
            "Quitar {at}  «Marcar varios avisos» · 2 cambios encima"
        )),
        "{out}"
    );
    assert!(
        out.contains(&format!("src/list.rs:3  @{texts} «Textos de avisos»")),
        "{out}"
    );
    assert!(
        out.contains("db/migrations/002_read.sql  migración: no se toca"),
        "{out}"
    );
    assert!(
        out.contains("src/types_gen.rs  generado: regenéralo"),
        "{out}"
    );
    assert!(
        out.ends_with(&format!(
            "  siguiente: jig --project demo remove {at} --prepare\n"
        )),
        "{out}"
    );
    assert!(out.lines().count() <= 30, "{out}");
    assert_eq!(env.folders(), before, "the report made a folder");

    // The folder: what is clean is undone, what was written over stays as it is.
    let prepared = env.demo(&["remove", &at, "--prepare"]);
    assert_eq!(prepared.code, 0, "{}{}", prepared.stdout, prepared.stderr);
    let out = &prepared.stdout;
    println!("{out}");
    assert!(
        first(out).starts_with(&format!("Preparado {at}  ")),
        "{out}"
    );
    let folder = PathBuf::from(out.lines().nth(1).unwrap().trim());
    assert!(!folder.join("src/notify.rs").exists(), "{out}");
    assert_eq!(
        read(&folder, "src/list.rs"),
        later.replace("    badge();\n", ""),
    );
    // The file renamed later loses the helper under its new name.
    assert_eq!(read(&folder, "src/helpers.rs"), UTIL);
    assert!(!folder.join("src/util.rs").exists());
    assert_eq!(read(&folder, "src/types_gen.rs"), types);
    assert_eq!(
        read(&folder, "db/migrations/002_read.sql"),
        "alter table notices add read_at int;\n"
    );
    assert!(out.contains("notify_many  src/web.rs:2"), "{out}");
    assert!(
        out.ends_with(&format!("prueba y jig land \"por qué\" --relates {at}\n")),
        "{out}"
    );
    let saved = read(&folder, ".jig/remove.md");
    assert!(
        saved.contains("src/list.rs:3") && saved.contains("- src/notify.rs"),
        "{saved}"
    );

    // A second time nothing is written over what is being done in that folder.
    write(&folder, "src/web.rs", "fn web() {}\n");
    write(&folder, "src/list.rs", "a medias\n");
    let again = env.demo(&["remove", &at, "--prepare"]);
    assert_eq!(again.code, 1, "{}{}", again.stdout, again.stderr);
    assert!(
        again.stderr.starts_with("Sin preparar  ya hay una carpeta"),
        "{}",
        again.stderr
    );
    assert_eq!(read(&folder, "src/list.rs"), "a medias\n");
    assert_eq!(read(&folder, "src/web.rs"), "fn web() {}\n");

    // Landing it takes the list of the rest nowhere.
    write(&folder, "src/list.rs", LIST);
    env.ok(&folder, &["land", "quita los avisos", "--relates", &at]);
    let landed = env.tip();
    let shown = env.demo(&["--json", "show", &format!("@{landed}")]);
    let shown: Value = serde_json::from_str(&shown.stdout).unwrap();
    let paths: Vec<&str> = shown["result"]["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"src/notify.rs"), "{paths:?}");
    assert!(
        paths
            .iter()
            .all(|p| !p.contains(".jig") && !p.ends_with("remove.md")),
        "{paths:?}"
    );

    // From then on it says so first, and prepares nothing.
    env.ok(&folder, &["release"]);
    let before = env.folders();
    let done = env.demo(&["remove", &at]);
    assert_eq!(done.code, 0, "{}", done.stderr);
    assert_eq!(
        first(&done.stdout),
        format!("Ya quitado {at}  en @{landed} «quita los avisos»")
    );
    let done = env.demo(&["remove", &at, "--prepare"]);
    assert_eq!(done.code, 7, "{}{}", done.stdout, done.stderr);
    assert_eq!(env.folders(), before);
}

#[test]
fn a_feature_that_grew_is_not_prepared_without_being_asked_for() {
    let env = Env::new(&[("src/a.rs", "fn a() {}\n")]);
    let feature = env.change("avisos", &[("src/n.rs", Some("fn n() {\n    one();\n}\n"))]);
    let grown: String = "fn n() {\n".to_string() + &"    more();\n".repeat(12) + "}\n";
    env.change("los avisos crecen", &[("src/n.rs", Some(&grown))]);
    let at = format!("@{feature}");

    let before = env.folders();
    let refused = env.demo(&["remove", &at, "--prepare"]);
    assert_eq!(refused.code, 1, "{}{}", refused.stdout, refused.stderr);
    let out = &refused.stdout;
    assert!(
        first(out).starts_with(&format!("Sin preparar {at}  ")),
        "{out}"
    );
    assert!(
        out.contains("Creció: ") && out.contains("pregunta a la persona"),
        "{out}"
    );
    assert!(out.ends_with("--prepare --grown\n"), "{out}");
    assert_eq!(env.folders(), before, "a folder was made");
    let json = env.demo(&["--json", "remove", &at, "--prepare"]);
    assert_eq!(json.code, 1);
    let reply: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(reply["error"]["details"]["reason"], "grown", "{reply}");

    let asked = env.demo(&["remove", &at, "--prepare", "--grown"]);
    assert_eq!(asked.code, 0, "{}{}", asked.stdout, asked.stderr);
    // The file grew after it was created: it is left whole, and said.
    let folder = PathBuf::from(asked.stdout.lines().nth(1).unwrap().trim());
    assert_eq!(read(&folder, "src/n.rs"), grown);
}

#[test]
fn what_cannot_be_removed_is_said_first() {
    let env = Env::new(&[("src/a.rs", "fn a() {}\n")]);
    let feature = env.change("algo", &[("src/b.rs", Some("fn b() {}\n"))]);
    let at = format!("@{feature}");

    let origin = env.demo(&["remove", "@1"]);
    assert_eq!(origin.code, 2, "{}{}", origin.stdout, origin.stderr);
    assert!(origin.stderr.contains("primer cambio"), "{}", origin.stderr);

    let reverted = env.demo(&["revert", &at, "--reason", "no iba"]);
    assert_eq!(reverted.code, 0, "{}{}", reverted.stdout, reverted.stderr);
    let revert = env.tip();
    let gone = env.demo(&["remove", &at]);
    assert_eq!(gone.code, 0, "{}", gone.stderr);
    assert_eq!(
        first(&gone.stdout),
        format!("Ya quitado {at}  lo revirtió @{revert}")
    );
    let undo = env.demo(&["remove", &format!("@{revert}")]);
    assert_eq!(undo.code, 2, "{}{}", undo.stdout, undo.stderr);
    assert!(undo.stderr.contains("jig reapply"), "{}", undo.stderr);
}
