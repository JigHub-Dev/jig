//! Network transport (petition P5): the protocol of `docs/PROTOCOLO.md` over HTTPS (HTTP/2 and
//! HTTP/1.1, rustls), with tokens issued by someone else (RFC 9068, Ed25519, DPoP) and scopes.
//!
//! Off unless `<home>/jigd.toml` has a `[net]` table. The Unix socket is untouched: its identity is
//! still the local system's. Layout: `config` (the file), `jwt` (algorithms and keys), `jwks` (downloading a key set), `dpop`, `auth`
//! (token validation), `scope` (what a token may do), `policy` (request rewriting and status codes),
//! `http` (the server) and `audit` (`access.log`).

mod all_events;
mod anonymous;
mod audit;
mod auth;
mod config;
pub(crate) mod dpop;
#[cfg(test)]
pub(crate) mod hold;
mod http;
mod jwks;
mod jwt;
mod limit;
mod policy;
mod scope;
#[cfg(test)]
mod tests;
mod tip;

use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::Arc;

use jig_types::JigError;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

pub use audit::ACCESS_LOG;
pub use config::{Approvers, NET_CONFIG_FILE, NetConfig};
pub(crate) use config::{EntrySeen, Limits};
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

/// The longest signed result accepted.
const MAX_SIGNED_BYTES: usize = 2 * 1024 * 1024;

/// The payload of a result a runner signed: a compact JWS with its Ed25519 key in the header, which must be
/// the key its token is bound to (`jkt`).
pub(crate) fn runner_signed(
    signed: &str,
    jkt: &str,
) -> std::result::Result<serde_json::Value, String> {
    let parts = jwt::split(signed, MAX_SIGNED_BYTES).map_err(|e| e.0)?;
    if parts.header.get("alg").and_then(serde_json::Value::as_str) != Some("Ed25519") {
        return Err("se firma con Ed25519".into());
    }
    let jwk = parts.header.get("jwk").ok_or("falta jwk en la cabecera")?;
    let key = jwt::Jwk::parse(jwk).map_err(|e| e.0)?.key;
    if key.thumbprint != jkt {
        return Err("la clave no es la del token".into());
    }
    jwt::verify(
        jwt::Alg::Ed25519,
        &key,
        parts.signing_input,
        &parts.signature,
    )
    .map_err(|e| e.0)?;
    Ok(parts.payload)
}

/// Reads the network configuration (`<home>/jigd.toml`, or `explicit`). `None`: the network is off.
pub fn load_net_config(home: &Path, explicit: Option<&Path>) -> Result<Option<NetConfig>> {
    config::load(home, explicit)
}

/// The system users allowed to declare an author on the local socket (`[delegates] allow`).
pub fn load_delegates(home: &Path, explicit: Option<&Path>) -> Result<Vec<String>> {
    config::load_delegates(home, explicit)
}

/// Whether this server only hosts (`[server] host_only`): it runs no project command.
pub fn load_host_only(home: &Path, explicit: Option<&Path>) -> Result<bool> {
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

fn tls_acceptor(cert: &Path, key: &Path) -> Result<TlsAcceptor> {
    let fail = |what: &str, e: &dyn std::fmt::Display| {
        JigError::invalid(format!("configuración de red inválida: {what}: {e}"))
    };
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(|e| fail(&format!("no se pudo leer {}", cert.display()), &e))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| fail(&format!("certificado ilegible en {}", cert.display()), &e))?;
    if certs.is_empty() {
        return Err(fail(
            &format!("{} no trae ningún certificado", cert.display()),
            &"vacío",
        ));
    }
    let key = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| fail(&format!("no se pudo leer la clave {}", key.display()), &e))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| fail("versiones de TLS", &e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| fail("certificado y clave no coinciden", &e))?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn bind(addr: SocketAddr, what: &str) -> Result<TcpListener> {
    let listener = TcpListener::bind(addr)
        .map_err(|e| JigError::invalid(format!("no se pudo escuchar en {what} {addr}: {e}")))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

impl Server {
    /// Starts the network listeners in their own threads. Everything that can be wrong with the
    /// configuration (keys that cannot be read, a certificate that does not match, an address in use)
    /// is an error here, before any client is served.
    pub fn start_net(self: &Arc<Self>, cfg: NetConfig) -> Result<NetHandle> {
        let mut auth = auth::Authenticator::new(&cfg.issuers);
        auth.remember_at_most(cfg.max_dpop_proofs);
        self.copies.configure(cfg.limits.copies);
        // A second listener of the same server would leave the first one's: both see one clock.
        let _ = self.dpop_clock.set(auth.clock_notice());
        auth.check_keys(http::wall_clock_ms())
            .map_err(|e| JigError::invalid(format!("configuración de red inválida: {e}")))?;
        let access = audit::Access::open(self.home())?;
        let acceptor = cfg
            .tls
            .as_ref()
            .map(|(cert, key)| tls_acceptor(cert, key))
            .transpose()?;
        let listen = cfg.listen.map(|a| bind(a, "listen")).transpose()?;
        let listen_http = cfg
            .listen_http
            .map(|a| bind(a, "listen_http"))
            .transpose()?;
        for socket in [&listen, &listen_http].into_iter().flatten() {
            if let Ok(addr) = socket.local_addr() {
                crate::project_exec::note_listening(addr.port());
            }
        }
        let handle = NetHandle {
            listen: listen.as_ref().and_then(|l| l.local_addr().ok()),
            listen_http: listen_http.as_ref().and_then(|l| l.local_addr().ok()),
        };
        let _ = self.net_limits.set(cfg.limits.clone());
        let issuers = cfg.issuers.iter().map(|i| (i.name.clone(), i.iss.clone()));
        let _ = self.net_issuers.set(issuers.collect());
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
            auth,
            cfg,
        });
        let connections = Arc::new(Semaphore::new(shared.cfg.max_connections));
        // Every open stream and every request waits in a blocking thread: with fewer threads than
        // places, the streams would leave the requests queued behind them.
        let (requests, streams) = shared.cfg.limits.totals();
        let blocking = requests
            .saturating_add(streams)
            .saturating_add((shared.cfg.max_in_flight / 4).max(1))
            .saturating_add(64);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(blocking)
            .thread_name("jig-net")
            .enable_all()
            .build()
            .map_err(|e| JigError::internal(format!("no se pudo crear el motor de red: {e}")))?;
        std::thread::Builder::new()
            .name("jig-net-main".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let mut loops = Vec::new();
                    for (listener, tls) in [(listen, acceptor), (listen_http, None)] {
                        let Some(listener) = listener else { continue };
                        let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                            continue;
                        };
                        loops.push(tokio::spawn(http::accept_loop(
                            Arc::clone(&shared),
                            listener,
                            tls,
                            Arc::clone(&connections),
                        )));
                    }
                    for l in loops {
                        let _ = l.await;
                    }
                });
            })
            .map_err(|e| JigError::internal(format!("no se pudo arrancar la red: {e}")))?;
        Ok(handle)
    }
}
