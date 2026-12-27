//! The caps a token puts on its own identity: `max_changes_per_hour` and `max_files_per_change`.
//!
//! The network layer sends them beside a request that puts changes in; the server keeps them on the
//! thread that serves it, and every change that thread queues or holds for a person is charged here.
//! Changes are counted per identity and project, in memory: a restart starts the hour again.

// lang:file

use jig_types::tr;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use jig_types::{ErrorCode, JigError};

use crate::util::{Result, lock};

const HOUR: Duration = Duration::from_secs(3600);

/// The changes of the last hour of each `(identity, project)` that has a cap.
#[derive(Default)]
pub(crate) struct Counts(Mutex<HashMap<(String, String), VecDeque<Instant>>>);

#[derive(Clone)]
struct Active {
    counts: Arc<Counts>,
    who: String,
    max_changes: Option<u64>,
    max_files: Option<u64>,
}

thread_local! {
    static CURRENT: RefCell<Option<Active>> = const { RefCell::new(None) };
}

/// Holds the caps of a request on this thread until dropped.
pub(crate) struct Entered(Option<Active>);

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.set(self.0.take());
    }
}

/// `caps` is `{iss, sub, max_changes_per_hour?, max_files_per_change?}`, as the transport writes it.
pub(crate) fn enter(counts: &Arc<Counts>, caps: Option<&Value>) -> Entered {
    let active = caps.filter(|c| c.is_object()).map(|c| Active {
        counts: Arc::clone(counts),
        who: format!(
            "{}\n{}",
            c["iss"].as_str().unwrap_or(""),
            c["sub"].as_str().unwrap_or("")
        ),
        max_changes: c["max_changes_per_hour"].as_u64(),
        max_files: c["max_files_per_change"].as_u64(),
    });
    Entered(CURRENT.replace(active))
}

fn refused(limit: &str, max: u64, count: u64, retry_after_s: Option<u64>) -> JigError {
    let message = match limit {
        "max_changes_per_hour" => {
            tr!(
                es: "tu token admite {max} cambios por hora en este proyecto y ya llevas {count}",
                en: "your token allows {max} changes an hour in this project and you already have {count}")
        }
        _ => tr!(
            es: "tu token admite {max} archivos por cambio y este lleva {count}",
            en: "your token allows {max} files per change and this one has {count}"),
    };
    let mut details =
        json!({"reason": "identity_limit", "limit": limit, "max": max, "count": count});
    if let Some(s) = retry_after_s {
        details["retry_after_s"] = json!(s);
    }
    JigError::new(ErrorCode::QuotaExceeded, message).with_details(details)
}

/// Seconds until the oldest counted change leaves the hour.
fn wait_s(done: &VecDeque<Instant>, now: Instant) -> u64 {
    let oldest = done.front().copied().unwrap_or(now);
    HOUR.saturating_sub(now.duration_since(oldest))
        .as_secs()
        .max(1)
}

/// Changes taken from the hour. Dropping it gives them back, unless [`Charge::keep`] said they entered.
#[must_use]
pub(crate) struct Charge(Option<Taken>);

/// Where the changes were counted, for whom and project, when, and how many.
type Taken = (Arc<Counts>, (String, String), Instant, usize);

impl Charge {
    pub(crate) fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let Some((counts, key, at, n)) = self.0.take() else {
            return;
        };
        if let Some(done) = lock(&counts.0).get_mut(&key) {
            for _ in 0..n {
                if let Some(i) = done.iter().rposition(|t| *t == at) {
                    done.remove(i);
                }
            }
        }
    }
}

