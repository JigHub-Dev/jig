//! The seams between the trunk engine and the program around it: what differs between programs is
//! behind one of these traits, and the engine names no implementation but the null ones. The engine
//! is meant to become a library that a program of another project depends on, so this is its public
//! surface to be: each trait says what the engine asks, when, and what an answer of "nothing" means.
//!
//! | Hook | A program that only hosts |
//! |---|---|
//! | [`Executor`] | [`NoExecutor`]: runs nothing |
//! | [`BatchGate`] | [`NoGate`]: every change enters untested, and says so |
//! | [`Folders`] | [`NoFolders`]: no agent works in a folder of this disk |
//! | [`VerifyHooks`] | [`NoRepairer`]: has no repairer |
//! | [`Upstream`] | [`OwnTrunk`]: owns every trunk it serves |
//! | [`LandRoute`] | none: every `land` enters in the store |
//!
//! `Hooks::hosting_only` is all of the above. `jigd` sets its own in `local_exec.rs`.

// lang:file

use jig_types::msg;
use std::path::Path;
use std::sync::Arc;

use crate::batch::{GateRun, Regenerated};
use crate::config::ProjectConfig;
use crate::inline_land::FolderLand;
use crate::project::Project;
use crate::run::{CommandOutcome, RunSpec};
use crate::server::Server;
use jig_types::{JigError, TxRecord};
use serde_json::Value;

use crate::util::Result;
use crate::verify::{ExecPlan, Executed};

/// Where the commands of a project run.
pub(crate) trait Executor: std::fmt::Debug + Send + Sync {
    /// Why this program runs no command of any project; `None` when it may.
    fn refusal(&self) -> Option<&'static str>;

    /// Runs one shell command here. The project has already been asked whether it may.
    fn shell(&self, spec: &RunSpec<'_>) -> Result<CommandOutcome>;

    /// Runs a verification plan here. The verifier has already decided that this program may.
    fn verify(&self, p: &Project, cfg: &ProjectConfig, plan: ExecPlan<'_>) -> Result<Executed>;
}

/// The check a batch passes before it enters, on the tree it leaves.
pub(crate) trait BatchGate: std::fmt::Debug + Send + Sync {
    /// The outer error is a problem of this program; the inner one, a gate that failed.
    fn run(
        &self,
        p: &Project,
        gate: GateRun<'_>,
    ) -> Result<std::result::Result<Regenerated, JigError>>;
}

/// The gate of a program that runs nothing: every change enters untested, and says so.
#[derive(Debug)]
pub(crate) struct NoGate;

impl BatchGate for NoGate {
    fn run(
        &self,
        p: &Project,
        gate: GateRun<'_>,
    ) -> Result<std::result::Result<Regenerated, JigError>> {
        if gate.check.is_some() || !gate.touched.is_empty() {
            gate.seen.exec_off = p.exec_off();
        }
        Ok(Ok(Vec::new()))
    }
}

/// The executor of a program that only hosts.
#[derive(Debug)]
pub(crate) struct NoExecutor;

impl Executor for NoExecutor {
    fn refusal(&self) -> Option<&'static str> {
        Some("host_only")
    }

    fn shell(&self, _spec: &RunSpec<'_>) -> Result<CommandOutcome> {
        Err(JigError::internal(
            msg!(
                es: "este programa no ejecuta comandos",
                en: "this program does not run commands"
            )
            .get(),
        ))
    }

    fn verify(&self, _: &Project, _: &ProjectConfig, _: ExecPlan<'_>) -> Result<Executed> {
        Err(JigError::internal(
            msg!(
                es: "este programa no ejecuta comandos",
                en: "this program does not run commands"
            )
            .get(),
        ))
    }
}

/// The working folders, as far as the engine has to think of them.
pub(crate) trait Folders: std::fmt::Debug + Send + Sync {
    /// Whether agents work in folders of this machine; without them the operations of a person
    /// are refused.
    fn agents_work_here(&self) -> bool {
        true
    }

    /// Puts right what a previous process left: `(killed, abandoned, released)`.
    fn recover(&self, p: &Project) -> Result<(usize, usize, usize)>;

    /// Before a collection: drops what free folders still name of refused changes.
    fn forget_refused_photos(&self, p: &Project) -> Result<()>;

