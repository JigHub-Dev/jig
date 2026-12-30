//! The daemon: project registry, request dispatch, idempotency, activity log and the Unix socket.

// lang:begin

use jig_fs::os::DirBuilderExt;
use jig_fs::os::{UnixListener, UnixStream};
use jig_types::{msg, tr};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, TryLockError, Weak};
use std::time::{Duration, Instant};

use jig_core::diff;
use jig_scan::{StatCache, scan};
use jig_store::{Store, clean_staging, list_projects};
use jig_types::{Author, ErrorCode, Hash, JigError, Manifest, TxId, TxKind, TxRecord};
use serde_json::{Value, json};

use crate::activity::ActivityLog;
use crate::caller::Caller;
use crate::card::FolderCard;
use crate::config::ProjectConfig;
use crate::hooks::Hooks;
use crate::ledger::{self, LEDGER_MAX_BYTES, LEDGER_TTL, LedgerEntry};
use crate::owner_caps::OwnerSlot;
use crate::policy::ServerPolicy;
use crate::project::{Project, write_template};
use crate::usage::Intake;
use crate::util::{Args, Result, busy, lock, now_ms};

/// Files, manifest, what was left out (count and list) and the secrets that entered.
type Imported = (usize, Hash, (usize, Vec<Value>), Vec<String>);

mod approvals;
mod health;

/// File name of the socket inside the jig home.
pub const SOCKET_NAME: &str = "jigd.sock";
/// Descriptors the server keeps for what is not a client connection: store files, logs, the verifier's
/// children and their pipes.
const FD_RESERVE: usize = 96;
/// Longest request line the server reads.
const MAX_LINE: u64 = 4 * 1024 * 1024;

/// Default time a connection may stay silent before the server closes it.
pub const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Default cap on simultaneous connections; one more is answered `Busy` and closed.
pub const DEFAULT_MAX_CONNECTIONS: usize = 256;
/// How long a client may take to receive a response before the server gives up writing it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a starting server waits for the home lock a dead predecessor may still appear to hold.
const LOCK_WAIT: Duration = Duration::from_secs(2);
/// How often the request ledger is pruned while the server runs.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// The most times an order that did not fit is asked again after dropping automatic photos.
const ROOM_ROUNDS: usize = 8;

/// Operations whose result the server remembers by request id (the generic path of `execute`).
const REMEMBERED_OPS: [&str; 11] = [
    "start",
    "photo",
    "sync",
    "test_result",
    "undo",
    "restore_paths",
    "discard",
    "release",
    "project_delete",
    "freeze_set",
    "freeze_remove",
];
/// Operations that remember and verify their own results (their replay depends on the state they
/// changed); like the remembered ones, one request id never runs twice at once.
/// What this server understands beyond the operations themselves, said by `ping`: a client that
/// needs one asks first, because an older server ignores arguments it does not know.
/// `land_files_base`: `land` with `files` joins against `base`, and its `dry_run` answers
/// `{clean, tip, conflicts, zones}`.
/// `blob_put`: `blob_missing`, `blob_put` and `files[].blob` exist.
/// `revert`: the operation that undoes `@tx` without a folder.
/// `project_group`: the operation, and `org`/`issuer` on `project_create`, `import`, `git_import` and
/// `project_copy`.
/// `expect_project_id`: every operation takes it, and refuses with `ProjectMismatch` when the
/// project behind the name is not that one.
/// `delete_expect_head`: `project_delete` takes `expect_head` and `force_pending`.
/// `land_trunk_scope`: the scope `project:<p>:land:<trunk>` grants, and limits writing to that trunk.
/// `token_paths`: the `paths` claim of a token limits the paths it may change in any trunk.
/// `freeze_windows`: `freeze_set`, `freeze_remove` and `freezes`, and the writes they refuse.
/// `freeze_except`: `freeze_set` takes `except`, the trunk patterns a project-wide window leaves out.
/// `approval_diff`: `approval` takes `diff: true` and answers the held change as a diff.
/// `approvals_all_trunks`: `approvals` takes `all_trunks`.
/// `push_links`: `push_apply` takes symlinks that stay inside the project.
/// `tree_pages`: `limit`/`after` of `tree`. `diff_stat_limit`: `limit` of a `diff` with `stat`.
pub const CAPABILITIES: [&str; 24] = [
    "history_push",
    "push_links",
    "land_files_base",
    "blob_put",
    "revert",
    "project_group",
    "tree_pages",
    "diff_stat_limit",
    "show_hashes",
    "runner_revoked",
    "expect_project_id",
    "delete_expect_head",
    "land_trunk_scope",
    "token_paths",
    "freeze_windows",
    "freeze_except",
    "approval_diff",
    "approvals_all_trunks",
    "history_upload",
    "history_pack",
    // `history_pack` with `new`: lots while the project does not exist yet.
    "history_pack_new",
    // A merge follows renamed files; a copy only does when its server does.
    "follow_renames",
    // `jig undo <photo> <path>...` asks before it sends the operation.
    "restore_paths",
    // `trunk_history`: a copy can bring down the contents of earlier changes.
    "trunk_history",
];

const SELF_RECORDING_OPS: [&str; 10] = [
    "push_apply",
    "git_bundle_apply",
    "history_apply",
    "import",
    "project_create",
    "git_import",
    "land",
    "resolve",
    "graft",
    "revert",
];

/// How a server is opened.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// The jig home.
    pub home: PathBuf,
    /// Default parent of the folders of the agents.
    pub work: PathBuf,
    pub policy: ServerPolicy,
    pub auto_gc: crate::autogc::AutoGc,
    pub delete_backups: crate::lifecycle::DeleteBackups,
    /// How long a connection may stay silent.
    pub read_timeout: Duration,
    /// Connections served at once on the socket.
    pub max_connections: usize,
    pub replan_limit: Option<usize>,
    pub activity_max_bytes: Option<u64>,
}

impl EngineConfig {
    /// The defaults of `jigd` without a `jigd.toml`.
    pub fn new(home: PathBuf, work: PathBuf) -> EngineConfig {
        EngineConfig {
            home,
            work,
            policy: ServerPolicy::default(),
            auto_gc: Default::default(),
            delete_backups: Default::default(),
            read_timeout: DEFAULT_READ_TIMEOUT,
            max_connections: DEFAULT_MAX_CONNECTIONS,
            replan_limit: None,
            activity_max_bytes: None,
        }
    }
}

/// What only a person's program does: it needs a folder of its own disk, or runs something in one.
const PERSON_OPERATIONS: &[&str] = &[
    "adopt",
    "authorship",
    "child",
    "dash",
    "export",
    "git_export",
    "import",
    "kit",
    "main_folder",
    "photo",
    "photos",
    "reapply",
    "reclaim",
    "release",
    "history_get",
    "history_drop",
    "remote_clone",
    "repair",
    "resolve",
    "resolver_status",
    "restore_paths",
    "split",
    "start",
    "status",
    "sync",
    "test_result",
    "trust",
    "undo",
];

/// Refuses, in a server with no working folders, what has to be asked of a person's `jigd`.
fn refuse_person_operation(op: &str, args: &Args<'_>) -> Result<()> {
    let of_a_folder = op == "land" && args.0.get("folder").is_some();
    if !of_a_folder && !PERSON_OPERATIONS.contains(&op) {
        return Ok(());
    }
    Err(JigError::new(
        ErrorCode::Forbidden,
        tr!(es: "`{op}` no se hace en este servidor: use the jig CLI with a local jigd", en: "`{op}` is not done on this server: use the jig CLI with a local jigd"),
    )
    .with_details(json!({"reason": "no_folders", "op": op})))
}

/// Every operation `jigd` answers, in the order `docs/PROTOCOLO.md` documents them. A test keeps this
/// list, the dispatch code and the document in step.
pub const OPERATIONS: &[&str] = &[
    "ping",
    "projects",
    "health",
    "import",
    "project_create",
    "git_import",
    "import_status",
    "git_mirror",
    "git_index",
    "git_bundle",
    "git_push",
    "git_export",
    "export",
    "blob_missing",
    "blob_put",
    "git_bundle_put",
    "git_bundle_apply",
    "push_state",
    "history_base",
    "history_missing",
    "history_put",
    "history_pack",
    "push_apply",
    "push_unlink",
    "history_apply",
    "history_get",
    "history_drop",
    "remote_clone",
    "trunk_tree",
    "trunk_records",
    "trunk_blobs",
    "trunk_history",
    "read_batch",
    "main_folder",
    "start",
    "photo",
    "photos",
    "status",
    "sync",
    "resolve",
    "land",
    "undo",
    "restore_paths",
    "discard",
    "release",
    "test_result",
    "kit",
    "trust",
    "folders",
    "queue",
    "runs",
    "tests",
    "board",
    "resolver_status",
    "concerns",
    "log",
    "show",
    "diff",
    "cat",
    "tree",
    "blame",
    "why",
    "search",
    "note",
    "events",
    "markers",
    "mark_create",
    "mark_move",
    "mark_delete",
    "freeze_set",
    "freeze_remove",
    "freezes",
    "approvals",
    "approval",
    "approval_policy",
    "zone_for",
    "approve",
    "reject",
    "reclaim",
    "dash",
    "verify_status",
    "verify_now",
    "verify_cancel",
    "verify_dismiss",
    "verify_accept_rules",
    "verify_forget",
    "repair",
    "reapply",
    "gc",
    "leftovers",
    "child",
    "adopt",
    "split",
    "authorship",
    "project_copy",
    "derivatives",
    "project_info",
    "project_access",
    "project_server_exec",
    "usage",
    "project_quota",
    "project_delete",
    "trunks",
    "trunk_create",
    "trunk_close",
    "graft",
    "revert",
    "stats",
    "cuts",
    "cuts_report",
    "cuts_resolve",
    "presence",
    "notices",
    "notice_claim",
    "notice_close",
    "runner_claim",
    "runner_heartbeat",
    "job_tree",
    "blob_get",
    "runner_result",
    "runner_list",
    "runner_revoke",
    "runner_revoked",
    "token_revoke",
    "runner_allow",
    "project_group",
    "task_list",
    "job_submit",
    "job_status",
    "job_cancel",
];

/// Separates the id a client sent from the scope the server adds to it.
const SCOPE_MARK: char = '\u{1f}';

/// The key a request is remembered under: its id, scoped by who asks (the caller the transport
/// verified), the operation and the arguments. A request without an id gets one of its own, so
/// nothing ever replays it.
fn scoped_request_id(id: &str, caller: Option<&Value>, op: &str, args: &Value) -> String {
    if id.is_empty() {
        static ANONYMOUS: AtomicUsize = AtomicUsize::new(0);
        let n = ANONYMOUS.fetch_add(1, Ordering::Relaxed);
        return format!("{SCOPE_MARK}{}-{}-{n}", std::process::id(), now_ms());
    }
    let who = caller.and_then(|c| c["id"].as_str()).unwrap_or("");
    // Asking what a `land` answered is the same request as that `land`.
    let mut args = args.clone();
    if op == "land"
        && let Some(map) = args.as_object_mut()
    {
        map.remove("resume_only");
        // And a resend may declare what the first one did not (`resume_land`).
        map.remove("clobber_guard");
    }
    let scope = Hash::of(json!([who, op, args]).to_string().as_bytes()).to_hex();
    format!("{id}{SCOPE_MARK}{scope}")
}

/// The seconds a client is told to wait before it asks a server that is stopping again.
const RETRY_AFTER_S: u64 = 2;
/// Left before a drained server ends: responses still being written, the notice of each open stream.
const FLUSH: Duration = Duration::from_secs(1);
/// What nobody asked for in this long is let go when the server has had no requests either.
const IDLE_RELEASE: Duration = Duration::from_secs(45);
/// And after this many times that, however busy the server is with other things: one with many
/// clients never has a quiet spell.
const BUSY_RELEASE: u32 = 3;
/// How often the allocator's free pages go back to the system while requests keep coming.
const TRIM_EVERY: Duration = Duration::from_secs(30);

/// Operations that only wait: a stop does not wait for them.
const WAITING_OPS: [&str; 2] = ["events", "runner_claim"];

/// What a request gets while the server stops.
pub(crate) fn shutting_down() -> JigError {
    JigError::new(
        ErrorCode::Unavailable,
        msg!(es: "jigd se está parando: repite la misma petición en unos segundos", en: "jigd is stopping: repeat the same request in a few seconds").get(),
    )
    .with_details(json!({"reason": "shutting_down", "retry_after_s": RETRY_AFTER_S}))
}

/// What is answered about a project that is here and did not open. One of its files missing is not the project missing: a
/// client takes `NotFound` for a project somebody deleted.
fn not_opened(name: &str, mut e: JigError) -> JigError {
    if e.code == ErrorCode::NotFound {
        e.code = ErrorCode::Io;
        e.message = tr!(es: "el proyecto {name} está en el servidor, pero le falta algo y no abrió: {}", en: "project {name} is on the server, but something of it is missing and it did not open: {}", e.message);
    }
    if e.details.is_null() {
        e.details = json!({"reason": "project_failed"});
    }
    e
}

/// One operation being served.
struct Working<'a>(&'a AtomicUsize);

impl<'a> Working<'a> {
    fn new(count: &'a AtomicUsize) -> Working<'a> {
        count.fetch_add(1, Ordering::SeqCst);
        Working(count)
    }
}

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The free bytes of the disk that holds `path`, when the system says.
pub(crate) fn disk_free(path: &Path) -> Option<u64> {
    health::disk(path)["free_bytes"].as_u64()
}

/// The id the client sent, out of a scoped request id.
pub(crate) fn client_request_id(scoped: &str) -> &str {
    scoped.split(SCOPE_MARK).next().unwrap_or(scoped)
}

/// The running daemon state; shared between connection threads.
pub struct Server {
    pub(crate) home: PathBuf,
    work_default: PathBuf,
    pub(crate) projects: RwLock<HashMap<String, Arc<Project>>>,
    pub(crate) broken: Mutex<HashMap<String, JigError>>,
    /// The projects found at startup that are not open yet, each with the lock held while it opens.
    /// A project leaves only once it is in `projects` (with its trunks) or in `broken`.
    pub(crate) unopened: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    pub(crate) activity: Arc<ActivityLog>,
    /// One lock per request id being served, so the same id arriving twice runs once.
    inflight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// What keeps a checked `expect_project_id` true while its request is served.
    pub(crate) names: crate::expect::NameLocks,
    connections: AtomicUsize,
    /// What the tests of [`Server::while_asked`] watch; nothing outside them.
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) stop_probe: crate::gone::Probe,
    /// The bundle pieces being sent, and the least an answer has to move in each window.
    pub(crate) pieces: crate::answer::Pieces,
    /// Who builds a bundle or loads a whole history now: one at a time.
    pub(crate) turn: crate::gitbundle::Turn,
    pub(crate) send_window_ms: AtomicU64,
    pub(crate) send_min: AtomicU64,
    /// When the last connection ended (ms), for `--idle-exit`.
    quiet_since: AtomicU64,
    max_connections: usize,
    /// The paper cuts: the errors answered to clients, grouped (see `cuts.rs`).
    pub(crate) cuts: crate::cuts::CutsLog,
    /// The `git_import`s run since the server started (`import_status`).
    pub(crate) imports: crate::lifecycle::Imports,
    /// The verification jobs waiting for a runner, and the runners connected (P16).
    pub(crate) runners: Arc<jig_runner::queue::Queue>,
    /// The `sub`s whose older tokens are refused (`token_revoke`); the network layer asks it.
    pub(crate) token_cutoffs: Arc<jig_net::auth::Cutoffs>,
    /// The changes of the last hour of each identity whose token caps them.
    change_counts: Arc<crate::identity_caps::Counts>,
    /// `[net.limits]`, once the network is served; `health` judges by them.
    pub(crate) net_limits: OnceLock<crate::net::Limits>,
    /// `(label, iss)` of every `[auth.issuers.*]`, once the network is served.
    pub(crate) net_issuers: OnceLock<Vec<(String, String)>>,
    /// What has arrived near each `[[net.limits.identity]]`, since the start.
    pub(crate) net_seen: std::sync::Mutex<Vec<crate::net::EntrySeen>>,
    read_timeout: Duration,
    replan_limit: usize,
    last_prune: Mutex<Instant>,
    /// When the idle trunks were last looked at (P1).
    pub(crate) last_idle_check: Mutex<Instant>,
    /// When presence and notices were last swept (P16).
    pub(crate) last_sweep: Mutex<Instant>,
    /// System users that may declare the author of a change on someone else's behalf (`[delegates]
    /// allow` of `jigd.toml`, P3 §3.1).
    delegates: Vec<String>,
    /// `--net-config`: the file read instead of `<home>/jigd.toml`.
    net_config: Option<PathBuf>,
    /// The automatic photos of the open folders, once the server serves.
    auto_photos: OnceLock<Box<dyn crate::hooks::AutoPhotographer>>,
    /// Keeps the main folders up to date, once the server serves.
    pub(crate) follower: Arc<crate::main_folder::Follower>,
    /// The collector `serve` starts (`[gc]` of `jigd.toml`).
    auto_gc: crate::autogc::AutoGc,
    pub(crate) delete_backups: crate::lifecycle::DeleteBackups,
    /// `[server] host_only` (P16 §3).
    host_only: bool,
    /// Opened with [`Server::open_hosting`].
    pub(crate) hosting: bool,
    /// Where `host_only` comes from, when `jigd` read it from its configuration.
    pub(crate) host_only_why: Option<&'static str>,
    /// What the engine of every project is told.
    engine: crate::policy::EnginePolicy,
    /// What differs between programs, for every project.
    hooks: Hooks,
    /// `[projects.<name>.sandbox] unconfined`.
    unconfined: std::collections::BTreeSet<String>,
    /// `[server] trust_own_org_runners`.
    pub(crate) trust_own_org_runners: bool,
    /// `[intake]` of `jigd.toml`.
    pub(crate) intake: crate::usage::Intake,
    /// The uploads being applied now.
    pub(crate) applies: crate::gitcaps::Applies,
    /// Port and token of the board once it is on (contract F5 §2.1).
    dash: Mutex<Option<(u16, String)>>,
    /// This server as an `Arc`, set once it serves (the board needs one).
    me: OnceLock<Weak<Server>>,
    /// [`Server::start`] has run.
    started: AtomicBool,
    /// [`Server::shutdown`] was called.
    stopping: AtomicBool,
    /// [`Server::drain`] was called: no new operation is taken.
    draining: AtomicBool,
    /// The grace of the [`Server::drain`] under way, in seconds: a refused client is told.
    grace_s: AtomicU64,
    /// Operations being served, but the ones that only wait.
    working: AtomicUsize,
    /// When a request last ended, in milliseconds since `born`; what is idle long enough goes.
    last_request: AtomicU64,
    born: Instant,
    idle_release: Duration,
    /// The places of `project_copy`; the network listener sets its caps.
    pub(crate) copies: crate::copy_slots::CopySlots,
    /// The turns of the reads of the copies (`trunk_*`).
    pub(crate) reads: crate::feed::ReadSlots,
    /// The places taken by projects being made (`[net.limits]` on what one identity owns).
    pub(crate) owner_slots: crate::owner_caps::OwnerSlots,
    /// What the backups of deleted projects take, and since when that is known.
    pub(crate) backup_bytes: Mutex<Option<(Instant, u64)>>,
    /// Set by the network listener, for `health`.
    pub(crate) dpop_clock: OnceLock<crate::net::dpop::ClockNotice>,
    started_ms: u64,
    _lock: File,
}

