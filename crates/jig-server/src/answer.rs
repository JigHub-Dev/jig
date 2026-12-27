//! What bounds the memory of the answers being sent: a `git_bundle` piece is some megabytes that
//! stay in memory until the caller has taken them, long after the turn that built them.

// lang:file

use jig_types::msg;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use jig_types::{ErrorCode, JigError};
use serde_json::json;

use crate::util::Result;

/// The most bundle pieces one server holds to be sent.
pub(crate) const PIECES: usize = 8;
/// An answer may take as long as it takes while it moves: its connection is closed when a whole
/// window passes with fewer than these bytes taken (`[net.limits] send_window_s`, `send_min_kb`).
pub(crate) const WINDOW: Duration = Duration::from_secs(60);
pub(crate) const MIN_BYTES: u64 = 16 * 1024;
const COME_BACK_S: u64 = 2;

/// The places of the pieces of one server.
#[derive(Default)]
pub(crate) struct Pieces(Arc<AtomicUsize>);

/// One of them, until it is dropped.
pub struct Piece(Arc<AtomicUsize>);

impl Pieces {
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    pub(crate) fn take(&self) -> Result<Piece> {
        if self.0.fetch_add(1, Ordering::SeqCst) < PIECES {
            return Ok(Piece(Arc::clone(&self.0)));
        }
        self.0.fetch_sub(1, Ordering::SeqCst);
        Err(JigError::new(
            ErrorCode::Busy,
            msg!(
                es: "el servidor está enviando otras descargas: espera y reintenta",
                en: "the server is sending other downloads: wait and retry"
            )
            .get(),
        )
        .with_details(json!({"reason": "bundle_busy", "retry_after_s": COME_BACK_S})))
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

thread_local! {
    /// `Some` while a transport collects what the answer of this thread holds.
    static HELD: RefCell<Option<Option<Piece>>> = const { RefCell::new(None) };
}

/// Runs a request and answers with the place its answer holds, for the transport to keep until the
/// answer has left. A transport that does not ask through this holds nothing.
pub fn collect<T>(request: impl FnOnce() -> T) -> (T, Option<Piece>) {
    HELD.set(Some(None));
    let answer = request();
    (answer, HELD.take().flatten())
}

/// Keeps `piece` with the answer of the request of this thread; with nobody to send it, it is free
/// at once.
pub(crate) fn hold(piece: Piece) {
    HELD.with_borrow_mut(|held| {
        if let Some(place) = held {
            *place = Some(piece);
        }
    });
}

#[cfg(test)]
pub(crate) mod tests;
