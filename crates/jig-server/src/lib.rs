#![forbid(unsafe_code)]
//! `jigd`: the jig server. Projects, working folders, the trunk commit section and the socket protocol.
//!
//! Layout under `$JIG_HOME` besides the store's own: `jigd.sock`, `jigd.lock`, `activity.log`,
//! `requests/` (responses by request id) and per project `server.json`, `cache/` and `receipts/`.

mod activity;
mod affected;
mod agent_settings;
mod answer;
pub use answer::{Piece as AnswerPlace, collect as collect_answer};
mod approval;
mod auth;
mod authorship;
mod autogc;
mod autophoto;
mod background;
mod batch;
mod batchdir;
mod board;
mod brake;
mod caller;
mod card;
mod claude_tmpdir;
mod client_config;
mod clobber;
mod config;
mod conflict_marks;
mod copy_slots;
mod cuts;
mod derive;
mod diffs;
mod dossier;
mod draft_names;
mod events;
mod expect;
mod exportscan;
mod feed;
mod folder_ops;
mod freeze;
mod gate;
mod gc;
mod gitbridge;
mod gitbundle;
mod gitcaps;
mod gitindex;
mod gitupload;
mod gone;
mod graft;
mod group_migration;
mod history;
mod hooks;
mod identity_caps;
mod inline_land;
mod kit;
mod land;
mod land_queue;
mod landfilter;
mod ledger;
mod leftovers;
mod lifecycle;
mod local_exec;
mod main_folder;
mod markers;
mod markers_ops;
mod names;
mod net;
mod organization;
mod owner_caps;
mod policy;
mod presence;
mod project;
mod project_exec;
mod queue;
mod read;
mod read_batch;
pub mod redact;
mod repair;
mod repair_run;
mod replica;
mod resolve;
mod restore;
mod revert;
#[cfg(feature = "test-rig")]
mod rig;
mod rulemerge;
mod runner_access;
mod runners;
mod search;
mod server;
mod settings;
mod sources;
mod stats;
mod stored;
mod subagent;
mod tasks;
mod token_revoke;
mod tree_cache;
mod trunkhist;
mod trunks;
mod trust;
mod upload_events;
mod uploads;
mod usage;
mod util;
mod verify;
mod verify_copy;
mod wake;
mod winmount;
mod writer;

use jig_runner::{capture, shell as run};

pub use approval::ApprovalSettings;
pub use autogc::{AutoGc, load_auto_gc};
pub use caller::{Caller, Person};
pub use card::{FolderCard, FolderState, PhotoRecord};
pub use config::{CONFIG_FILE, ProjectConfig};
pub use copy_slots::CopyCaps;
pub use events::{
    DELETED_KEPT, EventLog, Gone, Leave, NEWS_BUFFER, Page, Since, cut, deletions, news, news_past,
    stamp,
};
pub use feed::CopyReadTurn;
pub use lifecycle::DeleteBackups;
pub use markers_ops::{REF_KEYS, is_ref_key};
pub use net::{
    ACCESS_LOG, Approvers, NET_CONFIG_FILE, NetConfig, NetHandle, load_allow_landlock_only,
    load_delegates, load_delete_backups, load_host_only, load_memory, load_net_config,
    load_projects_widen_filter, load_shutdown_grace, load_trust_own_org_runners, load_unconfined,
};
pub use net::{Exempt as NetExempt, Limits as NetLimits};
pub use policy::{HostOnly, ServerPolicy};
pub use project::Project;
pub use read::Hidden;
pub use read::with_private_paths_shown;
pub use search::{search_cache_held, set_memory_limits};
pub use wake::{run_by_service, waiting_copies, wake_copies};

/// What the caches of copies, of Git lines and of `stats` hold (bytes, bytes, rows), for tests.
#[doc(hidden)]
pub fn other_caches_held() -> (u64, u64, u64) {
    (
        feed::cache_held(),
        gitindex::cache_held(),
        stats::rows_held(),
    )
}
pub use server::{
    DEFAULT_MAX_CONNECTIONS, DEFAULT_READ_TIMEOUT, EngineConfig, OPERATIONS, SOCKET_NAME, Server,
    error_value,
};
pub use usage::{EntryQuota, Intake, load_intake};
pub use writer::valid_patterns;
pub use writer::with_token;
