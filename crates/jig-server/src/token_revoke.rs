//! `token_revoke`: refuses the tokens of a `sub` issued before a time, without waiting for them to
//! expire. Kept with the revoked runners, so backups carry it and a restore only adds.

// lang:file

use jig_types::{msg, tr};
use serde_json::{Value, json};

use jig_store::{read_revoked, write_revoked};
use jig_types::JigError;

use crate::runners::DENIED;
use crate::server::Server;
use crate::util::{Args, Result, lock, now_ms};

/// Starts a line of the revocations that is a cutoff and no runner: a control character, which no
/// `iss`, `sub` or runner id may hold.
const MARK: &str = "token\u{1e}";

/// How far ahead of this clock `before` may be: the clocks of issuer and server differ a little.
const AHEAD_S: u64 = 60;

fn line(sub: &str, before: u64) -> String {
    format!("{MARK}{before}\u{1e}{sub}")
}

/// The `(sub, before)` of a line written by [`line`].
pub(crate) fn parse_line(text: &str) -> Option<(&str, u64)> {
    let (before, sub) = text.strip_prefix(MARK)?.split_once('\u{1e}')?;
    Some((sub, before.parse().ok()?))
}

impl Server {
    pub(crate) fn token_revoke(&self, args: &Args<'_>) -> Result<Value> {
        let sub = args.str("sub")?.trim();
        if sub.is_empty() || sub.chars().any(char::is_control) {
            return Err(JigError::invalid(
                msg!(es: "'sub' inválido", en: "invalid 'sub'").get(),
            ));
        }
        let before = (args.0.get("before"))
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                JigError::invalid(
                    msg!(
                        es: "falta 'before': segundos desde 1970",
                        en: "'before' is missing: seconds since 1970"
                    )
                    .get(),
                )
            })?;
        let now_s = now_ms() / 1000;
        if before > now_s + AHEAD_S {
            return Err(JigError::invalid(
                msg!(
                    es: "'before' está en el futuro (¿milisegundos en vez de segundos?)",
                    en: "'before' is in the future (milliseconds instead of seconds?)"
                )
                .get(),
            ));
        }
        let _one = lock(&DENIED);
        let kept = read_revoked(self.home());
        // Applied also when it cannot be saved. A list that cannot be read is not written over.
        self.token_cutoffs.revoke(sub, before);
        self.token_cutoffs.prune(now_s);
        let saved = kept.and_then(|mut denied| {
            denied.retain(|l| parse_line(l).is_none());
            denied.extend(self.runners.denied());
            let cutoffs = self.token_cutoffs.entries();
            denied.extend(cutoffs.iter().map(|(sub, before)| line(sub, *before)));
            write_revoked(self.home(), &denied)
        });
        saved.map_err(|e| {
            let message = tr!(
                    es: "los tokens quedaron revocados en este servidor, pero la revocación NO se guardó y no \
                 sobrevivirá a un reinicio: {}. Arregla projects/.runners/denied y repite",
                    en: "the tokens are revoked on this server, but the revocation was NOT saved and will not survive a restart: {}. Fix projects/.runners/denied and retry",
                e.message
            );
            JigError::new(e.code, message)
                .with_details(json!({"reason": "revocation_not_saved", "applied": true}))
        })?;
        crate::history::drop_uploads_of(self.home(), sub);
        self.log_event(json!({"event": "token_revoke", "sub": sub, "before": before}));
        Ok(json!({"revoked": true, "sub": sub, "before": before}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(home: &std::path::Path, work: &std::path::Path) -> Server {
        Server::open_with(home, work, Default::default()).unwrap()
    }

    fn revoke(server: &Server, sub: &str, before: u64) -> Value {
        server.handle_value(json!({"id": "", "op": "token_revoke",
            "args": {"sub": sub, "before": before}}))
    }

    #[test]
    fn a_cutoff_survives_a_restart_and_never_moves_back() {
        let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let now = now_ms() / 1000;
        {
            let server = open(home.path(), work.path());
            assert_eq!(revoke(&server, "bot", now)["ok"], true);
            assert_eq!(revoke(&server, "bot", now - 30)["ok"], true);
        }
        let server = open(home.path(), work.path());
        assert!(server.token_cutoffs.refuses("bot", now - 1));
        assert!(!server.token_cutoffs.refuses("bot", now));
        assert!(!server.token_cutoffs.refuses("other", 0));
        assert!(server.runners.denied().is_empty(), "a cutoff is no runner");
        assert_eq!(read_revoked(home.path()).unwrap().len(), 1);
    }

    #[test]
    fn a_time_far_ahead_is_refused() {
        let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = open(home.path(), work.path());
        let reply = revoke(&server, "bot", now_ms());
        assert_eq!(reply["error"]["code"], "InvalidArgument", "{reply}");
        assert!(!server.token_cutoffs.refuses("bot", 0));
    }
}
