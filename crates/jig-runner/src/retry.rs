//! How long a client goes on asking a server that is restarting: the same request, with the same
//! id, so that nothing is done twice.

use std::time::{Duration, Instant};

use serde_json::Value;

/// The wait in all, unless `JIG_RETRY_S` says another (0: no long wait).
const BUDGET: Duration = Duration::from_secs(120);
/// What is left after the server's own grace for it to end and start again.
const MARGIN: Duration = Duration::from_secs(30);
/// No server is waited for longer than this, whatever grace it says.
const MAX_GRACE: Duration = Duration::from_secs(24 * 3600);
/// The longest wait between two attempts.
const MAX_PAUSE: Duration = Duration::from_secs(10);

/// How long in all a restarting server is waited for.
/// `grace` is what a stopping server said it gives what is in flight: it is waited for that long.
pub fn restart_budget(grace: Option<Duration>) -> Duration {
    budget(
        std::env::var("JIG_RETRY_S")
            .ok()
            .and_then(|s| s.parse().ok()),
        grace,
    )
}

fn budget(configured: Option<u64>, grace: Option<Duration>) -> Duration {
    let own = || grace.map_or(BUDGET, |g| BUDGET.max(g.min(MAX_GRACE) + MARGIN));
    configured.map_or_else(own, Duration::from_secs)
}

/// The grace a server that is stopping says it gives (`[server] shutdown_grace_s`).
pub fn grace(reply: &Value) -> Option<Duration> {
    shutting_down(reply)?;
    reply["error"]["details"]["grace_s"]
        .as_u64()
        .map(Duration::from_secs)
}

/// Until when a restarting server is asked again, kept across the attempts of one request.
#[derive(Default)]
pub struct Wait {
    until: Option<Instant>,
    graced: bool,
}

impl Wait {
    /// Notes an attempt that found the server restarting; `grace` is what it said, if anything.
    /// The wait is set once, and once more when the server first says its grace. Returns the
    /// budget when the wait begins with this call.
    pub fn restarting(&mut self, grace: Option<Duration>) -> Option<Duration> {
        let first = self.until.is_none();
        if !first && (self.graced || grace.is_none()) {
            return None;
        }
        let budget = restart_budget(grace);
        if budget.is_zero() {
            return None;
        }
        self.until = self.until.max(Some(Instant::now() + budget));
        self.graced = grace.is_some();
        first.then_some(budget)
    }

    /// The end of the wait, once one has begun.
    pub fn until(&self) -> Option<Instant> {
        self.until
    }
}

/// The wait `reply` asks for, when it is a server saying it is stopping.
pub fn shutting_down(reply: &Value) -> Option<Duration> {
    let details = &reply["error"]["details"];
    (details["reason"] == "shutting_down")
        .then(|| Duration::from_secs(details["retry_after_s"].as_u64().unwrap_or(1)))
}

/// Whether `reply` says the token expired before the write was applied: nothing entered, and the
/// same request goes again with a renewed one.
pub fn token_expired(reply: &Value) -> bool {
    reply["ok"] != true && reply["error"]["details"]["reason"] == "token_expired"
}

/// Whether the server turned down the token itself, and not for being expired: revoked, or no longer
/// taken for a reason it does not say. Nothing of the request was applied.
pub fn token_rejected(status: u16, reply: &Value) -> bool {
    status == 401
        && reply["ok"] != true
        && reply["error"]["code"] == "Unauthenticated"
        && !token_expired(reply)
}

/// The most times one request renews an expired token: a server slower than a token lives would
/// otherwise be asked for ever.
pub const MAX_RENEWALS: u32 = 3;

/// The wait before the next attempt after `attempt` of them: it doubles from 250 ms up to 10 s,
/// and is never under what the server asked for.
pub fn pause(attempt: u32, asked: Option<Duration>) -> Duration {
    let own = Duration::from_millis(250 << attempt.saturating_sub(1).min(6)).min(MAX_PAUSE);
    asked.map_or(own, |a| own.max(a.min(MAX_PAUSE)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_server_that_says_its_grace_is_waited_for_that_long_and_more() {
        let secs = Duration::from_secs;
        assert_eq!(budget(None, None), secs(120));
        assert_eq!(budget(None, Some(secs(30))), secs(120));
        assert_eq!(budget(None, Some(secs(600))), secs(630));
        assert_eq!(budget(Some(5), Some(secs(600))), secs(5));
        let reply = json!({"error": {"details": {"reason": "shutting_down", "grace_s": 600}}});
        assert_eq!(grace(&reply), Some(secs(600)));
        assert_eq!(
            grace(&json!({"error": {"details": {"grace_s": 600}}})),
            None
        );
    }

    #[test]
    fn the_pause_grows_and_honors_what_the_server_asked() {
        assert_eq!(pause(1, None), Duration::from_millis(250));
        assert_eq!(pause(3, None), Duration::from_secs(1));
        assert_eq!(pause(40, None), MAX_PAUSE);
        assert_eq!(
            pause(1, Some(Duration::from_secs(2))),
            Duration::from_secs(2)
        );
        let reply = json!({"error": {"details": {"reason": "shutting_down", "retry_after_s": 2}}});
        assert_eq!(shutting_down(&reply), Some(Duration::from_secs(2)));
        assert_eq!(shutting_down(&json!({"ok": true})), None);
        let lapsed = json!({"ok": false, "error": {"details": {"reason": "token_expired"}}});
        assert!(token_expired(&lapsed));
        assert!(!token_expired(&reply));
    }
}
