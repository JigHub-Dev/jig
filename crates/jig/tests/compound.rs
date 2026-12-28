//! What one command takes where it took several, with real `jig` and `jigd` processes in temporary
//! homes: `diff` and `resolve` of several paths, `log <path>`, `land --release` and
//! `release <folder>`; and what is taken, or answered, as agents already write it: the marks of a
//! refused `land`, a long reason, `cat file@N`, `--paths a,b`, `log dir/`, `search -- --x`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;

use serde_json::Value;
use tempfile::TempDir;

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

struct Env {
    home: TempDir,
    work: TempDir,
    project: TempDir,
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
    /// A server of its own with the project `demo`: `a.txt`, `b.txt` and `c.txt`.
    fn new() -> Env {
        let env = Env {
            home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
            work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
            project: tempfile::Builder::new().prefix("p").tempdir().unwrap(),
        };
        for name in ["a.txt", "b.txt", "c.txt"] {
            write(env.project.path(), name, "uno\ndos\ntres\n");
        }
        env.ok(env.outside(), &["import", ".", "--project", "demo"]);
        env
    }

    /// A directory that is in no folder.
    fn outside(&self) -> &Path {
        self.project.path()
    }

    fn run_as(&self, cwd: &Path, args: &[&str], agent: Option<&str>) -> Out {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jig"));
        cmd.args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_LANG", "es")
            .env_remove("JIG_AGENT")
            .env_remove("JIG_FOLDER_PATH")
            .env_remove("JIG_NO_AUTOSTART");
        if let Some(a) = agent {
            cmd.env("JIG_AGENT", a);
        }
        let o = cmd.output().unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        self.run_as(cwd, args, Some("agente"))
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = self.jig(cwd, args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.all());
        o
    }

    fn start_as(&self, task: &str, agent: &str) -> (String, PathBuf) {
        let s = self.run_as(
            self.outside(),
            &["start", task, "--project", "demo"],
            Some(agent),
        );
        assert_eq!(s.code, 0, "{}", s.all());
        let path = PathBuf::from(s.stdout.lines().next().unwrap());
        let id = path.file_name().unwrap().to_string_lossy().into_owned();
        (id, path)
    }

    fn start(&self, task: &str) -> (String, PathBuf) {
        self.start_as(task, "agente")
    }

    /// The state of a folder: `busy` or `free`.
    fn state(&self, id: &str) -> String {
        let o = self.ok(self.outside(), &["folders", "--project", "demo", "--json"]);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        let folders = v["result"]["folders"].as_array().unwrap();
        let card = folders.iter().find(|f| f["folder"] == id).unwrap();
        card["state"].as_str().unwrap().to_string()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = Command::new("pkill")
            .args(["-f", &format!("jigd --home {}", self.home.path().display())])
            .status();
    }
}

fn write(root: &Path, path: &str, content: &str) {
    let file = root.join(path);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap()
}

#[test]
fn land_release_frees_the_folder_only_when_the_change_entered() {
    let env = Env::new();
    let (id, folder) = env.start("uno");
    let empty = env.jig(&folder, &["land", "nada", "--release"]);
    assert_eq!(empty.code, 7, "{}", empty.all());
    assert_eq!(env.state(&id), "busy");

    let (_, other) = env.start_as("otro", "otra");
    write(&other, "a.txt", "de otra\ndos\ntres\n");
    let first = env.run_as(&other, &["land", "antes"], Some("otra"));
    assert_eq!(first.code, 0, "{}", first.all());
    write(&folder, "a.txt", "mío\ndos\ntres\n");
    let clash = env.jig(&folder, &["land", "choca", "--release"]);
    assert_eq!(clash.code, 3, "{}", clash.all());
    assert_eq!(env.state(&id), "busy");

    env.ok(&folder, &["resolve", "a.txt", "--mine"]);
    let landed = env.ok(&folder, &["land", "entra", "--release"]);
    assert!(
        landed.stdout.contains("Entró @") && landed.stdout.contains("Liberada"),
        "{}",
        landed.all()
    );
    assert!(!landed.stdout.contains("siguiente:"), "{}", landed.stdout);
    assert_eq!(env.state(&id), "free");
}

