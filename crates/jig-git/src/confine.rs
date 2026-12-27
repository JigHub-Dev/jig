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

/// What holds git's own threads and caches under `memory`.
fn settings(memory: u64) -> [String; 8] {
    let part = |of: u64| (memory / of).max(1 << 20);
    [
        "pack.threads=1".to_string(),
        "index.threads=1".to_string(),
        format!("pack.windowMemory={}", part(8)),
        format!("pack.deltaCacheSize={}", part(8)),
        format!("core.deltaBaseCacheLimit={}", part(8)),
        format!("core.bigFileThreshold={}", part(8)),
        format!("core.packedGitWindowSize={}", part(16)),
        format!("core.packedGitLimit={}", part(4)),
    ]
}

/// The limits of this thread as a piece of a git configuration file (empty when there are none).
/// The `-c` settings of [`limit`] do not reach the `upload-pack` git starts on a local source: git
/// clears them for another repository. What it does read is the global configuration file.
pub fn limits_config() -> String {
    CURRENT.with(|c| {
        let Some(confinement) = c.borrow().clone() else {
            return String::new();
        };
        settings(confinement.scope.caps().memory)
            .iter()
            .filter_map(|setting| {
                let (key, value) = setting.split_once('=')?;
                let (section, name) = key.split_once('.')?;
                Some(format!("[{section}]\n\t{name} = {value}\n"))
            })
            .collect()
    })
}

/// Puts the limits of this thread on `cmd`, which has no subcommand yet.
pub(crate) fn limit(cmd: &mut Command) {
    CURRENT.with(|c| {
        let Some(confinement) = c.borrow().clone() else {
            return;
        };
        let memory = confinement.scope.caps().memory;
        // One thread and small caches: what git holds stays well under the limit, which also
        // refuses any single allocation over it where the system has no address-space limit.
        cmd.env("GIT_ALLOC_LIMIT", memory.to_string())
            .env("TMPDIR", &confinement.tmp);
        for setting in settings(memory) {
            cmd.arg("-c").arg(setting);
        }
        confinement.scope.limit(cmd);
    });
}

#[cfg(all(test, unix))]
mod tests {
    use jig_fs::os::PermissionsExt;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use jig_fs::{ChildCaps, ChildScope};

    use super::{Confinement, confined, limits_config};

    fn run(mut cmd: std::process::Command) {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The `upload-pack` of a local source and the `pack-objects` it starts are not reached by `-c`.
    #[test]
    fn the_limits_reach_the_upload_pack_of_a_local_source() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let source = at("source");
        let mut init = crate::git(None);
        init.args(["init", "-q"]).arg(&source);
        run(init);
        std::fs::write(source.join("a"), "a\n").unwrap();
        let mut add = crate::git(Some(&source));
        add.args(["add", "a"]);
        run(add);
        let mut commit = crate::git(Some(&source));
        commit.args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        commit.args(["commit", "-qm", "a"]);
        run(commit);
        let seen = at("seen");
        let hook = at("hook");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\ngit config --get pack.threads > '{}'\nexec \"$@\"\n",
                seen.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let scope = ChildScope::new(
            ChildCaps {
                memory: 400 << 20,
                cpu_s: 60,
                file: 1 << 30,
                oom_score_adj: 0,
            },
            &at("pids"),
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
        let confinement = Rc::new(Confinement {
            scope,
            tmp: dir.path().to_path_buf(),
        });
        confined(confinement, || {
            let global = at("global");
            std::fs::write(
                &global,
                format!(
                    "[uploadpack]\n\tpackObjectsHook = {}\n{}",
                    hook.display(),
                    limits_config()
                ),
            )
            .unwrap();
            let mut clone = crate::git(None);
            clone
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &global)
                .args(["clone", "-q", "--mirror", "--no-local", "--"])
                .arg(&source)
                .arg(at("copy"));
            run(clone);
        });
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "1\n");
        assert_eq!(limits_config(), "", "none outside a confinement");
    }
}