/// Takes one change of `project` for each entry of `files` (how many files that change has), or says
/// which cap of this request's token refuses them. Nothing is refused without a cap.
pub(crate) fn charge(project: &str, files: &[usize]) -> Result<Charge> {
    let Some(active) = CURRENT.with_borrow(Clone::clone) else {
        return Ok(Charge(None));
    };
    if let Some(max) = active.max_files
        && let Some(n) = files.iter().map(|n| *n as u64).find(|n| *n > max)
    {
        return Err(refused("max_files_per_change", max, n, None));
    }
    let Some(max) = active.max_changes else {
        return Ok(Charge(None));
    };
    let now = Instant::now();
    let key = (active.who.clone(), project.to_string());
    let mut all = lock(&active.counts.0);
    all.retain(|_, done| {
        done.retain(|t| now.duration_since(*t) < HOUR);
        !done.is_empty()
    });
    let done = all.entry(key.clone()).or_default();
    let had = done.len() as u64;
    if had.saturating_add(files.len() as u64) > max {
        return Err(refused(
            "max_changes_per_hour",
            max,
            had,
            Some(wait_s(done, now)),
        ));
    }
    done.extend(files.iter().map(|_| now));
    drop(all);
    Ok(Charge(Some((active.counts, key, now, files.len()))))
}

/// Refuses up front what would not all enter. Charged and given back at once: each change is charged
/// as it enters.
pub(crate) fn check(project: &str, files: &[usize]) -> Result<()> {
    charge(project, files).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Server;

    struct Lab {
        server: Server,
        _dirs: [tempfile::TempDir; 3],
        asked: u32,
    }

    fn lab() -> Lab {
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let [home, work, src] = &dirs;
        std::fs::write(src.path().join("a.txt"), "uno\n").unwrap();
        let server = Server::open_with(home.path(), work.path(), Default::default()).unwrap();
        let import = json!({"id": "i", "op": "import",
            "args": {"project": "demo", "dir": src.path()}});
        let reply = server.handle_value(import);
        assert_eq!(reply["ok"], true, "{reply}");
        Lab {
            server,
            _dirs: dirs,
            asked: 0,
        }
    }

    impl Lab {
        /// A `land` of new `files`, as the transport of a token with `caps` would ask it.
        fn land(&mut self, files: &[&str], caps: Value) -> Value {
            self.asked += 1;
            let files: Vec<Value> = files
                .iter()
                .map(|p| json!({"path": p, "content": format!("{p}\n")}))
                .collect();
            self.server
                .handle_value(json!({"id": format!("l{}", self.asked), "op": "land",
                "args": {"project": "demo", "motive": "m", "files": files},
                "identity_caps": caps}))
        }
    }

    fn caps(sub: &str, changes: u64, files: u64) -> Value {
        json!({"iss": "i", "sub": sub, "max_changes_per_hour": changes,
            "max_files_per_change": files})
    }

    #[test]
    fn a_change_over_either_cap_is_refused_and_takes_nothing() {
        let mut lab = lab();
        let big = lab.land(&["b.txt", "c.txt"], caps("bot", 1, 1));
        assert_eq!(big["error"]["code"], "QuotaExceeded", "{big}");
        let details = &big["error"]["details"];
        assert_eq!(details["reason"], "identity_limit", "{big}");
        assert_eq!(details["limit"], "max_files_per_change", "{big}");
        // The refused one did not use the hour's only change.
        let first = lab.land(&["d.txt"], caps("bot", 1, 1));
        assert_eq!(first["ok"], true, "{first}");
        let second = lab.land(&["e.txt"], caps("bot", 1, 1));
        let details = &second["error"]["details"];
        assert_eq!(details["limit"], "max_changes_per_hour", "{second}");
        assert!(details["retry_after_s"].as_u64().is_some_and(|s| s <= 3600));
        // Another identity has its own hour, and a token without caps has none.
        let other = lab.land(&["f.txt"], caps("other", 1, 1));
        assert_eq!(other["ok"], true, "{other}");
        let free = lab.land(&["g.txt", "h.txt"], Value::Null);
        assert_eq!(free["ok"], true, "{free}");
    }

    #[test]
    fn a_revert_is_one_more_change_of_the_hour() {
        let mut lab = lab();
        let first = lab.land(&["b.txt"], caps("bot", 1, 5));
        let tx = first["result"]["tx"].as_u64().unwrap();
        let revert = lab.server.handle_value(json!({"id": "r", "op": "revert",
            "args": {"project": "demo", "tx": tx, "motive": "m"},
            "identity_caps": caps("bot", 1, 5)}));
        assert_eq!(
            revert["error"]["details"]["reason"], "identity_limit",
            "{revert}"
        );
    }
}
