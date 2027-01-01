//! Jobs on demand: the commands a project declares under `[tasks]` in `jig.toml`, which a client queues
//! for the project's runners (`task_list`, `job_submit`, `job_status`, `job_cancel`).
//!
//! `jigd` reads and queues. It never runs one, with or without runners: the only executor of a
//! `Task::Job` is `jig runner` (`jig_runner::job`), and the shared executor refuses it. The command
//! comes from `jig.toml` at `@tx` of the main trunk, never from the request. Secrets, the live log and
//! files travel between the runner and the client's outbox; `jigd` only holds the outbox's address and
//! token, in memory, to hand them to whoever takes the job.

// lang:file
// lang:file
use jig_types::tr;
use std::collections::BTreeMap;
use std::sync::Arc;

use jig_core::Glob;
use jig_runner::exec::Task;
use jig_runner::job::{
    JobTask, MAX_FILES, Outbox, SECRETS_LABEL, TASKS_LABEL, env_name_ok, forbidden_env,
    parse_outbox,
};
use jig_runner::queue::{JobSpec, Known, NewJob, Submitter};
use jig_store::Store;
use jig_types::{EntryKind, ErrorCode, Hash, JigError, Manifest, RelPath};
use serde_json::{Value, json};

use crate::config::{CONFIG_FILE, ProjectConfig};
use crate::project::Project;
use crate::server::{Server, tx_arg};
use crate::util::{Args, Result, now_ms};

const DEFAULT_TIMEOUT_S: i64 = 900;
/// The longest a command may be given anywhere in `jig.toml`.
const MAX_TIMEOUT_S: i64 = 7 * 24 * 3600;
const MAX_NAME: usize = 64;
const MAX_RUN: usize = 16 * 1024;
const MAX_LABELS: usize = 16;
const MAX_ENV: usize = 32;
const MAX_ENV_BYTES: usize = 4 * 1024;
const MAX_KEY: usize = 128;
const MAX_TOKEN: usize = 4 * 1024;

fn invalid(message: impl Into<String>) -> JigError {
    JigError::invalid(message)
}

/// The `[tasks.<name>]` tables of the `jig.toml` of `manifest`, whole, with the keys jig ignores.
fn read_tasks(store: &Store, manifest: &Manifest) -> Result<BTreeMap<String, toml::Value>> {
    let path = RelPath::new(CONFIG_FILE)?;
    let Some(entry) = manifest
        .get(&path)
        .filter(|e| matches!(e.kind, EntryKind::File { .. }))
    else {
        return Ok(BTreeMap::new());
    };
    let text = String::from_utf8(store.read(&entry.hash)?).map_err(|_| {
        invalid(tr!(es: "jig.toml no es texto UTF-8", en: "jig.toml is not UTF-8 text"))
    })?;
    let doc: toml::Value = toml::from_str(&text)
        .map_err(|e| invalid(tr!(es: "jig.toml inválido: {e}", en: "invalid jig.toml: {e}")))?;
    let Some(tasks) = doc.get("tasks") else {
        return Ok(BTreeMap::new());
    };
    let tasks = tasks
        .as_table()
        .ok_or_else(|| invalid(tr!(es: "jig.toml: [tasks] es una tabla de [tasks.<nombre>]", en: "jig.toml: [tasks] is a table of [tasks.<name>]")))?;
    tasks
        .iter()
        .map(|(name, table)| {
            if !table.is_table() {
                return Err(invalid(tr!(es: "jig.toml: [tasks.{name}] no es una tabla", en: "jig.toml: [tasks.{name}] is not a table")));
            }
            Ok((name.clone(), table.clone()))
        })
        .collect()
}

fn as_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(s) => json!(s),
        toml::Value::Integer(n) => json!(n),
        // `inf` and `nan` have no JSON: `null`.
        toml::Value::Float(f) => json!(f),
        toml::Value::Boolean(b) => json!(b),
        toml::Value::Datetime(d) => json!(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.iter().map(as_json).collect()),
        toml::Value::Table(t) => {
            Value::Object(t.iter().map(|(k, v)| (k.clone(), as_json(v))).collect())
        }
    }
}

