//! Limits on processes started over content jig did not write (see `../childcaps.rs`). **Windows
//! does not apply them yet** (it takes a job object): a scope is refused, so that nothing that asks
//! for limits runs without them.

use jig_types::tr;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct ChildCaps {
    pub memory: u64,
    pub cpu_s: u64,
    pub file: u64,
    pub oom_score_adj: i32,
}

pub struct ChildScope {
    caps: ChildCaps,
}

impl ChildScope {
    pub fn new(
        _caps: ChildCaps,
        _record: &Path,
        _deadline: Instant,
    ) -> std::io::Result<ChildScope> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            tr!(es: "en Windows jig aún no puede poner límites a las órdenes sobre contenido ajeno", en: "on Windows jig cannot yet put limits on commands over content that is not yours"),
        ))
    }

    pub fn expired(&self) -> bool {
        false
    }

    pub fn caps(&self) -> ChildCaps {
        self.caps
    }

    pub fn limit(&self, _cmd: &mut Command) {}
}
