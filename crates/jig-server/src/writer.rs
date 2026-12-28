//! Who is writing a trunk, asked at the one place where a record enters it (`Store::append`, which every
//! served trunk guards with [`Writer::admit`]). No operation checks on its own, so a new one cannot
//! forget to.
//!
//! The writer of a request is what its transport verified. It follows the request to the append, across
//! the batch another request may lead (`batch::Job::writer`). A thread that entered none is the server
//! itself: no identity (no freeze window exempts it) and no trunk limit.

// lang:file

use jig_types::{msg, tr};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use jig_core::Glob;
use jig_types::{ErrorCode, JigError, RelPath};
use serde_json::{Value, json};

use crate::project::Project;
use crate::util::{Args, Result};

#[derive(Debug, Clone, Default)]
pub(crate) struct Writer {
    /// The verified identity: the `sub` of a token, or `local:<user>`.
    who: Option<String>,
    /// By project, the only trunks its token may write (`project:<p>:land:<trunk>`).
    limit: BTreeMap<String, Vec<String>>,
    /// The paths its token may change (the `paths` claim); `None`: any.
    paths: Option<PathLimit>,
    /// Over the network, whether the token is still good.
    token: Option<TokenCheck>,
}

/// Patterns of the paths a change may touch, `!` leaving some out; with none, nothing enters.
#[derive(Debug, Clone, serde::Deserialize)]
struct PathLimit {
    globs: Vec<String>,
    /// The token may read the project, so a refusal may name the paths.
    show: bool,
}

/// Whether every one of `patterns` can be read: a token with one that cannot is refused whole.
pub fn valid_patterns(patterns: &[String]) -> std::result::Result<(), String> {
    patterns
        .iter()
        .try_for_each(|p| Glob::new(p.strip_prefix('!').unwrap_or(p)).map(drop))
}

/// The most paths a refusal names.
const NAMED_PATHS: usize = 20;

/// Why the token of a request stopped being good (`token_expired`, `token_revoked`), if it did.
#[derive(Clone)]
struct TokenCheck(Arc<dyn Fn() -> Option<&'static str> + Send + Sync>);

impl std::fmt::Debug for TokenCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenCheck")
    }
}

/// The refusal of a write whose token is no longer good.
pub(crate) fn lapsed(reason: &str) -> JigError {
    JigError::new(
        ErrorCode::Unauthenticated,
        msg!(
            es: "el token dejó de valer antes de aplicar el cambio: renuévalo y repite la misma petición",
            en: "the token stopped being valid before the change was applied: renew it and repeat the same request"
        ).get(),
    )
    .with_details(json!({"reason": reason}))
}

/// Runs `f` as a request of the token `check` speaks for: a write is refused once `check` gives a
/// reason. For a transport that authenticates, around [`crate::Server::handle_value`].
pub fn with_token<T>(
    check: impl Fn() -> Option<&'static str> + Send + Sync + 'static,
    f: impl FnOnce() -> T,
) -> T {
    let mut writer = Writer::current();
    writer.token = Some(TokenCheck(Arc::new(check)));
    let _entered = writer.enter();
    f()
}

thread_local! {
    static CURRENT: RefCell<Writer> = RefCell::default();
}

/// Restores the writer the thread had when it is dropped.
pub(crate) struct Entered(Writer);

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.set(std::mem::take(&mut self.0));
    }
}