/// What jig reads of a `[tasks.<name>]` table.
struct Definition {
    run: String,
    timeout_s: i64,
    runs_on: Vec<String>,
    files: Vec<String>,
}

fn label_ok(label: &str) -> bool {
    !label.is_empty() && label.len() <= 64 && !label.chars().any(char::is_control)
}

fn texts(value: Option<&toml::Value>, what: &str, most: usize) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let wrong = || {
        invalid(
            tr!(es: "jig.toml: {what} es una lista de hasta {most} textos", en: "jig.toml: {what} is a list of up to {most} texts"),
        )
    };
    let list = value
        .as_array()
        .filter(|a| a.len() <= most)
        .ok_or_else(wrong)?;
    list.iter()
        .map(|v| v.as_str().map(str::to_string).ok_or_else(wrong))
        .collect()
}

fn definition(name: &str, table: &toml::Value) -> Result<Definition> {
    let plain = name.len() <= MAX_NAME
        && !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !plain {
        return Err(invalid(
            tr!(es: "jig.toml: el nombre de una tarea son letras, cifras, - y _ (hasta 64)", en: "jig.toml: the name of a task is letters, digits, - and _ (up to 64)"),
        ));
    }
    let at = |key: &str| format!("[tasks.{name}] {key}");
    let run = table
        .get("run")
        .and_then(toml::Value::as_str)
        .filter(|r| !r.trim().is_empty() && r.len() <= MAX_RUN && !r.contains('\0'))
        .ok_or_else(|| {
            invalid(
                tr!(es: "jig.toml: {} es obligatorio", en: "jig.toml: {} is required", at("run")),
            )
        })?;
    let timeout_s = match table.get("timeout_s") {
        None => DEFAULT_TIMEOUT_S,
        Some(v) => v
            .as_integer()
            .filter(|n| (1..=MAX_TIMEOUT_S).contains(n))
            .ok_or_else(|| {
                invalid(tr!(es: "jig.toml: {} va de 1 a {MAX_TIMEOUT_S}", en: "jig.toml: {} goes from 1 to {MAX_TIMEOUT_S}", at("timeout_s")))
            })?,
    };
    let runs_on = texts(table.get("runs_on"), &at("runs_on"), MAX_LABELS)?;
    if !runs_on.iter().all(|l| label_ok(l)) {
        return Err(invalid(
            tr!(es: "jig.toml: {} no es válido", en: "jig.toml: {} is not valid", at("runs_on")),
        ));
    }
    let files = texts(table.get("files"), &at("files"), MAX_FILES)?;
    for pattern in &files {
        RelPath::new(pattern)
            .map_err(|e| invalid(format!("jig.toml: {}: {}", at("files"), e.message)))?;
        Glob::new(pattern).map_err(|e| invalid(format!("jig.toml: {}: {e}", at("files"))))?;
    }
    Ok(Definition {
        run: run.to_string(),
        timeout_s,
        runs_on,
        files,
    })
}

/// `env`: up to 32 variables and 4 KiB; none that changes what the machine runs.
fn env_of(args: &Args<'_>) -> Result<Vec<(String, String)>> {
    let value = match args.0.get("env") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(v) => v,
    };
    let wrong = || {
        invalid(
            tr!(es: "'env' es un objeto de textos, hasta 32 variables y 4 KiB", en: "'env' is an object of texts, up to 32 variables and 4 KiB"),
        )
    };
    let map = value.as_object().ok_or_else(wrong)?;
    if map.len() > MAX_ENV {
        return Err(wrong());
    }
    let mut bytes = 0;
    let mut env = BTreeMap::new();
    for (name, value) in map {
        let value = value.as_str().ok_or_else(wrong)?;
        if !env_name_ok(name) || forbidden_env(name) || value.contains('\0') {
            return Err(invalid(tr!(es: "'env': la variable {name} no se admite", en: "'env': the variable {name} is not allowed"))
                .with_details(json!({"reason": "env_name"})));
        }
        bytes += name.len() + value.len();
        env.insert(name.clone(), value.to_string());
    }
    if bytes > MAX_ENV_BYTES {
        return Err(wrong());
    }
    Ok(env.into_iter().collect())
}

