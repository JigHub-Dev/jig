//! The one way to run "the tests a change affects" (contracts F7, F12 §3 and F12.1).
//!
//! `[verify] affected` prints words: selectors, `@dependents` (what only depends on the change), `@touched`
//! (back to what it touches), or `ALL` / `NONE`. Everything that turns that answer into a command lives
//! here, so that every place that runs affected tests does it the same way: the verifier, the gate of
//! `land` for reverted content, the repairer's acceptance and the culprit search. A place only brings its
//! own way of running a shell line (the verifier's folder, the repair package) and its own policy (what to
//! do on `ALL`, `NONE` or an `affected` that fails).

// lang:file

use jig_types::{msg, tr};
use std::path::Path;
use std::time::Duration;

use crate::shell::CommandOutcome;

/// The line is one word per selector: quoting for `sh`.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// What `affected` answered.
#[derive(Debug, PartialEq, Eq)]
pub enum Picked {
    /// `ALL`: the whole battery.
    Full,
    /// `NONE`: nothing that has tests changed.
    Nothing,
    /// Selectors.
    Run(Selection),
}

/// What `affected` picked, told apart (contract F12 §3): what the change touches directly and what only
/// depends on it. The words after `@dependents` are dependents; `@touched` goes back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub touched: Vec<String>,
    pub dependents: Vec<String>,
}

/// The words of an `affected` answer as a [`Selection`] (the words are not quoted yet).
pub fn parse_selection(words: &[&str]) -> Selection {
    let mut sel = Selection::default();
    let mut dependents = false;
    for w in words {
        match *w {
            "@dependents" => dependents = true,
            "@touched" => dependents = false,
            w if dependents => sel.dependents.push(w.to_string()),
            w => sel.touched.push(w.to_string()),
        }
    }
    sel
}

/// The text `affected` wrote, as an answer, or why it cannot be used.
pub fn parse_answer(raw: &str) -> std::result::Result<Picked, String> {
    let words: Vec<&str> = raw.split_whitespace().collect();
    match words.as_slice() {
        [] => Err(msg!(
            es: "el comando affected no devolvió nada",
            en: "the affected command returned nothing"
        )
        .get()
        .into()),
        list if list.iter().any(|w| w.contains(STEP)) => Err(msg!(
            es: "el comando affected escribió un byte nulo",
            en: "the affected command wrote a null byte"
        )
        .get()
        .into()),
        ["ALL"] => Ok(Picked::Full),
        ["NONE"] => Ok(Picked::Nothing),
        list if list.iter().any(|w| matches!(*w, "ALL" | "NONE")) => Err(msg!(
            es: "el comando affected mezcla ALL o NONE con selectores",
            en: "the affected command mixes ALL or NONE with selectors"
        )
        .get()
        .into()),
        list => Ok(Picked::Run(parse_selection(list))),
    }
}

/// Separates the commands of a line that has several (no command may hold a NUL byte). Each one runs as
/// its own `sh -c`: what one writes cannot change how the shell reads another.
pub const STEP: char = '\0';

/// The base command followed by the test groups' commands (`[[verify.group]]`); with no groups it is the
/// base command exactly as written, so its receipts stay the same.
pub fn compose(base: Option<&str>, groups: &[String]) -> String {
    let mut parts: Vec<&str> = base.into_iter().collect();
    parts.extend(groups.iter().map(String::as_str));
    parts.join(&STEP.to_string())
}

/// `env` (shell `export`s) in front of every command of `line`.
pub fn with_env(env: &str, line: &str) -> String {
    line.split(STEP)
        .map(|c| format!("{env}{c}"))
        .collect::<Vec<_>>()
        .join(&STEP.to_string())
}

/// A line as a person reads it.
pub fn shown(line: &str) -> String {
    line.replace(STEP, " ; luego ")
}

/// Runs the commands of `line` one after another with `run`, within one time limit. The first that fails
/// (or times out) decides the result; the outputs are joined.
pub fn run_steps<E>(
    line: &str,
    timeout: Duration,
    mut run: impl FnMut(&str, Duration) -> std::result::Result<CommandOutcome, E>,
) -> std::result::Result<CommandOutcome, E> {
    let started = std::time::Instant::now();
    let mut steps = line.split(STEP);
    let mut all = run(steps.next().unwrap_or_default(), timeout)?;
    for step in steps {
        if !all.success() {
            break;
        }
        let left = timeout
            .saturating_sub(started.elapsed())
            .max(Duration::from_millis(1));
        let next = run(step, left)?;
        all.output.push_str(&next.output);
        all.duration_ms += next.duration_ms;
        all.exit_code = next.exit_code;
        all.timed_out = next.timed_out;
    }
    Ok(all)
}

/// The packages a selection names (its words that are not flags).
pub fn selected(sel: &Selection) -> Vec<String> {
    sel.touched
        .iter()
        .chain(&sel.dependents)
        .filter(|w| !w.starts_with('-'))
        .cloned()
        .collect()
}

