//! Work a thread does for somebody who may stop wanting it: the loops over a history ask here.

// lang:file

use jig_types::tr;
use std::cell::RefCell;
use std::rc::Rc;

use jig_types::{ErrorCode, JigError};
use serde_json::json;

thread_local! {
    static STOP: RefCell<Option<Rc<dyn Fn() -> bool>>> = const { RefCell::new(None) };
}

/// Runs `work` on this thread; each [`check_stop`] in it fails once `stop` says so.
pub fn stoppable<T>(stop: impl Fn() -> bool + 'static, work: impl FnOnce() -> T) -> T {
    /// Puts back what there was, also if `work` panics: threads are reused.
    struct Restore(Option<Rc<dyn Fn() -> bool>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STOP.set(self.0.take());
        }
    }
    let _restore = Restore(STOP.replace(Some(Rc::new(stop))));
    work()
}

/// Fails when the work of this thread is no longer wanted. Never does outside [`stoppable`].
pub fn check_stop() -> Result<(), JigError> {
    let stop = STOP.with_borrow(Clone::clone);
    if !stop.is_some_and(|s| s()) {
        return Ok(());
    }
    let mut e = JigError::new(
        ErrorCode::Io,
        tr!(es: "quien lo pidió se ha ido: se deja de calcular", en: "whoever asked for it is gone: the computation stops"),
    );
    e.details = json!({"reason": "caller_gone"});
    Err(e)
}