impl Server {
    /// Takes the home lock, runs recovery on every project and opens the activity log.
    ///
    /// `Busy` if another `jigd` already serves this home. A project that fails to open
    /// (for example `Corrupt`) is reported by every request that names it; the others keep working.
    #[cfg(feature = "person")]
    pub fn open(home: &Path, work_default: &Path) -> Result<Server> {
        Server::open_with(home, work_default, ServerPolicy::default())
    }

    /// Like [`Server::open`] under `policy`, which holds from the first project opened and cannot be
    /// changed afterwards.
    #[cfg(feature = "person")]
    pub fn open_with(home: &Path, work_default: &Path, policy: ServerPolicy) -> Result<Server> {
        let hooks = policy.hooks();
        Server::open_under(home, work_default, policy, hooks)
    }

    /// Opens a server that only hosts: no working folder and no command of any project, whatever
    /// `cfg.policy` says. Takes the home lock and runs recovery, like [`Server::start`] expects.
    pub fn open_hosting(cfg: EngineConfig) -> Result<Arc<Server>> {
        let policy = ServerPolicy {
            host_only: true,
            ..cfg.policy.clone()
        };
        let mut server = Server::open_under(&cfg.home, &cfg.work, policy, Hooks::hosting_only())?;
        server.hosting = true;
        Ok(server.configured(cfg))
    }

    /// Opens a person's server, with its working folders; `cfg.policy.host_only` says whether
    /// commands of projects run in them.
    #[cfg(feature = "person")]
    pub fn open_person(cfg: EngineConfig) -> Result<Arc<Server>> {
        let server = Server::open_with(&cfg.home, &cfg.work, cfg.policy.clone())?;
        Ok(server.configured(cfg))
    }

    fn configured(self, cfg: EngineConfig) -> Arc<Server> {
        let server = self
            .with_limits(cfg.read_timeout, cfg.max_connections)
            .with_auto_gc(cfg.auto_gc)
            .with_delete_backups(cfg.delete_backups);
        let server = match cfg.activity_max_bytes {
            Some(bytes) => server.with_activity_max_bytes(bytes),
            None => server,
        };
        Arc::new(match cfg.replan_limit {
            Some(limit) => server.with_replan_limit(limit),
            None => server,
        })
    }