#[test]
fn land_release_keeps_a_folder_with_work_that_did_not_land() {
    let env = Env::new();
    let (id, folder) = env.start("partes");
    write(&folder, "a.txt", "entra\n");
    write(&folder, "b.txt", "se queda\n");
    let part = env.jig(
        &folder,
        &["land", "solo a", "--paths", "a.txt", "--release"],
    );
    assert_eq!(part.code, 16, "{}", part.all());
    assert!(part.stdout.contains("Entró @"), "{}", part.all());
    assert_eq!(env.state(&id), "busy");
    assert_eq!(read(&folder, "b.txt"), "se queda\n");
}

#[test]
fn land_release_with_json_answers_once() {
    let env = Env::new();
    let (id, folder) = env.start("json");
    write(&folder, "a.txt", "otro\n");
    let o = env.ok(&folder, &["land", "entra", "--release", "--json"]);
    let v: Value = serde_json::from_str(&o.stdout).unwrap();
    assert_eq!(v["result"]["landed"], true, "{v}");
    assert_eq!(v["result"]["release"]["folder"], id.as_str(), "{v}");
    // Released already: nothing asks for it.
    assert!(v["result"]["next_step"].is_null(), "{v}");
}

#[test]
fn diff_takes_several_paths() {
    let env = Env::new();
    let (_, folder) = env.start("diff");
    write(&folder, "a.txt", "A\n");
    write(&folder, "b.txt", "B\n");
    write(&folder, "c.txt", "C\n");
    for args in [
        &["diff", "a.txt", "c.txt"][..],
        &["diff", "c.txt", "a.txt", "--all"],
    ] {
        let o = env.ok(&folder, args);
        assert!(
            o.stdout.contains("\na.txt  +")
                && o.stdout.contains("\nc.txt  +")
                && !o.stdout.contains("\nb.txt  ")
                && o.stdout.contains("2 archivos"),
            "{args:?}: {}",
            o.stdout
        );
    }
    let json = env.ok(&folder, &["diff", "a.txt", "c.txt", "--stat", "--json"]);
    let v: Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(v["result"]["matching"], 2, "{v}");
    assert_eq!(v["result"]["added"], 2, "{v}");
    assert_eq!(v["result"]["removed"], 6, "{v}");

    env.ok(&folder, &["land", "tres"]);
    let of_change = env.ok(&folder, &["diff", "@2", "a.txt", "b.txt"]);
    assert!(
        of_change.stdout.contains("\na.txt  +")
            && of_change.stdout.contains("\nb.txt  +")
            && !of_change.stdout.contains("\nc.txt  "),
        "{}",
        of_change.stdout
    );
    let shown = env.ok(
        &folder,
        &["show", "@2", "--diff", "--json", "a.txt", "b.txt"],
    );
    let v: Value = serde_json::from_str(&shown.stdout).unwrap();
    assert_eq!(v["result"]["diff"]["matching"], 2, "{v}");
}

#[test]
fn log_takes_a_path() {
    let env = Env::new();
    let (_, folder) = env.start("log");
    write(&folder, "a.txt", "A\n");
    env.ok(&folder, &["land", "toca a"]);
    let a = env.ok(&folder, &["log", "a.txt"]);
    assert!(a.stdout.contains("toca a"), "{}", a.stdout);
    let b = env.ok(&folder, &["log", "b.txt"]);
    assert!(!b.stdout.contains("toca a"), "{}", b.stdout);
    let old = env.jig(&folder, &["log", "--path", "a.txt"]);
    assert_eq!(old.code, 2, "{}", old.all());
    assert!(old.stderr.contains("jig log <ruta>"), "{}", old.stderr);
}

/// A home whose server is `env`'s, answering as one from before `log <folder>`: nothing for the
/// folders `sub` and `other`.
#[cfg(unix)]
fn older_server(env: &Env) -> Env {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    let older = Env {
        home: tempfile::Builder::new().prefix("o").tempdir().unwrap(),
        work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
        project: tempfile::Builder::new().prefix("p").tempdir().unwrap(),
    };
    let to = jig_fs::socket_path(env.home.path());
    let front = UnixListener::bind(jig_fs::socket_path(older.home.path())).unwrap();
    std::thread::spawn(move || {
        for client in front.incoming() {
            let (client, to) = (client.unwrap(), to.clone());
            std::thread::spawn(move || {
                let mut asked = BufReader::new(&client);
                let mut line = String::new();
                while asked.read_line(&mut line).is_ok_and(|n| n > 0) {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let server = UnixStream::connect(&to).unwrap();
                    (&server).write_all(line.as_bytes()).unwrap();
                    let mut answer = String::new();
                    BufReader::new(&server).read_line(&mut answer).unwrap();
                    let mut answer: Value = serde_json::from_str(&answer).unwrap();
                    let path = request["args"]["path"].as_str().unwrap_or("");
                    if request["op"] == "log" && ["sub", "other"].contains(&path) {
                        answer["result"]["records"] = serde_json::json!([]);
                    }
                    let _ = (&client).write_all(format!("{answer}\n").as_bytes());
                    line.clear();
                }
            });
        }
    });
    older
}

