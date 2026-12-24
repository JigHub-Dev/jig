//! Petitions IN1, IN2 and IN4: creating, deleting and following the import of projects by protocol.

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use common::Daemon;
use serde_json::{Value, json};

#[test]
fn a_project_is_created_from_files_sent_inline() {
    let d = Daemon::launch();
    let made = d.ok(
        "project_create",
        json!({"project": "nuevo", "agent": "web-app", "files": [
            {"path": "README.md", "content": "hola\n"},
            {"path": "bin/run.sh", "content": "#!/bin/sh\n", "executable": true},
            {"path": "dato.bin", "content_base64": "AAEC"},
        ]}),
    );
    assert_eq!(made["tx"], 1, "{made}");
    assert_eq!(made["files"], 3, "{made}");
    let cat = |path: &str| {
        d.ok(
            "cat",
            json!({"project": "nuevo", "path": path, "inline": true}),
        )
    };
    assert_eq!(cat("README.md")["content"], "hola\n");
    assert_eq!(cat("bin/run.sh")["executable"], true);
    assert_eq!(cat("dato.bin")["size"], 3);
    let first = d.ok("show", json!({"project": "nuevo", "tx": 1}));
    assert!(first.to_string().contains("web-app"), "{first}");
    // It takes work like any other project.
    d.start("nuevo", "tarea", "a1");

    // Without files it is born empty.
    let empty = d.ok("project_create", json!({"project": "vacio"}));
    assert_eq!(empty["files"], 0, "{empty}");

    d.err("project_create", json!({"project": "nuevo"}));
    for (i, path) in ["../fuera", "/etc/x", ".jig/x"].iter().enumerate() {
        let name = format!("malo{i}");
        let e = d.err(
            "project_create",
            json!({"project": name, "files": [{"path": path, "content": "x"}]}),
        );
        assert_eq!(e["code"], "InvalidArgument", "{path}: {e}");
        d.err("project_info", json!({"project": name}));
    }
}

#[test]
fn deleting_asks_for_the_name_backs_up_first_and_frees_it() {
    let d = Daemon::launch();
    let create = json!({"project": "borrame", "files": [{"path": "a.txt", "content": "a\n"}]});
    d.ok("project_create", create.clone());
    let (folder, path) = d.start("borrame", "tarea", "a1");

    for bad in [
        json!({"project": "borrame"}),
        json!({"project": "borrame", "confirm": "otro"}),
    ] {
        let e = d.err("project_delete", bad);
        assert_eq!(e["details"]["reason"], "confirm_required", "{e}");
    }
    let confirmed = json!({"project": "borrame", "confirm": "borrame"});
    let e = d.err("project_delete", confirmed.clone());
    assert_eq!(e["details"]["reason"], "busy_folders", "{e}");
    d.ok("status", json!({"folder": folder, "agent": "a1"}));

    d.ok("release", json!({"folder": folder, "agent": "a1"}));
    let gone = d.ok("project_delete", confirmed.clone());
    assert_eq!(gone["deleted"], true, "{gone}");
    assert_eq!(gone["warnings"], json!([]), "{gone}");
    assert_eq!(gone["backup_skipped"], Value::Null, "{gone}");
    let backup = Path::new(gone["backup"]["path"].as_str().unwrap());
    assert!(
        backup.join("projects/borrame/log/trunk.log").is_file(),
        "{gone}"
    );
    assert!(!d.home.path().join("projects/borrame").exists());
    assert!(!path.exists(), "the free folder goes too");
    let e = d.err("project_info", json!({"project": "borrame"}));
    assert_eq!(e["code"], "NotFound", "{e}");
    assert_eq!(d.err("project_delete", confirmed)["code"], "NotFound");

    // The name is free again.
    d.ok("project_create", create);
    d.start("borrame", "otra", "a1");
}