    /// Starts the automatic photos of the open folders once `server` serves; `None` where no agent
    /// works in folders. `net_config` is the file `jigd` was told to read instead of its own.
    fn photograph(
        &self,
        _server: &Arc<Server>,
        _net_config: Option<&Path>,
    ) -> Option<Box<dyn AutoPhotographer>> {
        None
    }
}

/// The automatic photos of a serving program, as the server has to think of them.
pub(crate) trait AutoPhotographer: std::fmt::Debug + Send + Sync {
    /// Folders may have been opened or released.
    fn resync(&self);
    /// The server is stopping.
    fn stop(&self);
    /// How many open folders are watched.
    fn watching(&self) -> usize;
    /// An order did not fit under the limit on bytes of the project these are the trunks of, short
    /// by `short` bytes: drops the oldest automatic photos that free that much, and no more, so
    /// that they are never why an order does not fit. Whether anything went, and so whether to ask
    /// again.
    fn make_room(&self, trunks: &[Arc<Project>], short: u64) -> bool;
    /// What `status` says while none are being taken for lack of room.
    fn notice(&self) -> Option<&'static str>;
}

/// What the program adds around the verifier: today, the repairer.
pub(crate) trait VerifyHooks: std::fmt::Debug + Send + Sync {
    /// The verifier of `p` has just started.
    fn started(&self, p: &Arc<Project>);

    /// A reversion is in the trunk.
    fn reverted(&self, p: &Project, culprit: &TxRecord, revert_tx: u64, tests: &[String]);

    /// The repairs to show in the status and the board.
    fn repairs(&self, p: &Project) -> Vec<Value>;

    /// What is being done about the change `of`.
    fn repair_of(&self, p: &Project, of: u64) -> Option<Value>;
}

/// Whether the trunk of a project is another server's.
pub(crate) trait Upstream: std::fmt::Debug + Send + Sync {
    /// Such a trunk is written, verified and indexed there.
    fn written_elsewhere(&self, p: &Project) -> bool;

    /// Whether this machine accepts to run what the project's `jig.toml` says.
    fn require_trust(&self, p: &Project, cfg: &ProjectConfig) -> Result<()>;
}

/// How a `land` with its files inside enters when the policy does not keep it in the store.
pub(crate) trait LandRoute: std::fmt::Debug + Send + Sync {
    fn land_through_folder(&self, server: &Server, land: FolderLand<'_, '_>) -> Result<Value>;
}

/// The hooks of one project; every trunk of it shares them.
#[derive(Debug, Clone)]
pub(crate) struct Hooks {
    pub executor: Arc<dyn Executor>,
    pub gate: Arc<dyn BatchGate>,
    pub folders: Arc<dyn Folders>,
    pub verify: Arc<dyn VerifyHooks>,
    pub upstream: Arc<dyn Upstream>,
    pub land: Option<Arc<dyn LandRoute>>,
    /// Whether this server is accepting connections: verifiers and indexers only run then.
    pub serving: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug)]
pub(crate) struct NoFolders;

impl Folders for NoFolders {
    fn agents_work_here(&self) -> bool {
        false
    }

    fn recover(&self, _p: &Project) -> Result<(usize, usize, usize)> {
        Ok((0, 0, 0))
    }

    fn forget_refused_photos(&self, _p: &Project) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct NoRepairer;

impl VerifyHooks for NoRepairer {
    fn started(&self, _p: &Arc<Project>) {}

    fn reverted(&self, _p: &Project, _culprit: &TxRecord, _revert_tx: u64, _tests: &[String]) {}

    fn repairs(&self, _p: &Project) -> Vec<Value> {
        Vec::new()
    }

    fn repair_of(&self, _p: &Project, _of: u64) -> Option<Value> {
        None
    }
}

#[derive(Debug)]
pub(crate) struct OwnTrunk;

impl Upstream for OwnTrunk {
    fn written_elsewhere(&self, _p: &Project) -> bool {
        false
    }

    /// Nothing runs here, so there is nothing to approve: [`NoExecutor`] refuses.
    fn require_trust(&self, _p: &Project, _cfg: &ProjectConfig) -> Result<()> {
        Ok(())
    }
}

impl Hooks {
    /// A program that only hosts: it runs no command and makes no folder.
    pub(crate) fn hosting_only() -> Hooks {
        Hooks {
            executor: Arc::new(NoExecutor),
            gate: Arc::new(NoGate),
            folders: Arc::new(NoFolders),
            verify: Arc::new(NoRepairer),
            upstream: Arc::new(OwnTrunk),
            land: None,
            serving: Default::default(),
        }
    }
}
