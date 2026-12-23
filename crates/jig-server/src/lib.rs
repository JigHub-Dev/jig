#![forbid(unsafe_code)]
//! `jigd`: the jig server. Projects, working folders, the trunk commit section and the socket protocol.
//!
//! Layout under `$JIG_HOME` besides the store's own: `jigd.sock`, `jigd.lock`, `activity.log`,
//! `requests/` (responses by request id) and per project `server.json`, `cache/` and `receipts/`.

mod activity;
mod affected;
mod agent_settings;
mod approval;
mod auth;
mod authorship;
mod autogc;
mod batch;
mod batchdir;
mod board;
mod brake;
mod caller;
mod card;
mod claude_tmpdir;
mod client_config;
mod config;
mod conflict_marks;
mod copy_slots;
mod cuts;
mod derive;
mod diffs;
mod dossier;
mod events;
mod expect;
mod exportscan;
mod feed;
mod folder_ops;
mod gate;
mod gc;
mod gitbridge;
mod gitbundle;
mod gitcaps;
mod gitindex;
mod gitupload;
mod graft;
mod group_migration;
mod hooks;
mod inline_land;
mod kit;
mod land;
mod landfilter;
mod ledger;
mod lifecycle;
mod local_exec;
mod markers;
mod markers_ops;
mod net;
mod organization;
mod owner_caps;
mod policy;
mod presence;
mod project;
mod project_exec;
mod queue;
mod read;
mod repair;
mod repair_run;
mod replica;
mod resolve;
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
mod subagent;
mod trunks;
mod trust;
mod uploads;
mod usage;
mod util;
mod verify;
mod verify_copy;
mod writer;

use jig_runner::{capture, shell as run};

pub use approval::ApprovalSettings;
pub use autogc::{AutoGc, load_auto_gc};
pub use caller::{Caller, Person};
pub use card::{FolderCard, FolderState, PhotoRecord};
pub use config::{CONFIG_FILE, ProjectConfig};
pub use events::{DELETED_KEPT, EventLog, Gone, Leave, Page, Since, cut, stamp};
pub use lifecycle::DeleteBackups;
pub use net::{
    ACCESS_LOG, Approvers, NET_CONFIG_FILE, NetConfig, NetHandle, load_allow_landlock_only,
    load_delegates, load_delete_backups, load_host_only, load_net_config,
    load_projects_widen_filter, load_trust_own_org_runners, load_unconfined,
};
pub use policy::{HostOnly, ServerPolicy};
pub use project::Project;
pub use server::{
    DEFAULT_MAX_CONNECTIONS, DEFAULT_READ_TIMEOUT, EngineConfig, OPERATIONS, SOCKET_NAME, Server,
};
pub use usage::{EntryQuota, Intake, load_intake};