#[cfg(unix)]
#[test]
fn log_of_a_folder_says_when_the_server_cannot_search_one() {
    let env = Env::new();
    let (_, folder) = env.start("carpetas");
    write(&folder, "sub/x.txt", "x\n");
    write(&folder, "other/y.txt", "y\n");
    env.ok(&folder, &["land", "dos carpetas"]);
    let older = older_server(&env);
    let said = |from: &Env, args: &[&str]| {
        let all = [&["--project", "demo", "--json", "log"][..], args].concat();
        let o = from.ok(env.outside(), &all);
        let v: Value = serde_json::from_str(&o.stdout).unwrap();
        v["result"]["warnings"][0]["code"] == "no_folder_log"
    };
    // A folder, and a path that is not there: it may have been one.
    for path in ["sub", "gone"] {
        assert!(said(&older, &[path]), "{path}");
    }
    // A file, also when another filter leaves nothing of it.
    assert!(!said(&older, &["a.txt"]));
    assert!(!said(&older, &["a.txt", "--agent", "nadie"]));
    // A server that searches folders is never warned about.
    for args in [&["sub"][..], &["sub", "--agent", "nadie"], &["gone"]] {
        assert!(!said(&env, args), "{args:?}");
    }
    let text = older.ok(env.outside(), &["--project", "demo", "log", "sub"]);
    assert!(
        text.stdout.contains("carpeta") && text.stdout.contains("jig log <archivo>"),
        "{}",
        text.stdout
    );
}

#[test]
fn resolve_takes_several_paths_and_says_what_was_left() {
    let env = Env::new();
    let (_, mine) = env.start("mio");
    let (_, other) = env.start_as("otro", "otra");
    for name in ["a.txt", "b.txt"] {
        write(&other, name, "del tronco\n");
        write(&mine, name, "mío\n");
    }
    let first = env.run_as(&other, &["land", "antes"], Some("otra"));
    assert_eq!(first.code, 0, "{}", first.all());
    let clash = env.jig(&mine, &["sync"]);
    assert_eq!(clash.code, 3, "{}", clash.all());

    let some = env.jig(&mine, &["resolve", "a.txt", "c.txt", "b.txt", "--theirs"]);
    assert_ne!(some.code, 0, "{}", some.all());
    assert!(
        some.stderr
            .contains("Sin resolver  c.txt\n  resueltos: a.txt, b.txt\n"),
        "{}",
        some.all()
    );
    // What to do next is said once, at the end.
    assert_eq!(
        some.stdout.matches("siguiente:").count(),
        1,
        "{}",
        some.stdout
    );
    assert!(
        some.stdout.ends_with("  siguiente: jig land \"por qué\"\n"),
        "{}",
        some.stdout
    );
    assert_eq!(read(&mine, "a.txt"), "del tronco\n");
    assert_eq!(read(&mine, "b.txt"), "del tronco\n");
}

#[test]
fn release_takes_one_of_your_folders_by_id_or_path() {
    let env = Env::new();
    let (first, _) = env.start("uno");
    let (second, second_path) = env.start("dos");
    let (third, third_path) = env.start("tres");
    let (child, _) = env.start_as("hijo", "agente/sub");

    // By id from a directory that is no folder, and again.
    env.ok(env.outside(), &["release", &first]);
    assert_eq!(env.state(&first), "free");
    let again = env.ok(env.outside(), &["release", &first]);
    assert!(again.stdout.contains("ya no está"), "{}", again.all());

    // By id from another folder of yours, by path, and a sub-agent's.
    env.ok(&third_path, &["release", &second]);
    assert_eq!(env.state(&second), "free");
    assert!(second_path.exists());
    env.ok(env.outside(), &["release", third_path.to_str().unwrap()]);
    assert_eq!(env.state(&third), "free");
    env.ok(env.outside(), &["release", &child]);
    assert_eq!(env.state(&child), "free");
}

