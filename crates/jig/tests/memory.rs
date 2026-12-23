//! What `jigd` itself takes while hostile and heavy histories are uploaded with `jig git upload`: the
//! cases of a hosting rehearsal of `git upload`, against a real `jigd` over HTTPS. Run it
//! under the memory limit of the unit, and alone:
//! `systemd-run --user --scope -p MemoryMax=1664M cargo test -p jig --test memory -- --ignored`
#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_runner::client::Key;
use serde_json::{Value, json};
use tempfile::TempDir;

const ISS: &str = "https://issuer.test";
const MIB: usize = 1 << 20;
/// The most `jigd` may grow over what it takes idle.
const CEILING_KB: u64 = 300 * 1024;

struct Jigd {
    child: Child,
    home: TempDir,
    cfg: TempDir,
    _work: TempDir,
    issuer: Key,
    url: String,
}

impl Drop for Jigd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn temp(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .unwrap()
}

fn jigd_path() -> PathBuf {
    let dir = Path::new(env!("CARGO_BIN_EXE_jig"))
        .parent()
        .unwrap()
        .to_path_buf();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "-j", "3", "-p", "jigd", "--bin", "jigd"])
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if dir.ends_with("release") {
        cmd.arg("--release");
    }
    assert!(cmd.status().unwrap().success(), "could not build jigd");
    dir.join("jigd")
}

fn start() -> Jigd {
    let jigd = jigd_path();
    let (home, work, cfg) = (temp("h"), temp("w"), temp("c"));
    let certified = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).unwrap();
    std::fs::write(cfg.path().join("cert.pem"), certified.cert.pem()).unwrap();
    std::fs::write(
        cfg.path().join("key.pem"),
        certified.signing_key.serialize_pem(),
    )
    .unwrap();
    let issuer = Key::load_or_create(&cfg.path().join("issuer.key")).unwrap();
    let mut jwk = issuer.jwk();
    jwk["kid"] = json!("k1");
    std::fs::write(
        cfg.path().join("jwks.json"),
        json!({"keys": [jwk]}).to_string(),
    )
    .unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("https://127.0.0.1:{port}");
    let dir = cfg.path().display();
    // The caps of a small hosting.
    std::fs::write(
        home.path().join("jigd.toml"),
        format!(
            "[server]\nhost_only = true\n\n[intake]\nland_max_mb = 128\nimport_max_mb = 2048\nnew_project_quota_mb = 2048\n\n\
             [net]\nlisten = \"127.0.0.1:{port}\"\ntls_cert = \"{dir}/cert.pem\"\ntls_key = \"{dir}/key.pem\"\n\
             public_url = \"{url}\"\n\n[auth.issuers.main]\niss = \"{ISS}\"\naudience = \"{url}\"\n\
             jwks = \"file://{dir}/jwks.json\"\nmax_lifetime_s = 3600\n"
        ),
    )
    .unwrap();
    // The memory limit of the unit, where there is a user manager to set it.
    let scope = [
        "--user",
        "--scope",
        "-q",
        "-p",
        "MemoryMax=1664M",
        "-p",
        "MemorySwapMax=0",
    ];
    let limited = Command::new("systemd-run")
        .args(scope)
        .arg("true")
        .status()
        .is_ok_and(|s| s.success());
    let mut command = if limited {
        let mut command = Command::new("systemd-run");
        command.args(scope).arg(jigd);
        command
    } else {
        eprintln!("AVISO: sin systemd-run: jigd corre sin límite de memoria");
        Command::new(jigd)
    };
    let child = command
        .arg("--home")
        .arg(home.path())
        .arg("--work")
        .arg(work.path())
        .env("JIG_DIE_WITH_PID", std::process::id().to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "jigd did not listen"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    Jigd {
        child,
        home,
        cfg,
        _work: work,
        issuer,
        url,
    }
}