fn quoted(list: &[String]) -> String {
    list.iter()
        .map(|w| shell_quote(w))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The command templates that test a selection (`[verify] run_affected`, `run_touched`, `repeat_touched`)
/// and the battery they fall back to.
#[derive(Debug, Clone, Copy)]
pub struct Templates<'a> {
    pub run_affected: Option<&'a str>,
    pub run_touched: Option<&'a str>,
    pub repeat: u32,
    /// The full battery: `run_affected` defaults to `<battery> {}`.
    pub battery: Option<&'a str>,
}

/// A selection turned into what runs: the command and the `export`s that go before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub command: String,
    pub env: String,
}

impl Templates<'_> {
    /// The command that tests a selection (contract F12 §3). Without `run_touched` it is what it always
    /// was: `run_affected` (or the battery) with `{}` replaced by every selector. With it, the dependents
    /// (if any) go through that template and what the change touches through `run_touched`, which may
    /// repeat them (`{repeat}`). `{repeat}` also works in `run_affected`. `None` when there is neither a
    /// template nor a battery.
    pub fn command(&self, sel: &Selection) -> Option<String> {
        let base = match (self.run_affected, self.battery) {
            (Some(t), _) => t.to_string(),
            (None, Some(b)) => format!("{b} {{}}"),
            (None, None) => return None,
        };
        let all: Vec<String> = sel.touched.iter().chain(&sel.dependents).cloned().collect();
        let command = match self.run_touched {
            Some(rt) if !sel.touched.is_empty() => {
                let mut parts = Vec::new();
                if !sel.dependents.is_empty() {
                    parts.push(base.replace("{}", &quoted(&sel.dependents)));
                }
                parts.push(rt.replace("{}", &quoted(&sel.touched)));
                parts.join(" && ")
            }
            _ => base.replace("{}", &quoted(&all)),
        };
        Some(command.replace("{repeat}", &self.repeat.to_string()))
    }

    /// The `export`s that tell a command what the selection is (`JIG_TOUCHED`, `JIG_DEPENDENTS`,
    /// `JIG_REPEAT_TOUCHED`).
    pub fn exports(&self, sel: &Selection) -> String {
        format!(
            "export JIG_TOUCHED={}; export JIG_DEPENDENTS={}; export JIG_REPEAT_TOUCHED={}; ",
            shell_quote(&sel.touched.join(" ")),
            shell_quote(&sel.dependents.join(" ")),
            self.repeat
        )
    }

    /// What runs for a selection: the command, and the zone `export`s (see [`zone_exports`]) followed by
    /// the selection's.
    pub fn plan(&self, zone_env: &str, sel: &Selection) -> Option<Plan> {
        Some(Plan {
            command: self.command(sel)?,
            env: format!("{zone_env}{}", self.exports(sel)),
        })
    }
}

/// What `affected` needs to be asked: the changed paths (`A|M|D<TAB>path`), the trunk's transactions, the
/// zone `export`s and the folder whose `.jig/` receives the files it reads and writes.
pub struct Ask<'a> {
    pub affected: &'a str,
    pub changed: &'a [String],
    pub base_tx: u64,
    pub tip_tx: u64,
    pub zone_env: &'a str,
    pub dir: &'a Path,
}

/// The most changed paths handed to `affected`.
pub const MAX_CHANGED: usize = 100_000;

/// Asks the project's `affected` command what a change affects. `run` executes the shell line it is given
/// (in the folder of the caller, with the caller's limits and `timeout`) and says how it ended.
pub fn pick(
    ask: &Ask<'_>,
    timeout: Duration,
    run: impl FnOnce(&str, Duration) -> std::result::Result<CommandOutcome, String>,
) -> std::result::Result<Picked, String> {
    if ask.changed.len() > MAX_CHANGED {
        return Err(
            tr!(es: "{} rutas cambiadas: demasiadas", en: "{} changed paths: too many", ask.changed.len()),
        );
    }
    let dir = ask.dir.join(".jig");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let (input, output) = (dir.join("changed.txt"), dir.join("affected.out"));
    let mut text = ask.changed.join("\n");
    text.push('\n');
    std::fs::write(&input, text).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&output);
    let line = format!(
        "{zone_env}export JIG_CHANGED={i}; export JIG_BASE_TX={b}; export JIG_TIP_TX={t}; ( {affected} ) < {i} > {o}",
        zone_env = ask.zone_env,
        affected = ask.affected,
        i = shell_quote(&input.to_string_lossy()),
        o = shell_quote(&output.to_string_lossy()),
        b = ask.base_tx,
        t = ask.tip_tx,
    );
    let out = run(&line, timeout)?;
    if !out.success() {
        return Err(if out.timed_out {
            msg!(es: "el comando affected superó su plazo", en: "the affected command timed out")
                .get()
                .to_string()
        } else {
            tr!(
                es: "el comando affected falló con código {}",
                en: "the affected command failed with code {}", out.exit_code)
        });
    }
    let raw = std::fs::read_to_string(&output)
        .map_err(|e| tr!(es: "salida ilegible: {e}", en: "unreadable output: {e}"))?;
    parse_answer(&raw)
}