#[test]
fn release_by_name_never_takes_another_agents_folder_nor_drops_a_draft() {
    let env = Env::new();
    let (theirs, theirs_path) = env.start_as("ajena", "otra");
    let (mine, mine_path) = env.start("mia");
    for args in [
        &["release", theirs.as_str()][..],
        &["release", theirs_path.to_str().unwrap()],
    ] {
        for cwd in [env.outside(), mine_path.as_path()] {
            let o = env.jig(cwd, args);
            assert_eq!(o.code, 2, "{args:?}: {}", o.all());
            assert!(o.stderr.contains("no es tuya"), "{}", o.all());
        }
    }
    assert_eq!(env.state(&theirs), "busy");

    // Saying nothing about who you are is not being its owner.
    let nobody = env.run_as(env.outside(), &["release", &theirs], None);
    assert_eq!(nobody.code, 2, "{}", nobody.all());
    assert_eq!(env.state(&theirs), "busy");

    write(&mine_path, "a.txt", "sin entrar\n");
    let draft = env.jig(env.outside(), &["release", &mine]);
    assert_eq!(draft.code, 16, "{}", draft.all());
    let discard = env.jig(env.outside(), &["release", &mine, "--discard"]);
    assert_eq!(discard.code, 2, "{}", discard.all());
    assert_eq!(env.state(&mine), "busy");
    assert_eq!(read(&mine_path, "a.txt"), "sin entrar\n");
}

/// Two folders change line 2 of `a.txt`; the other one lands first and also changes `b.txt`.
fn clash(env: &Env) -> PathBuf {
    let (_, mine) = env.start("mia");
    let (_, theirs) = env.start_as("ajena", "otra");
    write(&theirs, "a.txt", "uno\nde otra\ntres\n");
    write(&theirs, "b.txt", "cambiado\n");
    let first = env.run_as(&theirs, &["land", "antes"], Some("otra"));
    assert_eq!(first.code, 0, "{}", first.all());
    write(&mine, "a.txt", "uno\nmío\ntres\n");
    write(&mine, "c.txt", "mía\n");
    mine
}

#[test]
fn a_refused_land_marks_the_clashing_files_and_nothing_else() {
    let env = Env::new();
    let mine = clash(&env);
    let refused = env.jig(&mine, &["land", "choca"]);
    assert_eq!(refused.code, 3, "{}", refused.all());
    let first = refused.stderr.lines().next().unwrap();
    assert!(
        first.starts_with("No entró  ")
            && first.contains("Dejé las marcas en a.txt")
            && first.contains("foto #"),
        "{}",
        refused.all()
    );
    let marked = read(&mine, "a.txt");
    assert!(
        marked.contains("<<<<<<< mine\nmío\n") && marked.contains("de otra\n>>>>>>> theirs"),
        "{marked}"
    );
    // What the trunk changed elsewhere stays out of the folder.
    assert_eq!(read(&mine, "b.txt"), "uno\ndos\ntres\n");
    assert_eq!(read(&mine, "c.txt"), "mía\n");

    write(&mine, "a.txt", "uno\nde las dos\ntres\n");
    env.ok(&mine, &["resolve", "a.txt"]);
    env.ok(&mine, &["land", "entra"]);
    for (path, content) in [
        ("a.txt", "uno\nde las dos\ntres\n"),
        ("b.txt", "cambiado\n"),
    ] {
        let shown = env.ok(env.outside(), &["cat", path, "--project", "demo"]);
        assert_eq!(shown.stdout, content);
    }
}

#[test]
fn undoing_the_marks_of_a_land_leaves_no_file_closing_as_it_stands() {
    let env = Env::new();
    let mine = clash(&env);
    let refused = env.jig(&mine, &["land", "choca"]);
    let photo = refused.stderr.split("foto #").nth(1).unwrap_or_default();
    let photo: String = photo.chars().take_while(char::is_ascii_digit).collect();
    env.ok(&mine, &["undo", &photo]);
    assert_eq!(read(&mine, "a.txt"), "uno\nmío\ntres\n");
    // Closing it as it stands would drop the trunk's side without saying so.
    let closed = env.jig(&mine, &["resolve", "a.txt"]);
    assert_eq!(closed.code, 2, "{}", closed.all());
    assert!(closed.stderr.contains("--theirs"), "{}", closed.all());
}

