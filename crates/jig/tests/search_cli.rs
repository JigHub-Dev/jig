//! F10 end to end: `jig search` with real `jig` and `jigd` processes in a temporary home. No model is
//! installed there, so the answer is the lexical one and says so.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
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
        cmd.args(["build", "-p", "jig-server", "--bin", "jigd"])
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if dir.ends_with("release") {
            cmd.arg("--release");
        }
        assert!(cmd.status().unwrap().success(), "could not build jigd");
    });
    jigd
}

impl Env {
    fn jig(&self, cwd: &Path, args: &[&str]) -> Out {
        let o = Command::new(env!("CARGO_BIN_EXE_jig"))
            .args(args)
            .current_dir(cwd)
            .env("JIG_HOME", self.home.path())
            .env("JIG_WORK", self.work.path())
            .env("JIG_JIGD", jigd_path())
            .env("JIG_DIE_WITH_PID", std::process::id().to_string())
            .env("JIG_AGENT", "agente")
            .env_remove("JIG_NO_AUTOSTART")
            .output()
            .unwrap();
        Out {
            code: o.status.code().unwrap(),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // Ask the server of this temporary home for its pid and end exactly that process.
        if let Ok(mut s) = UnixStream::connect(self.home.path().join("jigd.sock")) {
            let _ = s.write_all(b"{\"id\":\"bye\",\"op\":\"ping\",\"args\":{}}\n");
            let mut line = String::new();
            let _ = BufReader::new(s).read_line(&mut line);
            if let Some(pid) = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| v["result"]["pid"].as_u64())
            {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
        }
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

#[test]
fn jig_search_answers_in_text_and_json_and_says_there_is_no_model() {
    let env = Env {
        home: tempfile::Builder::new().prefix("h").tempdir().unwrap(),
        work: tempfile::Builder::new().prefix("w").tempdir().unwrap(),
    };
    let p = tempfile::Builder::new().prefix("p").tempdir().unwrap();
    write(
        p.path(),
        "src/net.rs",
        "/// Where the client address comes from.\nfn client_ip(req: &Request) -> IpAddr {\n    req.peer_addr()\n}\n",
    );
    write(
        p.path(),
        "src/billing.rs",
        "fn invoice_total(items: &[Item]) -> i64 {\n    0\n}\n",
    );
    let imp = env.jig(p.path(), &["import", ".", "--project", "demo"]);
    assert_eq!(imp.code, 0, "{}{}", imp.stdout, imp.stderr);

    let text = env.jig(
        p.path(),
        &[
            "search",
            "where is the client ip computed",
            "--project",
            "demo",
            "--code",
        ],
    );
    assert_eq!(text.code, 0, "{}{}", text.stdout, text.stderr);
    assert!(
        text.stdout.contains("léxico, sin modelo"),
        "{}",
        text.stdout
    );
    assert!(
        text.stdout.contains("no hay modelo de vectores instalado"),
        "{}",
        text.stdout
    );
    assert!(text.stdout.contains("src/net.rs:1-4"), "{}", text.stdout);
    assert!(
        text.stdout.contains("jig cat"),
        "next step: {}",
        text.stdout
    );

    let json = env.jig(
        p.path(),
        &[
            "search",
            "client ip",
            "--project",
            "demo",
            "--json",
            "-n",
            "1",
        ],
    );
    assert_eq!(json.code, 0);
    let v: Value = serde_json::from_str(json.stdout.trim()).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["result"]["code"].as_array().unwrap().len(), 1);
    assert_eq!(v["result"]["code"][0]["path"], "src/net.rs");
    assert_eq!(v["result"]["engine"]["semantic"], false);

    let status = env.jig(p.path(), &["search", "--status", "--project", "demo"]);
    assert_eq!(status.code, 0);
    assert!(
        status.stdout.contains("Índice de búsqueda: fresh"),
        "{}",
        status.stdout
    );

    let re = env.jig(p.path(), &["search", "--reindex", "--project", "demo"]);
    assert_eq!(re.code, 0, "{}{}", re.stdout, re.stderr);

    let usage = env.jig(p.path(), &["search", "--project", "demo"]);
    assert_eq!(usage.code, 2, "{}{}", usage.stdout, usage.stderr);
    assert!(usage.stderr.contains("uso: jig search"), "{}", usage.stderr);
    let both = env.jig(
        p.path(),
        &["search", "x", "--code", "--changes", "--project", "demo"],
    );
    assert_eq!(both.code, 2);
}