#[test]
fn deleting_removes_everything_under_the_work_folder_without_following_links() {
    let d = Daemon::launch();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("queda"), "x").unwrap();
    for name in ["borrame", "vecino"] {
        d.ok("project_create", json!({"project": name}));
        std::fs::create_dir_all(d.work.path().join(name).join(".resolve/paquete")).unwrap();
    }
    let work = d.work.path().join("borrame");
    std::os::unix::fs::symlink(outside.path(), work.join(".resolve/enlace")).unwrap();

    let gone = d.ok(
        "project_delete",
        json!({"project": "borrame", "confirm": "borrame"}),
    );
    assert_eq!(gone["warnings"], json!([]), "{gone}");
    assert!(!work.exists());
    assert!(
        outside.path().join("queda").is_file(),
        "a link is not followed"
    );
    assert!(d.work.path().join("vecino/.resolve/paquete").is_dir());

    // A link in the place of the work folder is left alone and reported.
    std::fs::remove_dir_all(d.work.path().join("vecino")).unwrap();
    std::os::unix::fs::symlink(outside.path(), d.work.path().join("vecino")).unwrap();
    let gone = d.ok(
        "project_delete",
        json!({"project": "vecino", "confirm": "vecino"}),
    );
    assert_ne!(gone["warnings"], json!([]), "{gone}");
    assert!(outside.path().join("queda").is_file());
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=Ana", "-c", "user.email=ana@ejemplo.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_git_import_says_how_far_it_is() {
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    for i in 0..3 {
        common::write(repo.path(), "a.txt", &format!("{i}\n"));
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "c"]);
    }
    let d = Daemon::launch();
    let status = |name: &str| -> Value { d.ok("import_status", json!({"project": name})) };
    assert_eq!(status("g")["state"], "unknown");
    d.ok("git_import", json!({"project": "g", "repo": repo.path()}));
    let done = status("g");
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(
        (&done["done"], &done["total"]),
        (&json!(3), &json!(3)),
        "{done}"
    );

    // A failed import is told as such, and nothing appears.
    let not_a_repo = tempfile::tempdir().unwrap();
    d.err(
        "git_import",
        json!({"project": "h", "repo": not_a_repo.path()}),
    );
    let failed = status("h");
    assert_eq!(failed["state"], "failed", "{failed}");
    assert!(failed["error"]["message"].is_string(), "{failed}");
    d.err("project_info", json!({"project": "h"}));
}

#[test]
fn an_export_refuses_private_paths_unless_asked() {
    let project = tempfile::tempdir().unwrap();
    common::write(project.path(), "a.txt", "a\n");
    common::write(project.path(), "cloud/billing.rs", "// private\n");
    common::write(
        project.path(),
        "jig.toml",
        "[export]\nprivate = [\"crates/jig-cloud*/**\", \"cloud/**\"]\n",
    );
    let d = Daemon::launch();
    d.import("p", project.path(), false);
    let out = tempfile::tempdir().unwrap();
    for op in ["export", "git_export"] {
        let dest = out.path().join(op);
        let refused = d.err(op, json!({"project": "p", "dest": dest}));
        assert_eq!(refused["details"]["reason"], "private_paths", "{refused}");
        assert_eq!(refused["details"]["paths"][0], "cloud/billing.rs");
        assert!(!dest.exists(), "{op}");
        d.ok(
            op,
            json!({"project": "p", "dest": dest, "include_private": true}),
        );
    }
}

#[test]
fn a_restricted_import_reads_only_from_the_import_roots() {
    let project = tempfile::tempdir().unwrap();
    common::write(project.path(), "a.txt", "a\n");
    let d = Daemon::launch();
    for (op, source) in [("import", "dir"), ("git_import", "repo")] {
        let mut args = json!({"project": "x", "restricted": true});
        args[source] = json!(project.path());
        let refused = d.err(op, args);
        assert_eq!(refused["details"]["reason"], "import_root", "{refused}");
    }
    d.err("project_info", json!({"project": "x"}));
}

/// A repository whose configuration and hooks all leave a witness file if anything runs them.
struct Trap {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    head: String,
}