impl Jigd {
    fn create(&self, project: &str) {
        let mut socket = UnixStream::connect(self.home.path().join("jigd.sock")).unwrap();
        let line = json!({"id": project, "op": "project_create", "args": {"project": project}});
        writeln!(socket, "{line}").unwrap();
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], true, "{reply}");
    }

    fn status_kb(&self, key: &str) -> u64 {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).unwrap();
        let line = status.lines().find(|l| l.starts_with(key)).unwrap();
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    /// `jig git upload` of `repo` to `project`, from a machine of its own.
    fn upload(&self, project: &str, repo: &Path) -> (bool, String) {
        let home = temp("m");
        let authority = self.url.trim_start_matches("https://");
        let key =
            Key::load_or_create(&home.path().join("remotes").join(authority).join("dpop.key"))
                .unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let token = self.issuer.jws(
            &json!({"alg": "Ed25519", "typ": "at+jwt", "kid": "k1"}),
            &json!({
                "iss": ISS, "aud": self.url, "sub": project, "client_id": "jig", "human": project,
                "scope": format!("project:{project}:read project:{project}:land"),
                "jti": format!("{project}-{now}"), "iat": now, "exp": now + 3600,
                "cnf": {"jkt": key.thumbprint()},
            }),
        );
        let token_file = home.path().join("token");
        std::fs::write(&token_file, token).unwrap();
        let out = Command::new("timeout")
            .arg("600")
            .arg(env!("CARGO_BIN_EXE_jig"))
            .args(["--server", &self.url, "--project", project, "git", "upload"])
            .arg(repo)
            .current_dir(home.path())
            .env("JIG_HOME", home.path())
            .env("JIG_TOKEN_FILE", &token_file)
            .env("JIG_CA_FILE", self.cfg.path().join("cert.pem"))
            .env_remove("JIG_REMOTE")
            .env_remove("JIG_FOLDER_PATH")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn leftovers(&self) -> Vec<PathBuf> {
        ["git-bundle", "uploads/.new"]
            .iter()
            .flat_map(|d| {
                std::fs::read_dir(self.home.path().join(d))
                    .into_iter()
                    .flatten()
            })
            .map(|e| e.unwrap().path())
            .collect()
    }
}

fn git(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Ensayo",
            "-c",
            "user.email=ensayo@ejemplo.test",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn repository() -> TempDir {
    let repo = temp("g");
    git(repo.path(), &["init", "-q", "-b", "main"], b"");
    repo
}

/// Bytes that do not compress.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(len);
    out
}

/// Makes the bytes of one file when they are written.
type Content = Box<dyn Fn() -> Vec<u8>>;