    /// The opening both programs share.
    fn open_under(
        home: &Path,
        work_default: &Path,
        policy: ServerPolicy,
        hooks: Hooks,
    ) -> Result<Server> {
        // Before anything is written: without its volume, this home is an empty folder.
        jig_fs::check_volume(home).map_err(JigError::invalid)?;
        jig_fs::check_home_mount(home).map_err(JigError::invalid)?;
        // Before anything is written: a restore cut short is finished first, or an empty home
        // would serve without the revocations it set aside.
        if let Some(warning) = jig_store::check_unfinished_restore(home)? {
            eprintln!("jigd: {warning}");
        }
        if !home.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(home)?;
        }
        enforce_permissions(home)?;
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(home.join("jigd.lock"))?;
        if !jig_fs::lock_exclusive_within(&lock_file, LOCK_WAIT)? {
            return Err(busy(
                tr!(es: "ya hay un jigd usando {}", en: "a jigd is already using {}", home.display()),
            ));
        }
        let activity = Arc::new(ActivityLog::open(home)?);
        let engine = policy.engine();
        let server = Server {
            home: home.to_path_buf(),
            work_default: work_default.to_path_buf(),
            projects: RwLock::new(HashMap::new()),
            broken: Mutex::new(HashMap::new()),
            unopened: Default::default(),
            activity,
            inflight: Mutex::new(HashMap::new()),
            names: Default::default(),
            connections: AtomicUsize::new(0),
            pieces: Default::default(),
            turn: Default::default(),
            stop_probe: Default::default(),
            send_window_ms: AtomicU64::new(crate::answer::WINDOW.as_millis() as u64),
            send_min: AtomicU64::new(crate::answer::MIN_BYTES),
            quiet_since: AtomicU64::new(now_ms()),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            cuts: crate::cuts::CutsLog::open(home),
            imports: Default::default(),
            runners: Default::default(),
            token_cutoffs: Default::default(),
            change_counts: Default::default(),
            owner_slots: Default::default(),
            backup_bytes: Default::default(),
            net_limits: Default::default(),
            net_issuers: Default::default(),
            net_seen: Default::default(),
            read_timeout: DEFAULT_READ_TIMEOUT,
            replan_limit: crate::project::DEFAULT_REPLAN_LIMIT,
            last_prune: Mutex::new(Instant::now()),
            last_idle_check: Mutex::new(Instant::now()),
            last_sweep: Mutex::new(Instant::now()),
            delegates: policy.delegates,
            net_config: None,
            auto_photos: OnceLock::new(),
            follower: Default::default(),
            auto_gc: Default::default(),
            host_only: policy.host_only,
            hosting: false,
            host_only_why: None,
            delete_backups: Default::default(),
            engine,
            hooks,
            trust_own_org_runners: policy.trust_own_org_runners,
            unconfined: policy.unconfined,
            intake: {
                crate::history::set_room_ttl(policy.intake.history_upload_ttl_s);
                policy.intake
            },
            applies: Default::default(),
            dash: Mutex::new(None),
            me: OnceLock::new(),
            started: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            grace_s: AtomicU64::new(0),
            working: AtomicUsize::new(0),
            last_request: AtomicU64::new(0),
            born: Instant::now(),
            idle_release: IDLE_RELEASE,
            copies: Default::default(),
            reads: Default::default(),
            dpop_clock: OnceLock::new(),
            started_ms: now_ms(),
            _lock: lock_file,
        };
        server.load_revoked_runners()?;
        let staged = clean_staging(home)?;
        crate::gitcaps::clean_leftovers(home);
        let pruned = ledger::prune(home, LEDGER_TTL, LEDGER_MAX_BYTES, None);
        server.log_event(
            json!({"event": "start", "staging_removed": staged, "ledger_pruned": pruned}),
        );
        server.migrate_server_exec()?;
        server.migrate_groups()?;
        // Each project is opened by whoever asks for it first, and by [`Server::start`] behind the
        // requests: none waits for the others.
        for name in list_projects(home)? {
            lock(&server.unopened).insert(name, Default::default());
        }
        Ok(server)
    }

    /// Opens the listed projects that `name` can mean and are not open yet. Whoever asks for one
    /// while it opens waits for it; whoever asks for another does not.
    fn open_listed(&self, name: &str) {
        let listed: Vec<(String, Arc<Mutex<()>>)> = lock(&self.unopened)
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(k, slot)| (k.clone(), Arc::clone(slot)))
            .collect();
        for (name, slot) in listed {
            let _opening = lock(&slot);
            // Whoever held the lock before may have opened it.
            if !lock(&self.unopened).contains_key(&name) {
                continue;
            }
            self.open_one(&name);
            lock(&self.unopened).remove(&name);
        }
    }

    /// The names still to open, sorted.
    fn unopened_names(&self) -> Vec<String> {
        let mut names: Vec<String> = lock(&self.unopened).keys().cloned().collect();
        names.sort();
        names
    }

    /// Opens every project still to open: what asks about all of them needs all of them.
    pub(crate) fn open_all(&self) {
        for name in self.unopened_names() {
            self.open_listed(&name);
        }
    }

    /// Opens a project and its trunks, recovers them and serves them; one that cannot goes to
    /// `broken`. Only [`Server::open_listed`] calls it, and nothing here may ask for a project by name.
    fn open_one(&self, name: &str) {
        let failed = |e: JigError| {
            self.log_event(json!({
                "event": "project_failed",
                "project": name,
                "code": e.code,
            }));
            lock(&self.broken).insert(name.to_string(), e);
        };
        let mut project = match Project::open(&self.home, &self.work_default, name) {
            Ok(project) => project,
            Err(e) => return failed(e),
        };
        self.apply_policy(&mut project);
        project
            .replan_limit
            .store(self.replan_limit, Ordering::Relaxed);
        // One project that cannot recover is flagged; the others are served.
        let (killed, abandoned, released) = match self.recover_folders(&project) {
            Ok(done) => done,
            Err(e) => return failed(e),
        };
        self.log_event(json!({
            "event": "recovery",
            "project": name,
            "tip": project.store.tip().0,
            "truncated_bytes": project.store.recovery().truncated_bytes,
            "abandoned_folders": abandoned,
            "released_reservations": released,
            "killed_command_groups": killed,
        }));
        project.ext.set_activity(Arc::clone(&self.activity));
        let _ = project.ext.runners.set(Arc::clone(&self.runners));
        let project = Arc::new(project);
        project
            .family
            .register(crate::trunks::PRINCIPAL_NAME, &project);
        self.projects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), Arc::clone(&project));
        crate::verify::start_if_serving(&project);
        // What the trunk moved while nobody was looking.
        if project
            .main_card()
            .is_ok_and(|c| c.is_some_and(|c| c.follow))
        {
            crate::main_folder::moved(&project.follow_hook);
        }
        crate::search::start_if_serving(&project);
        let mut instances = vec![Arc::clone(&project)];
        // The other trunks of the project (P1): each is served by an instance of its own.
        for meta in project.store.trunk_metas().unwrap_or_default() {
            match self.attach_trunk(&project, &meta.name) {
                Ok(instance) => instances.push(instance),
                Err(e) => {
                    self.log_event(json!({
                        "event": "trunk_failed",
                        "project": name,
                        "trunk": meta.name,
                        "code": e.code,
                    }));
                    lock(&self.broken).insert(crate::trunks::instance_key(name, &meta.name), e);
                }
            }
        }
        // Changes a person approved that a crash left half-way enter now, once (same request id).
        for project in instances {
            crate::background::spawn(
                crate::background::Lane::Approvals,
                0,
                Some(Duration::ZERO),
                move || {
                    project.redrive_approved();
                    crate::background::Next::Done
                },
            );
        }
    }

    /// Opens, one at a time and on a thread of its own, the projects nobody has asked for yet.
    fn start_opening(self: &Arc<Self>) {
        let names = self.unopened_names();
        if names.is_empty() {
            return;
        }
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("jig-open".into())
            .spawn(move || {
                for name in names {
                    let Some(server) = weak.upgrade().filter(|s| !s.stopping()) else {
                        return;
                    };
                    server.open_listed(&name);
                }
                // Opening parsed every tip once; what that left behind goes back to the system.
                jig_fs::trim_heap();
            });
    }

    /// Sets the unreadable folder cards aside, saying so in the log, then recovers the folders.
    pub(crate) fn recover_folders(&self, project: &Project) -> Result<(usize, usize, usize)> {
        for (folder, at) in project.set_aside_bad_cards()? {
            self.log_event(json!({
                "event": "folder_card_set_aside",
                "project": project.base_name(),
                "trunk": project.trunk(),
                "folder": folder,
                "warning": project.lost_card_warning(&folder, at),
            }));
        }
        project.ext.hooks.folders.recover(project)
    }

    /// Makes an error that leaves by the network fit to leave: the paths it marked as this disk's
    /// and the secrets of the environment are replaced, as [`jig_runner::redact`] says.
    pub fn scrub(&self, error: &mut Value) {
        let temp = std::env::temp_dir();
        let roots = [
            (self.home.as_path(), "<home>"),
            (self.work_default.as_path(), "<project>"),
            (temp.as_path(), "<tmp>"),
        ];
        jig_runner::redact::error(error, &roots);
    }

    /// Makes what a successful answer or an event says fit to leave by the network: the fields that
    /// say where something is on this disk are taken out, and every error it keeps (the objects
    /// that [`kept_error`] marked) gets [`Server::scrub`]. Nothing else of `value` is touched.
    pub fn scrub_kept(&self, value: &mut Value) {
        drop_server_paths(value);
        self.scrub_marked(value);
    }

    fn scrub_marked(&self, value: &mut Value) {
        match value {
            Value::Object(map) if map.contains_key(jig_runner::redact::SERVER_PATHS) => {
                self.scrub(value);
            }
            Value::Object(map) => map.values_mut().for_each(|v| self.scrub_marked(v)),
            Value::Array(items) => items.iter_mut().for_each(|v| self.scrub_marked(v)),
            _ => {}
        }
    }

    /// What the successful answer to `op` says of errors, made fit to leave by the network.
    pub fn scrub_result(&self, op: &str, result: &mut Value) {
        self.scrub_kept(result);
        // Its `next` names where the backup is.
        if op == "project_delete" && result.get("backup").is_some_and(Value::is_object) {
            result["next"] =
                json!(msg!(es: "el nombre queda libre; la copia la recupera quien administra el servidor", en: "the name is free; whoever runs the server can recover the copy").get());
        }
        // Lists that are error messages written as plain text.
        let (list, key) = match op {
            "project_delete" => ("warnings", None),
            "health" => ("problems", Some("text")),
            _ => return,
        };
        for item in result
            .get_mut(list)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let text = match key {
                Some(key) => &mut item[key],
                None => item,
            };
            let mut said = json!({"message": text.take()});
            self.scrub(&mut said);
            *text = said["message"].take();
        }
    }

    /// Once per home (D79): the projects that existed before `server_exec` get it written as `true`.
    /// From then on a project without it does not allow it.
    fn migrate_groups(&self) -> Result<()> {
        let done = crate::group_migration::migrate(&self.home)?;
        if done != Default::default() {
            self.log_event(json!({
                "event": "group_migrated",
                "projects": done.projects,
                "exceptions": done.exceptions,
                "unreadable": done.unreadable,
            }));
        }
        Ok(())
    }

    fn migrate_server_exec(&self) -> Result<()> {
        if let Some(done) = jig_store::migrate_server_exec(&self.home)? {
            self.log_event(json!({
                "event": "server_exec_migrated",
                "allowed": done.allowed,
                "from_network": done.review,
                "failed": done.failed,
            }));
        }
        Ok(())
    }

    /// Sets how long a silent connection lives and how many connections are served at once.
    pub fn with_limits(mut self, read_timeout: Duration, max_connections: usize) -> Server {
        self.read_timeout = read_timeout;
        self.max_connections = max_connections.max(1);
        self
    }

    /// Sets how long a runner's lease lives without a heartbeat.
    pub fn with_runner_lease(self, lease: Duration) -> Server {
        self.runners.set_lease(lease);
        self
    }

    /// Sets what a runner's job may take beyond the limit of its commands.
    pub fn with_runner_grace(self, grace: Duration) -> Server {
        self.runners.set_grace(grace);
        self
    }

    /// Sets how long a runner that overran a job gets no other, the first time.
    pub fn with_runner_cooldown(self, cooldown: Duration) -> Server {
        self.runners.set_cooldown(cooldown);
        self
    }

    /// Sets the file `--net-config` named, for what is read from it while serving.
    pub fn with_net_config(mut self, file: Option<PathBuf>) -> Server {
        self.net_config = file;
        self
    }

    /// Says where the policy's `host_only` came from, for `health`, and records that a server
    /// reachable from outside was told to run commands.
    pub fn with_host_only_origin(mut self, origin: &crate::HostOnly) -> Server {
        self.host_only_why = Some(origin.why());
        if let Some(listeners) = origin.exposed_and_off() {
            self.log_event(json!({"event": "host_only_off_exposed", "because": listeners}));
        }
        self
    }

    /// Sets what is kept of the backups `project_delete` makes.
    pub fn with_delete_backups(mut self, limits: crate::lifecycle::DeleteBackups) -> Server {
        self.delete_backups = limits;
        self
    }

    /// Sets how the server collects garbage by itself.
    pub fn with_auto_gc(mut self, auto_gc: crate::autogc::AutoGc) -> Server {
        self.auto_gc = auto_gc;
        self
    }

    /// The caps on `project_copy`: how many run at once, how many per identity, and how long one
    /// waits for a place. A transport names the identity in `caller.copy`.
    pub fn set_copy_caps(&self, total: usize, per_identity: usize, wait: Duration) {
        self.copies.configure(crate::copy_slots::CopyCaps {
            total,
            per_identity,
            wait,
        });
    }

    /// `[net.limits]` from a transport that serves the network itself, as [`Server::start_net`] does
    /// for `jigd`: the disk caps and what `health` says of them depend on it. The first value stays.
    pub fn set_net_limits(&self, limits: crate::net::Limits) {
        let _ = self.net_limits.set(limits);
    }

    /// `(label, iss)` of every issuer such a transport accepts, for `health`. The first value stays.
    pub fn set_net_issuers(&self, issuers: Vec<(String, String)>) {
        let _ = self.net_issuers.set(issuers);
    }

    /// The `clock_notice` of the transport's DPoP checks, for `health`. The first value stays.
    pub fn set_dpop_clock(&self, notice: jig_net::dpop::ClockNotice) {
        let _ = self.dpop_clock.set(notice);
    }

    /// An authenticated request, compared with each `[[net.limits.identity]]` of
    /// [`Server::set_net_limits`] so that `health` can point at a mistyped one.
    pub fn note_net_identity(&self, issuer: (&str, &str), client_id: Option<&str>, sub: &str) {
        if let Some(limits) = self.net_limits.get() {
            let mut seen = crate::util::lock(&self.net_seen);
            limits.observe(&mut seen, issuer, client_id, sub);
        }
    }

    /// Whether this server only hosts (`[server] host_only`).
    pub fn hosts_only(&self) -> bool {
        self.host_only
    }

    /// Puts the server's policy on a project nobody else can see yet.
    fn apply_policy(&self, project: &mut Project) {
        project.ext.hooks = self.hooks.clone();
        project.ext.policy = self.engine;
        project.ext.server_since_ms = self.started_ms;
        project.ext.unconfined = self.unconfined.contains(project.base_name());
        project.tree_caps = self.intake.tree_caps();
        self.intake.apply_entry_rules(project.store.blobs());
        let _ = (project.follow_hook)
            .set((Arc::clone(&self.follower), project.base_name().to_string()));
        project
            .land_max
            .store(self.intake.land_max(), Ordering::Relaxed);
    }

    pub(crate) fn widens_filter(&self) -> bool {
        self.engine.widens_filter
    }

    /// Sets how many times a `land` is planned before it answers `Busy` (default 50). Projects
    /// opened later by `import` and the ones already open both use it.
    pub fn with_replan_limit(mut self, limit: usize) -> Server {
        self.replan_limit = limit.max(1);
        for project in self
            .projects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            project
                .replan_limit
                .store(self.replan_limit, Ordering::Relaxed);
        }
        self
    }

    /// The jig home this server runs on.
    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    /// The path of the socket this server listens on.
    pub fn socket_path(&self) -> PathBuf {
        jig_fs::socket_path(&self.home)
    }

    /// Creates the socket, inside the home.
    #[cfg(windows)]
    pub fn bind(&self) -> Result<UnixListener> {
        let socket = self.socket_path();
        jig_fs::check_socket_len(&socket).map_err(JigError::invalid)?;
        jig_fs::prepare_short_dir(&socket)?;
        // A bound socket file cannot be renamed here: it is bound at its own name. The lock of the
        // home says no other `jigd` is using it, and the folder is in the user's profile.
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(UnixListener::bind(&socket)?)
    }

    /// Creates the socket with mode 0600 (bound in a private directory, then renamed into place).
    #[cfg(unix)]
    pub fn bind(&self) -> Result<UnixListener> {
        if jig_fs::self_marked() {
            return Err(JigError::invalid(
                msg!(es: "jigd no arranca: este proceso está dentro del aislamiento de un resolutor o de un reparador \
                 (o tiene limitado RLIMIT_LOCKS, que jig usa para reconocerlos). Arráncalo desde una sesión normal", en: "jigd does not start: this process is inside the isolation of a resolver or a repairer \
                 (or has RLIMIT_LOCKS limited, which jig uses to recognize them). Start it from a normal session").get(),
            ));
        }
        let socket = self.socket_path();
        jig_fs::check_socket_len(&socket).map_err(JigError::invalid)?;
        // Bound under a private name first: in the home, a directory of its own; a short socket's
        // directory is private already.
        let staging = self.home.join(jig_fs::BIND_DIR);
        let _ = std::fs::remove_dir_all(&staging);
        let tmp = if jig_fs::is_short_socket(&socket) {
            jig_fs::prepare_short_dir(&socket)?;
            let tmp = socket.with_extension("new");
            let _ = std::fs::remove_file(&tmp);
            tmp
        } else {
            std::fs::DirBuilder::new().mode(0o700).create(&staging)?;
            staging.join(SOCKET_NAME)
        };
        let listener = UnixListener::bind(&tmp)?;
        jig_fs::os::set_mode(&tmp, 0o600)?;
        match std::fs::remove_file(&socket) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::fs::rename(&tmp, &socket)?;
        let _ = std::fs::remove_dir(&staging);
        Ok(listener)
    }

    /// Starts what runs on its own: verifiers, the marker tick, the automatic collector and the
    /// search indexes. [`Server::serve`] does it too; only the first call acts.
    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.me.set(Arc::downgrade(self));
        self.hooks.serving.store(true, Ordering::SeqCst);
        crate::verify::start_all(self);
        self.start_markers_tick();
        self.start_idle_release();
        self.start_auto_gc(self.auto_gc.clone());
        self.start_auto_photos();
        self.follower.start(Arc::downgrade(self));
        for project in self.opened_instances() {
            crate::search::start_if_serving(&project);
        }
        self.start_opening();
        // The build id is a hash of the binary: take it now, not in the middle of the first error.
        let _ = std::thread::Builder::new()
            .name("jig-build-id".into())
            .spawn(|| {
                let _ = health::build_id();
            });
    }

    /// Watches the open folders, on a server where agents work.
    fn start_auto_photos(self: &Arc<Self>) {
        let config = self.net_config.as_deref();
        if let Some(photos) = self.hooks.folders.photograph(self, config) {
            let _ = self.auto_photos.set(photos);
        }
    }

    /// Ends [`Server::serve`] and the periodic work. Requests being answered finish; verifier
    /// threads end with the process.
    pub fn shutdown(&self) {
        self.flush_activity();
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(auto) = self.auto_photos.get() {
            auto.stop();
        }
        self.follower.stop();
        // Wakes the `accept` that is waiting.
        let _ = UnixStream::connect(self.socket_path());
    }

    /// The revocations of `token_revoke`: a network layer refuses what they refuse (hand them to
    /// its `jig_net::auth::Authenticator::follow`).
    pub fn token_cutoffs(&self) -> Arc<jig_net::auth::Cutoffs> {
        Arc::clone(&self.token_cutoffs)
    }

    /// Whether the server is stopping and takes no new operation.
    pub fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Stops in order: from now on every operation but `ping` and `health` is answered
    /// `Unavailable` (`details.reason = "shutting_down"`), what is being served gets up to `grace`
    /// to finish, and [`Server::serve`] ends. `false` when something was still running: ending the
    /// process then is what a crash is, which recovery handles.
    pub fn drain(&self, grace: Duration) -> bool {
        self.grace_s.store(grace.as_secs(), Ordering::SeqCst);
        self.draining.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + grace;
        while self.working.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let finished = self.working.load(Ordering::SeqCst) == 0;
        std::thread::sleep(FLUSH);
        self.shutdown();
        finished
    }

    /// From now on `SIGTERM`, `SIGINT` and `SIGHUP` [`Server::drain`] the server, so that
    /// [`Server::serve`] returns and the program ends; a second signal ends it at once. For the
    /// program that serves (`jigd`), once per process, before `serve`.
    pub fn drain_on_termination(self: &Arc<Self>, grace: Duration) -> std::io::Result<()> {
        jig_fs::catch_termination()?;
        let weak = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("jig-stop".into())
            .spawn(move || {
                jig_fs::wait_for_termination();
                let Some(server) = weak.upgrade() else { return };
                server.log_event(json!({"event": "stopping", "grace_s": grace.as_secs()}));
                if !server.drain(grace) {
                    server.log_event(json!({"event": "stop_grace_expired"}));
                }
            })?;
        Ok(())
    }

    /// Accepts connections until [`Server::shutdown`], one thread per connection; above the cap a connection is
    /// answered `Busy` and closed without reading from it.
    pub fn serve(self: &Arc<Self>, listener: UnixListener) {
        self.start();
        let cap = self.connection_cap();
        // One descriptor kept apart: when the process runs out of them, it is given back for a moment to
        // accept the waiting connection and answer it `Busy`, instead of spinning on a failing `accept`.
        let mut spare = File::open("/dev/null").ok();
        while !self.stopping.load(Ordering::SeqCst) {
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) => {
                    if is_out_of_descriptors(&e) {
                        // Kept in the record of cuts: always the same words.
                        // lang:end
                        self.record_door("Io", "Too many open files al aceptar una conexión");
                        // lang:begin
                        drop(spare.take());
                        if let Ok((stream, _)) = listener.accept() {
                            refuse(stream);
                        }
                        spare = File::open("/dev/null").ok();
                    }
                    if e.kind() != std::io::ErrorKind::Interrupted {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    continue;
                }
            };
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            if self.connections.fetch_add(1, Ordering::SeqCst) >= cap {
                self.connections.fetch_sub(1, Ordering::SeqCst);
                self.record_door(
                    "Busy",
                    // Kept in the record of cuts: always the same words.
                    // lang:end
                    &format!("demasiadas conexiones abiertas (límite {cap})"),
                    // lang:begin
                );
                refuse(stream);
                continue;
            }
            let server = Arc::clone(self);
            let spawned = std::thread::Builder::new().spawn(move || {
                server.handle_connection(stream);
                server.quiet_since.store(now_ms(), Ordering::SeqCst);
                server.connections.fetch_sub(1, Ordering::SeqCst);
            });
            if spawned.is_err() {
                self.connections.fetch_sub(1, Ordering::SeqCst);
            }
        }
        for project in self.opened_instances() {
            project.save_folder_caches();
            project.store.blobs().save_usage();
        }
        // Whoever comes next finds no socket and starts another server.
        if self.draining() {
            let _ = std::fs::remove_file(self.socket_path());
        }
    }

    /// How long the server has had nobody connected.
    pub fn idle_for(&self) -> Duration {
        // An open folder being watched keeps the server: nobody else would photograph it.
        let watching = self.auto_photos.get().is_some_and(|a| a.watching() > 0);
        // Nor would anybody send what a copy has queued.
        let queued = self.opened_instances().iter().any(|p| p.holds_jigd());
        if watching || queued || self.connections.load(Ordering::SeqCst) > 0 {
            return Duration::ZERO;
        }
        Duration::from_millis(now_ms().saturating_sub(self.quiet_since.load(Ordering::SeqCst)))
    }

    /// How many connections are served at once: the configured cap, and never more than the open-file limit
    /// leaves room for (the store, the verifier's children and the logs need descriptors too).
    pub(crate) fn connection_cap(&self) -> usize {
        cap_for_limit(self.max_connections, jig_fs::nofile_soft())
    }

    /// Notes something that went wrong before a request existed (a refused or failed accept).
    fn record_door(&self, code: &str, message: &str) {
        self.cuts.record(&crate::cuts::CutEvent {
            // A name kept in the record of cuts.
            // lang:end
            op: "(conexión)".into(),
            // lang:begin
            code: code.into(),
            message: crate::stored::to_spanish(message),
            source: "server".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            build: health::build_id().into(),
            ms: now_ms(),
            ..crate::cuts::CutEvent::default()
        });
    }

    /// Notes an error answered to a client. It is filed under the project it names only if the
    /// caller may write there; the request log keeps the rest.
    fn record_cut(&self, request: &Value, e: &JigError) {
        // Nobody was there to be answered.
        if e.details["reason"] == "caller_gone" {
            return;
        }
        let args = request.get("args");
        let text = |key: &str| args.and_then(|a| a.get(key)).and_then(Value::as_str);
        let folder = text("folder");
        let project =
            text("project").or_else(|| folder.and_then(|f| f.rsplit_once('-')).map(|p| p.0));
        let project =
            project.filter(|_| request.get("writes_project") != Some(&Value::Bool(false)));
        self.cuts.record(&crate::cuts::CutEvent {
            op: request
                .get("op")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .chars()
                .take(40)
                .collect(),
            code: crate::cuts::code_name(e.code),
            message: crate::stored::to_spanish(&e.message),
            project: project.map(str::to_string),
            agent: text("agent")
                .filter(|a| !crate::caller::names_the_daemon(a))
                .map(jig_types::limits::cut_agent),
            source: "server".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            build: health::build_id().into(),
            human: None,
            ms: now_ms(),
        });
    }

    /// Runs the `[markers]` rules once a minute: a rule with `min_age` moves when time passes, not
    /// only when the verifier does.
    fn start_markers_tick(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let _ = std::thread::Builder::new()
            .name("jig-markers".into())
            .spawn(move || {
                for minute in 0u64.. {
                    std::thread::sleep(Duration::from_secs(60));
                    let Some(server) = weak.upgrade().filter(|s| !s.stopping()) else {
                        return;
                    };
                    // Once an hour, what the search indexes take on disk.
                    if minute % 60 == 0 {
                        server.sweep_search_indexes();
                    }
                    server.cuts.flush();
                    for project in server.opened_instances() {
                        project.markers_tick();
                        project.follow_tick();
                        project.follow_history();
                    }
                }
            });
    }

    /// How much a big answer has to move in each `window` for its connection to be kept.
    pub fn set_send_pace(&self, window: Duration, min: u64) {
        let ms = window.as_millis() as u64;
        self.send_window_ms.store(ms, Ordering::SeqCst);
        self.send_min.store(min, Ordering::SeqCst);
    }

    /// The window and the least bytes an answer has to move in it.
    pub fn send_pace(&self) -> (Duration, u64) {
        let window = Duration::from_millis(self.send_window_ms.load(Ordering::SeqCst));
        (window, self.send_min.load(Ordering::SeqCst))
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn handle_connection(&self, stream: UnixStream) {
        // A process the resolver started may not talk to the server (the sandbox already keeps it from
        // connecting; this is the second wall for a project that turned the sandbox off, review RB4).
        if let Some(refusal) = jig_resolver::peer_refusal(&stream) {
            if refusal == jig_resolver::Refusal::Unidentified {
                self.log_event(json!({"event": "refused_peer", "reason": "unidentified_peer"}));
            }
            refuse_peer(stream, refusal);
            return;
        }
        let _ = stream.set_read_timeout(Some(self.read_timeout));
        let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let caller = jig_fs::peer_user(&stream).map(|user| Caller::local(&user, &self.delegates));
        // One descriptor per connection: `&UnixStream` reads and writes, so no `try_clone` doubles them.
        let mut reader = BufReader::new(&stream);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .by_ref()
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut line);
            match read {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let (response, piece) = crate::answer::collect(|| {
                if line.len() as u64 > MAX_LINE {
                    error_response(
                        Value::Null,
                        &JigError::invalid(msg!(es: "la petición supera el tamaño máximo", en: "the request is over the maximum size").get()),
                    )
                } else {
                    crate::events::Leave::from_socket(&stream)
                        .during(|| self.handle_line_from(&line, caller.as_ref()))
                }
            });
            let mut bytes = response.to_string().into_bytes();
            drop(response);
            bytes.push(b'\n');
            let (window, min) = self.send_pace();
            let sent = jig_fs::write_paced(&stream, &bytes, window, min as usize);
            drop((bytes, piece));
            if sent.is_err() || line.len() as u64 > MAX_LINE {
                return;
            }
        }
    }

    /// Handles one request line and returns the response object.
    pub fn handle_line(&self, line: &[u8]) -> Value {
        self.handle_line_from(line, None)
    }

    /// Like [`Server::handle_line`] for a request that arrived from a verified `caller` (the peer of a
    /// socket connection). A `caller` the client wrote in the request is discarded either way.
    pub fn handle_line_from(&self, line: &[u8], caller: Option<&Caller>) -> Value {
        let mut request: Value = match serde_json::from_slice(line) {
            Ok(v) => v,
            Err(e) => {
                return error_response(
                    Value::Null,
                    &JigError::invalid(tr!(es: "JSON inválido: {e}", en: "invalid JSON: {e}")),
                );
            }
        };
        if let Some(map) = request.as_object_mut() {
            map.remove("caller");
            map.remove("person");
            // Only the network transport, from a token with `run`, says who a runner is.
            map.remove("runner");
            map.remove("revoker");
            map.remove("identity_caps");
            map.remove("writes_project");
            if let Some(caller) = caller {
                map.insert("caller".into(), caller.to_value());
            }
        }
        let mut response = self.handle_value(request);
        // Said over the socket as it is: the paths are of the caller's own disk.
        jig_runner::redact::unmark(&mut response);
        response
    }

    /// Handles one parsed request and returns the response object. Both the socket and the network
    /// transport end here, so the answer to a request is the same whichever way it arrived.
    pub fn handle_value(&self, request: Value) -> Value {
        #[cfg(feature = "test-rig")]
        if let Some(reply) = crate::rig::rigged(self.home(), &request) {
            return reply;
        }
        // Every answer of this request is in the language it asks for, Spanish when it asks for none.
        let _lang = jig_types::lang::enter(jig_types::lang::of_request(&request));
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let op = request.get("op").and_then(Value::as_str).unwrap_or("");
        // Counted before `draining` is read, so that `drain` sees it or it sees `drain`.
        let _working = (!WAITING_OPS.contains(&op)).then(|| Working::new(&self.working));
        if self.draining() && !matches!(op, "ping" | "health") {
            let mut refused = shutting_down();
            refused.details["grace_s"] = json!(self.grace_s.load(Ordering::SeqCst));
            return error_response(id, &refused);
        }
        let started = Instant::now();
        let outcome = catch_unwind(AssertUnwindSafe(|| self.execute(&request)))
            .unwrap_or_else(|_| Err(JigError::internal(msg!(es: "error interno al atender la petición", en: "internal error while serving the request").get())));
        let outcome = outcome.map_err(|e| self.whose_disk(&request, e));
        self.log_request(&request, &outcome, started.elapsed().as_millis() as u64);
        // Any request may have opened or released a folder.
        if !matches!(op, "ping" | "health" | "events")
            && let Some(auto) = self.auto_photos.get()
        {
            auto.resync();
        }
        // Those who only ask whether the server is there do not keep it busy.
        if !matches!(op, "ping" | "health" | "events") {
            self.last_request
                .store(self.born.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
        if let Err(e) = &outcome {
            self.record_cut(&request, e);
        }
        match outcome {
            Ok(result) => json!({"id": id, "ok": true, "result": result}),
            Err(e) => error_response(id, &e),
        }
    }

    /// To who asks from another machine, a full disk is the server's: freeing their own is no use.
    fn whose_disk(&self, request: &Value, mut e: JigError) -> JigError {
        let remote = self.hosting || request["args"]["over_network"] == true;
        if remote && e.code == ErrorCode::Io && e.details["reason"] == "disk_full" {
            e.message = msg!(
                es: "el disco del servidor está lleno: no puede guardar nada nuevo. Lo tuyo sigue donde lo tienes; avisa a quien administra el servidor y repite lo mismo cuando haya sitio",
                en: "the server's disk is full: it cannot store anything new. Your work is still where you have it; tell whoever runs the server and run the same again when there is room"
            )
            .get()
            .into();
        }
        e
    }

    fn execute(&self, request: &Value) -> Result<Value> {
        let op = request
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| JigError::invalid(msg!(es: "falta 'op'", en: "missing 'op'").get()))?;
        let client_id = request.get("id").and_then(Value::as_str).unwrap_or("");
        let empty = json!({});
        let args = request.get("args").unwrap_or(&empty);
        if !args.is_object() {
            return Err(JigError::invalid(
                msg!(es: "'args' debe ser un objeto", en: "'args' must be an object").get(),
            ));
        }
        // The only `caller` an operation sees is the one the transport verified, never one in `args`.
        let verified;
        let args = {
            let mut owned = args.clone();
            if let Some(map) = owned.as_object_mut() {
                map.remove("caller");
                // Likewise the identity of a runner.
                map.remove("runner");
                if let Some(r) = request.get("runner").filter(|r| r.is_object()) {
                    map.insert("runner".into(), r.clone());
                }
                // And the authenticated person behind it.
                map.remove("person");
                if let Some(p) = request.get("person").filter(|p| p.is_string()) {
                    map.insert("person".into(), p.clone());
                }
                // And which trunks a token may write.
                map.remove("trunk_limit");
                if let Some(t) = request.get("trunk_limit").filter(|t| t.is_object()) {
                    map.insert("trunk_limit".into(), t.clone());
                }
                // And which paths it may change.
                map.remove("path_limit");
                if let Some(p) = request.get("path_limit").filter(|p| p.is_object()) {
                    map.insert("path_limit".into(), p.clone());
                }
                // And what a token may revoke.
                map.remove("revoker");
                if let Some(r) = request.get("revoker").filter(|r| r.is_object()) {
                    map.insert("revoker".into(), r.clone());
                }
                if let Some(c) = request.get("caller").filter(|c| c.is_object()) {
                    map.insert("caller".into(), c.clone());
                }
            }
            // The name as it is stored, whatever casing asked for it.
            self.canonical_project(&mut owned);
            verified = owned;
            &verified
        };
        // What the append point of every trunk asks about, for as long as this request runs.
        let _writer = crate::writer::Writer::of(&Args(args)).enter();
        let _caps = crate::identity_caps::enter(&self.change_counts, request.get("identity_caps"));
        self.prune_ledger_if_due();
        self.close_idle_trunks_if_due();
        self.sweep_inboxes_if_due();
        // Two clients may pick the same id: what is remembered is this caller asking for exactly this.
        let scoped = scoped_request_id(client_id, request.get("caller"), op, args);
        let request_id = scoped.as_str();
        let remembered = REMEMBERED_OPS.contains(&op);
        if client_id.is_empty() || !(remembered || SELF_RECORDING_OPS.contains(&op)) {
            return self.dispatch(request_id, op, &Args(args));
        }
        // One request id never runs twice at once: a second arrival waits for the first and then
        // finds its stored result.
        // An apply to a project that exists takes minutes: its retry is not held meanwhile, a proxy
        // or an older `jig` gives up on it first. It is told to come back.
        let patience = (matches!(op, "history_apply" | "push_apply")
            && args.get("new") != Some(&json!(true)))
        .then_some(self.applies.wait);
        self.with_request_lock(request_id, patience, || {
            if !remembered {
                return self.dispatch(request_id, op, &Args(args));
            }
            if let Some(entry) = ledger::lookup(&self.home, request_id)? {
                return Ok(entry.response);
            }
            let result = self.dispatch(request_id, op, &Args(args))?;
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: op.to_string(),
                    response: result.clone(),
                    check: None,
                },
                false,
            )?;
            Ok(result)
        })
    }

    /// Runs `f` while no other request with this id does; with `patience`, waits no longer than that
    /// for the other one and says it is busy.
    fn with_request_lock(
        &self,
        request_id: &str,
        patience: Option<Duration>,
        f: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        let slot = {
            let mut map = lock(&self.inflight);
            Arc::clone(map.entry(request_id.to_string()).or_default())
        };
        let until = patience.map(|patience| Instant::now() + patience);
        let outcome = loop {
            let _turn = match (slot.try_lock(), until) {
                (Ok(turn), _) => turn,
                (Err(TryLockError::Poisoned(turn)), _) => turn.into_inner(),
                (Err(TryLockError::WouldBlock), None) => lock(&slot),
                (Err(TryLockError::WouldBlock), Some(until)) if Instant::now() < until => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                (Err(TryLockError::WouldBlock), Some(_)) => break Err(crate::gitcaps::apply_busy()),
            };
            break f();
        };
        let mut map = lock(&self.inflight);
        // The map and this call hold one reference each; any more means another request waits.
        if Arc::strong_count(&slot) == 2 {
            map.remove(request_id);
        }
        outcome
    }

    /// Deletes the ledger entries past their time to live, at most once per [`PRUNE_EVERY`].
    fn prune_ledger_if_due(&self) {
        let since = {
            let mut last = lock(&self.last_prune);
            let since = last.elapsed();
            if since < PRUNE_EVERY {
                return;
            }
            *last = Instant::now();
            since
        };
        let pruned = ledger::prune(&self.home, LEDGER_TTL, LEDGER_MAX_BYTES, Some(since));
        self.log_event(json!({"event": "ledger_pruned", "removed": pruned}));
    }

    fn dispatch(&self, request_id: &str, op: &str, args: &Args<'_>) -> Result<Value> {
        crate::caller::refuse_reserved_names(op, args)?;
        crate::caller::refuse_long_fields(op, args)?;
        self.check_caller(op, args)?;
        if !self.hooks.folders.agents_work_here() {
            refuse_person_operation(op, args)?;
        }
        // Before anything looks the project up, so that nothing is done for another one.
        let run = || {
            self.with_expected_project(op, args.0, || self.dispatch_checked(request_id, op, args))
        };
        // A limit on bytes never refuses an order because of the automatic photos: the oldest of
        // them make room, as many as it takes, and the order is asked again.
        crate::usage::take_draft_left();
        let mut out = run();
        for _ in 0..ROOM_ROUNDS {
            match &out {
                Err(e) if self.make_room_for(args, e) => {
                    crate::usage::take_draft_left();
                    out = run();
                }
                _ => break,
            }
        }
        // Still refused: the draft of the `land` goes, as it does without automatic photos.
        if let Some(folder) = crate::usage::take_draft_left()
            && matches!(&out, Err(e) if e.code == jig_types::ErrorCode::QuotaExceeded)
            && let Ok(project) = self.folder_project(&folder)
        {
            project.forget_draft(&folder);
        }
        out
    }

    /// Whether `refused` was for a limit on bytes and automatic photos of the project the order
    /// names were dropped to make room.
    fn make_room_for(&self, args: &Args<'_>, refused: &JigError) -> bool {
        let Some(photos) = self.auto_photos.get() else {
            return false;
        };
        let said = |key: &str| refused.details[key].as_u64();
        let (jig_types::ErrorCode::QuotaExceeded, Some(quota), Some(used)) =
            (refused.code, said("quota_bytes"), said("used_bytes"))
        else {
            return false;
        };
        let more = said("incoming_bytes").unwrap_or(0);
        let short = used.saturating_add(more).saturating_sub(quota).max(1);
        let named = |key: &str| args.0.get(key).and_then(Value::as_str);
        let of_folder = || named("folder").and_then(|f| Some(f.rsplit_once('-')?.0));
        let Some(Ok(project)) = named("project").or_else(of_folder).map(|n| self.project(n)) else {
            return false;
        };
        let trunks: Vec<_> = (self.opened_instances().into_iter())
            .filter(|p| p.base_name() == project.base_name())
            .collect();
        photos.make_room(&trunks, short)
    }

    fn dispatch_checked(&self, request_id: &str, op: &str, args: &Args<'_>) -> Result<Value> {
        // A request about another trunk (`trunk`, or `v1@12`) is pointed at the instance that serves it.
        let routed = self.route_trunk(op, args)?;
        if let Some(((ta, a), (tb, b))) = &routed.across {
            return self.diff_across(args, (ta, a), (tb, b));
        }
        let rewritten;
        let args = match routed.args {
            Some(v) => {
                rewritten = v;
                Args(&rewritten)
            }
            None => Args(args.0),
        };
        let args = &args;
        // `@name` in a reference argument becomes the `@N` it points at (petition P2); the answer
        // says what each name resolved to.
        let project = args
            .0
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                args.0
                    .get("folder")
                    .and_then(Value::as_str)
                    .and_then(|f| f.rsplit_once('-'))
                    .map(|(p, _)| p.to_string())
            })
            .and_then(|name| self.project(&name).ok());
        let writes = matches!(
            op,
            "start"
                | "child"
                | "land"
                | "graft"
                | "revert"
                | "reapply"
                | "git_push"
                | "git_bundle_put"
                | "git_bundle_apply"
                | "history_apply"
                | "trunk_create"
        ) || (op == "project_server_exec" && args.flag("allow"))
            || (op == "main_folder" && args.0.get("dir").is_some());
        if writes
            && let Some(project) = &project
            && crate::history::only_receives(project)
        {
            return Err(crate::history::receive_only());
        }
        let mut resolved = None;
        if let Some(project) = &project
            && let Some((rewritten, names)) = project.resolve_refs(op, args.0)?
        {
            resolved = Some((rewritten, names));
        }
        let (args, names) = match &resolved {
            Some((rewritten, names)) => (Args(rewritten), Some(names)),
            None => (Args(args.0), None),
        };
        // What `log` reads of each record, for `annotate_git` below.
        let mut seen = crate::gitindex::Origins::new();
        // Asked for by hand: a server that could not be reached a moment ago is tried again.
        if matches!(op, "sync" | "remote_clone" | "history_get") {
            jig_runner::remote::forget_unreachable();
        }
        // With a connection again, what a copy has queued leaves before anything else is done.
        let sent = self.send_waiting_queues(op, &args, project.as_ref());
        // Before anything: what a copy must not do by itself includes what the verifier answers.
        let answered = match self.replica_gate(op, &args) {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => crate::verify::around(self, op, &args, |args| {
                let done = self.dispatch_core(request_id, op, args, &mut seen);
                match (&done, &project) {
                    (Err(e), Some(project))
                        if matches!(op, "start" | "status" | "sync") && project.brought_back(e) =>
                    {
                        self.dispatch_core(request_id, op, args, &mut seen)
                    }
                    _ => done,
                }
            }),
            // The current version is in the copy: without a connection it is read from there.
            Err(e)
                if matches!(op, "cat" | "tree")
                    && e.details["reason"] == "offline"
                    && args.0.get("tx").is_none_or(Value::is_null) =>
            {
                self.dispatch_core(request_id, op, &args, &mut seen)
                    .map(|mut answer| {
                        let tx = answer["tx"].as_u64().unwrap_or(0);
                        jig_types::lang::add_notice(
                            &mut answer,
                            &tr!(es: "sin conexión: esto sale de la copia de este equipo (@{tx}), que puede ir detrás del servidor", en: "no connection: this comes from the copy on this computer (@{tx}), which may be behind the server"),
                        );
                        answer
                    })
            }
            // A copy that brought its history down reads it from there without a connection.
            Err(e)
                if matches!(op, "log" | "show" | "diff" | "blame" | "why" | "cat" | "tree")
                    && e.details["reason"] == "offline"
                    && args.0.get("folder").is_none_or(Value::is_null) =>
            {
                match &project {
                    Some(project) => project.offline_history(op, args.0, e).and_then(|(sent, upto)| {
                        let mut answer =
                            self.dispatch_core(request_id, op, &Args(&sent), &mut seen)?;
                        crate::replica::full_history::from_the_copy(&mut answer, upto);
                        Ok(answer)
                    }),
                    None => Err(e),
                }
            }
            Err(e) => Err(e),
        };
        // A `land` that stops at a conflict has already left the server's tree in the folder.
        let mut result = match answered {
            Ok(result) => result,
            Err(mut e) => {
                if op == "land"
                    && let Some(project) = &project
                {
                    let mut note = json!({});
                    project.note_client_config(&mut note)?;
                    if let (Some(found), Some(details)) =
                        (note.get("client_config"), e.details.as_object_mut())
                    {
                        details.insert("client_config".into(), found.clone());
                    } else if let Some(found) = note.get("client_config") {
                        e.details = json!({"client_config": found});
                    }
                }
                for said in &sent {
                    jig_types::lang::add_notice(&mut e.details, said);
                }
                return Err(e);
            }
        };
        for said in &sent {
            jig_types::lang::add_notice(&mut result, said);
        }
        // `start` says only once it has answered which folder it is about.
        if op == "start"
            && let Some(project) = &project
            && let Some(folder) = result["folder"].as_str().map(str::to_string)
        {
            let of_folder = self.folder_project(&folder).ok();
            let caller = args.0.get("agent").and_then(Value::as_str);
            for said in (of_folder.as_ref().unwrap_or(project)).take_said(&folder, caller) {
                jig_types::lang::add_notice(&mut result, &said);
            }
        }
        // One line, whatever folder asks, while changes of the copy are stopped.
        if let Some(project) = &project
            && (op == "start" || (op == "status" && args.flag("follow") && !args.flag("no_photo")))
            && let Some(line) = project.stopped_queues_line()
        {
            jig_types::lang::add_notice(&mut result, &line);
        }
        if let Some(names) = names
            && let Some(map) = result.as_object_mut()
        {
            map.insert("resolved".into(), Value::Object(names.clone()));
        }
        if let Some(project) = &project
            && ((op == "log" && args.flag("with_markers")) || op == "show")
        {
            project.annotate_markers(&mut result);
        }
        if let Some(project) = &project
            && matches!(op, "log" | "show")
        {
            project.annotate_git(&mut result, seen);
        }
        self.mark_trunk(op, project.as_ref(), &mut result);
        // What a client keeps to send back as `expect_project_id`.
        if matches!(
            op,
            "project_create"
                | "import"
                | "git_import"
                | "git_bundle_apply"
                | "history_apply"
                | "push_apply"
                | "project_copy"
        ) && let Some(map) = result.as_object_mut()
            && let Some(id) = map
                .get("project")
                .and_then(Value::as_str)
                .and_then(|name| self.project_id_of(name))
        {
            map.entry("project_id").or_insert_with(|| json!(id));
        }
        // Where a server's tree reaches this machine. A clone's project exists only now.
        if matches!(op, "remote_clone" | "start" | "sync" | "land" | "split") {
            let cloned = (op == "remote_clone")
                .then(|| args.0.get("project").and_then(Value::as_str))
                .flatten()
                .and_then(|name| self.project(name).ok());
            if let Some(project) = cloned.as_ref().or(project.as_ref()) {
                project.note_client_config(&mut result)?;
            }
        }
        // A copy that asked for its history brings what this order brought in.
        if let Some(project) = &project
            && matches!(op, "sync" | "start" | "land")
        {
            project.follow_history();
        }
        // Only what a person or an agent asked for: a `status` of a hook changes nothing.
        if let Some(project) = &project
            && matches!(
                op,
                "start" | "status" | "sync" | "land" | "release" | "child"
            )
            && (op != "status" || args.flag("follow"))
            && project.replica().is_some()
        {
            let project = Arc::clone(project);
            // The folder this order left photographed; the others say more than one folder's work.
            let folder = match op {
                "status" if args.flag("no_photo") => None,
                "status" | "sync" | "land" => args.opt_str("folder").ok().flatten(),
                _ => None,
            }
            .map(str::to_string);
            // Apart: the order does not wait for the server to hear it.
            std::thread::spawn(move || project.announce(folder.as_deref()));
        }
        Ok(result)
    }

    /// `status`, `sync`, `start` and `land` send what the folders of a copy have queued. A `land`
    /// sends its own folder's itself, under the folder's lock.
    fn send_waiting_queues(
        &self,
        op: &str,
        args: &Args<'_>,
        project: Option<&Arc<Project>>,
    ) -> Vec<String> {
        let folder = args.0.get("folder").and_then(Value::as_str);
        let asks = match op {
            "status" => args.flag("follow") && !args.flag("no_photo"),
            "sync" | "start" => true,
            "land" => folder.is_some() && !args.flag("dry_run") && !args.flag("resume_only"),
            _ => false,
        };
        if !asks {
            return Vec::new();
        }
        // A folder of another trunk belongs to that trunk's instance.
        let of_folder = folder.and_then(|f| self.folder_project(f).ok());
        match of_folder.as_ref().or(project) {
            Some(project) => {
                let caller = args.0.get("agent").and_then(Value::as_str);
                let mut said = folder
                    .map(|f| project.take_said(f, caller))
                    .unwrap_or_default();
                said.extend(project.send_queues(folder.filter(|_| op == "land"), folder));
                said
            }
            None => Vec::new(),
        }
    }

    fn dispatch_core(
        &self,
        request_id: &str,
        op: &str,
        args: &Args<'_>,
        seen: &mut crate::gitindex::Origins,
    ) -> Result<Value> {
        self.check_server_room(op, args)?;
        match op {
            "ping" => Ok(json!({
                "capabilities": CAPABILITIES,
                "history_pack_max_bytes": crate::history::PACK_MAX_BYTES,
                "version": env!("CARGO_PKG_VERSION"),
                "built_from": option_env!("JIG_BUILD_TX"),
                "pid": std::process::id(),
                "home": self.home,
                "projects": self.project_names(),
                "limits": self.limits(),
            })),
            "projects" => Ok(self.projects_view(args.flag("diaries"))),
            "project_copy" => self.project_copy(args),
            "derivatives" => self.derivatives_op(args),
            "project_info" => self.project_info(args),
            "project_access" => self.project_access(args),
            "project_server_exec" => self.project_server_exec(args),
            "usage" => self.usage_op(args),
            "project_quota" => self.project_quota(args),
            "stats" => self.project(args.str("project")?)?.stats_op(args),
            "cuts" => crate::cuts::cuts_op(&self.cuts, args),
            "cuts_report" => crate::cuts::report_op(&self.cuts, args),
            "cuts_resolve" => self.cuts_resolve(args),
            "health" => self.health(args),
            "main_folder" => self.main_folder(args),
            "leftovers" => self.leftovers(args),
            "runner_claim" => self.runner_op("runner_claim", args),
            "runner_heartbeat" => self.runner_op("runner_heartbeat", args),
            "job_tree" => self.runner_op("job_tree", args),
            "blob_get" => self.runner_op("blob_get", args),
            "runner_result" => self.runner_op("runner_result", args),
            "runner_list" => self.runner_list(args),
            "runner_revoke" => self.runner_revoke(args),
            "runner_revoked" => self.runner_revoked(args),
            "token_revoke" => self.token_revoke(args),
            "runner_allow" => self.runner_allow(args),
            "project_group" => self.project_group(args),
            "task_list" => self.task_list(args),
            "job_submit" => self.job_submit(args),
            "job_status" => self.job_status(args),
            "job_cancel" => self.job_cancel(args),
            "trunks" => self.trunks_op(args),
            "freeze_set" => self.freeze_set(args),
            "freeze_remove" => self.freeze_remove(args),
            "freezes" => self.freezes_op(args),
            "trunk_create" => self.trunk_create_op(args),
            "trunk_close" => self.trunk_close_op(args),
            "graft" => self.graft_op(request_id, args),
            "revert" => self.revert_op(request_id, args),
            "presence" => self.presence_op(args),
            "notices" => self.notices_op(args),
            "notice_claim" => self.notice_claim(args),
            "notice_close" => self.notice_close(args),
            "import" => self.import(request_id, args),
            "project_create" => self.project_create(request_id, args),
            "import_status" => self.import_status(args),
            "project_delete" => self.project_delete(args),
            "git_import" => self.git_capped(|| self.git_import(request_id, args)),
            "blob_missing" => self.blob_missing(args),
            "blob_put" => self.blob_put(args),
            "git_bundle_put" => self.git_bundle_put(args),
            "git_bundle_apply" => self.git_bundle_apply(request_id, args),
            "history_base" => self.history_base(args),
            "history_missing" => self.history_missing(args),
            "history_put" => self.history_put(args),
            "history_pack" => self.history_pack(args),
            "history_apply" => self.history_apply(request_id, args),
            "push_apply" => self.push_apply(request_id, args),
            "push_state" => self.push_state(args),
            "push_unlink" => self.push_unlink(args),
            "history_get" => self.history_get(args),
            "history_drop" => self.history_drop(args),
            "remote_clone" => self.remote_clone(args),
            "trunk_tree" => self.trunk_tree(args),
            "trunk_records" => self.trunk_records(args),
            "trunk_blobs" => self.trunk_blobs(args),
            "trunk_history" => self.trunk_history(args),
            "git_mirror" => self.while_asked(|| {
                self.git_capped(|| {
                    let project = self.project(args.str("project")?)?;
                    // Every record of the project is loaded, by whoever may only read it: one at a
                    // time, as the bundles are built. What only says where the mirror is does not wait.
                    let loads = args.0["known_of"].is_array() || args.flag("sync");
                    let _turn = loads
                        .then(|| self.turn.take(crate::gitbundle::TURN_WAIT))
                        .transpose()?;
                    #[cfg(feature = "test-rig")]
                    let _load = loads.then(|| crate::rig::mirror_load(&self.home));
                    match args.0["known_of"].as_array() {
                        Some(shas) => project
                            .git_common(&shas.iter().filter_map(Value::as_str).collect::<Vec<_>>()),
                        None => project.git_mirror(args.flag("sync")),
                    }
                })
            }),
            "git_index" => self.while_asked(|| {
                let project = self.project(args.str("project")?)?;
                // Looking an origin up loads every record too.
                let loads = args.0.get("origin").is_some_and(|v| !v.is_null());
                let _turn = loads
                    .then(|| self.turn.take(crate::gitbundle::TURN_WAIT))
                    .transpose()?;
                #[cfg(feature = "test-rig")]
                let _load = loads.then(|| crate::rig::mirror_load(&self.home));
                project.git_index_op(args)
            }),
            "git_bundle" => self.while_asked(|| {
                self.git_capped(|| {
                    self.project(args.str("project")?)?.git_bundle(
                        args.opt_u64("base")?,
                        args.opt_u64("tip")?,
                        args.opt_u64("offset")?.unwrap_or(0),
                        args.opt_u64("length")?,
                        &self.turn,
                        &self.pieces,
                    )
                })
            }),
            "git_push" if args.flag("pull") => self.git_capped(|| {
                // `jig git pull`: the client fetched into a repository on this machine.
                if args.flag("over_network") {
                    return Err(JigError::invalid(
                        msg!(es: "jig git pull se ejecuta en la máquina del servidor, no por la red", en: "jig git pull runs on the server’s machine, not over the network").get(),
                    ));
                }
                self.project(args.str("project")?)?.git_pull(
                    args.str("gitdir")?,
                    args.str("sha")?,
                    args.flag("dry_run"),
                )
            }),
            "git_push" => self.git_capped(|| {
                let project = self.project(args.str("project")?)?;
                let (gitdir, sha, base) =
                    (args.str("gitdir")?, args.str("sha")?, args.str("base")?);
                if args.flag("over_network") {
                    project.git_push_from_network(&self.intake_for(args), gitdir, sha, base)
                } else {
                    project.git_push(gitdir, sha, base)
                }
            }),
            "start" => {
                let project = self.project(args.str("project")?)?;
                let responsible = crate::caller::responsible_of(args)?;
                let offline = self.pull_for_start(&project)?;
                let mut started = project.start_as(
                    args.str("task")?,
                    args.opt_str("agent")?,
                    args.opt_str("model")?,
                    args.opt_str("human")?,
                    responsible.as_ref(),
                )?;
                project.note_responsible(&mut started)?;
                project.follow_on_start(&mut started, args.opt_str("agent")?);
                if let Some(warning) = offline {
                    if !started["warnings"].is_array() {
                        started["warnings"] = json!([]);
                    }
                    started["warnings"]
                        .as_array_mut()
                        .into_iter()
                        .for_each(|list| list.push(warning.clone()));
                }
                Ok(started)
            }
            "photo" => self.folder_project(args.str("folder")?)?.photo(
                args.str("folder")?,
                args.opt_str("agent")?,
                args.opt_str("reason")?.unwrap_or("manual"),
            ),
            "sync" => self.folder_project(args.str("folder")?)?.sync(
                args.str("folder")?,
                args.opt_str("agent")?,
                args.flag("resolve"),
            ),
            "resolve" => self.folder_project(args.str("folder")?)?.resolve(
                request_id,
                args.str("folder")?,
                args.opt_str("agent")?,
                args.str("path")?,
                args.str("take")?,
            ),
            "land" if args.0.get("files").is_some_and(|f| !f.is_null()) => {
                self.land_inline(request_id, args)
            }
            "land" if args.flag("resume_only") => {
                let folder = args.str("folder")?;
                self.folder_project(folder)?.resume_land_request(
                    request_id,
                    folder,
                    args.opt_str("agent")?,
                )
            }
            "land" => {
                let folder = args.str("folder")?;
                let project = self.folder_project(folder)?;
                let extras = land_extras(args, project.replica().is_some())?;
                self.land_folder(request_id, args, folder, extras)
                    .map(|answer| project.say_move(folder, answer))
            }
            "child" => {
                if args.opt_str("action")? == Some("list") {
                    return self
                        .folder_project(args.str("folder")?)?
                        .child_list(args.str("folder")?);
                }
                let agent_path = args.str("agent_path")?;
                let action = args.opt_str("action")?.unwrap_or("start");
                if action == "find" {
                    return self.project(args.str("project")?)?.child_find(agent_path);
                }
                if action == "finish" {
                    let project = self.project(args.str("project")?)?;
                    let found = project.child_find(agent_path)?;
                    return match found["folder"].as_str() {
                        Some(folder) => project.child_finish(folder, Some(agent_path)),
                        None => Ok(json!({"folder": null, "released": false})),
                    };
                }
                self.folder_project(args.str("folder")?)?.child_start(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    &crate::subagent::ChildReq {
                        agent_path,
                        session: args.opt_str("session")?,
                        agent_parent: args.opt_str("agent_parent")?,
                        subtask: args.opt_str("subtask")?,
                        inherit_tip: args.opt_str("inherit")?.map(|i| i == "tip"),
                    },
                )
            }
            "authorship" => {
                let paths: Vec<String> = args
                    .0
                    .get("paths")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p.as_str().map(str::to_string))
                    .collect();
                self.folder_project(args.str("folder")?)?.authorship_op(
                    args.str("folder")?,
                    args.opt_str("action")?.unwrap_or("list"),
                    args.opt_str("agent_path")?.unwrap_or(""),
                    &paths,
                    args.opt_str("task")?,
                )
            }
            "adopt" => self.folder_project(args.str("folder")?)?.adopt(
                args.str("folder")?,
                args.str("child")?,
                args.opt_str("agent")?,
            ),
            "split" => {
                let groups: Vec<crate::subagent::SplitGroup> = args
                    .0
                    .get("groups")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|g| crate::subagent::SplitGroup {
                        paths: g["paths"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|p| p.as_str().map(str::to_string))
                            .collect(),
                        task: g["task"].as_str().map(str::to_string),
                        motive: g["motive"].as_str().unwrap_or("").to_string(),
                    })
                    .collect();
                if let Some(g) = groups.iter().position(|g| g.motive.trim().is_empty()) {
                    return Err(JigError::invalid(tr!(es: "el grupo {} no tiene motivo", en: "group {} has no reason",
                        g + 1
                    )));
                }
                self.folder_project(args.str("folder")?)?.split(
                    request_id,
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    &groups,
                    &replace_arg(args),
                    args.flag("clobber_guard"),
                    args.flag("dry_run"),
                )
            }
            "note" => self.project(args.str("project")?)?.note_op(
                tx_arg(args)?,
                args.opt_str("text")?,
                args.opt_str("kind")?.unwrap_or("info"),
                args.opt_str("agent")?.unwrap_or("agent"),
                crate::caller::of(args).and_then(|c| c.person).as_ref(),
                args.opt_str("resolve")?,
            ),
            "kit" => self.folder_project(args.str("folder")?)?.kit_op(
                args.str("folder")?,
                args.opt_str("agent")?,
                args.flag("cursor"),
                args.flag("uninstall"),
            ),
            "trust" => self.project(args.str("project")?)?.trust_op(
                args.opt_str("approve")?,
                args.flag("always"),
                args.flag("revoke"),
            ),
            "search" => self.project(args.str("project")?)?.search_op(
                args.opt_str("query")?.unwrap_or(""),
                args.opt_str("mode")?.unwrap_or("both"),
                args.opt_u64("n")?,
                args.flag("reindex"),
                args.flag("over_network"),
            ),
            "why" if args.0.get("folder").is_some_and(|f| !f.is_null()) => {
                self.folder_project(args.str("folder")?)?.why_draft(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    args.str("path")?,
                    args.opt_u64("line")?,
                )
            }
            "why" => self.project(args.str("project")?)?.why(
                args.str("path")?,
                args.opt_u64("line")?,
                tx_arg(args)?,
                args.flag("public_view"),
            ),
            "test_result" => {
                let exit_code = args
                    .0
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| JigError::invalid(msg!(es: "falta 'exit_code'", en: "missing 'exit_code'").get()))?;
                self.folder_project(args.str("folder")?)?.test_result(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    args.str("command")?,
                    exit_code,
                    args.opt_u64("duration_ms")?.unwrap_or(0),
                    args.str("manifest_before")?,
                    args.str("manifest_after")?,
                )
            }
            "undo" => self.folder_project(args.str("folder")?)?.undo(
                args.str("folder")?,
                args.opt_str("agent")?,
                args.u64("photo")?,
            ),
            "restore_paths" => {
                let paths: Vec<String> = match args.0.get("paths").filter(|p| !p.is_null()) {
                    Some(p) => serde_json::from_value(p.clone())
                        .map_err(|_| JigError::invalid(msg!(es: "'paths' es una lista de rutas", en: "'paths' is a list of paths").get()))?,
                    None => Vec::new(),
                };
                self.folder_project(args.str("folder")?)?.restore_paths(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    args.u64("photo")?,
                    &paths,
                )
            }
            "discard" => {
                let paths: Vec<String> = match args.0.get("paths").filter(|p| !p.is_null()) {
                    Some(p) => serde_json::from_value(p.clone())
                        .map_err(|_| JigError::invalid(msg!(es: "'paths' es una lista de rutas", en: "'paths' is a list of paths").get()))?,
                    None => Vec::new(),
                };
                self.folder_project(args.str("folder")?)?.discard(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    &paths,
                    args.flag("all"),
                )
            }
            "release" => self.folder_project(args.str("folder")?)?.release_with(
                args.str("folder")?,
                args.opt_str("agent")?,
                args.flag("discard"),
            ),
            "status" => {
                let folder = args.str("folder")?;
                let project = self.folder_project(folder)?;
                let agent = args.opt_str("agent")?;
                // Only who asks for it moves a folder: hooks and dashboards only look.
                let status =
                    if args.flag("follow") && !args.flag("no_photo") && project.replica().is_some()
                    {
                        project.status_following(folder, agent)
                    } else {
                        project.status(folder, agent, args.flag("no_photo"))
                    };
                let status = status.map(|mut answer| {
                    let said = self.auto_photos.get().and_then(|a| a.notice());
                    if let (Some(said), Some(notices)) = (said, answer["notices"].as_array_mut()) {
                        notices.push(json!(said));
                    }
                    answer
                });
                // Said once to someone who asks, not to the hooks and dashboards that only look.
                match status {
                    Ok(answer) if !args.flag("no_photo") => Ok(project.say_move(folder, answer)),
                    other => other,
                }
            }
            "photos" => self
                .folder_project(args.str("folder")?)?
                .photos(args.str("folder")?),
            "events" => self.project(args.str("project")?)?.events_op(
                args.opt_u64("after")?,
                args.opt_u64("limit")?,
                args.opt_u64("wait_ms")?,
            ),
            "markers" => self
                .project(args.str("project")?)?
                .markers_op(args.opt_str("name")?),
            "mark_create" => self.project(args.str("project")?)?.mark_create_op(args),
            "mark_move" => self.project(args.str("project")?)?.mark_move_op(args),
            "mark_delete" => self.project(args.str("project")?)?.mark_delete_op(args),
            "queue" => self.project(args.str("project")?)?.queue_op(),
            "runs" => self.project(args.str("project")?)?.runs_op(
                args.opt_u64("before")?,
                args.opt_u64("limit")?,
                args.flag("output"),
            ),
            "tests" => self
                .project(args.str("project")?)?
                .tests_op(tx_arg(args)?, args.flag("detail")),
            "folders" => self.project(args.str("project")?)?.folders(),
            "board" => self.project(args.str("project")?)?.board(),
            "resolver_status" => self.project(args.str("project")?)?.resolver_status(),
            "concerns" => {
                Ok(json!({"concerns": self.project(args.str("project")?)?.concerns_view(None, 20)}))
            }
            "log" if crate::dossier::logq::wants_query(args) => {
                self.project(args.str("project")?)?.log_query(args, seen)
            }
            "blame" => self.project(args.str("project")?)?.blame_file(
                args.str("path")?,
                tx_arg(args)?,
                args.flag("follow_renames"),
                args.flag("public_view"),
            ),
            "log"
                if ["path", "agent", "since"]
                    .iter()
                    .any(|k| args.0.get(*k).is_some_and(|v| !v.is_null())) =>
            {
                self.project(args.str("project")?)?.log_filtered(
                    args.opt_str("path")?,
                    args.opt_str("agent")?,
                    args.opt_str("since")?,
                    args.opt_u64("limit")?.unwrap_or(20),
                    args.flag("public_view"),
                    args.opt_u64("history_upto")?,
                    seen,
                )
            }
            "log" => self.project(args.str("project")?)?.log(
                args.opt_u64("from")?,
                args.opt_u64("to")?,
                args.opt_u64("limit")?.unwrap_or(20),
                args.flag("public_view"),
                seen,
            ),
            "show" => {
                let project = self.project(args.str("project")?)?;
                let mut shown = self.shown(args, &project, tx_arg(args)?)?;
                if args.flag("diff") {
                    // The change just shown, even if another entered meanwhile.
                    let tx = shown["tx"]
                        .as_u64()
                        .unwrap_or_else(|| project.store.tip().0);
                    let mut opts = crate::diffs::DiffOpts::from_args(args)?;
                    opts.hunks = true;
                    shown["diff"] = project.diff_tx(
                        Some(tx),
                        args.opt_str("path")?,
                        opts,
                        args.flag("public_view"),
                    )?;
                }
                Ok(shown)
            }
            "read_batch" => self.read_batch(args),
            "diff" if args.0.get("folder").is_some_and(|f| !f.is_null()) => {
                self.folder_project(args.str("folder")?)?.diff_draft(
                    args.str("folder")?,
                    args.opt_str("agent")?,
                    args.opt_str("path")?,
                    crate::diffs::DiffOpts::from_args(args)?,
                    args.opt_str("snapshot")?,
                )
            }
            "diff" => {
                let project = self.project(args.str("project")?)?;
                let (only, opts) = (
                    args.opt_str("path")?,
                    crate::diffs::DiffOpts::from_args(args)?,
                );
                match range_arg(args)? {
                    Some((from, to)) => {
                        project.diff_range(from, to, only, opts, args.flag("public_view"))
                    }
                    None => project.diff_tx(tx_arg(args)?, only, opts, args.flag("public_view")),
                }
            }
            "cat" => {
                // With a folder instead of a project: the file as the folder's base holds it.
                let folder = args.0.get("folder").and_then(Value::as_str);
                let project = match folder {
                    Some(f) => self.folder_project(f)?,
                    None => self.project(args.str("project")?)?,
                };
                let mut out = match folder {
                    Some(f) => project.cat_base(f, args.opt_str("agent")?, args.str("path")?)?,
                    None => project.cat_asked(
                        tx_arg(args)?,
                        args.str("path")?,
                        args.flag("public_view"),
                        args.flag("no_copy"),
                    )?,
                };
                if args.flag("inline")
                    || args.0.get("offset").is_some_and(|v| !v.is_null())
                    || out.get("blob").is_none()
                {
                    project.cat_content(
                        &mut out,
                        args.opt_u64("offset")?.unwrap_or(0),
                        args.opt_u64("length")?,
                    )?;
                }
                Ok(out)
            }
            "tree" => self.project(args.str("project")?)?.tree_op(
                args.opt_str("path")?,
                tx_arg(args)?,
                args.opt_u64("limit")?,
                args.opt_str("after")?,
                args.flag("public_view"),
            ),
            "git_export" => self.project(args.str("project")?)?.git_export(
                tx_arg(args)?,
                args.str("dest")?,
                args.opt_str("push")?,
                args.opt_str("markers")?,
                args.flag("include_private"),
                args.flag("skip_export_scan"),
            ),
            "export" => self.project(args.str("project")?)?.export(
                tx_arg(args)?,
                args.str("dest")?,
                args.flag("include_private"),
                args.flag("skip_export_scan"),
            ),
            "approvals" | "approval" | "approval_policy" | "zone_for" | "approve" | "reject"
            | "reclaim" | "dash" => self.approval_op(op, args),
            other => Err(JigError::unknown_op(other)),
        }
    }

    /// What `show` answers about `@tx` of `project`, without the `diff`.
    pub(crate) fn shown(
        &self,
        args: &Args<'_>,
        project: &Project,
        tx: Option<u64>,
    ) -> Result<Value> {
        let mut shown = project.show(tx, args.flag("public_view"))?;
        // The network drops it for readers without a token.
        let tx = tx.unwrap_or_else(|| project.store.tip().0);
        shown["verification"] = project.verification_of(tx);
        if !args.flag("hide_group")
            && let Some(group) = self.group_of_project(args.str("project")?)?
        {
            shown["group"] = json!(group);
        }
        Ok(shown)
    }

    /// Every project served, open or still to open.
    pub fn project_names(&self) -> Vec<String> {
        // Those still to open first: one that opens in between is then in the second look.
        let mut names = self.unopened_names();
        names.retain(|n| !lock(&self.broken).contains_key(n));
        names.extend(
            self.projects
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .keys()
                .filter(|k| !k.contains('~'))
                .cloned(),
        );
        names.sort();
        names.dedup();
        names
    }

    pub fn project(&self, name: &str) -> Result<Arc<Project>> {
        self.open_listed(crate::trunks::base_of(name));
        if let Some(p) = self
            .projects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
        {
            return Ok(Arc::clone(p));
        }
        if let Some(e) = lock(&self.broken).get(name) {
            return Err(not_opened(name, e.clone()));
        }
        if let Some(stored) = self.stored_name(name)?
            && stored != name
        {
            return self.project(&stored);
        }
        Err(JigError::not_found(
            tr!(es: "el proyecto {name} no existe", en: "project {name} does not exist"),
        ))
    }

    /// The project a folder id belongs to: ids are `<project>-<NN>`.
    /// What a command run inside a folder may reach. The client says where the marker that named its
    /// folder is (`folder_root`), so a copy of that marker anywhere else, such as in a downloaded
    /// tree, acts on nothing. With `from_folder` (the working commands), writes stay in that folder
    /// and those of its sub-agents, and reads of anything else follow `agent_reads`.
    fn check_caller(&self, op: &str, args: &Args<'_>) -> Result<()> {
        let text = |key: &str| args.0.get(key).and_then(Value::as_str);
        let from = text("from_folder");
        let (Some(marker), Some(root)) = (from.or_else(|| text("folder")), text("folder_root"))
        else {
            return Ok(());
        };
        let card = |folder: &str| {
            self.folder_project(folder)
                .and_then(|p| FolderCard::load(&p.cards_dir(), folder))
        };
        let not_there = |made: String| {
            JigError::invalid(
                tr!(es: "{root} dice ser la carpeta {marker}{made}: su .jig/folder.json no es de ahí (¿viene de un archivo descargado?). No se hace nada.", en: "{root} claims to be folder {marker}{made}: its .jig/folder.json does not belong there (does it come from a downloaded file?). Nothing is done."
                ),
            )
        };
        let Ok(mine) = card(marker) else {
            // Without `from_folder`, the operation itself says what is wrong with the folder.
            return match from {
                Some(_) => Err(not_there(
                    msg!(es: ", que no existe", en: ", which does not exist")
                        .get()
                        .into(),
                )),
                None => Ok(()),
            };
        };
        let real = |p: &Path| jig_fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // The main folder is the person's to move: the card follows it, and a copy is refused.
        if real(Path::new(&mine.path)) != real(Path::new(root))
            && !(mine.main
                && self.main_moved(&*self.folder_project(marker)?, &mine, Path::new(root))?)
        {
            return Err(not_there(
                tr!(es: ", que está en {}", en: ", which is in {}", mine.path),
            ));
        }
        if from.is_none() {
            return Ok(());
        }
        let write = matches!(
            op,
            "start"
                | "sync"
                | "land"
                | "release"
                | "resolve"
                | "undo"
                | "restore_paths"
                | "discard"
                | "split"
                | "adopt"
        );
        if !write
            && !matches!(
                op,
                "status" | "log" | "show" | "diff" | "cat" | "why" | "tree" | "read_batch"
            )
        {
            return Ok(());
        }
        // Its own folder, or one made from it for a sub-agent.
        let own = |folder: &str| {
            let mut next = Some(folder.to_string());
            for _ in 0..16 {
                match next {
                    Some(id) if id == mine.id => return true,
                    Some(id) => next = card(&id).ok().and_then(|c| c.lineage.parent),
                    None => break,
                }
            }
            false
        };
        let config = self.net_config.as_deref();
        let reads = crate::net::load_agent_reads(&self.home, config);
        let refused = |what: String| {
            let why = if write {
                msg!(es: "desde una carpeta solo se escribe en ella y en las de sus subagentes", en: "from a folder you only write in it and in those of its sub-agents").get().to_string()
            } else {
                tr!(es: "`agent_reads` de {} no lo permite", en: "`agent_reads` in {} does not allow it",
                    crate::net::agent_reads_file(&self.home, config).display()
                )
            };
            Err(
                JigError::invalid(tr!(es: "{what} no es de tu carpeta {}: {why}.", en: "{what} does not belong to your folder {}: {why}.", mine.id))
                    .server_path(crate::net::agent_reads_file(&self.home, config))
                    .with_details(json!({"reason": "not_yours", "setting": "agent_reads"})),
            )
        };
        if let Some(project) = text("project")
            && project != mine.project
            && (write || !reads.allows(project))
        {
            return refused(tr!(es: "el proyecto {project}", en: "project {project}"));
        }
        if let Some(folder) = text("folder")
            && !own(folder)
            && (write || !card(folder).is_ok_and(|c| reads.allows_folder(&c.project)))
        {
            return refused(tr!(es: "la carpeta {folder}", en: "folder {folder}"));
        }
        // Writing, the agent is the folder's own or one of its sub-agents (`land --as` too).
        // `start` begins other work, under whatever name it is given.
        if write
            && op != "start"
            && mine.agent_explicit
            && let Some(owner) = mine.agent.as_deref()
            && let Some(other) = ["agent", "as"].into_iter().filter_map(text).find(|a| {
                !a.trim().is_empty() && *a != owner && !crate::agent_settings::is_ancestor(owner, a)
            })
        {
            return Err(JigError::invalid(tr!(es: "la carpeta {} es de {owner}: desde ella no se actúa como {other}.", en: "folder {} belongs to {owner}: you cannot act as {other} from it.",
                mine.id
            ))
            .with_details(json!({"reason": "not_owner", "owner": owner, "you": other})));
        }
        Ok(())
    }

    pub(crate) fn folder_project(&self, folder: &str) -> Result<Arc<Project>> {
        let (name, _) = folder.rsplit_once('-').ok_or_else(|| {
            JigError::invalid(tr!(es: "identificador de carpeta inválido: {folder}", en: "invalid folder id: {folder}"))
        })?;
        self.project(name)
    }

    /// `[intake]` as this request may use it. On a server that only hosts, only the server's
    /// administrator reaches a folder of its disk over the network (D89): for anybody else there
    /// are no import roots.
    fn intake_for(&self, args: &Args<'_>) -> Cow<'_, Intake> {
        if self.host_only && args.flag("over_network") && !args.flag("server_admin") {
            let mut intake = self.intake.clone();
            intake.import_roots.clear();
            return Cow::Owned(intake);
        }
        Cow::Borrowed(&self.intake)
    }

    /// `import(project, dir, template)`: creates the project with `@1` from a photo of `dir`.
    ///
    /// Everything is built in a staging directory and the project appears under its name, whole,
    /// only after `@1` is durable; a crash leaves nothing but a staging directory the next start
    /// removes. The response is stored (durably) before publishing, and a retry of the same request
    /// id is answered from it when the project holds that `@1`.
    fn import(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        let dir = Path::new(args.str("dir")?);
        let restricted = args.flag("restricted");
        let over_network = args.flag("over_network");
        // A template keeps a copy of the whole directory, filtered or not: only for `admin`, and never
        // from the network.
        let template = args.flag("template") && !restricted && !over_network;
        if !request_id.is_empty()
            && let Some(replayed) = self.replay_import(request_id, name)?
        {
            return Ok(replayed);
        }
        let intake = self.intake_for(args);
        let dir = if over_network {
            crate::sources::outside_dir(&intake, dir)?
        } else {
            crate::sources::source_dir(&intake, dir, restricted)?
        };
        if !dir.is_dir() {
            return Err(JigError::invalid(
                tr!(es: "{} no es una carpeta", en: "{} is not a folder", dir.display()),
            )
            .server_path(&dir));
        }
        let staged = Store::stage(&self.home, name)?;
        let staging = staged.dir().to_path_buf();
        let author = Author {
            agent: "jig".into(),
            model: None,
            human: None,
            responsible: None,
        };
        let prepared = self.prepare_new(&staged, args).and_then(|slot| {
            crate::project::init_kit_language(staged.dir())?;
            Ok(slot)
        });
        let imported = prepared.and_then(|slot| {
            if over_network {
                crate::sources::check_outside_tree(&dir, staged.blobs().ceiling())?;
            }
            import_tree(
                &staged,
                &dir,
                template,
                TxKind::Import,
                // Stored as the reason of the first change.
                // lang:end
                "importación inicial",
                // lang:begin
                author,
                self.widens_filter(),
                self.intake.tree_caps(),
            )
            .map(|done| (done, slot))
        });
        let ((files, manifest, excluded, secrets), _slot) = match imported {
            Ok(done) => done,
            Err(e) => {
                drop(staged);
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        let response = json!({
            "project": name,
            "tx": 1,
            "files": files,
            "template": template,
            "manifest": manifest,
            "excluded_count": excluded.0,
            "excluded": excluded.1,
            "secrets_entered": secrets,
        });
        self.publish_import(request_id, name, staged, response)
    }

    /// `land` of what `folder` holds, with what the request declares.
    pub(crate) fn land_folder(
        &self,
        request_id: &str,
        args: &Args<'_>,
        folder: &str,
        extras: crate::dossier::LandExtras,
    ) -> Result<Value> {
        let project = self.folder_project(folder)?;
        // Many land from the main folder: what the last one declared is not this one's.
        if FolderCard::load(&project.cards_dir(), folder).is_ok_and(|c| c.main) {
            project.with_folder(folder, |ctx| {
                (ctx.card.model, ctx.card.human, ctx.card.responsible) = (None, None, None);
                ctx.save()
            })?;
        }
        let (model, human) = (args.opt_str("model")?, args.opt_str("human")?);
        let responsible = crate::caller::responsible_of(args)?;
        let required = project.tip_config()?.project.require_responsible;
        if model.is_some() || human.is_some() || responsible.is_some() || required {
            // What the caller declares at `land` time replaces what `start` recorded.
            let declared = project.with_folder(folder, |ctx| {
                ctx.check_owner(args.opt_str("agent")?)?;
                ctx.declare(
                    model.map(str::trim).filter(|m| !m.is_empty()),
                    human.map(str::trim).filter(|h| !h.is_empty()),
                )?;
                ctx.declare_responsible(responsible)?;
                if required && ctx.card.responsible.is_none() {
                    return Err(JigError::forbidden(
                        msg!(es: "este proyecto exige un responsable del agente ([project] require_responsible) y esta identidad no lo tiene", en: "this project requires someone responsible for the agent ([project] require_responsible) and this identity has none").get(),
                        "responsible",
                        msg!(es: "declara JIG_RESPONSIBLE=<id> (o --responsible <id>) antes de jig land, o entra con un token que lleve la reclamación responsible", en: "set JIG_RESPONSIBLE=<id> (or --responsible <id>) before jig land, or land with a token that carries the responsible claim").get(),
                    ));
                }
                Ok(())
            });
            if let Err(e) = declared {
                return project.entered_anyway(folder, request_id, e);
            }
        }
        project.dossier.set_extras(folder, extras);
        let landed = project.land(
            request_id,
            folder,
            args.opt_str("agent")?,
            args.str("motive")?,
            args.flag("allow_mass_delete"),
            args.flag("retry_resolver"),
        );
        project.dossier.clear_extras(folder);
        // A clash leaves its marks in the folder. A copy marks its own, and where the resolver
        // tried, the folder keeps its versions, as that contract says.
        landed.map_err(|mut e| {
            if e.code == ErrorCode::Conflict
                && e.details["reason"] == "file_conflict"
                && e.details["resolver"].is_null()
                && project.replica().is_none()
            {
                // A folder that cannot be marked keeps the plain refusal.
                let _ = project.with_folder(folder, |ctx| {
                    ctx.check_owner(args.opt_str("agent")?)?;
                    ctx.mark_land_clash(&mut e)
                });
            }
            e
        })
    }

    /// `git_import(project, repo, branch, history)`: creates the project with one `@N` per commit of
    /// `branch` (see `gitbridge`); built in staging and published whole, like `import`. `repo` is read
    /// through a copy of jig's own (see `sources`).
    fn git_import(&self, request_id: &str, args: &Args<'_>) -> Result<Value> {
        let name = args.str("project")?;
        if !request_id.is_empty()
            && let Some(replayed) = self.replay_import(request_id, name)?
        {
            return Ok(replayed);
        }
        let repo = args.str("repo")?;
        // A refused source is a failed import too: `import_status` says why.
        self.imports.begin(name)?;
        let intake = self.intake_for(args);
        let checked = if args.flag("over_network") && !repo.starts_with("https://") {
            crate::sources::foreign_git_dir(&intake, repo).map(|_| ())
        } else {
            Ok(())
        };
        // Whatever the scope, the network does not send the server into its own network.
        let public_only = (args.flag("over_network") || args.flag("restricted"))
            && !self.intake.import_allow_private;
        let outcome = checked
            .and_then(|()| {
                // Over the network the folder is bound to the roots again when it is resolved to
                // be read: a link swapped after the check above does not lead out.
                let restricted = args.flag("restricted") || args.flag("over_network");
                crate::sources::git_source(&intake, repo, restricted, public_only)
            })
            .and_then(|repo| self.git_import_run(request_id, args, &repo));
        self.imports.finish(name, &outcome);
        outcome
    }

    pub(crate) fn git_import_run(
        &self,
        request_id: &str,
        args: &Args<'_>,
        repo: &crate::sources::GitSource,
    ) -> Result<Value> {
        let name = args.str("project")?;
        let branch = args.opt_str("branch")?;
        if branch.is_some_and(|b| b.starts_with('-')) {
            return Err(JigError::invalid(msg!(es: "el nombre de la rama no empieza por -", en: "the branch name does not start with -").get()));
        }
        let history = args
            .0
            .get("history")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let staged = Store::stage(&self.home, name)?;
        let staging = staged.dir().to_path_buf();
        let copy = staging.join("import-source.git");
        let progress = |done: u64, total: u64| self.imports.step(name, done, total);
        let limit = Duration::from_secs(self.intake.import_timeout_s);
        let deadline = Instant::now() + limit;
        let imported = self.prepare_new(&staged, args).and_then(|slot| {
            crate::project::init_kit_language(staged.dir())?;
            crate::sources::clone_bare(repo, &copy, limit, self.intake.import_max())?;
            crate::gitbridge::import_history(
                &staged,
                &copy,
                branch,
                history,
                deadline,
                &progress,
                self.widens_filter(),
                // The lower of `import_max_mb` and the quota of the new project.
                staged.blobs().ceiling().min(self.intake.import_max()),
                self.intake.tree_caps(),
                args.flag("secrets_out"),
            )
            .map_err(|mut e| {
                // The caller knows the source, not the server's copy of it.
                let shown = match repo {
                    crate::sources::GitSource::Https { url, .. } => url.clone(),
                    crate::sources::GitSource::Dir(dir) => dir.display().to_string(),
                };
                e.message = e.message.replace(&copy.display().to_string(), &shown);
                match repo {
                    crate::sources::GitSource::Dir(_) => e.server_path(&shown),
                    crate::sources::GitSource::Https { .. } => e,
                }
            })
            .map(|done| (done, slot))
        });
        let _ = std::fs::remove_dir_all(&copy);
        let (mut response, _slot) = match imported {
            Ok(done) => done,
            Err(e) => {
                drop(staged);
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
        };
        response["project"] = json!(name);
        self.publish_import(request_id, name, staged, response)
    }

    /// The quota a new project gets when nothing is asked for: the configured one, or
    /// `NETWORK_QUOTA_MB` for one made over the network.
    pub(crate) fn default_quota(&self, args: &Args<'_>) -> Option<u64> {
        let networked = args.0.get("quota_capped").is_some();
        let unsaid = networked && self.intake.new_project_quota_mb.is_none();
        self.intake
            .new_project_quota()
            .or_else(|| unsaid.then_some(crate::usage::NETWORK_QUOTA_MB << 20))
    }

    /// The limits and the owner of a project that is being imported or created. What it answers is
    /// held until the project is served: its place among those its owner may have.
    pub(crate) fn prepare_new(&self, staged: &Store, args: &Args<'_>) -> Result<OwnerSlot<'_>> {
        let asked = match args.0.get("quota_bytes") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_u64().ok_or_else(|| {
                JigError::invalid(msg!(es: "'quota_bytes' debe ser un número de bytes o null", en: "'quota_bytes' must be a number of bytes or null").get())
            })?),
        };
        // 0 asks for no limit, which only `admin` may; anybody else can only lower the default.
        // Said by the network transport: whether the caller is short of `all:admin`.
        let capped = args.0.get("quota_capped").and_then(Value::as_bool);
        let default = self.default_quota(args);
        let quota = if args.flag("restricted") || capped == Some(true) {
            [asked.filter(|n| *n > 0), default]
                .into_iter()
                .flatten()
                .min()
        } else {
            asked.map_or(default, |n| Some(n).filter(|n| *n > 0))
        };
        let max = self.intake.import_max();
        self.intake.apply_entry_rules(staged.blobs());
        staged
            .blobs()
            .set_ceiling(Some(quota.map_or(max, |q| q.min(max))));
        let slot = self.reserve_owner_caps(args, args.str("project")?, quota)?;
        // The one an administrator names, else the one of its creator's token.
        let group = match self.named_for_new(args, args.str("project")?)? {
            Some(named) => Some(named),
            None => args.opt_str("creator_group")?.map(str::to_string),
        };
        let owner = crate::project::Owner::of(args);
        crate::project::init_settings(staged.dir(), owner, group, quota)?;
        // Made over the network, or on a server opened to host: nothing of it runs here until an
        // administrator allows it (D79).
        let allow = !self.hosting && !args.flag("over_network");
        jig_store::write_server_exec(staged.dir(), allow, false)?;
        Ok(slot)
    }

    /// Stores the response, publishes the staged project under its name and starts serving it.
    pub(crate) fn publish_import(
        &self,
        request_id: &str,
        name: &str,
        staged: Store,
        response: Value,
    ) -> Result<Value> {
        // The last step before all of it is there to be seen.
        let allowed = crate::writer::Writer::current().running().admit(
            &self.home,
            name,
            crate::trunks::PRINCIPAL_NAME,
        );
        if let Err(e) = allowed {
            let dir = staged.dir().to_path_buf();
            drop(staged);
            let _ = std::fs::remove_dir_all(dir);
            return Err(e);
        }
        if !request_id.is_empty() {
            ledger::store(
                &self.home,
                request_id,
                &LedgerEntry {
                    op: "import".into(),
                    response: response.clone(),
                    check: None,
                },
                true,
            )?;
        }
        let store = match staged.publish() {
            Ok(store) => store,
            Err(e) => {
                if !request_id.is_empty() {
                    ledger::forget(&self.home, request_id);
                }
                return Err(e);
            }
        };
        self.serve_new_project(name, store);
        Ok(response)
    }

    /// Starts serving a project that was just published (an import or a copy).
    pub(crate) fn serve_new_project(&self, name: &str, store: Store) -> Arc<Project> {
        let mut project = Project::from_store(&self.home, &self.work_default, store);
        self.apply_policy(&mut project);
        project
            .replan_limit
            .store(self.replan_limit, Ordering::Relaxed);
        project.ext.set_activity(Arc::clone(&self.activity));
        let _ = project.ext.runners.set(Arc::clone(&self.runners));
        let project = Arc::new(project);
        project
            .family
            .register(crate::trunks::PRINCIPAL_NAME, &project);
        self.projects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), Arc::clone(&project));
        crate::verify::start_if_serving(&project);
        crate::search::start_if_serving(&project);
        project
    }

    /// The stored response of an `import` with this request id, when the project it created exists
    /// with that same `@1`.
    pub(crate) fn replay_import(&self, request_id: &str, name: &str) -> Result<Option<Value>> {
        let Some(entry) = ledger::lookup(&self.home, request_id)? else {
            return Ok(None);
        };
        if entry.op != "import"
            || entry.response.get("project").and_then(Value::as_str) != Some(name)
        {
            return Ok(None);
        }
        let Ok(project) = self.project(name) else {
            return Ok(None);
        };
        let recorded = entry
            .response
            .get("manifest")
            .and_then(Value::as_str)
            .and_then(|h| Hash::from_hex(h).ok());
        let first = project.store.record_head(TxId(1)).ok().map(|r| r.manifest);
        Ok((recorded.is_some() && recorded == first).then_some(entry.response))
    }

    pub(crate) fn log_event(&self, event: Value) {
        self.activity.event(event);
    }

    /// Every open project (its first trunk; see [`Server::all_instances`] for every trunk).
    pub(crate) fn all_projects(&self) -> Vec<Arc<Project>> {
        self.open_all();
        self.opened_projects()
    }

    /// [`Server::all_projects`] without opening any: for what only matters where something is in
    /// memory, and for the paths a request takes, which must not wait for other projects.
    pub(crate) fn opened_projects(&self) -> Vec<Arc<Project>> {
        self.projects
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(k, _)| !k.contains('~'))
            .map(|(_, p)| Arc::clone(p))
            .collect()
    }

    /// How many whole trunk records have been parsed, over all projects (tests).
    pub fn record_reads(&self) -> u64 {
        let all = self.opened_instances();
        all.iter().map(|p| p.store.record_reads()).sum()
    }

    /// Sets how long without requests before the caches are let go.
    pub fn with_idle_release(mut self, after: Duration) -> Server {
        self.idle_release = after;
        self
    }

    /// Lets go of what can be read again from disk and has not been used for a while, each thing by
    /// itself: a project nobody reads keeps nothing in memory while others are in use. The scans of the
    /// folders wait for a quiet spell.
    fn start_idle_release(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let after = self.idle_release;
        let step = (after / 4).clamp(Duration::from_millis(20), Duration::from_secs(5));
        let _ = std::thread::Builder::new()
            .name("jig-idle".into())
            .spawn(move || {
                let mut rested = None;
                let (mut trimmed, mut seen) = (Instant::now(), 0);
                loop {
                    std::thread::sleep(step);
                    let Some(server) = weak.upgrade().filter(|s| !s.stopping()) else {
                        return;
                    };
                    let last = server.last_request.load(Ordering::Relaxed);
                    let quiet = server
                        .born
                        .elapsed()
                        .saturating_sub(Duration::from_millis(last));
                    let resting = quiet >= after && server.working.load(Ordering::SeqCst) == 0;
                    let freed =
                        server.release_unused(if resting { after } else { after * BUSY_RELEASE });
                    let first = resting && rested != Some(last);
                    if first {
                        rested = Some(last);
                        for project in server.opened_instances() {
                            project.release_folder_caches();
                        }
                    }
                    // Under load nothing else gives the allocator's free pages back.
                    let busy = trimmed.elapsed() >= TRIM_EVERY && last != seen;
                    if freed || first || busy {
                        jig_fs::trim_heap();
                        (trimmed, seen) = (Instant::now(), last);
                    }
                }
            });
    }

    /// Drops the search indexes on disk that are not worth their space.
    fn sweep_search_indexes(&self) {
        let open: Vec<_> = (self.projects.read().unwrap_or_else(|e| e.into_inner()))
            .iter()
            .map(|(key, p)| (key.clone(), Arc::clone(p)))
            .collect();
        let now = std::time::SystemTime::now();
        crate::search::sweep_disk(&self.home, &open, now, crate::search::DISK_CAP);
    }

    /// Whether anything left.
    fn release_unused(&self, after: Duration) -> bool {
        let mut freed = jig_store::release_unused(after);
        freed |= crate::search::release_unused(after);
        freed |= crate::dossier::release_unused_paths(after);
        freed |= crate::feed::release_unused(after);
        freed |= crate::gitindex::release_unused(after);
        freed |= crate::stats::release_unused(after);
        for project in self.opened_instances() {
            freed |= project.dossier.release_unused(after);
            freed |= project.release_events(after);
        }
        freed
    }

    /// How many folders have their last scan in memory.
    pub fn folder_caches_held(&self) -> usize {
        let all = self.opened_instances();
        all.iter().map(|p| p.folder_caches_held()).sum()
    }

    /// Writes to `activity.log` what it only counted, for a process about to exit.
    pub fn flush_activity(&self) {
        self.activity.flush_repeats();
    }

    /// Sets the size at which `activity.log` rotates.
    pub fn with_activity_max_bytes(self, bytes: u64) -> Server {
        self.activity.set_max_bytes(bytes);
        self
    }

    fn log_request(&self, request: &Value, outcome: &Result<Value>, duration_ms: u64) {
        // Readers of the event diary poll all day; the diary is its own record.
        if request.get("op").and_then(Value::as_str) == Some("events") && outcome.is_ok() {
            return;
        }
        let args = request.get("args");
        let text = |key: &str| args.and_then(|a| a.get(key)).and_then(Value::as_str);
        let folder = text("folder");
        let project =
            text("project").or_else(|| folder.and_then(|f| f.rsplit_once('-')).map(|p| p.0));
        self.log_event(json!({
            "op": request.get("op"),
            "id": request.get("id"),
            "project": project,
            "folder": folder,
            "agent": text("agent").map(jig_types::limits::cut_agent),
            "ok": outcome.is_ok(),
            "code": outcome.as_ref().err().map(|e| e.code),
            "ms": duration_ms,
        }));
        // A slow request parsed something big: what it freed goes back to the system.
        if duration_ms >= 100 {
            jig_fs::trim_heap();
        }
    }
}