fn needs_of(args: &Args<'_>) -> Result<Vec<String>> {
    let value = match args.0.get("needs") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(v) => v,
    };
    let wrong = || {
        invalid(
            tr!(es: "'needs' es una lista de hasta 16 etiquetas", en: "'needs' is a list of up to 16 labels"),
        )
    };
    let list = value
        .as_array()
        .filter(|a| a.len() <= MAX_LABELS)
        .ok_or_else(wrong)?;
    list.iter()
        .map(|v| {
            v.as_str()
                .filter(|l| label_ok(l))
                .map(str::to_string)
                .ok_or_else(wrong)
        })
        .collect()
}

/// `outbox: {url, token}`. No error repeats either.
fn outbox_of(args: &Args<'_>) -> Result<Option<Outbox>> {
    let value = match args.0.get("outbox") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let token = text("token").filter(|t| {
        !t.is_empty() && t.len() <= MAX_TOKEN && t.chars().all(|c| c.is_ascii_graphic())
    });
    let (Some(url), Some(token)) = (text("url"), token) else {
        return Err(invalid(
            tr!(es: "'outbox' es {{url, token}}", en: "'outbox' is {{url, token}}"),
        ));
    };
    parse_outbox(url)?;
    Ok(Some(Outbox {
        url: url.to_string(),
        token: token.to_string(),
    }))
}

/// Who asks and what for, read before anything of the request is judged: a key already used answers
/// with its job whatever the rest says.
fn submitter(args: &Args<'_>, key: &str) -> Submitter {
    let caller = &args.0["caller"];
    let who = format!(
        "{} {}",
        caller["issuer"].as_str().unwrap_or_default(),
        caller["id"].as_str().unwrap_or_default()
    );
    let given = |name: &str| args.0.get(name).filter(|v| !v.is_null()).cloned();
    let tx = match tx_arg(args) {
        Ok(tx) => json!(tx),
        Err(_) => given("tx").unwrap_or_default(),
    };
    // The token of an outbox is new with every request: its address is what tells them apart.
    let outbox = given("outbox").map(|o| o.get("url").cloned().unwrap_or(o));
    let print = [
        ("task", json!(given("task"))),
        ("tx", tx),
        ("env", given("env").unwrap_or_else(|| json!({}))),
        ("needs", given("needs").unwrap_or_else(|| json!([]))),
        ("fresh", given("fresh").unwrap_or(Value::Bool(false))),
        ("outbox", json!(outbox)),
    ];
    Submitter {
        who,
        key: key.to_string(),
        print: print
            .into_iter()
            .map(|(name, value)| (name, Hash::of(value.to_string().as_bytes()).to_hex()))
            .collect(),
    }
}

/// What `job_submit` says of a key already used.
fn reused(known: Known) -> Result<Value> {
    let mut answer =
        serde_json::to_value(known.job).map_err(|e| JigError::internal(e.to_string()))?;
    answer["job_id"] = json!(known.job_id);
    if !known.differs.is_empty() {
        answer["reused"] = json!(true);
        answer["differs"] = json!(known.differs);
    }
    Ok(answer)
}

impl Server {
    /// The project of a job operation: its main trunk, the only one with jobs.
    fn jobs_project(&self, args: &Args<'_>) -> Result<(String, Arc<Project>)> {
        let name = args.str("project")?;
        if let Some(trunk) = args.opt_str("trunk")?
            && trunk != crate::trunks::PRINCIPAL_NAME
        {
            return Err(invalid(
                tr!(es: "las tareas salen solo del tronco principal", en: "tasks come only from the main trunk"),
            ));
        }
        Ok((name.to_string(), self.project(name)?))
    }

    pub(crate) fn task_list(&self, args: &Args<'_>) -> Result<Value> {
        let (_, project) = self.jobs_project(args)?;
        let tx = project.tx_id(tx_arg(args)?)?;
        let manifest = project.store.manifest(tx)?;
        let tasks: Vec<Value> = read_tasks(&project.store, &manifest)?
            .iter()
            .map(|(name, table)| json!({"name": name, "table": as_json(table)}))
            .collect();
        Ok(json!({"tx": tx.0, "tasks": tasks}))
    }