impl Trap {
    fn new(bare: bool) -> Trap {
        let tmp = tempfile::tempdir().unwrap();
        let (work, scripts) = (tmp.path().join("work"), tmp.path().join("scripts"));
        std::fs::create_dir(&work).unwrap();
        std::fs::create_dir(&scripts).unwrap();
        std::fs::create_dir(tmp.path().join("witness")).unwrap();
        // With content: git does not check who owns an empty repository.
        git(&work, &["init", "-q"]);
        common::write(&work, "a.txt", "a\n");
        common::write(
            &work,
            ".gitattributes",
            "a.txt filter=trap diff=trap merge=trap\n",
        );
        common::write(tmp.path(), "outside", "fuera del repositorio\n");
        std::os::unix::fs::symlink(tmp.path().join("outside"), work.join("abs")).unwrap();
        std::os::unix::fs::symlink("../../../../outside", work.join("up")).unwrap();
        // A submodule whose configuration asks to run a script.
        let modules = format!(
            "[submodule \"sub\"]\n\tpath = sub\n\turl = {0}\n\tupdate = !{0}\n",
            scripts.join("submodule").display()
        );
        common::write(&work, ".gitmodules", &modules);
        git(&work, &["add", "-A"]);
        let gitlink = format!("160000,{},sub", "1".repeat(40));
        git(&work, &["update-index", "--add", "--cacheinfo", &gitlink]);
        git(&work, &["commit", "-q", "-m", "c"]);
        let out = Command::new("git")
            .arg("-C")
            .arg(&work)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let repo = if bare {
            let repo = tmp.path().join("bare.git");
            git(
                tmp.path(),
                &["clone", "-q", "--bare", "work", repo.to_str().unwrap()],
            );
            repo
        } else {
            work
        };
        let git_dir = if bare {
            repo.clone()
        } else {
            repo.join(".git")
        };

        let witness = tmp.path().join("witness");
        let script = |path: PathBuf| {
            let name = path.file_name().unwrap().to_str().unwrap();
            let dir = path.parent().unwrap().file_name().unwrap();
            let mark = witness.join(format!("{}-{name}", dir.to_str().unwrap()));
            // A filter must give back what it reads.
            let then = if name == "smudge" || name == "clean" {
                "cat\n"
            } else {
                ""
            };
            let text = format!("#!/bin/sh\n: > '{}'\n{then}", mark.display());
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        std::fs::create_dir_all(git_dir.join("hooks")).unwrap();
        for hook in ["post-checkout", "post-receive", "reference-transaction"] {
            script(scripts.join(hook));
            script(git_dir.join("hooks").join(hook));
        }
        let fsmonitor = script(scripts.join("fsmonitor"));
        let pack = script(scripts.join("pack-objects"));
        // A bare repository need not read the attributes of its commits.
        std::fs::create_dir_all(git_dir.join("info")).unwrap();
        common::write(&git_dir, "info/attributes", "a.txt filter=trap\n");
        let (smudge, clean) = (
            script(scripts.join("smudge")),
            script(scripts.join("clean")),
        );
        let alias = script(scripts.join("alias"));
        script(scripts.join("submodule"));
        let shell = format!("!{}", alias.display());
        let update = format!("!{}", scripts.join("submodule").display());
        let path = |p: &Path| p.to_str().unwrap().to_string();
        for (key, value) in [
            ("core.hooksPath", path(&scripts)),
            ("core.fsmonitor", path(&fsmonitor)),
            ("core.alternateRefsCommand", path(&alias)),
            ("uploadpack.packObjectsHook", path(&pack)),
            ("alias.trap", shell.clone()),
            ("alias.upload-pack", shell.clone()),
            ("alias.clone", shell),
            ("filter.trap.smudge", path(&smudge)),
            ("filter.trap.clean", path(&clean)),
            ("diff.trap.textconv", path(&alias)),
            ("merge.trap.driver", path(&alias)),
        ] {
            git(&repo, &["config", key, &value]);
        }
        let trap = Trap { tmp, repo, head };

        // The traps do go off for a git that reads this configuration: the test is not blind.
        git(&trap.repo, &["trap"]);
        git(&trap.repo, &["cat-file", "--filters", "HEAD:a.txt"]);
        let blob = trap.tmp.path().join("outside");
        git(
            &trap.repo,
            &["hash-object", "--path=a.txt", blob.to_str().unwrap()],
        );
        for ran in ["scripts-alias", "scripts-smudge", "scripts-clean"] {
            assert!(trap.ran().contains(&ran.into()), "{ran}: {:?}", trap.ran());
        }
        git(&trap.repo, &["update-ref", "refs/control", "HEAD"]);
        assert!(trap.ran().contains(&"scripts-reference-transaction".into()));
        if !bare {
            // Git refuses the submodule command of `.gitmodules` if it looks at it.
            let quiet = "--ignore-submodules=all";
            git(&trap.repo, &["status", "--porcelain", quiet]);
            assert!(trap.ran().contains(&"scripts-fsmonitor".into()));
        }
        let own_hooks = format!("core.hooksPath={}", git_dir.join("hooks").display());
        git(
            &trap.repo,
            &["-c", &own_hooks, "update-ref", "-d", "refs/control"],
        );
        assert!(trap.ran().contains(&"hooks-reference-transaction".into()));
        for mark in trap.ran() {
            std::fs::remove_file(trap.tmp.path().join("witness").join(mark)).unwrap();
        }
        // Set last: the filter process would take the place of `smudge` and `clean` above, and git
        // refuses to go on at all with a submodule command in its configuration.
        let process = path(&scripts.join("alias"));
        for (key, value) in [
            ("filter.trap.process", &process),
            ("submodule.sub.update", &update),
        ] {
            git(&trap.repo, &["config", key, value]);
        }
        trap
    }

    /// The scripts that have run.
    fn ran(&self) -> Vec<String> {
        std::fs::read_dir(self.tmp.path().join("witness"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// `git_import` of the repository brings its commit and runs none of its scripts.
    fn import(&self) {
        let d = Daemon::launch();
        d.ok("git_import", json!({"project": "t", "repo": self.repo}));
        let index = d.ok("git_index", json!({"project": "t"}));
        assert_eq!(index["entries"][0]["origin_commit"], self.head, "{index}");

        // Links that leave the tree are left out, as is the submodule; nothing outside is touched.
        let outside = self.tmp.path().join("outside");
        let (folder, path) = d.start("t", "tarea", "a1");
        for link in ["abs", "up"] {
            assert!(
                std::fs::symlink_metadata(path.join(link)).is_err(),
                "{link}"
            );
        }
        assert!(!path.join("sub").join(".git").exists());
        d.ok("release", json!({"folder": folder, "agent": "a1"}));
        assert_eq!(
            std::fs::read_to_string(outside).unwrap(),
            "fuera del repositorio\n"
        );
        assert_eq!(self.ran(), Vec::<String>::new(), "{}", self.repo.display());
    }
}

#[test]
fn a_git_import_runs_nothing_of_the_repository_it_reads() {
    for bare in [false, true] {
        Trap::new(bare).import();
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `program` as root: directly, or through `sudo` when it asks for no password.
fn as_root(program: &str) -> Command {
    if run(Command::new("id").arg("-u")) == "0" {
        return Command::new(program);
    }
    let mut cmd = Command::new("sudo");
    cmd.args(["-n", program]);
    cmd
}

/// A system user that lasts as long as the test. The paths it was given come back on drop, so that
/// their temporary directories can be removed.
struct OtherUser {
    name: String,
    given: Vec<PathBuf>,
}

impl OtherUser {
    /// `Err` says why no user can be made here.
    fn create() -> Result<OtherUser, String> {
        if !cfg!(target_os = "linux") {
            return Err("crear el usuario de prueba solo está escrito para Linux".into());
        }
        match as_root("true").output() {
            Ok(o) if o.status.success() => {}
            _ => return Err("no soy root y `sudo -n` pide clave".into()),
        }
        // Several tests of this process make one at the same time: the pid alone is not enough.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "jigt{}{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        // One a killed run left under this name goes first.
        if Command::new("id")
            .arg(&name)
            .output()
            .is_ok_and(|o| o.status.success())
        {
            run(as_root("userdel").arg(&name));
        }
        // The guard exists before the user does: a panic from here on still removes it.
        let other = OtherUser {
            name,
            given: Vec::new(),
        };
        run(as_root("useradd").args([
            "--no-create-home",
            "--shell",
            "/usr/sbin/nologin",
            &other.name,
        ]));
        Ok(other)
    }

    /// Makes `dir` this user's, readable (not writable) by everyone else.
    fn give(&mut self, dir: &Path) {
        self.given.push(dir.to_path_buf());
        run(as_root("chmod").args(["-R", "u+rwX,go+rX,go-w"]).arg(dir));
        run(as_root("chown").arg("-R").arg(&self.name).arg(dir));
    }
}

impl Drop for OtherUser {
    fn drop(&mut self) {
        let me = run(Command::new("id").arg("-u"));
        for dir in &self.given {
            let _ = as_root("chown").arg("-R").arg(&me).arg(dir).status();
        }
        let removed = as_root("userdel").arg(&self.name).status();
        if !removed.is_ok_and(|s| s.success()) {
            eprintln!("AVISO: queda el usuario de prueba {}", self.name);
        }
    }
}

/// The case of a web app: the clone belongs to the web app's user and `jigd`, another user, reads it.
#[test]
fn a_git_import_reads_a_repository_that_belongs_to_another_user() {
    let mut other = match OtherUser::create() {
        Ok(other) => other,
        Err(why) => {
            // Straight to stderr: the test harness does not capture it.
            let _ = writeln!(
                std::io::stderr(),
                "SALTADA a_git_import_reads_a_repository_that_belongs_to_another_user: {why}"
            );
            return;
        }
    };
    for bare in [false, true] {
        let trap = Trap::new(bare);
        other.give(&trap.repo);

        // With jig's environment and no `safe.directory`, git refuses to work in this repository...
        let as_jig = || {
            let mut cmd = Command::new("git");
            cmd.env("LC_ALL", "C")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            cmd
        };
        let status = as_jig()
            .arg("-C")
            .arg(&trap.repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&status.stderr);
        assert!(said.contains("dubious ownership"), "bare={bare}: {said}");
        // ...and to copy it. Git 2.53 does not check the owner of what `upload-pack` serves: there the
        // import below passes with or without the fix, and the test says so.
        let out = as_jig()
            .args(["clone", "--mirror", "--no-local", "--quiet", "--"])
            .arg(&trap.repo)
            .arg(trap.tmp.path().join("refused.git"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            let _ = writeln!(
                std::io::stderr(),
                "AVISO (bare={bare}): este git copia un repositorio de otro usuario sin safe.directory; aquí no se prueba el arreglo"
            );
        } else {
            assert!(said.contains("dubious ownership"), "bare={bare}: {said}");
        }

        trap.import();
    }
}

/// `jigd` with `root` as its only import root.
fn with_import_root(root: &Path) -> Daemon {
    let mut d = Daemon::launch();
    d.stop();
    common::write(
        d.home.path(),
        "jigd.toml",
        &format!("[intake]\nimport_roots = [\"{}\"]\n", root.display()),
    );
    d.restart();
    d
}

#[test]
fn over_the_network_only_the_import_roots_are_read() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    common::write(elsewhere.path(), "secret", "s\n");
    let leaking = root.path().join("leaking");
    std::fs::create_dir(&leaking).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), leaking.join("out")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), root.path().join("linked")).unwrap();
    let sound = root.path().join("sound");
    std::fs::create_dir(&sound).unwrap();
    common::write(&sound, "a.txt", "a\n");

    let no_roots = Daemon::launch();
    let args = json!({"project": "x", "dir": sound, "over_network": true});
    assert_eq!(
        no_roots.err("import", args)["details"]["reason"],
        "import_root"
    );

    let d = with_import_root(root.path());
    for dir in [
        elsewhere.path().to_path_buf(),
        leaking,
        root.path().join("linked"),
    ] {
        let args = json!({"project": "x", "dir": dir, "over_network": true});
        assert_eq!(
            d.err("import", args)["details"]["reason"],
            "import_root",
            "{dir:?}"
        );
    }
    d.ok(
        "import",
        json!({"project": "x", "dir": sound, "over_network": true}),
    );

    // Repositories that borrow from elsewhere or bring something to run.
    for (name, file, text) in [
        ("alternates", "objects/info/alternates", "/tmp\n"),
        ("common", "commondir", "/tmp\n"),
        ("hook", "hooks/post-checkout", "#!/bin/sh\n"),
        ("config", "config", "[core]\n\tfsmonitor = /tmp/x\n"),
        ("included", "config", "[include]\n\tpath = /etc/passwd\n"),
    ] {
        let repo = root.path().join(name);
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "--bare"]);
        std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
        std::fs::write(repo.join(file), text).unwrap();
        let args = json!({"project": "y", "repo": repo, "over_network": true});
        let e = d.err("git_import", args);
        assert_eq!(e["details"]["reason"], "import_repository", "{name}: {e}");
    }
    let linked = root.path().join("objects-linked");
    std::fs::create_dir(&linked).unwrap();
    git(&linked, &["init", "-q", "--bare"]);
    std::fs::remove_dir_all(linked.join("objects")).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), linked.join("objects")).unwrap();
    let args = json!({"project": "y", "repo": linked, "over_network": true});
    assert_eq!(
        d.err("git_import", args)["details"]["reason"],
        "import_repository"
    );
}