#[test]
fn a_reason_over_the_limit_keeps_every_word_in_the_notes() {
    let env = Env::new();
    let (_, folder) = env.start("largo");
    write(&folder, "a.txt", "otro\n");
    let sentence = "Esta frase del motivo mide lo suyo y termina aquí. ";
    let reason = sentence.repeat(14).trim_end().to_string();
    assert!(reason.chars().count() > 500);
    let notes = folder.join("nota.md");
    std::fs::write(&notes, "Lo que ya iba en las notas.").unwrap();
    let landed = env.ok(
        &folder,
        &["land", &reason, "--notes-file", notes.to_str().unwrap()],
    );
    assert!(
        landed.stdout.contains("el motivo pasaba de 500 caracteres"),
        "{}",
        landed.all()
    );
    let shown = env.ok(&folder, &["show", "@2", "--full", "--json"]);
    let text = serde_json::from_str::<Value>(&shown.stdout)
        .unwrap()
        .to_string();
    let head = sentence.repeat(9).trim_end().to_string();
    let rest = sentence.repeat(5).trim_end().to_string();
    assert!(text.contains(&format!("\"{head}\"")), "{text}");
    assert!(
        text.contains(&format!("{rest}\\n\\nLo que ya iba en las notas.")),
        "{text}"
    );
}

#[test]
fn a_version_glued_to_a_path_is_answered_with_the_command() {
    let env = Env::new();
    for spelled in ["a.txt@1", "@1:a.txt"] {
        for extra in [&[][..], &["--inline"]] {
            let args = [&["cat", spelled, "--project", "demo"][..], extra].concat();
            let o = env.jig(env.outside(), &args);
            assert_eq!(o.code, 2, "{args:?}: {}", o.all());
            assert!(
                o.stderr.contains("jig cat @1 a.txt --project demo"),
                "{}",
                o.all()
            );
        }
    }
    // A file of that very name is that file.
    let (_, folder) = env.start("literal");
    write(&folder, "a.txt@1", "soy yo\n");
    env.ok(&folder, &["land", "nombre raro"]);
    let shown = env.ok(env.outside(), &["cat", "a.txt@1", "--project", "demo"]);
    assert_eq!(shown.stdout, "soy yo\n");
}

#[test]
fn paths_joined_by_commas_are_refused_with_the_command() {
    let env = Env::new();
    let (_, folder) = env.start("comas");
    for name in ["a.txt", "b.txt", "c.txt", "x,y"] {
        write(&folder, name, "nuevo\n");
    }
    for args in [
        &["land", "dos a la vez", "--paths", "a.txt,b.txt"][..],
        &["land", "dos a la vez", "--paths", "c.txt", "a.txt,b.txt"],
    ] {
        let o = env.jig(&folder, args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.all());
        assert!(
            o.stderr.contains("jig land 'dos a la vez' --paths ")
                && o.stderr.contains("a.txt b.txt"),
            "{}",
            o.all()
        );
    }
    // Nothing entered, and a name with a comma is still a name.
    let landed = env.jig(&folder, &["land", "la coma", "--paths", "x,y"]);
    assert_eq!(landed.code, 0, "{}", landed.all());
    assert!(landed.stdout.contains("Entró @2"), "{}", landed.all());
}

#[test]
fn options_in_one_argument_a_folder_with_a_slash_and_a_question_after_dashes() {
    let env = Env::new();
    let glued = env.jig(
        env.outside(),
        &[
            "--server https://jig.test --project demo",
            "start",
            "una tarea",
        ],
    );
    assert_eq!(glued.code, 2, "{}", glued.all());
    assert!(
        glued
            .stderr
            .contains("jig --server https://jig.test --project demo start 'una tarea'"),
        "{}",
        glued.all()
    );

    let (_, folder) = env.start("carpeta");
    write(&folder, "sub/x.txt", "x\n");
    env.ok(&folder, &["land", "en sub"]);
    for dir in ["sub/", "sub"] {
        let log = env.ok(env.outside(), &["log", dir, "--project", "demo"]);
        assert!(log.stdout.contains("en sub"), "{dir}: {}", log.all());
    }

    let asked = env.ok(
        env.outside(),
        &["search", "--project", "demo", "--", "--tres"],
    );
    assert!(!asked.all().contains("uso: jig search"), "{}", asked.all());
}