    pub(crate) fn job_submit(&self, args: &Args<'_>) -> Result<Value> {
        let (name, project) = self.jobs_project(args)?;
        let key = args.str("key")?;
        if key.is_empty() || key.len() > MAX_KEY || key.chars().any(char::is_control) {
            return Err(invalid(
                tr!(es: "'key' es un texto de hasta 128 bytes", en: "'key' is a text of up to 128 bytes"),
            ));
        }
        let (project_id, group_generation) = self.project_instance(&name)?;
        let by = submitter(args, key);
        if let Some(known) = self.runners.job_of_key(&name, &project_id, &by, now_ms()) {
            return reused(known);
        }
        let task = args.str("task")?;
        let asked_tx = tx_arg(args)?;
        let env = env_of(args)?;
        let needs = needs_of(args)?;
        let fresh = match args.0.get("fresh") {
            None | Some(Value::Null) => false,
            Some(v) => v.as_bool().ok_or_else(|| {
                invalid(tr!(es: "'fresh' es true o false", en: "'fresh' is true or false"))
            })?,
        };
        let outbox = outbox_of(args)?;
        let secrets = needs.iter().any(|n| n == SECRETS_LABEL);
        if secrets && outbox.is_none() {
            return Err(invalid(
                tr!(es: "pedir jig-secrets exige un 'outbox'", en: "asking for jig-secrets needs an 'outbox'"),
            ));
        }
        let tx = project.tx_id(asked_tx)?;
        let manifest = project.store.manifest(tx)?;
        let tasks = read_tasks(&project.store, &manifest)?;
        let Some(table) = tasks.get(task) else {
            return Err(JigError::not_found(
                tr!(es: "no hay [tasks.{task}] en el jig.toml de {tx}", en: "there is no [tasks.{task}] in the jig.toml of {tx}"),
            ));
        };
        let definition = definition(task, table)?;
        let cfg = ProjectConfig::from_manifest(&project.store, &manifest)?;
        let mut runs_on = definition.runs_on;
        runs_on.extend(needs.iter().cloned());
        runs_on.push(TASKS_LABEL.to_string());
        runs_on.sort();
        runs_on.dedup();
        let caller = &args.0["caller"];
        let job = NewJob {
            spec: JobSpec {
                job_id: String::new(),
                project: name.clone(),
                // Said now: a project made again or handed to another group does not run it.
                project_id,
                group_generation,
                trunk: crate::trunks::PRINCIPAL_NAME.to_string(),
                tx: tx.0,
                manifest: project.store.record(tx)?.manifest.to_hex(),
                task: Task::Job(Box::new(JobTask {
                    name: task.to_string(),
                    line: definition.run,
                    timeout_ms: definition.timeout_s.unsigned_abs() * 1000,
                    files: definition.files,
                    env,
                    outbox,
                    fresh,
                    secrets,
                })),
                env: vec![
                    ("JIG_PROJECT".into(), name.clone()),
                    ("JIG_TASK".into(), task.to_string()),
                    ("JIG_TX".into(), tx.0.to_string()),
                    ("GOFLAGS".into(), "-trimpath".into()),
                ],
                env_passthrough: cfg.commands.env_passthrough.clone(),
                isolated_home: true,
            },
            tree: Arc::new(manifest),
            runs_on,
            level: "task".to_string(),
            queued_ms: now_ms(),
            rank: 0,
        };
        // Without a network there is no `[net.limits]`: the defaults hold.
        let caps = self.net_limits.get().map(|l| l.jobs).unwrap_or_default();
        // Asked twice at once: the one that arrives second finds the key taken.
        let (id, known) = self.runners.submit_once(job, by.clone(), caps, now_ms())?;
        if known {
            let project_id = self.project_instance(&name)?.0;
            if let Some(known) = self.runners.job_of_key(&name, &project_id, &by, now_ms()) {
                return reused(known);
            }
        }
        self.log_event(json!({
            "event": "job_submitted", "project": name, "job_id": id, "task": task, "tx": tx.0,
            "by": caller["id"],
        }));
        Ok(json!({"job_id": id}))
    }