#[test]
fn a_network_push_reads_a_repository_of_another_user_only_inside_the_roots() {
    let root = tempfile::tempdir().unwrap();
    let d = with_import_root(root.path());
    let project = common::synthetic_project(&[("a.txt", "a\n")]);
    d.import("demo", project.path(), false);
    let mirror = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let (path, base) = (
        mirror["path"].as_str().unwrap().to_string(),
        mirror["head_commit"].as_str().unwrap().to_string(),
    );
    let repo = root.path().join("c");
    git(root.path(), &["clone", "-q", "--no-local", &path, "c"]);
    common::write(&repo, "nuevo.txt", "n\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "mine"]);
    let out = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let push = |gitdir: &Path| {
        json!({"project": "demo", "gitdir": gitdir, "sha": sha, "base": base,
               "over_network": true})
    };

    // Outside the roots: refused for that, before `git` looks (it is not even a repository).
    let elsewhere = tempfile::tempdir().unwrap();
    let e = d.err("git_push", push(elsewhere.path()));
    assert_eq!(e["details"]["reason"], "import_root", "{e}");

    let mut other = match OtherUser::create() {
        Ok(other) => Some(other),
        Err(why) => {
            let _ = writeln!(std::io::stderr(), "AVISO: sin otro usuario: {why}");
            None
        }
    };
    if let Some(other) = &mut other {
        other.give(&repo);
    }
    assert_eq!(d.ok("git_push", push(&repo.join(".git")))["commits"], 1);
}

/// `git` with `input` on its standard input; returns what it prints.
fn git_in(repo: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=Ana", "-c", "user.email=ana@ejemplo.com"])
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_tree_that_names_the_git_directory_is_not_imported_with_or_without_history() {
    let d = Daemon::launch();
    for name in [".GIT", ".git ", ".git\u{200c}", "git~1", ".."] {
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q", "--bare"]);
        let blob = git_in(repo.path(), &["hash-object", "-w", "--stdin"], "x\n");
        let inner = git_in(
            repo.path(),
            &["mktree"],
            &format!("100644 blob {blob}\tconfig\n"),
        );
        let tree = git_in(
            repo.path(),
            &["mktree"],
            &format!("040000 tree {inner}\t{name}\n"),
        );
        let commit = git_in(repo.path(), &["commit-tree", &tree, "-m", "c"], "");
        git(repo.path(), &["update-ref", "refs/heads/main", &commit]);
        for history in [true, false] {
            let e = d.err(
                "git_import",
                json!({"project": "x", "repo": repo.path(), "history": history}),
            );
            assert_eq!(e["code"], "InvalidArgument", "{name:?} {history}: {e}");
        }
        d.err("project_info", json!({"project": "x"}));
    }
}

#[test]
fn a_network_push_over_the_quota_is_cut_while_it_is_read() {
    let root = tempfile::tempdir().unwrap();
    let d = with_import_root(root.path());
    let project = common::synthetic_project(&[("a.txt", "a\n")]);
    d.import("demo", project.path(), false);
    let mirror = d.ok("git_mirror", json!({"project": "demo", "sync": true}));
    let (path, base) = (
        mirror["path"].as_str().unwrap().to_string(),
        mirror["head_commit"].as_str().unwrap().to_string(),
    );
    let repo = root.path().join("c");
    git(root.path(), &["clone", "-q", "--no-local", &path, "c"]);
    common::write(&repo, "big.txt", &"x".repeat(4 << 20));
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "big"]);
    let sha = git_in(&repo, &["rev-parse", "HEAD"], "");
    let used = d.ok("usage", json!({"project": "demo"}))["bytes"]
        .as_u64()
        .unwrap();
    d.ok(
        "project_quota",
        json!({"project": "demo", "quota_bytes": used + (1 << 20)}),
    );
    let e = d.err(
        "git_push",
        json!({"project": "demo", "gitdir": repo.join(".git"), "sha": sha, "base": base,
               "over_network": true}),
    );
    assert_eq!(e["code"], "QuotaExceeded", "{e}");
}

#[test]
fn a_folder_whose_marker_names_another_home_is_left_alone() {
    let d = Daemon::launch();
    let source = common::synthetic_project(&[]);
    d.import("demo", source.path(), false);
    let (folder, dir) = d.start("demo", "mine", "ana");
    let other = tempfile::tempdir().unwrap();
    let path = dir.join(".jig/folder.json");
    let mut marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    marker["home"] = serde_json::json!(other.path());
    let taken = serde_json::to_vec(&marker).unwrap();
    std::fs::write(&path, &taken).unwrap();
    let refused = d.call("sync", serde_json::json!({"folder": folder}));
    assert_eq!(refused["error"]["code"], "Conflict", "{refused}");
    assert_eq!(std::fs::read(&path).unwrap(), taken);
}
