//! Whether the token of a write is still good, asked at the one place where a record enters a trunk
//! (`Store::append`, which every served trunk guards with [`Writer::admit`]).
//!
//! The check follows the request to the append, across the batch another request may lead
//! (`batch::Job::writer`). A thread that entered none is the server itself or the local socket.

use std::cell::RefCell;
use std::sync::Arc;

use jig_types::{ErrorCode, JigError};
use serde_json::json;

use crate::util::Result;

#[derive(Debug, Clone, Default)]
pub(crate) struct Writer {
    /// Over the network, whether the token is still good.
    token: Option<TokenCheck>,
}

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
        "el token dejó de valer antes de aplicar el cambio: renuévalo y repite la misma petición",
    )
    .with_details(json!({"reason": reason}))
}

/// Runs `f` as a request of the token `check` speaks for.
pub(crate) fn with_token<T>(
    check: impl Fn() -> Option<&'static str> + Send + Sync + 'static,
    f: impl FnOnce() -> T,
) -> T {
    let writer = Writer {
        token: Some(TokenCheck(Arc::new(check))),
    };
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
    pub(crate) fn current() -> Writer {
        CURRENT.with_borrow(Clone::clone)
    }

    pub(crate) fn enter(self) -> Entered {
        Entered(CURRENT.replace(self))
    }

    /// Refuses a write with a token that is no longer good.
    pub(crate) fn admit(&self) -> Result<()> {
        match self.token.as_ref().and_then(|check| (check.0)()) {
            Some(reason) => Err(lapsed(reason)),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lapsed_token_writes_nothing_and_follows_the_job() {
        let job = super::with_token(|| Some("token_expired"), super::Writer::current);
        // Outside the request the thread is the server again; what was queued keeps the token.
        assert!(super::Writer::current().admit().is_ok());
        let error = job.admit().unwrap_err();
        assert_eq!(error.code, jig_types::ErrorCode::Unauthenticated);
        assert_eq!(error.details["reason"], "token_expired");
    }
}