    pub(crate) fn job_status(&self, args: &Args<'_>) -> Result<Value> {
        self.job_answer(args, false)
    }

    pub(crate) fn job_cancel(&self, args: &Args<'_>) -> Result<Value> {
        self.job_answer(args, true)
    }

    fn job_answer(&self, args: &Args<'_>, cancel: bool) -> Result<Value> {
        let (name, _) = self.jobs_project(args)?;
        let (project_id, _) = self.project_instance(&name)?;
        let unknown = || {
            JigError::new(
                ErrorCode::NotFound,
                tr!(es: "jigd no conoce ese trabajo", en: "jigd does not know that job"),
            )
            .with_details(json!({"reason": "unknown_job"}))
        };
        // By its id, or by the key the same identity asked for it with.
        let by_key = matches!(args.0.get("job_id"), None | Some(Value::Null));
        let job_id = if by_key {
            let by = submitter(args, args.str("key")?);
            let known = self.runners.job_of_key(&name, &project_id, &by, now_ms());
            known.ok_or_else(unknown)?.job_id
        } else {
            args.str("job_id")?.to_string()
        };
        let job_id = job_id.as_str();
        let found = if cancel {
            self.runners
                .cancel_once(&name, &project_id, job_id, now_ms())
        } else {
            self.runners.job_view(&name, &project_id, job_id, now_ms())
        };
        let Some(job) = found else {
            return Err(unknown());
        };
        if cancel {
            self.log_event(json!({
                "event": "job_canceled", "project": name, "job_id": job_id,
                "by": args.0["caller"]["id"],
            }));
        }
        let mut answer =
            serde_json::to_value(job).map_err(|e| JigError::internal(e.to_string()))?;
        if by_key {
            answer["job_id"] = json!(job_id);
        }
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use jig_runner::client::Key;

    use super::*;

    const RUNNER: &str = "runner:mini";
    const TOKEN: &str = "outbox-token-that-is-never-written";

    struct Lab {
        server: Server,
        home: tempfile::TempDir,
        keys: tempfile::TempDir,
        witness: std::path::PathBuf,
        _work: tempfile::TempDir,
    }

    impl Lab {
        fn new() -> Lab {
            let home = tempfile::tempdir().unwrap();
            let work = tempfile::tempdir().unwrap();
            let keys = tempfile::tempdir().unwrap();
            let witness = keys.path().join("ran");
            let server = Server::open(home.path(), work.path()).unwrap();
            let toml = format!(
                "[tasks.deploy]\nrun = \"touch {}\"\nruns_on = [\"linux\"]\nfiles = [\"dist/*\"]\nat = \"03:00\"\n",
                witness.display()
            );
            let lab = Lab {
                server,
                home,
                keys,
                witness,
                _work: work,
            };
            let files = json!([{"path": "jig.toml", "content": toml}]);
            lab.ok("project_create", json!({"project": "p", "files": files}));
            lab.ok(
                "runner_allow",
                json!({"project": "p", "issuer": "", "id": RUNNER}),
            );
            lab
        }

        fn call(&self, op: &str, args: Value) -> Value {
            self.server
                .handle_value(json!({"id": "", "op": op, "args": args}))
        }

        fn ok(&self, op: &str, args: Value) -> Value {
            let reply = self.call(op, args);
            assert_eq!(reply["ok"], true, "{op}: {reply}");
            reply["result"].clone()
        }

        fn key(&self) -> Key {
            Key::load_or_create(&self.keys.path().join("key")).unwrap()
        }

        fn runner(&self, op: &str, args: Value) -> Value {
            let jkt = self.key().thumbprint();
            self.server
                .handle_value(json!({"id": "", "op": op, "args": args,
                "runner": {"sub": RUNNER, "jkt": jkt, "scopes": ["all:run"]}}))
        }

        fn claim(&self, labels: &[&str]) -> Value {
            let reply = self.runner("runner_claim", json!({"labels": labels}));
            assert_eq!(reply["ok"], true, "{reply}");
            reply["result"].clone()
        }

        fn submit(&self, more: Value) -> Value {
            let mut args = json!({"project": "p", "task": "deploy", "key": "k"});
            for (name, value) in more.as_object().unwrap() {
                args[name] = value.clone();
            }
            self.call("job_submit", args)
        }

        fn id(&self, more: Value) -> String {
            let reply = self.submit(more);
            reply["result"]["job_id"]
                .as_str()
                .unwrap_or_else(|| panic!("{reply}"))
                .to_string()
        }

        fn status(&self, id: &str) -> Value {
            self.ok("job_status", json!({"project": "p", "job_id": id}))
        }
    }

    fn holds(dir: &Path, needle: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                return holds(&path, needle);
            }
            std::fs::read(&path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
        })
    }

    #[test]
    fn task_list_gives_each_table_whole_with_the_keys_jig_ignores() {
        let lab = Lab::new();
        let list = lab.ok("task_list", json!({"project": "p"}));
        assert_eq!(list["tx"], 1);
        assert_eq!(list["tasks"][0]["name"], "deploy");
        assert_eq!(list["tasks"][0]["table"]["at"], "03:00");
        assert_eq!(list["tasks"][0]["table"]["runs_on"], json!(["linux"]));
    }

    #[test]
    fn without_runners_a_job_waits_and_jigd_never_runs_it() {
        let lab = Lab::new();
        let id = lab.id(json!({}));
        assert_eq!(lab.status(&id)["state"], "queued");
        assert!(!lab.witness.exists());
        // Nor does a runner that does not take jobs get it, nor one without the labels of the task.
        assert!(lab.claim(&["linux"])["job"].is_null());
        assert!(lab.claim(&[TASKS_LABEL])["job"].is_null());
        assert_eq!(lab.status(&id)["state"], "queued");
    }

    #[test]
    fn a_job_is_submitted_claimed_run_and_its_result_kept_without_secrets_on_disk() {
        let lab = Lab::new();
        let outbox = json!({"url": "https://hub.example/o", "token": TOKEN});
        let id = lab.id(json!({
            "outbox": outbox, "needs": [SECRETS_LABEL],
            // Ignored: the command is the trunk's.
            "run": "rm -rf /", "line": "rm -rf /", "command": "rm -rf /",
        }));
        let claimed = lab.claim(&["linux", TASKS_LABEL, SECRETS_LABEL]);
        let job = &claimed["job"];
        assert_eq!(job["job_id"], id.as_str());
        assert_eq!(job["task"]["what"], "job");
        let line = job["task"]["line"].as_str().unwrap();
        assert!(line.starts_with("touch "), "{line}");
        assert_eq!(lab.status(&id)["state"], "claimed");
        let held = json!({"job_id": id, "lease": claimed["lease"]});
        assert_eq!(lab.runner("job_tree", held)["ok"], true);
        let key = lab.key();
        let claims = json!({"job_id": id, "manifest": job["manifest"], "ran": true, "exit_code": 0,
            "timed_out": false, "duration_ms": 7, "output": "done", "command": line,
            "scope": "given", "fallback": null, "env": ""});
        let signed = key.jws(&json!({"alg": "Ed25519", "jwk": key.jwk()}), &claims);
        let args = json!({"lease": claimed["lease"], "signed": signed});
        assert_eq!(lab.runner("runner_result", args)["ok"], true);
        let done = lab.status(&id);
        assert_eq!(
            (&done["state"], &done["exit_code"]),
            (&json!("done"), &json!(0))
        );
        assert_eq!(done["output"], "done");
        assert!(!lab.witness.exists());
        assert!(!holds(lab.home.path(), TOKEN.as_bytes()));
    }

    #[test]
    fn a_task_not_declared_and_bad_arguments_are_refused() {
        let lab = Lab::new();
        let missing = lab.submit(json!({"task": "other"}));
        assert_eq!(missing["error"]["code"], "NotFound", "{missing}");
        for bad in [
            json!({"env": {"PATH": "/x"}}),
            json!({"env": {"JIG_TX": "9"}}),
            json!({"env": {"LD_PRELOAD": "x"}}),
            json!({"env": {"A": "x".repeat(MAX_ENV_BYTES)}}),
            json!({"needs": [SECRETS_LABEL]}),
            json!({"outbox": {"url": "http://hub.example", "token": "t"}}),
            json!({"trunk": "other"}),
        ] {
            let reply = lab.submit(bad.clone());
            assert_eq!(reply["error"]["code"], "InvalidArgument", "{bad}: {reply}");
        }
    }

    #[test]
    fn a_key_is_one_job_and_cancel_is_idempotent_and_reaches_the_runner() {
        let lab = Lab::new();
        let id = lab.id(json!({}));
        assert_eq!(lab.id(json!({})), id);
        // Whatever the rest says, even what would be refused: the same job, and nothing new.
        let other = lab.submit(json!({"env": {"PATH": "/x"}, "task": "other"}));
        assert_eq!(other["result"]["job_id"], id.as_str(), "{other}");
        assert_eq!(other["result"]["state"], "queued");
        assert_eq!(other["result"]["reused"], true);
        assert_eq!(other["result"]["differs"], json!(["task", "env"]));
        let same = lab.submit(json!({}));
        assert!(same["result"]["differs"].is_null(), "{same}");
        let by_key = lab.ok("job_status", json!({"project": "p", "key": "k"}));
        assert_eq!(by_key["job_id"], id.as_str());
        let claimed = lab.claim(&["linux", TASKS_LABEL]);
        for _ in 0..2 {
            let seen = lab.ok("job_cancel", json!({"project": "p", "job_id": id}));
            assert_eq!(seen["state"], "canceled");
        }
        let seen = lab.ok("job_cancel", json!({"project": "p", "key": "k"}));
        assert_eq!(seen["state"], "canceled");
        // The key is remembered as long as the job, ended too.
        assert_eq!(lab.id(json!({})), id);
        let unknown = lab.call("job_cancel", json!({"project": "p", "key": "none"}));
        assert_eq!(
            unknown["error"]["details"]["reason"], "unknown_job",
            "{unknown}"
        );
        let held = json!({"job_id": id, "lease": claimed["lease"]});
        let beat = lab.runner("runner_heartbeat", held);
        assert_eq!(beat["result"]["cancel"], true, "{beat}");
        let unknown = lab.call("job_status", json!({"project": "p", "job_id": "T-none"}));
        assert_eq!(unknown["error"]["code"], "NotFound", "{unknown}");
    }

    #[test]
    fn a_job_reaches_only_runners_of_the_projects_group() {
        let lab = Lab::new();
        let group = "https://i.example team";
        lab.ok("project_group", json!({"project": "p", "group": group}));
        let id = lab.id(json!({}));
        let claim = |sub: &str, group: &str| {
            lab.server
                .handle_value(json!({"id": "", "op": "runner_claim",
                "args": {"labels": ["linux", TASKS_LABEL]},
                "runner": {"sub": sub, "jkt": "k", "scopes": ["all:run"],
                    "issuer": "https://i.example", "group": group}}))
        };
        let other = claim("runner:other", "https://i.example other");
        assert!(other["result"]["job"].is_null(), "{other}");
        assert_eq!(lab.status(&id)["state"], "queued");
        let same = claim("runner:same", group);
        assert_eq!(same["result"]["job"]["job_id"], id.as_str(), "{same}");
    }

    #[test]
    fn a_job_asked_before_the_group_changed_is_canceled_and_never_run() {
        let lab = Lab::new();
        let id = lab.id(json!({}));
        lab.ok(
            "project_group",
            json!({"project": "p", "group": "https://i.example team"}),
        );
        lab.ok(
            "runner_allow",
            json!({"project": "p", "issuer": "", "id": RUNNER}),
        );
        assert!(lab.claim(&["linux", TASKS_LABEL])["job"].is_null());
        assert_eq!(lab.status(&id)["state"], "canceled");
    }

    #[test]
    fn a_revoked_runner_takes_no_job() {
        let lab = Lab::new();
        let id = lab.id(json!({}));
        lab.claim(&[]);
        lab.ok("runner_revoke", json!({"id": RUNNER}));
        let reply = lab.runner("runner_claim", json!({"labels": ["linux", TASKS_LABEL]}));
        assert_eq!(reply["error"]["details"]["reason"], "runner_revoked");
        assert_eq!(lab.status(&id)["state"], "queued");
    }
}