/// Photographs `dir` into the staged project, appends `@1` and registers the template if asked;
/// returns the file count, the hash of the `@1` manifest and what was left out as not source.
///
/// The configuration the tree carries must parse and validate: a project whose `jig.toml` cannot be
/// read could not start a single folder. All contents are made durable once, then the record is
/// appended.
#[allow(clippy::too_many_arguments)]
pub(crate) fn import_tree(
    store: &Store,
    dir: &Path,
    template: bool,
    kind: TxKind,
    motive: &str,
    author: Author,
    widens_filter: bool,
    caps: crate::usage::TreeCaps,
) -> Result<Imported> {
    let mut cache = StatCache::new();
    // Which names stay out is `[scan]`'s to say, below.
    cache.set_lets_secrets(true);
    cache.set_entry_limit(Some(caps.per_commit));
    let mut manifest = scan(dir, store, &mut cache)?.manifest;
    caps.check_commit(manifest.len() as u64)?;
    let cfg = ProjectConfig::from_manifest(store, &manifest)?;
    cfg.validate()?;
    // Only source enters: the rest stays where it is, and the answer says which.
    let mut screen = crate::landfilter::ImportScreen::new(&cfg.land, widens_filter);
    screen.arriving = Some(crate::landfilter::arriving_scan(Some(&cfg)));
    let paths: Vec<_> = manifest.entries.keys().cloned().collect();
    screen.sweep(store, &mut manifest, &paths)?;
    // Nothing is stopped by name unless its own `[scan]` says so.
    let scan = jig_core::review::effective_scan(cfg.scan.as_ref());
    let secrets = screen.sweep_names(&scan, &mut manifest);
    let manifest_hash = store.put_manifest_charged(&manifest)?;
    store.sync_blobs()?;
    let record = TxRecord {
        by_verifier: false,
        id: TxId(1),
        parent: TxId(0),
        manifest: manifest_hash,
        changes: diff(&Manifest::new(), &manifest),
        kind,
        motive: motive.into(),
        task: String::new(),
        author,
        folder: None,
        time_unix_ms: now_ms(),
        dossier: Default::default(),
    };
    store.append(&record)?;
    if template {
        write_template(store.dir(), dir)?;
    }
    Ok((manifest.len(), manifest_hash, screen.report(), secrets))
}

