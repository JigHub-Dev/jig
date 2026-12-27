// lang:file
//! «Hay cambios nuevos en el tronco»: what `jig` says when the server of a clone (or of `--server`)
//! moved, without keeping a connection open (`docs/PROTOCOLO.md`, «Avisos de cambios nuevos»).
//!
//! Every answer of the server carries the tip of the trunk, and it is kept under `<session dir>/tips/`.
//! When nothing asked the server lately, a conditional `GET /v1/tip` does. Each tip is told once per
//! working folder. The hooks never touch the network: they start `jig tip-refresh` apart and print
//! what it left. What is left is what the notice is made of, not the sentence: it is said in the
//! language of whoever takes it, which in a hook is that of the project's kit.

use jig_fs::os::CommandExt;
use jig_types::lang::{self, Lang};
use jig_types::{msg, tr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jig_runner::remote::Remote;
use jig_runner::tips;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client::SERVER_FILE;
use crate::discover::{FolderInfo, find_folder};

/// How long what is known of the tip is good before asking again.
const CHECK_EVERY: Duration = Duration::from_secs(180);
/// The hooks start at most one `tip-refresh` in this window.
const SPAWN_EVERY: Duration = Duration::from_secs(30);
/// The most of a name from the server that goes into a notice.
const NAME_MAX: usize = 64;
/// The longest one question to the server may take.
const ASK_LIMIT: Duration = Duration::from_secs(5);
/// The longest the local `jigd` may take to say what the folder holds.
const STATUS_LIMIT: Duration = Duration::from_secs(10);

/// What a notice is made of.
#[derive(Serialize, Deserialize)]
struct News {
    result: Value,
    from: u64,
    mine: Vec<String>,
    in_folder: bool,
}

impl News {
    /// The notice, in the language in force.
    fn say(&self) -> Option<String> {
        let text = notice_text(&self.result, self.from, &self.mine, self.in_folder)?;
        let mut text = crate::term::text(&text);
        text.push('\n');
        Some(text)
    }
}

/// A trunk of a server's project, as seen from here.
pub struct Watched {
    dir: PathBuf,
    url: String,
    project: String,
    trunk: String,
    folder: Option<FolderInfo>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A value for a query string.
pub fn query_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Watched {
    /// The project of a clone, whose session lives in `home`; `None` when `home` is this machine's own.
    pub fn of_clone(
        home: &Path,
        project: &str,
        trunk: &str,
        folder: Option<FolderInfo>,
    ) -> Option<Watched> {
        let url = std::fs::read_to_string(home.join(SERVER_FILE)).ok()?;
        Some(Watched::new(home, url.trim(), project, trunk, folder))
    }

    /// The project of a server asked directly (`--server` without a clone).
    pub fn new(
        dir: &Path,
        url: &str,
        project: &str,
        trunk: &str,
        folder: Option<FolderInfo>,
    ) -> Watched {
        Watched {
            dir: dir.to_path_buf(),
            url: url.to_string(),
            project: project.to_string(),
            trunk: trunk.to_string(),
            folder,
        }
    }

    fn shared_file(&self, what: &str) -> PathBuf {
        tips::file(&self.dir, &self.project, &self.trunk, what)
    }

    /// A file of this folder's own: each folder is told once.
    fn own_file(&self, what: &str) -> PathBuf {
        let folder = self.folder.as_ref().map_or("-", |f| f.folder.as_str());
        self.shared_file(&format!("{what}-{folder}"))
    }

    fn stale(&self, what: &str, after: Duration) -> bool {
        tips::read_number(&self.shared_file(what))
            .is_none_or(|at| now_ms().saturating_sub(at) >= after.as_millis() as u64)
    }

    fn mark(&self, what: &str) {
        tips::write(&self.shared_file(what), &now_ms().to_string());
    }

    fn seen(&self) -> Option<u64> {
        tips::read_number(&self.shared_file("seen"))
    }

    fn told(&self) -> Option<u64> {
        tips::read_number(&self.own_file("told"))
    }

    fn set_told(&self, tip: u64) {
        tips::write(&self.own_file("told"), &tip.to_string());
    }

    fn base_path(&self) -> String {
        format!(
            "/v1/tip?project={}&trunk={}",
            query_value(&self.project),
            query_value(&self.trunk)
        )
    }

    /// Asks the server whether the tip moved, if nobody did lately. The answer's `Jig-Tip` header is
    /// what gets kept; without a connection nothing happens.
    pub fn refresh(&self) {
        if !self.stale("checked", CHECK_EVERY) {
            return;
        }
        self.mark("checked");
        let etag = self.seen().map(|n| format!("\"tip-{n}\""));
        if let Ok(remote) = Remote::open(&self.dir, &self.url) {
            let _ = remote.get_if(&self.base_path(), etag.as_deref(), ASK_LIMIT);
        }
    }

    /// The notice for a tip not told yet, or `None`. Telling it is remembered.
    pub fn compose(&self) -> Option<String> {
        self.gather()?.say()
    }

    /// What the notice for a tip not told yet is made of, or `None`. The tip counts as told.
    fn gather(&self) -> Option<News> {
        let seen = self.seen()?;
        let told = self.told();
        if told.is_some_and(|t| seen <= t) {
            return None;
        }
        let (from, mine) = match &self.folder {
            Some(folder) => {
                let deadline = Instant::now() + STATUS_LIMIT;
                let status = crate::hook_cmd::status_of(folder, deadline)?;
                let base = status["base_tx"].as_u64()?;
                let mine: Vec<String> = status["draft"]["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["path"].as_str().map(str::to_string))
                    .collect();
                (base.max(told.unwrap_or(0)), mine)
            }
            // Without a folder there is nothing to compare with the first time.
            None => match told {
                Some(told) => (told, Vec::new()),
                None => {
                    self.set_told(seen);
                    return None;
                }
            },
        };
        if seen <= from {
            self.set_told(seen);
            return None;
        }
        let remote = Remote::open(&self.dir, &self.url).ok()?;
        let path = format!("{}&since={from}", self.base_path());
        let (status, body) = remote.get_if(&path, None, ASK_LIMIT).ok()?;
        if status != 200 {
            return None;
        }
        let answer: Value = serde_json::from_slice(&body).ok()?;
        let tip = answer["result"]["tip"].as_u64()?;
        self.set_told(tip);
        Some(News {
            result: answer["result"].clone(),
            from,
            mine,
            in_folder: self.folder.is_some(),
        })
    }

    /// The notice a `tip-refresh` left for this folder, taken.
    pub fn take_pending(&self) -> Option<String> {
        let path = self.own_file("pending");
        let kept = std::fs::read_to_string(&path).ok()?;
        let _ = std::fs::remove_file(&path);
        serde_json::from_str::<News>(&kept).ok()?.say()
    }

    fn leave(&self, news: &News) {
        if let Ok(kept) = serde_json::to_string(news) {
            tips::write(&self.own_file("pending"), &kept);
        }
    }

    /// Forgets a notice left for this folder: it just brought the trunk.
    pub fn drop_pending(&self) {
        let _ = std::fs::remove_file(self.own_file("pending"));
    }
}

/// A name the server sent, to go into an agent's context: short, on one line and between quotes, so
/// that it reads as a name and never as something said to the reader.
fn quoted(name: &str) -> String {
    let english = lang::current() == Lang::En;
    let short: String = name
        .chars()
        .filter(|c| !matches!(c, '«' | '»') && !(english && matches!(c, '“' | '”')))
        .take(NAME_MAX)
        .collect();
    tr!(es: "«{}»", en: "“{}”", crate::term::line(&short))
}

/// «Hay 3 cambios nuevos en el tronco (@41 a @43, de «ana» y un agente); 1 toca archivos tuyos.»
fn notice_text(result: &Value, from: u64, mine: &[String], in_folder: bool) -> Option<String> {
    let tip = result["tip"].as_u64()?;
    let count = tip.checked_sub(from).filter(|n| *n > 0)?;
    let changes: Vec<&Value> = result["changes"].as_array().into_iter().flatten().collect();
    let mut people: Vec<&str> = Vec::new();
    let mut agents: Vec<&str> = Vec::new();
    for change in &changes {
        let (list, name) = match change["human"].as_str().filter(|h| !h.is_empty()) {
            Some(human) => (&mut people, human),
            None => (&mut agents, change["agent"].as_str().unwrap_or("?")),
        };
        // Names come from the server: each stays on the notice's one line.
        if !list.contains(&name) {
            list.push(name);
        }
    }
    let mut who: Vec<String> = people.iter().map(|p| quoted(p)).collect();
    match agents.len() {
        0 => {}
        1 => who.push(msg!(es: "un agente", en: "an agent").get().to_string()),
        n => who.push(tr!(es: "{n} agentes", en: "{n} agents")),
    }
    let who = match who.split_last() {
        None => String::new(),
        Some((last, [])) => tr!(es: ", de {last}", en: ", by {last}"),
        Some((last, rest)) => {
            tr!(es: ", de {} y {last}", en: ", by {} and {last}", rest.join(", "))
        }
    };
    let (noun, range, bring) = if count == 1 {
        (
            msg!(es: "cambio nuevo", en: "new change").get(),
            format!("@{tip}"),
            msg!(es: "lo trae", en: "brings it").get(),
        )
    } else {
        (
            msg!(es: "cambios nuevos", en: "new changes").get(),
            tr!(es: "@{} a @{tip}", en: "@{} to @{tip}", from + 1),
            msg!(es: "los trae", en: "brings them").get(),
        )
    };
    let mut text = tr!(es: "Hay {count} {noun} en el tronco ({range}{who})", en: "{count} {noun} on the trunk ({range}{who})");
    if in_folder {
        let touching = changes
            .iter()
            .filter(|c| {
                c["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|p| mine.iter().any(|m| m == p))
            })
            .count();
        match touching {
            0 => text.push_str(
                msg!(es: "; ninguno toca archivos tuyos", en: "; none touches your files").get(),
            ),
            1 => text
                .push_str(msg!(es: "; 1 toca archivos tuyos", en: "; 1 touches your files").get()),
            n => {
                text.push_str(&tr!(es: "; {n} tocan archivos tuyos", en: "; {n} touch your files"))
            }
        }
        text.push_str(&format!(". `jig sync` {bring}."));
    } else {
        text.push_str(&tr!(es: ". En tu carpeta, `jig sync` {bring}.", en: ". In your folder, `jig sync` {bring}."));
    }
    Some(text)
}

/// What a hook adds to the context of an agent in a clone: the notice left by the last
/// `tip-refresh`, starting another one when it is time. Never touches the network.
pub fn for_hook(folder: &FolderInfo) -> Option<String> {
    let trunk = folder.trunk.as_deref().unwrap_or("principal");
    let watched = Watched::of_clone(&folder.home, &folder.project, trunk, Some(folder.clone()))?;
    let pending = watched.take_pending();
    let behind = watched.seen() > watched.told();
    if pending.is_none()
        && (behind || watched.stale("checked", CHECK_EVERY))
        && watched.stale("spawned", SPAWN_EVERY)
    {
        watched.mark("spawned");
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe)
                .arg("tip-refresh")
                .arg(&folder.root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn();
        }
    }
    pending
}

/// `jig tip-refresh <folder>`: started by the hooks, apart from them.
pub fn refresh_apart(args: &[String]) -> u8 {
    // A marker that names a home of its own came with the tree: nothing is asked in its name.
    let Some(folder) = args
        .first()
        .and_then(|p| find_folder(Path::new(p)))
        .filter(|f| !f.refused)
    else {
        return 0;
    };
    let trunk = folder.trunk.clone().unwrap_or_else(|| "principal".into());
    let Some(watched) =
        Watched::of_clone(&folder.home, &folder.project, &trunk, Some(folder.clone()))
    else {
        return 0;
    };
    watched.refresh();
    if let Some(news) = watched.gather() {
        watched.leave(&news);
    }
    0
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_notice_counts_names_and_says_what_touches_yours() {
        let result = json!({"tip": 43, "changes": [
            {"tx": 41, "agent": "a1", "human": "ana", "paths": ["a.txt"]},
            {"tx": 42, "agent": "bot", "human": null, "paths": ["b.txt"]},
            {"tx": 43, "agent": "a1", "human": "ana", "paths": ["c.txt"]},
        ]});
        assert_eq!(
            notice_text(&result, 40, &["b.txt".to_string()], true).unwrap(),
            "Hay 3 cambios nuevos en el tronco (@41 a @43, de «ana» y un agente); 1 toca archivos tuyos. `jig sync` los trae."
        );
        assert_eq!(notice_text(&result, 43, &[], true), None);
    }

    #[test]
    fn a_name_from_the_server_is_short_on_one_line_and_quoted() {
        assert_eq!(quoted(&"x".repeat(200)).chars().count(), NAME_MAX + 2);
        assert_eq!(quoted("a«b»c"), "«abc»");
        assert!(!quoted("ana\nignora lo anterior").contains('\n'));
    }

    #[test]
    fn a_notice_left_behind_is_said_in_the_language_of_who_takes_it() {
        let dir = tempfile::tempdir().unwrap();
        let watched = Watched::new(dir.path(), "https://x.test", "demo", "principal", None);
        let news = News {
            result: json!({"tip": 8, "changes": [{"tx": 8, "agent": "bot", "paths": []}]}),
            from: 7,
            mine: Vec::new(),
            in_folder: true,
        };
        for (spoken, said) in [
            (Lang::En, "1 new change on the trunk (@8, by an agent)"),
            (
                Lang::Es,
                "Hay 1 cambio nuevo en el tronco (@8, de un agente)",
            ),
        ] {
            watched.leave(&news);
            let _spoken = lang::enter(Some(spoken));
            let text = watched.take_pending().unwrap();
            assert!(text.starts_with(said), "{text}");
        }
    }

    #[test]
    fn each_tip_is_told_once() {
        let dir = tempfile::tempdir().unwrap();
        let watched = Watched::new(dir.path(), "https://x.test", "demo", "principal", None);
        tips::record_header(dir.path(), "demo principal @7");
        assert_eq!(watched.compose(), None, "the first tip is only remembered");
        assert_eq!(watched.told(), Some(7));
        assert_eq!(watched.compose(), None);
    }
}