/// One commit per entry of `commits`, each with `files` of name and content.
fn fast_import(commits: &[Vec<(String, Content)>]) -> TempDir {
    let repo = repository();
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["-c", "core.compression=1", "fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut to = child.stdin.take().unwrap();
    for (n, files) in commits.iter().enumerate() {
        write!(
            to,
            "commit refs/heads/main\ncommitter E <e@ejemplo.test> {} +0000\ndata 2\nc\n\n",
            1_700_000_000 + n
        )
        .unwrap();
        for (name, content) in files {
            let data = content();
            write!(to, "M 100644 inline {name}\ndata {}\n", data.len()).unwrap();
            to.write_all(&data).unwrap();
            writeln!(to).unwrap();
        }
    }
    drop(to);
    assert!(child.wait().unwrap().success());
    repo
}

fn heavy(files: usize, mib: usize) -> TempDir {
    let commit = (0..files)
        .map(|i| {
            let content: Content =
                Box::new(move || noise(mib * MIB, i as u64 + 1));
            (format!("a{i:02}.bin"), content)
        })
        .collect();
    fast_import(&[commit])
}

/// A couple of megabytes of pack that are two files of 850 MiB, the second a difference of the first.
fn swollen() -> TempDir {
    let zeros = |tail: Vec<u8>| -> Content {
        Box::new(move || {
            let mut data = vec![0; 850 * MIB - tail.len()];
            data.extend_from_slice(&tail);
            data
        })
    };
    let repo = fast_import(&[
        vec![("grande.bin".to_string(), zeros(vec![0; 1024]))],
        vec![("grande.bin".to_string(), zeros(noise(1024, 9)))],
    ]);
    git(repo.path(), &["config", "core.bigFileThreshold", "4g"], b"");
    git(
        repo.path(),
        &["repack", "-adfq", "--window=2", "--depth=2"],
        b"",
    );
    repo
}

fn delta() -> TempDir {
    let first: Content = Box::new(|| noise(300 * MIB, 7));
    let second: Content = Box::new(|| {
        let mut data = noise(300 * MIB, 7);
        data.truncate(300 * MIB - 1024);
        data.extend(noise(1024, 8));
        data
    });
    fast_import(&[
        vec![("grande.bin".to_string(), first)],
        vec![("grande.bin".to_string(), second)],
    ])
}

fn bomb() -> TempDir {
    let repo = repository();
    let leaf = git(repo.path(), &["hash-object", "-w", "--stdin"], b"x\n");
    let ten = |mode: &str, kind: &str, name: &str, id: &str| {
        (0..10)
            .map(|i| format!("{mode} {kind} {id}\t{name}{i}\n"))
            .collect::<String>()
    };
    let mut level = git(
        repo.path(),
        &["mktree"],
        ten("100644", "blob", "f", &leaf).as_bytes(),
    );
    for _ in 0..8 {
        level = git(
            repo.path(),
            &["mktree"],
            ten("040000", "tree", "d", &level).as_bytes(),
        );
    }
    let commit = git(repo.path(), &["commit-tree", &level, "-m", "bomba"], b"");
    git(
        repo.path(),
        &["update-ref", "refs/heads/main", &commit],
        b"",
    );
    repo
}

fn many(commits: usize) -> TempDir {
    let repo = repository();
    let mut stream = String::new();
    for n in 0..commits {
        stream.push_str(&format!(
            "commit refs/heads/main\ncommitter Persona <persona.de.ensayo.numero.uno@ejemplo.test> {} +0000\ndata 2\nc\n\n",
            1_700_000_000 + n
        ));
    }
    git(repo.path(), &["fast-import", "--quiet"], stream.as_bytes());
    repo
}

#[derive(Clone, Copy, PartialEq)]
enum Expect {
    Enters,
    Refused,
}

#[test]
#[ignore = "heavy: run alone, under the memory limit of the unit"]
fn jigd_stays_small_and_up_whatever_is_uploaded() {
    use Expect::{Enters, Refused};
    let (normal, fits) = (heavy(1, 1), heavy(12, 10));
    let repos = [
        ("grande", heavy(6, 100), Refused),
        ("hinchado", swollen(), Refused),
        ("bomba", bomb(), Refused),
        ("delta", delta(), Refused),
        ("c250k", many(250_000), Refused),
        ("cabe", fits, Enters),
    ];
    let mut jigd = start();
    let pid = jigd.child.id();
    let cases: &[&[usize]] = &[
        &[0],
        &[1],
        &[2],
        &[3],
        &[4],
        &[5],
        &[1, 4],
        &[2, 2],
        &[5, 5],
    ];
    let mut failed = Vec::new();
    for (round, case) in cases.iter().enumerate() {
        let names: Vec<&str> = case.iter().map(|i| repos[*i].0).collect();
        let label = names.join("+");
        let projects: Vec<String> = (0..case.len()).map(|n| format!("r{round}-{n}")).collect();
        for project in &projects {
            jigd.create(project);
        }
        let idle = jigd.status_kb("VmRSS:");
        // Starts the peak again from here.
        std::fs::write(format!("/proc/{pid}/clear_refs"), "5").unwrap();
        let started = Instant::now();
        let outcomes: Vec<(bool, String)> = std::thread::scope(|scope| {
            let running: Vec<_> = case
                .iter()
                .zip(&projects)
                .map(|(i, project)| {
                    let (jigd, repo) = (&jigd, repos[*i].1.path());
                    scope.spawn(move || jigd.upload(project, repo))
                })
                .collect();
            running.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let up = jigd.child.try_wait().unwrap().is_none();
        assert!(up, "{label}: jigd died: {outcomes:?}");
        let grown = jigd.status_kb("VmHWM:").saturating_sub(idle);
        eprintln!(
            "MEDIDA {label}: jigd +{} MiB (idle {} MiB), {} s",
            grown / 1024,
            idle / 1024,
            started.elapsed().as_secs()
        );
        for (i, (ok, text)) in case.iter().zip(&outcomes) {
            eprintln!(
                "  {}: {}",
                repos[*i].0,
                text.trim().lines().last().unwrap_or("")
            );
            if *ok != (repos[*i].2 == Enters) {
                failed.push(format!("{label}: {} ended ok={ok}: {text}", repos[*i].0));
            }
        }
        if grown > CEILING_KB {
            failed.push(format!("{label}: jigd grew {} MiB", grown / 1024));
        }
        let left = jigd.leftovers();
        if !left.is_empty() {
            failed.push(format!("{label}: left {left:?}"));
        }
        let next = format!("n{round}");
        jigd.create(&next);
        let (ok, text) = jigd.upload(&next, normal.path());
        assert!(ok, "{label}: the next upload failed: {text}");
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