/// Answers a connection the server has no room for: `Busy`, then close.
/// The connections to serve at once under an open-file limit `soft`: the `configured` cap, but at most what is
/// left after [`FD_RESERVE`] descriptors for everything else (never under a quarter of the limit, never under 4).
pub(crate) fn cap_for_limit(configured: usize, soft: Option<u64>) -> usize {
    let Some(soft) = soft else {
        return configured;
    };
    let soft = usize::try_from(soft).unwrap_or(usize::MAX);
    let room = soft.saturating_sub(FD_RESERVE).max(soft / 4).max(4);
    configured.min(room)
}

/// Whether an `accept` failed for lack of descriptors (`EMFILE`, a process limit; `ENFILE`, the system's).
fn is_out_of_descriptors(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(23 | 24))
}

fn refuse(mut stream: UnixStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let error = busy(msg!(es: "jigd tiene demasiadas conexiones abiertas; reintenta en unos segundos", en: "jigd has too many open connections; retry in a few seconds").get());
    let mut bytes = error_response(Value::Null, &error).to_string().into_bytes();
    bytes.push(b'\n');
    let _ = stream.write_all(&bytes);
}

/// Sets the permissions the jig home needs: `0700` on the home and on the directories of every
/// project (and the request ledger), `0600` on the files that hold state. Blobs are immutable
/// `0444` and sit below directories only the owner can enter, so they are left as they are.
fn enforce_permissions(home: &Path) -> Result<()> {
    fn set(path: &Path, mode: u32) -> Result<()> {
        match jig_fs::os::set_mode(path, mode) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
    fn files_in(dir: &Path) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                set(&entry.path(), 0o600)?;
            }
        }
        Ok(())
    }
    set(home, 0o700)?;
    files_in(home)?;
    set(&home.join("requests"), 0o700)?;
    set(&home.join("projects"), 0o700)?;
    let Ok(projects) = std::fs::read_dir(home.join("projects")) else {
        return Ok(());
    };
    for project in projects.flatten() {
        let dir = project.path();
        if !dir.is_dir() {
            continue;
        }
        set(&dir, 0o700)?;
        files_in(&dir)?;
        for sub in ["blobs", "log", "folders", "cache", "receipts"] {
            set(&dir.join(sub), 0o700)?;
            if sub != "blobs" {
                files_in(&dir.join(sub))?;
            }
        }
    }
    Ok(())
}

