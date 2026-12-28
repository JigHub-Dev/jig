//! Network transport (petition P5): the protocol of `docs/PROTOCOLO.md` over HTTPS (HTTP/2 and
//! HTTP/1.1, rustls), with tokens issued by someone else (RFC 9068, Ed25519, DPoP) and scopes.
//!
//! Off unless `<home>/jigd.toml` has a `[net]` table. The Unix socket is untouched: its identity is
//! still the local system's. Layout: `config` (the file), `jwt` (algorithms and keys), `jwks` (downloading a key set), `dpop`, `auth`
//! (token validation), `scope` (what a token may do), `policy` (request rewriting and status codes),
//! `http` (the server) and `audit` (`access.log`).

// lang:file

mod all_events;
mod anonymous;
mod audit;
pub(crate) use jig_net::auth;
mod config;
pub(crate) use jig_net::dpop;
#[cfg(test)]
pub(crate) mod hold;
mod http;
use jig_net::{jwks, jwt};
use jig_types::tr;
mod limit;
mod policy;
mod scope;
#[cfg(test)]
mod tests;
mod tip;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use jig_types::JigError;
use tokio::sync::Semaphore;

pub use audit::ACCESS_LOG;
pub(crate) use config::EntrySeen;
pub use config::{Approvers, NET_CONFIG_FILE, NetConfig};
pub use config::{Exempt, Limits};
pub(crate) use config::{agent_reads_file, load_agent_reads};
pub(crate) use scope::{can_read, only_reads};

use crate::server::Server;
use crate::util::Result;

/// Whether a token's scopes let it run the verification of `project`.
pub(crate) fn runner_may(scopes: &[String], project: &str) -> bool {
    scope::permits(
        scopes,
        scope::Class::Run,
        "runner_claim",
        scope::Where::Project(project),
    )
}

/// Whether a token's scopes run every project of the server.
pub(crate) fn runner_may_all(scopes: &[String]) -> bool {
    scope::permits(
        scopes,
        scope::Class::Run,
        "runner_claim",
        scope::Where::Global,
    )
}

/// Whether a token may revoke the runners of `project` (`None`: any runner).
pub(crate) fn may_revoke_runners(scopes: &[String], project: Option<&str>) -> bool {
    let at = project.map_or(scope::Where::Global, scope::Where::Project);
    scope::permits(scopes, scope::Class::Runners, "runner_revoke", at)
}

/// Reads the network configuration (`<home>/jigd.toml`, or `explicit`). `None`: the network is off.
pub fn load_net_config(home: &Path, explicit: Option<&Path>) -> Result<Option<NetConfig>> {
    config::load(home, explicit)
}

/// The system users allowed to declare an author on the local socket (`[delegates] allow`).
pub fn load_delegates(home: &Path, explicit: Option<&Path>) -> Result<Vec<String>> {
    config::load_delegates(home, explicit)
}

/// Whether this server only hosts (`[server] host_only`, on by default when `[net]` says it is
/// reached from outside): it runs no project command.
pub fn load_host_only(home: &Path, explicit: Option<&Path>) -> Result<crate::policy::HostOnly> {
    config::load_host_only(home, explicit)
}

/// `[resolver] allow_landlock_only`: whether resolvers may run on Linux without bubblewrap.
pub fn load_allow_landlock_only(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    config::load_allow_landlock_only(home, explicit)
}

/// `[projects.<name>.sandbox] unconfined`: the projects whose `jig.toml` may turn the isolation off.
pub fn load_unconfined(
    home: &Path,
    explicit: Option<&Path>,
) -> Result<std::collections::BTreeSet<String>> {
    config::load_unconfined(home, explicit)
}

/// `[server] trust_own_org_runners`: whether runners of one organisation confirm each other.
pub fn load_trust_own_org_runners(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    config::load_trust_own_org_runners(home, explicit)
}

/// `[memory]` of `jigd.toml`; see [`crate::set_memory_limits`].
pub fn load_memory(home: &Path, explicit: Option<&Path>) -> Result<(u64, u64)> {
    config::load_memory(home, explicit)
}

/// `[auto_photos]`; a file that cannot be read has already stopped `jigd` at its start.
pub(crate) fn load_auto_photos(home: &Path, explicit: Option<&Path>) -> crate::autophoto::Tuning {
    config::load_auto_photos(home, explicit).unwrap_or_default()
}

/// `[server] shutdown_grace_s`: how long [`Server::drain`] lets what is being served finish.
pub fn load_shutdown_grace(home: &Path, explicit: Option<&Path>) -> Result<std::time::Duration> {
    config::load_shutdown_grace(home, explicit)
}

/// `[server] delete_backups_*`: what is kept of the backups of deleted projects.
pub fn load_delete_backups(
    home: &Path,
    explicit: Option<&Path>,
) -> Result<crate::lifecycle::DeleteBackups> {
    config::load_delete_backups(home, explicit)
}