impl Writer {
    /// The writer of a request, from the members only the transport puts in its arguments.
    pub(crate) fn of(args: &Args<'_>) -> Writer {
        Writer {
            who: crate::caller::of(args).map(|c| c.id),
            limit: args
                .0
                .get("trunk_limit")
                .and_then(|v: &Value| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default(),
            // One that cannot be read lets nothing in.
            paths: args.0.get("path_limit").map(|v| {
                serde_json::from_value(v.clone()).unwrap_or(PathLimit {
                    globs: Vec::new(),
                    show: false,
                })
            }),
            // The transport put it around the whole request.
            token: Writer::current().token,
        }
    }

    /// Whether this request came from somewhere other than the local socket or this process.
    pub(crate) fn over_the_network(&self) -> bool {
        self.token.is_some()
            || self
                .who
                .as_deref()
                .is_some_and(|w| !w.starts_with("local:"))
    }

    pub(crate) fn current() -> Writer {
        CURRENT.with_borrow(Clone::clone)
    }

    pub(crate) fn enter(self) -> Entered {
        Entered(CURRENT.replace(self))
    }

    /// The writer of a request already accepted whose work goes on: its token running out no longer
    /// cuts it; revoked, it stays revoked.
    pub(crate) fn running(mut self) -> Writer {
        if let Some(check) = self.token.take() {
            let revoked = std::sync::OnceLock::new();
            self.token = Some(TokenCheck(Arc::new(move || {
                revoked.get().copied().or_else(|| {
                    let reason = (check.0)().filter(|r| *r != "token_expired")?;
                    Some(*revoked.get_or_init(|| reason))
                })
            })));
        }
        self
    }

    /// Refuses going on once the token is no longer good.
    pub(crate) fn check_token(&self) -> Result<()> {
        match self.token.as_ref().and_then(|check| (check.0)()) {
            Some(reason) => Err(lapsed(reason)),
            None => Ok(()),
        }
    }

    /// Refuses the write of `trunk` of `project`: with a token no longer good, outside the trunks of
    /// the token, or frozen.
    pub(crate) fn admit(&self, home: &Path, project: &str, trunk: &str) -> Result<()> {
        self.check_token()?;
        if let Some(trunks) = self.limit.get(project)
            && !trunks.iter().any(|t| t == trunk)
        {
            let needed = format!("project:{project}:land:{trunk}");
            return Err(JigError::new(
                ErrorCode::Forbidden,
                tr!(
                    es: "el token no tiene el alcance {needed}",
                    en: "the token does not have the {needed} scope"),
            )
            .with_details(json!({"reason": "trunk_scope", "trunk": trunk, "needed": needed})));
        }
        crate::freeze::check(home, project, trunk, self.who.as_deref())
    }

    /// Refuses a change that touches a path outside the `paths` of the token: added, edited or
    /// deleted, so both ends of a rename.
    pub(crate) fn admit_paths<'a>(&self, changed: impl Iterator<Item = &'a RelPath>) -> Result<()> {
        let Some(limit) = &self.paths else {
            return Ok(());
        };
        let (mut granted, mut left_out, mut unreadable) = (Vec::new(), Vec::new(), false);
        for pattern in &limit.globs {
            let (list, pattern) = match pattern.strip_prefix('!') {
                Some(rest) => (&mut left_out, rest),
                None => (&mut granted, pattern.as_str()),
            };
            match Glob::new(pattern) {
                Ok(glob) => list.push(glob),
                Err(_) => unreadable = true,
            }
        }
        // What grants matches as written; what leaves out, as any disk may read the name.
        let allowed = |path: &str| {
            !unreadable
                && !limit.globs.is_empty()
                && (granted.is_empty() || granted.iter().any(|g| g.matches_exact(path)))
                && !left_out.iter().any(|g| g.matches(path))
        };
        let outside: Vec<&str> = changed
            .map(RelPath::as_str)
            .filter(|p| !allowed(p))
            .collect();
        if outside.is_empty() {
            return Ok(());
        }
        let count = outside.len();
        let mut details = json!({"reason": "path_scope", "count": count});
        let mut message = tr!(
            es: "el token no puede cambiar {count} de las rutas de este cambio",
            en: "the token cannot change {count} of this change's paths");
        if limit.show {
            let named = &outside[..count.min(NAMED_PATHS)];
            message = format!("{message}: {}", named.join(", "));
            details["paths"] = json!(named);
        }
        Err(JigError::new(ErrorCode::Forbidden, message).with_details(details))
    }
}

impl Project {
    /// [`Writer::admit`] for this trunk, for what retires a trunk without appending to it.
    pub(crate) fn admit_writer(&self) -> Result<()> {
        Writer::current().admit(&self.home, self.base_name(), self.trunk())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    fn files_with(dir: &Path, root: &Path, needle: &str, found: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_with(&path, root, needle, found);
            } else if path.extension().is_some_and(|e| e == "rs")
                && std::fs::read_to_string(&path).unwrap().contains(needle)
            {
                let name = path.strip_prefix(root).unwrap().to_string_lossy();
                found.insert(name.into_owned());
            }
        }
    }

    #[test]
    fn a_lapsed_token_writes_nothing_and_follows_the_job() {
        let home = tempfile::tempdir().unwrap();
        let admit = |w: super::Writer| w.admit(home.path(), "demo", "principal");
        let job = super::with_token(|| Some("token_expired"), super::Writer::current);
        // Outside the request the thread is the server again; what was queued keeps the token.
        assert!(admit(super::Writer::current()).is_ok());
        let error = admit(job).unwrap_err();
        assert_eq!(error.code, jig_types::ErrorCode::Unauthenticated);
        assert_eq!(error.details["reason"], "token_expired");
    }

    /// A new file that writes a trunk has to be looked at here, and its operation added to
    /// `tests/write_gate.rs`.
    #[test]
    fn the_ways_into_a_trunk_are_the_known_ones() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let files = |needle: String| {
            let mut found = BTreeSet::new();
            files_with(&root, &root, &needle, &mut found);
            found.remove("writer.rs");
            found.into_iter().collect::<Vec<_>>()
        };
        // Skips the guard: only for copies and for projects nobody can open yet.
        assert_eq!(
            files(["append", "_unsynced("].concat()),
            [
                // The history search bench, in its tests: a store nobody else opens.
                "dossier/logq.rs",
                // Its tests: a store nobody else opens.
                "feed.rs",
                "gc/scale_tests.rs",
                "gitbridge.rs",
                // A project staged by `push_apply`: nobody can open it yet.
                "history_push.rs",
                "replica.rs"
            ]
        );
        // The same for a run of records: only the first copy of a trunk.
        assert_eq!(files(["append", "_run_unsynced("].concat()), ["replica.rs"]);
        assert_eq!(
            files(["store", ".append("].concat()),
            [
                "batch.rs",
                // Its tests.
                "diffs.rs",
                "folder_ops.rs",
                "inline_land.rs",
                "server.rs",
                "verify/runner.rs"
            ]
        );
        // Everything else that enters goes through the queue, with the writer in its job.
        assert_eq!(
            files([".submit", "(job"].concat()),
            [
                "approval.rs",
                "batch.rs",
                "gitupload.rs",
                "graft.rs",
                "land.rs",
                "revert.rs"
            ]
        );
        assert_eq!(
            files([".submit", "_held(job"].concat()),
            ["batch.rs", "inline_land.rs"]
        );
    }
}
