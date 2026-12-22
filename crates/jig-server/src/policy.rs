//! What `jigd` allows, fixed when the server opens its home: there is no moment, not even during
//! recovery, when a project is served with a more permissive value than the configured one.

use crate::usage::Intake;

/// The security settings of a server. [`crate::Server::open_with`] takes them and nothing changes them
/// afterwards.
#[derive(Debug, Clone)]
pub struct ServerPolicy {
    /// `[server] host_only` (P16 §3): no command of any project runs in this server.
    pub host_only: bool,
    /// `[server] projects_widen_filter`: whether a project's `[land]` may accept more than the
    /// server's filter does (`host_only` says no whatever this says).
    pub projects_widen_filter: bool,
    /// `[intake]`: how much new content may come in, and from where.
    pub intake: Intake,
    /// `[delegates] allow`: system users that may declare the author of a change on someone else's
    /// behalf (P3 §3.1).
    pub delegates: Vec<String>,
    /// `[server] trust_own_org_runners`: two runners of one organisation (same `responsible` within
    /// one issuer) with different keys may confirm each other. Off unless the administrator says so.
    pub trust_own_org_runners: bool,
    /// `[projects.<name>.sandbox] unconfined`: the projects whose `jig.toml` may run the resolver
    /// and the repairer with `sandbox = false`. For any other it is ignored.
    pub unconfined: std::collections::BTreeSet<String>,
}

impl Default for ServerPolicy {
    fn default() -> ServerPolicy {
        ServerPolicy {
            host_only: false,
            projects_widen_filter: true,
            intake: Intake::default(),
            delegates: Vec::new(),
            trust_own_org_runners: false,
            unconfined: Default::default(),
        }
    }
}