/// The notes and links a `land` request carries for the change's card.
/// `copy`: the change goes on to a server, which is the one that judges a declared author.
pub(crate) fn land_extras(args: &Args<'_>, copy: bool) -> Result<crate::dossier::LandExtras> {
    let mut links = Vec::new();
    for l in args
        .0
        .get("links")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = l["kind"].as_str().ok_or_else(|| {
            JigError::invalid(msg!(es: "un enlace sin 'kind'", en: "a link without 'kind'").get())
        })?;
        let to = l["to"].as_u64().ok_or_else(|| {
            JigError::invalid(msg!(es: "un enlace sin 'to'", en: "a link without 'to'").get())
        })?;
        links.push((kind.to_string(), to));
    }
    let (author, merged_by) = crate::caller::land_author(args, copy)?;
    Ok(crate::dossier::LandExtras {
        caller: args.opt_str("agent")?.map(str::to_string),
        // Sent by a copy, which alone knows them (`replica.rs`).
        reapplies: args.opt_u64("reapplies")?,
        resolves_conflict_with: args
            .0
            .get("resolves_conflict_with")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_u64)
            .take(crate::dossier::LINKS_MAX)
            .collect(),
        graft: None,
        author,
        merged_by,
        notes: args.opt_str("notes")?.map(str::to_string),
        links,
        notes_file: args.opt_str("notes_file")?.map(str::to_string),
        git: crate::gitbridge::origin_arg(args)?,
        keep_author: false,
        unchanged_since: crate::inline_land::since_of(args.0.get("if_unchanged_since"))?,
        unchanged_paths: Vec::new(),
        paths: args
            .0
            .get("paths")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect(),
        record_task: args.opt_str("record_task")?.map(str::to_string),
        declared_task: args.opt_str("task")?.map(str::to_string),
        dry_run: args.flag("dry_run"),
        mine: if args.flag("mine") {
            Some(
                args.opt_str("as")?
                    .or(args.opt_str("agent")?)
                    .unwrap_or("")
                    .to_string(),
            )
        } else {
            None
        },
        with_shared: args.flag("with_shared"),
        review: review_arg(args)?,
        replace: replace_arg(args),
        clobber_guard: args.flag("clobber_guard"),
    })
}