/// Whether projects may widen the server's filter (`[server] projects_widen_filter`).
pub fn load_projects_widen_filter(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    config::load_projects_widen_filter(home, explicit)
}

/// The addresses the network listeners ended up on (useful when the port was 0).
#[derive(Debug, Clone, Copy)]
pub struct NetHandle {
    /// The HTTPS listener (or plain HTTP on loopback when `listen` has no certificate).
    pub listen: Option<SocketAddr>,
    /// The plain HTTP listener for a proxy.
    pub listen_http: Option<SocketAddr>,
}

impl Server {
    /// Starts the network listeners in their own threads. Everything that can be wrong with the
    /// configuration (keys that cannot be read, a certificate that does not match, an address in use)
    /// is an error here, before any client is served.
    pub fn start_net(self: &Arc<Self>, cfg: NetConfig) -> Result<NetHandle> {
        self.start_net_stoppable(cfg).map(|(handle, _)| handle)
    }

    /// Like [`Server::start_net`], with the handle that stops the listeners.
    pub(crate) fn start_net_stoppable(
        self: &Arc<Self>,
        cfg: NetConfig,
    ) -> Result<(NetHandle, jig_net::serve::NetHandle)> {
        let mut auth = auth::Authenticator::new(&cfg.issuers);
        auth.remember_at_most(cfg.max_dpop_proofs);
        auth.follow(Arc::clone(&self.token_cutoffs));
        self.copies.configure(cfg.limits.copies);
        self.reads.configure(cfg.limits.copy_reads_per_identity);
        self.set_send_pace(cfg.send_window, cfg.send_min);
        crate::draft_names::serves_network(self.home());
        // A second listener of the same server would leave the first one's: both see one clock.
        let _ = self.dpop_clock.set(auth.clock_notice());
        auth.check_keys(http::wall_clock_ms()).map_err(|e| {
            JigError::invalid(tr!(
                es: "configuración de red inválida: {e}",
                en: "invalid network configuration: {e}"))
        })?;
        let access = audit::Access::open(self.home())?;
        let _ = self.net_limits.set(cfg.limits.clone());
        let issuers = cfg.issuers.iter().map(|i| (i.name.clone(), i.iss.clone()));
        let _ = self.net_issuers.set(issuers.collect());
        let auth = Arc::new(auth);
        // Every open stream and every request waits in a blocking thread: with fewer threads than
        // places, the streams would leave the requests queued behind them.
        let (requests, streams) = cfg.limits.totals();
        let listen = jig_net::serve::ListenConfig {
            listen: cfg.listen,
            listen_http: cfg.listen_http,
            tls: cfg.tls.clone(),
            trusted_proxies: cfg.trusted_proxies.clone(),
            public_url: cfg.public_url.clone(),
            max_connections: cfg.max_connections,
            max_header_bytes: cfg.max_header_bytes,
            max_concurrent_streams: cfg.max_concurrent_streams,
            idle_timeout: cfg.idle_timeout,
            request_timeout: cfg.request_timeout,
            runner_requests: cfg.limits.requests,
            per_runner_requests: cfg.limits.per_identity_requests,
            blocking_threads: (requests.saturating_add(streams))
                .saturating_add(cfg.limits.requests)
                .saturating_add((cfg.max_in_flight / 4).max(1))
                .saturating_add(64),
        };
        let shared = Arc::new(http::Shared {
            server: Arc::clone(self),
            anon_in_flight: Arc::new(Semaphore::new((cfg.max_in_flight / 4).max(1))),
            requests: limit::Gate::new(
                cfg.limits.requests,
                cfg.limits.per_identity_requests,
                cfg.limits.per_ip_requests,
            ),
            // Fewer places for the reads than for everything, so that some are left to write.
            reads: limit::Gate::new(
                (cfg.limits.requests - cfg.limits.requests / 4).max(1),
                cfg.limits.per_identity_requests,
                usize::MAX,
            ),
            streams: limit::Gate::new(
                cfg.limits.streams,
                cfg.limits.per_identity_streams,
                cfg.limits.per_ip_streams,
            ),
            own_requests: Default::default(),
            own_streams: Default::default(),
            org_requests: Default::default(),
            org_streams: Default::default(),
            connections: Default::default(),
            ips: Default::default(),
            opens: Default::default(),
            follows: Default::default(),
            clock: http::wall_clock_ms,
            limiter: Default::default(),
            access,
            auth: Arc::clone(&auth),
            cfg,
        });
        let routes = Arc::new(http::Routes(shared));
        let serving = jig_net::serve::serve(listen, auth, Arc::clone(self), routes)?;
        let (listen, listen_http) = serving.addrs();
        for addr in [listen, listen_http].into_iter().flatten() {
            crate::project_exec::note_listening(addr.port());
        }
        let handle = NetHandle {
            listen,
            listen_http,
        };
        Ok((handle, serving))
    }
}
