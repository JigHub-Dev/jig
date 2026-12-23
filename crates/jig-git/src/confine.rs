//! The limits of every `git` started on this thread while it serves a request: [`crate::git`] puts
//! them on each command it makes, so no caller can leave one out.

use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;

use jig_fs::ChildScope;

/// The limits, and where git may leave its temporary files.
pub struct Confinement {
    pub scope: ChildScope,
    pub tmp: PathBuf,
}

thread_local! {
    static CURRENT: RefCell<Option<Rc<Confinement>>> = const { RefCell::new(None) };
}

/// Runs `f` with every `git` of this thread under `confinement`.
pub fn confined<T>(confinement: Rc<Confinement>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Rc<Confinement>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take();
            CURRENT.with(|c| *c.borrow_mut() = before);
        }
    }
    let _restore = Restore(CURRENT.with(|c| c.borrow_mut().replace(confinement)));
    f()
}

/// Puts the limits of this thread on `cmd`, which has no subcommand yet.
pub(crate) fn limit(cmd: &mut Command) {
    CURRENT.with(|c| {
        let Some(confinement) = c.borrow().clone() else {
            return;
        };
        let memory = confinement.scope.caps().memory;
        let part = |of: u64| (memory / of).max(1 << 20);
        // One thread and small caches: what git holds stays well under the limit, which also
        // refuses any single allocation over it where the system has no address-space limit.
        cmd.env("GIT_ALLOC_LIMIT", memory.to_string())
            .env("TMPDIR", &confinement.tmp);
        for setting in [
            "pack.threads=1".to_string(),
            "index.threads=1".to_string(),
            format!("pack.windowMemory={}", part(8)),
            format!("pack.deltaCacheSize={}", part(8)),
            format!("core.deltaBaseCacheLimit={}", part(8)),
            format!("core.bigFileThreshold={}", part(8)),
            format!("core.packedGitWindowSize={}", part(16)),
            format!("core.packedGitLimit={}", part(4)),
        ] {
            cmd.arg("-c").arg(setting);
        }
        confinement.scope.limit(cmd);
    });
}