fn replace_arg(args: &Args<'_>) -> Vec<String> {
    args.0
        .get("replace")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect()
}

/// `review: true` or `review_reason`: the author asks for the change to be held for a person.
fn review_arg(args: &Args<'_>) -> Result<Option<String>> {
    let why = args
        .opt_str("review_reason")?
        .map(str::trim)
        .filter(|why| !why.is_empty());
    Ok(match why {
        Some(why) => Some(why.to_string()),
        None => args.flag("review").then(String::new),
    })
}

/// `tx` written as a range, `@A..@B` or `@A..` (to the tip): `(from, to)`.
pub(crate) fn range_arg(args: &Args<'_>) -> Result<Option<(u64, Option<u64>)>> {
    let Some(Value::String(s)) = args.0.get("tx") else {
        return Ok(None);
    };
    let Some((a, b)) = s.split_once("..") else {
        return Ok(None);
    };
    let num = |t: &str| -> Result<u64> {
        t.trim().trim_start_matches('@').parse().map_err(|_| {
            JigError::new(
                ErrorCode::InvalidArgument,
                tr!(es: "rango inválido: {s} (usa @A..@B o @A..)", en: "invalid range: {s} (use @A..@B or @A..)"),
            )
        })
    };
    let to = match b.trim() {
        "" | "tip" | "@tip" => None,
        t => Some(num(t)?),
    };
    Ok(Some((num(a)?, to)))
}

pub(crate) fn tx_arg(args: &Args<'_>) -> Result<Option<u64>> {
    match args.0.get("tx") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| JigError::invalid(msg!(es: "'tx' inválido", en: "invalid 'tx'").get())),
        Some(Value::String(s)) => {
            let s = s.trim().trim_start_matches('@');
            if s.is_empty() || s == "tip" {
                return Ok(None);
            }
            s.parse().map(Some).map_err(|_| {
                JigError::new(
                    ErrorCode::InvalidArgument,
                    tr!(es: "'tx' inválido: {s}", en: "invalid 'tx': {s}"),
                )
            })
        }
        Some(_) => Err(JigError::invalid(
            msg!(es: "'tx' inválido", en: "invalid 'tx'").get(),
        )),
    }
}

fn error_response(id: Value, e: &JigError) -> Value {
    json!({"id": id, "ok": false, "error": error_value(e)})
}

/// `said`, an object with the `message` of `e`, to be kept inside a successful answer or an event:
/// marked so that [`Server::scrub_kept`] finds it on the way out.
pub(crate) fn kept_error(mut said: Value, e: &JigError) -> Value {
    said[jig_runner::redact::SERVER_PATHS] = json!(e.server_paths);
    said
}

/// The fields of an answer that say where something is on this disk. Only the local socket gives
/// them: by the network they are taken out. A path of a repository is relative, so it stays.
const SERVER_PATH_KEYS: [&str; 7] = [
    "path",
    "dir",
    "home",
    "socket",
    "blob",
    "backup",
    "info_before",
];

fn drop_server_paths(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, v| {
                !(SERVER_PATH_KEYS.contains(&key.as_str())
                    && v.as_str().is_some_and(|s| Path::new(s).is_absolute()))
            });
            map.values_mut().for_each(drop_server_paths);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_server_paths),
        _ => {}
    }
}

/// An error with the paths it marked, for [`Server::scrub`] to take out. Every transport either
/// scrubs it or drops them.
pub fn error_value(e: &JigError) -> Value {
    let mut value = json!(e);
    if !e.server_paths.is_empty() {
        value[jig_runner::redact::SERVER_PATHS] = json!(e.server_paths);
    }
    value
}

/// How long a refused peer may take to send what it is told it cannot ask, and how much of it is read.
const REFUSE_WAIT: Duration = Duration::from_secs(2);
const REFUSE_MAX: usize = 64 * 1024;

/// Answers a peer that is not served. Its request is read (and dropped) first: closing before the
/// client has sent it would break its write and lose the answer.
fn refuse_peer(mut stream: UnixStream, refusal: jig_resolver::Refusal) {
    let (message, reason) = match refusal {
        jig_resolver::Refusal::Resolver => (
            msg!(es: "el servidor no atiende a procesos del resolutor ni del reparador", en: "the server does not serve processes of the resolver or the repairer").get(),
            "from_resolver",
        ),
        jig_resolver::Refusal::Unidentified => (
            msg!(es: "no se pudo identificar el proceso que conecta, así que no se atiende (terminó antes de la \
             respuesta, o está en otro contenedor o espacio de procesos). Espera la respuesta antes de \
             salir; desde un contenedor, conéctate por la red con `jig login`", en: "the connecting process could not be identified, so it is not served (it ended before the \
             answer, or it is in another container or process namespace). Wait for the answer before \
             exiting; from a container, connect over the network with `jig login`").get(),
            "unidentified_peer",
        ),
    };
    let deadline = Instant::now() + REFUSE_WAIT;
    let (mut chunk, mut read) = ([0u8; 4096], 0);
    while read < REFUSE_MAX {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 && !chunk[..n].contains(&b'\n') => read += n,
            _ => break,
        }
    }
    let error =
        JigError::new(ErrorCode::InvalidArgument, message).with_details(json!({"reason": reason}));
    let mut bytes = error_response(Value::Null, &error).to_string().into_bytes();
    bytes.push(b'\n');
    let _ = stream.set_write_timeout(Some(REFUSE_WAIT));
    let _ = stream.write_all(&bytes);
}
// lang:end

#[cfg(test)]
mod protocol_doc_tests {
    use super::*;

    const DOC: &str = include_str!("../../../docs/PROTOCOLO.md");

    fn documented() -> Vec<String> {
        DOC.lines()
            .filter_map(|l| l.strip_prefix("### `"))
            .filter_map(|l| l.split('`').next())
            .map(str::to_string)
            .collect()
    }

    /// The operation names that appear as match arms in the dispatch code.
    fn dispatched() -> std::collections::BTreeSet<String> {
        let sources = [
            include_str!("server.rs"),
            include_str!("verify/ops.rs"),
            include_str!("server/approvals.rs"),
        ];
        let arm = |line: &str| -> Vec<String> {
            let t = line.trim_start();
            if !t.starts_with('"') {
                return Vec::new();
            }
            let mut names = Vec::new();
            let mut rest = t;
            loop {
                let Some(body) = rest.strip_prefix('"') else {
                    return Vec::new();
                };
                let Some((name, after)) = body.split_once('"') else {
                    return Vec::new();
                };
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                    return Vec::new();
                }
                names.push(name.to_string());
                let after = after.trim_start();
                if let Some(next) = after.strip_prefix('|') {
                    rest = next.trim_start();
                } else if after.is_empty() || after.starts_with("=>") || after.starts_with("if ") {
                    return names;
                } else {
                    return Vec::new();
                }
            }
        };
        let mut out = std::collections::BTreeSet::new();
        for src in sources {
            // Only the code before the tests: the tests quote operation names too.
            let code = src.split("#[cfg(test)]").next().unwrap_or(src);
            // Decorating helpers match on op names for their own business; the dispatch is above them.
            let code = code.split("fn decorate").next().unwrap_or(code);
            for line in code.lines() {
                out.extend(arm(line));
            }
        }
        out
    }

    #[test]
    fn the_document_the_list_and_the_dispatch_name_the_same_operations() {
        let mut docs = documented();
        let mut list: Vec<String> = OPERATIONS.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            docs, list,
            "docs/PROTOCOLO.md and OPERATIONS differ (same order, one heading per operation)"
        );
        docs.sort();
        list.sort();
        list.dedup();
        assert_eq!(docs, list, "an operation is listed twice");
        let known: std::collections::BTreeSet<String> = list.iter().cloned().collect();
        let in_code = dispatched();
        let missing: Vec<&String> = in_code.difference(&known).collect();
        assert!(
            missing.is_empty(),
            "the dispatch answers operations that are not in OPERATIONS and docs/PROTOCOLO.md: {missing:?}"
        );
        let unreachable: Vec<&String> = known.difference(&in_code).collect();
        assert!(
            unreachable.is_empty(),
            "listed but not found in the dispatch: {unreachable:?}"
        );
    }

    #[test]
    fn every_listed_operation_is_known_to_the_server() {
        let home = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let server = Server::open(home.path(), work.path()).unwrap();
        for op in OPERATIONS.iter().filter(|o| **o != "dash") {
            let line = json!({"id": "t", "op": op, "args": {}}).to_string();
            let reply = server.handle_line(line.as_bytes());
            let message = reply["error"]["message"].as_str().unwrap_or("");
            assert!(
                !message.contains("operación desconocida"),
                "{op} is listed but the server does not know it"
            );
        }
        let reply = server.handle_line(br#"{"id":"t","op":"no_existe","args":{}}"#);
        assert!(
            reply["error"]["message"]
                .as_str()
                .unwrap()
                .contains("operación desconocida")
        );
    }
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;

    #[test]
    fn the_cap_on_connections_leaves_room_for_the_other_descriptors() {
        // launchd's 256: the old default of 256 connections would have used every one.
        assert_eq!(cap_for_limit(256, Some(256)), 160);
        assert_eq!(cap_for_limit(256, Some(10_240)), 256);
        assert_eq!(
            cap_for_limit(2, Some(256)),
            2,
            "never above what was configured"
        );
        assert_eq!(cap_for_limit(256, Some(64)), 16, "a quarter at least");
        assert_eq!(cap_for_limit(256, Some(8)), 4);
        assert_eq!(cap_for_limit(256, None), 256);
        assert_eq!(cap_for_limit(256, Some(u64::MAX)), 256);
    }

    #[test]
    fn running_out_of_descriptors_is_told_from_other_accept_errors() {
        for raw in [24, 23] {
            assert!(is_out_of_descriptors(&std::io::Error::from_raw_os_error(
                raw
            )));
        }
        assert!(!is_out_of_descriptors(&std::io::Error::from_raw_os_error(
            4
        )));
        assert!(!is_out_of_descriptors(&std::io::Error::other("otra cosa")));
    }

    /// Two projects with one file each, in a home no server holds.
    fn two_projects(dir: &Path) -> (PathBuf, PathBuf) {
        let source = dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        let (home, work) = (dir.join("home"), dir.join("work"));
        let server = Server::open(&home, &work).unwrap();
        for name in ["fast", "slow"] {
            let request =
                json!({"id": name, "op": "import", "args": {"project": name, "dir": source}});
            assert_eq!(server.handle_value(request)["ok"], true);
        }
        (home, work)
    }

    #[test]
    fn a_land_does_not_wait_for_another_project_to_open() {
        let dir = tempfile::tempdir().unwrap();
        let (home, work) = two_projects(dir.path());
        let server = Arc::new(Server::open(&home, &work).unwrap());
        assert_eq!(server.unopened_names(), ["fast", "slow"]);
        assert_eq!(server.project_names(), ["fast", "slow"]);
        let slot = lock(&server.unopened).get("slow").cloned().unwrap();
        // `slow` is opening for as long as this is held.
        let held = lock(&slot);
        let (said, heard) = std::sync::mpsc::channel();
        let lander = Arc::clone(&server);
        std::thread::spawn(move || {
            let files = json!([{"path": "b.txt", "content": "b\n"}]);
            let args = json!({"project": "fast", "motive": "m", "agent": "a", "files": files});
            let _ = said.send(lander.handle_value(json!({"id": "l", "op": "land", "args": args})));
        });
        let answer = heard.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(server.unopened_names(), ["slow"]);
        drop(held);
        server.project("slow").unwrap();
        assert!(server.unopened_names().is_empty());
    }

    #[test]
    fn a_project_with_a_missing_manifest_still_says_so_when_it_opens() {
        let dir = tempfile::tempdir().unwrap();
        let (home, work) = two_projects(dir.path());
        let manifest = {
            let server = Server::open(&home, &work).unwrap();
            let project = server.project("slow").unwrap();
            project.store.record_head(TxId(1)).unwrap().manifest
        };
        let blobs = home.join("projects/slow/blobs");
        let hex = manifest.to_hex();
        let mut removed = 0;
        for base in [blobs.clone(), blobs.join("manifests")] {
            removed +=
                usize::from(std::fs::remove_file(base.join(&hex[..2]).join(&hex[2..])).is_ok());
        }
        assert!(removed > 0, "the manifest is loose");
        let server = Server::open(&home, &work).unwrap();
        let error = server.project("slow").err().unwrap();
        assert_eq!(
            error.details["reason"], "project_failed",
            "{}",
            error.message
        );
        assert_ne!(error.code, ErrorCode::NotFound);
        let health = server.handle_value(json!({"id": "h", "op": "health", "args": {}}));
        assert!(
            health["result"]["problems"].to_string().contains("slow"),
            "{health}"
        );
        server.project("fast").unwrap();
    }
}
