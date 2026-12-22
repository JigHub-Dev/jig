//! The network section of the server's configuration: `<home>/jigd.toml` (or `--net-config <file>`).
//!
//! The network is off unless the file has a `[net]` table. Example:
//!
//! ```toml
//! [net]
//! listen = "127.0.0.1:7443"
//! tls_cert = "/etc/jig/cert.pem"
//! tls_key = "/etc/jig/key.pem"
//! public_url = "https://jigd.example.com"
//!
//! [delegates]
//! allow = ["alice"]   # system users that may `jig land --author` on the local socket
//!
//! [auth]
//! approvers = "human"
//!
//! [auth.issuers.main]
//! iss = "https://issuer.example.com"
//! audience = "https://jigd.example.com"
//! jwks = "https://issuer.example.com/jwks.json"   # or "file:///etc/jig/issuer-jwks.json"
//! algs = ["Ed25519"]
//! dpop = "required"
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jig_types::JigError;
use serde::Deserialize;

use crate::copy_slots::CopyCaps;

use super::jwks::{self, JwksUrl};
use super::jwt::Alg;
use crate::util::Result;

/// Name of the configuration file inside the jig home.
pub const NET_CONFIG_FILE: &str = "jigd.toml";

fn bad(message: impl std::fmt::Display) -> JigError {
    JigError::invalid(format!("configuración de red inválida: {message}"))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    /// What a command run inside a folder may read besides its own project: `"all"` (the default),
    /// `"own"`, or a list of project names.
    agent_reads: Option<AgentReads>,
    net: Option<NetSection>,
    #[serde(default)]
    server: ServerSection,
    #[serde(default)]
    auth: AuthSection,
    #[serde(default)]
    delegates: DelegatesSection,
    #[serde(default)]
    public: PublicSection,
    /// Read by `load_auto_gc`.
    #[serde(default)]
    #[allow(dead_code)]
    gc: crate::autogc::AutoGc,
    /// Read by `load_intake`.
    #[serde(default)]
    #[allow(dead_code)]
    intake: crate::usage::Intake,
    #[serde(default)]
    resolver: ResolverSection,
    #[serde(default)]
    projects: BTreeMap<String, ProjectSection>,
}

/// `[projects.<name>]`: what only the administrator may open for one project.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProjectSection {
    sandbox: ProjectSandbox,
}

/// `[projects.<name>.sandbox]`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProjectSandbox {
    /// `jig.toml` may turn the isolation of the resolver and the repairer off (`sandbox = false`).
    unconfined: bool,
}

/// `[resolver]` of `jigd.toml`: what the owner of the machine accepts for the agents of every project.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolverSection {
    /// Linux: run resolvers and repairers under Landlock alone when `bwrap` does not work (default
    /// false: they do not run).
    #[serde(default)]
    allow_landlock_only: bool,
}

/// `[server]`: how this server behaves, whatever any project says.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerSection {
    /// Run no command of any project (P16 §3).
    #[serde(default)]
    host_only: bool,
    /// Whether runners of one organisation confirm each other's failures (default false).
    #[serde(default)]
    trust_own_org_runners: bool,
    /// Whether a project's `[land]` may accept more than the server's filter (default true;
    /// `host_only` never lets it).
    projects_widen_filter: Option<bool>,
    /// What is kept of `backups-before-delete` (see `DeleteBackups`).
    delete_backups_keep_days: Option<u64>,
    delete_backups_max: Option<u64>,
    delete_backups_max_mb: Option<u64>,
}

/// Who may declare the author of a change on someone else's behalf (P3 §3.1) on the local socket;
/// over the network the `act_as` claim of the token says it.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegatesSection {
    #[serde(default)]
    allow: Vec<String>,
}

/// `[public]`: the limits of reading without a token (P11). A project is public only when an
/// administrator declares it (`project_access`); these numbers bound what an anonymous reader costs.
#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PublicSection {
    /// Cost units a single address may spend per minute (a small read costs 1, `diff` with `all` 60).
    rate_per_min: u32,
    /// The most units an address may have saved up.
    burst: u32,
    /// The address block (IPv4 /24, IPv6 /64) may spend this many times the budget of one address.
    subnet_factor: u32,
    /// Longest answer an anonymous request may get; a bigger one is refused with 413.
    max_response_bytes: usize,
}

impl Default for PublicSection {
    fn default() -> Self {
        PublicSection {
            rate_per_min: 1000,
            burst: 1000,
            subnet_factor: 4,
            max_response_bytes: 4 * 1024 * 1024,
        }
    }
}

/// The validated limits of anonymous reading.
#[derive(Debug, Clone, Copy)]
pub struct PublicLimits {
    pub rate_per_min: u32,
    pub burst: u32,
    pub subnet_factor: u32,
    pub max_response_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetSection {
    /// `host:port` of the HTTPS listener (HTTP/2 and HTTP/1.1 over rustls).
    listen: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    /// The URL clients use; `htu` of DPoP proofs is checked against it, not against `Host`.
    public_url: Option<String>,
    /// Which `[auth.issuers.<name>]` `jig runner login` uses; needed only with several.
    login_issuer: Option<String>,
    /// A plain HTTP listener for a TLS-terminating proxy: loopback only unless `behind_proxy`.
    listen_http: Option<String>,
    #[serde(default)]
    behind_proxy: bool,
    /// The addresses (CIDR) of the proxies whose `X-Forwarded-For` is believed.
    #[serde(default)]
    trusted_proxies: Vec<String>,
    /// `[net.limits]`: the caps per identity and per address.
    #[serde(default)]
    limits: LimitsSection,
    #[serde(default = "d_max_connections")]
    max_connections: usize,
    #[serde(default = "d_max_in_flight")]
    max_in_flight: usize,
    #[serde(default = "d_max_streams")]
    max_sse_streams: usize,
    #[serde(default = "d_max_dpop_proofs")]
    max_dpop_proofs: usize,
    #[serde(default = "d_concurrent_streams")]
    max_concurrent_streams: u32,
    #[serde(default = "d_header_bytes")]
    max_header_bytes: u32,
    #[serde(default = "d_idle")]
    idle_timeout_s: u64,
    #[serde(default = "d_request_timeout")]
    request_timeout_s: u64,
    #[serde(default = "d_keepalive")]
    sse_keepalive_s: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsSection {
    /// What one identity holds at once; by default a quarter of `max_in_flight` / `max_sse_streams`.
    per_identity_requests: Option<usize>,
    per_identity_streams: Option<usize>,
    /// Places that the identities of `[[net.limits.identity]]` cannot take; by default a quarter.
    reserve_requests: Option<usize>,
    reserve_streams: Option<usize>,
    /// Requests without a token at once from one address (IPv6: one /64).
    per_ip_public: Option<usize>,
    /// Requests and streams with a token at once from one address, outside the exceptions; by default
    /// half of the shared places.
    per_ip_requests: Option<usize>,
    per_ip_streams: Option<usize>,
    /// `project_copy` at once, in total and per person, and how long one waits for a place.
    copies: Option<usize>,
    copies_per_identity: Option<usize>,
    copy_wait_s: Option<u64>,
    /// Open connections from one address (IPv6: one /64); trusted proxies are not counted.
    per_ip_connections: Option<usize>,
    /// Requests and streams at once of all the people of one organization (the `responsible` of a
    /// token whose `responsible_kind` is `org`); by default half of the shared places.
    per_org_requests: Option<usize>,
    per_org_streams: Option<usize>,
    /// Units a minute one person may spend in heavy reads.
    read_units_per_min: Option<u32>,
    /// Projects one identity may own, made over the network without `all:admin`.
    projects_per_identity: Option<u64>,
    /// What the quotas of those projects may add up to, in GiB.
    projects_quota_gb: Option<u64>,
    /// The same two, for all the identities of one verified organization.
    projects_per_org: Option<u64>,
    projects_per_org_quota_gb: Option<u64>,
    /// The same two for the whole server, whoever owns the projects.
    projects_total: Option<u64>,
    projects_total_quota_gb: Option<u64>,
    #[serde(default)]
    identity: Vec<IdentitySection>,
}

/// One identity with its own places, told apart by what its validated token says.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentitySection {
    issuer: String,
    client_id: String,
    sub: String,
    requests: Option<usize>,
    streams: Option<usize>,
    /// `project_copy` at once when the token names no person; by default, and at most, one less than
    /// the total (at least 1).
    copies: Option<usize>,
    read_units_per_min: Option<u32>,
    per_org_requests: Option<usize>,
    per_org_streams: Option<usize>,
    projects_per_identity: Option<u64>,
    projects_quota_gb: Option<u64>,
}

/// The validated `[net.limits]`.
#[derive(Debug, Clone)]
pub(crate) struct Limits {
    /// Places shared by every identity that is not in `exempt`.
    pub requests: usize,
    pub streams: usize,
    pub per_identity_requests: usize,
    pub per_identity_streams: usize,
    pub per_ip_public: usize,
    pub per_ip_requests: usize,
    pub per_ip_streams: usize,
    pub copies: CopyCaps,
    pub per_ip_connections: usize,
    pub per_org_requests: usize,
    pub per_org_streams: usize,
    pub read_units_per_min: u32,
    pub projects_per_identity: u64,
    pub projects_quota_gb: u64,
    pub projects_per_org: u64,
    pub projects_per_org_quota_gb: u64,
    pub projects_total: u64,
    pub projects_total_quota_gb: u64,
    pub exempt: Vec<Exempt>,
}

/// An identity with its own places: it takes none of the shared ones, and no other takes its own.
#[derive(Debug, Clone)]
pub(crate) struct Exempt {
    /// The `[auth.issuers.<name>]` that carry the `iss` of the exception.
    pub issuers: Vec<String>,
    pub client_id: String,
    pub sub: String,
    pub requests: usize,
    pub streams: usize,
    pub copies: usize,
    /// Read budget and organization places of its own; `None`: it has no such limit.
    pub read_units_per_min: Option<u32>,
    pub per_org_requests: Option<usize>,
    pub per_org_streams: Option<usize>,
    /// Without one of its own, that of `[net.limits]`.
    pub projects_per_identity: u64,
    pub projects_quota_gb: u64,
}

impl Limits {
    /// Whether a token's client is that of some exception, whatever its subject: a service such as a
    /// web app also carries the tokens of the people who use it.
    pub(crate) fn lists_client(&self, issuer: &str, client_id: Option<&str>) -> bool {
        self.exempt.iter().any(|e| {
            client_id == Some(e.client_id.as_str()) && e.issuers.iter().any(|i| i == issuer)
        })
    }

    /// The exception a validated token falls under: issuer, `client_id` and `sub`, all three.
    pub(crate) fn exempt_of(
        &self,
        issuer: &str,
        client_id: Option<&str>,
        sub: &str,
    ) -> Option<&Exempt> {
        self.exempt.iter().find(|e| {
            e.sub == sub
                && client_id == Some(e.client_id.as_str())
                && e.issuers.iter().any(|i| i == issuer)
        })
    }

    /// Notes, for `jig health`, how an authenticated request compares with each exception. Only one
    /// of the exception's own `sub` says anything about a mistyped entry.
    pub(crate) fn observe(
        &self,
        seen: &mut Vec<EntrySeen>,
        (label, iss): (&str, &str),
        client_id: Option<&str>,
        sub: &str,
    ) {
        seen.resize_with(self.exempt.len(), EntrySeen::default);
        for (e, seen) in self.exempt.iter().zip(seen) {
            if e.sub != sub {
                continue;
            }
            let issuer_ok = e.issuers.iter().any(|i| i == label);
            let client_ok = client_id == Some(e.client_id.as_str());
            if issuer_ok && client_ok {
                seen.matched = true;
                continue;
            }
            if !issuer_ok {
                seen.near("issuer", iss);
            }
            if !client_ok {
                seen.near("client_id", client_id.unwrap_or("(ninguno)"));
            }
        }
    }

    /// Every place there is, shared and reserved: `(requests, streams)`.
    pub(crate) fn totals(&self) -> (usize, usize) {
        self.exempt
            .iter()
            .fold((self.requests, self.streams), |(r, s), e| {
                (r.saturating_add(e.requests), s.saturating_add(e.streams))
            })
    }
}

/// What has arrived near one exception since the server started.
#[derive(Debug, Default)]
pub(crate) struct EntrySeen {
    /// Some request matched all three fields.
    pub matched: bool,
    /// `(field, value seen)` of requests that matched only in part.
    pub near: std::collections::BTreeSet<(&'static str, String)>,
}

impl EntrySeen {
    fn near(&mut self, field: &'static str, value: &str) {
        // A few of each are enough to find a typo.
        if self.near.iter().filter(|(f, _)| *f == field).count() < 3 {
            let value = value.chars().filter(|c| !c.is_control()).take(128);
            self.near.insert((field, value.collect()));
        }
    }
}

/// A block of addresses, `10.0.0.0/8` or `::1/128`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cidr {
    addr: IpAddr,
    len: u32,
}

impl Cidr {
    fn parse(text: &str) -> Option<Cidr> {
        let (addr, len) = match text.split_once('/') {
            Some((a, l)) => (a, Some(l)),
            None => (text, None),
        };
        let addr: IpAddr = addr.parse().ok()?;
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        let len = match len {
            Some(l) => l.parse().ok()?,
            None => bits,
        };
        // A block of everything would let any client write its own address.
        (1..=bits).contains(&len).then_some(Cidr { addr, len })
    }

    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u32::from(a) ^ u32::from(b)) >> (32 - self.len) == 0,
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                (u128::from(a) ^ u128::from(b)) >> (128 - self.len) == 0
            }
            _ => false,
        }
    }
}

fn d_max_connections() -> usize {
    256
}
fn d_max_in_flight() -> usize {
    128
}
fn d_max_dpop_proofs() -> usize {
    super::dpop::MAX_REMEMBERED
}
fn d_max_streams() -> usize {
    64
}
fn d_concurrent_streams() -> u32 {
    100
}
fn d_header_bytes() -> u32 {
    32 * 1024
}
fn d_idle() -> u64 {
    60
}
fn d_request_timeout() -> u64 {
    30
}
fn d_keepalive() -> u64 {
    15
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct AuthSection {
    /// `human` (default): only an identity with an authenticated `human` claim decides approvals;
    /// `any`: an agent with `all:approve` may, never on its own change.
    approvers: Option<String>,
    #[serde(default)]
    issuers: BTreeMap<String, IssuerSection>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssuerSection {
    iss: String,
    audience: String,
    /// The key set (JWKS): `https://…` (downloaded, cached, renewed) or `file://<path>` (read from disk).
    jwks: String,
    /// PEM bundle of the certificates that vouch for the `jwks` server (default: the system's).
    jwks_ca_file: Option<PathBuf>,
    #[serde(default = "d_jwks_timeout")]
    jwks_timeout_s: u64,
    #[serde(default = "d_jwks_max")]
    jwks_max_bytes: usize,
    #[serde(default = "d_algs")]
    algs: Vec<String>,
    /// `required` (default), `optional` or `off`.
    dpop: Option<String>,
    #[serde(default = "d_dpop_algs")]
    dpop_algs: Vec<String>,
    #[serde(default = "d_dpop_window")]
    dpop_window_s: u64,
    #[serde(default = "d_typ")]
    typ: Vec<String>,
    #[serde(default = "d_lifetime")]
    max_lifetime_s: u64,
    #[serde(default = "d_leeway")]
    leeway_s: u64,
    #[serde(default = "d_scope_claim")]
    scope_claim: String,
    #[serde(default = "d_true")]
    require_client_id: bool,
    #[serde(default = "d_cache")]
    jwks_cache_s: u64,
    #[serde(default = "d_refresh")]
    jwks_min_refresh_s: u64,
    revoked_file: Option<PathBuf>,
    #[serde(default = "d_token_bytes")]
    max_token_bytes: usize,
}

fn d_algs() -> Vec<String> {
    vec!["Ed25519".into()]
}
fn d_dpop_algs() -> Vec<String> {
    vec!["Ed25519".into(), "ES256".into()]
}
fn d_dpop_window() -> u64 {
    60
}
fn d_typ() -> Vec<String> {
    vec!["at+jwt".into()]
}
fn d_lifetime() -> u64 {
    300
}
fn d_leeway() -> u64 {
    5
}
fn d_scope_claim() -> String {
    "scope".into()
}
fn d_true() -> bool {
    true
}
fn d_cache() -> u64 {
    300
}
fn d_refresh() -> u64 {
    10
}
fn d_jwks_timeout() -> u64 {
    5
}
fn d_jwks_max() -> usize {
    256 * 1024
}
fn d_token_bytes() -> usize {
    8192
}

/// Whether DPoP proofs are demanded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DpopMode {
    /// Every token must be bound to a key and every request carry its proof.
    Required,
    /// A token with `cnf.jkt` needs its proof; one without is accepted as a bearer token.
    Optional,
    /// Proofs are not looked at (a token that carries `cnf.jkt` is still refused as a bearer token).
    Off,
}

/// Where an issuer's keys come from.
#[derive(Debug, Clone)]
pub(crate) enum KeySource {
    JwksFile(PathBuf),
    /// Downloaded over HTTPS, cached, renewed.
    JwksUrl(JwksUrl),
}

#[derive(Debug, Clone)]
pub(crate) struct IssuerConfig {
    pub name: String,
    pub iss: String,
    pub audience: String,
    pub source: KeySource,
    pub algs: Vec<Alg>,
    pub dpop: DpopMode,
    pub dpop_algs: Vec<Alg>,
    pub dpop_window_s: u64,
    pub typ: Vec<String>,
    pub max_lifetime_s: u64,
    pub leeway_s: u64,
    pub scope_claim: String,
    pub require_client_id: bool,
    pub jwks_cache_s: u64,
    pub jwks_min_refresh_s: u64,
    pub revoked_file: Option<PathBuf>,
    pub max_token_bytes: usize,
}

/// Who may decide approvals over the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Approvers {
    /// Only an identity whose token names a `human` (rule F5, the default).
    Human,
    /// Any identity with `all:approve`, never the author of the change.
    Any,
}

/// The validated network configuration.
#[derive(Debug, Clone)]
pub struct NetConfig {
    pub listen: Option<SocketAddr>,
    pub tls: Option<(PathBuf, PathBuf)>,
    pub listen_http: Option<SocketAddr>,
    pub public_url: String,
    pub max_connections: usize,
    pub max_in_flight: usize,
    pub max_sse_streams: usize,
    pub max_dpop_proofs: usize,
    pub max_concurrent_streams: u32,
    pub max_header_bytes: u32,
    pub idle_timeout: Duration,
    pub request_timeout: Duration,
    pub sse_keepalive: Duration,
    pub approvers: Approvers,
    /// Connections from these write the client's address in `X-Forwarded-For`; empty without
    /// `behind_proxy`.
    pub(crate) trusted_proxies: Vec<Cidr>,
    pub(crate) limits: Limits,
    pub public: PublicLimits,
    pub(crate) issuers: Vec<IssuerConfig>,
    /// The `iss` that `GET /v1/auth-info` tells a client to log in with.
    pub(crate) login_issuer: Option<String>,
}

fn resolve(base: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base.join(path)
    }
}

fn parse_addr(what: &str, text: &str) -> Result<SocketAddr> {
    text.parse().map_err(|_| {
        bad(format!(
            "{what} = \"{text}\" no es una dirección host:puerto"
        ))
    })
}

fn parse_algs(what: &str, names: &[String]) -> Result<Vec<Alg>> {
    if names.is_empty() {
        return Err(bad(format!("{what}: la lista de algoritmos está vacía")));
    }
    names
        .iter()
        .map(|name| {
            Alg::from_name(name).ok_or_else(|| {
                bad(format!(
                    "{what}: el algoritmo \"{name}\" no tiene verificador compilado (hay: Ed25519, EdDSA, ES256, RS256); `none` nunca se acepta"
                ))
            })
        })
        .collect()
}

/// Reads `<home>/jigd.toml` (or `explicit`). `Ok(None)` when there is no file or it has no `[net]`
/// table: the network stays off and nothing changes for current clients.
pub fn load(home: &Path, explicit: Option<&Path>) -> Result<Option<NetConfig>> {
    let path = explicit.map_or_else(|| home.join(NET_CONFIG_FILE), Path::to_path_buf);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(None);
        }
        Err(e) => return Err(bad(format!("no se pudo leer {}: {e}", path.display()))),
    };
    let base = path.parent().unwrap_or(Path::new("."));
    parse(&text, base)
}

/// The system users `[delegates] allow` lists in `<home>/jigd.toml` (or `explicit`); none when there is
/// no file.
pub fn load_delegates(home: &Path, explicit: Option<&Path>) -> Result<Vec<String>> {
    let path = explicit.map_or_else(|| home.join(NET_CONFIG_FILE), Path::to_path_buf);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(bad(format!("no se pudo leer {}: {e}", path.display()))),
    };
    let file: FileConfig = toml::from_str(&text).map_err(|e| bad(e.message()))?;
    Ok(file.delegates.allow)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum AgentReads {
    /// `"all"` or `"own"`.
    Word(String),
    Projects(Vec<String>),
}

impl AgentReads {
    /// Another project than the caller's.
    pub(crate) fn allows(&self, project: &str) -> bool {
        match self {
            AgentReads::Word(word) => word == "all",
            AgentReads::Projects(names) => names.iter().any(|n| n == project),
        }
    }

    /// Another agent's folder, which belongs to `project`.
    pub(crate) fn allows_folder(&self, project: &str) -> bool {
        self.allows(project)
    }
}

/// The file `agent_reads` comes from: `explicit` (`--net-config`), or `<home>/jigd.toml`.
pub(crate) fn agent_reads_file(home: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    // The home of a server's clones is `<the person's>/remotes/<server>`: the setting is the person's.
    let home = match home.parent() {
        Some(remotes) if remotes.file_name().is_some_and(|n| n == "remotes") => {
            remotes.parent().unwrap_or(home)
        }
        _ => home,
    };
    home.join(NET_CONFIG_FILE)
}

/// `agent_reads` of [`agent_reads_file`], read each time so that a change counts at once. A file that
/// cannot be understood, or an `explicit` one that is not there, allows only the caller's own.
pub(crate) fn load_agent_reads(home: &Path, explicit: Option<&Path>) -> AgentReads {
    let all = AgentReads::Word("all".into());
    match std::fs::read_to_string(agent_reads_file(home, explicit)) {
        Ok(text) => toml::from_str::<FileConfig>(&text).map_or_else(
            |_| AgentReads::Word("own".into()),
            |file| file.agent_reads.unwrap_or(all),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => all,
        Err(_) => AgentReads::Word("own".into()),
    }
}

/// `[server] host_only` of `jigd.toml` (or of `explicit`); `false` without the file.
pub(crate) fn load_host_only(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    Ok(load_server_section(home, explicit)?.host_only)
}

/// `[server] trust_own_org_runners` of `jigd.toml`; `false` without it.
pub(crate) fn load_trust_own_org_runners(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    Ok(load_server_section(home, explicit)?.trust_own_org_runners)
}

/// `[server] projects_widen_filter` of `jigd.toml`; `true` without it.
pub(crate) fn load_projects_widen_filter(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    let server = load_server_section(home, explicit)?;
    Ok(server.projects_widen_filter.unwrap_or(true))
}

/// `[server] delete_backups_*` of `jigd.toml`; the defaults without them.
pub(crate) fn load_delete_backups(
    home: &Path,
    explicit: Option<&Path>,
) -> Result<crate::lifecycle::DeleteBackups> {
    let server = load_server_section(home, explicit)?;
    let default = crate::lifecycle::DeleteBackups::default();
    Ok(crate::lifecycle::DeleteBackups {
        keep_days: server.delete_backups_keep_days.unwrap_or(default.keep_days),
        max: server.delete_backups_max.unwrap_or(default.max),
        max_mb: server.delete_backups_max_mb.unwrap_or(default.max_mb),
    })
}

/// `[resolver] allow_landlock_only` of `jigd.toml`; `false` without it.
pub(crate) fn load_allow_landlock_only(home: &Path, explicit: Option<&Path>) -> Result<bool> {
    Ok(load_file(home, explicit)?.resolver.allow_landlock_only)
}

/// The projects whose `[projects.<name>.sandbox]` of `jigd.toml` says `unconfined = true`.
pub(crate) fn load_unconfined(home: &Path, explicit: Option<&Path>) -> Result<BTreeSet<String>> {
    Ok(load_file(home, explicit)?
        .projects
        .into_iter()
        .filter(|(_, p)| p.sandbox.unconfined)
        .map(|(name, _)| name)
        .collect())
}

fn load_server_section(home: &Path, explicit: Option<&Path>) -> Result<ServerSection> {
    Ok(load_file(home, explicit)?.server)
}

/// The whole file; an empty one when there is none and none was named.
fn load_file(home: &Path, explicit: Option<&Path>) -> Result<FileConfig> {
    let path = explicit.map_or_else(|| home.join(NET_CONFIG_FILE), Path::to_path_buf);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => String::new(),
        Err(e) => return Err(bad(format!("no se pudo leer {}: {e}", path.display()))),
    };
    toml::from_str(&text).map_err(|e| bad(e.message()))
}

pub(crate) fn parse(text: &str, base: &Path) -> Result<Option<NetConfig>> {
    let file: FileConfig = toml::from_str(text).map_err(|e| bad(e.message()))?;
    let Some(net) = file.net else {
        return Ok(None);
    };
    let listen = net
        .listen
        .as_deref()
        .map(|t| parse_addr("listen", t))
        .transpose()?;
    let listen_http = net
        .listen_http
        .as_deref()
        .map(|t| parse_addr("listen_http", t))
        .transpose()?;
    if listen.is_none() && listen_http.is_none() {
        return Err(bad("[net] necesita listen o listen_http"));
    }
    let tls = match (net.tls_cert, net.tls_key) {
        (Some(c), Some(k)) => Some((resolve(base, c), resolve(base, k))),
        (None, None) => None,
        _ => return Err(bad("tls_cert y tls_key van juntos")),
    };
    if let Some(addr) = listen
        && tls.is_none()
        && !addr.ip().is_loopback()
    {
        return Err(bad(format!(
            "listen = \"{addr}\" sin TLS: fuera de 127.0.0.1 hace falta tls_cert y tls_key (o usa listen_http detrás de un proxy con behind_proxy = true)"
        )));
    }
    if let Some(addr) = listen_http
        && !addr.ip().is_loopback()
        && !net.behind_proxy
    {
        return Err(bad(format!(
            "listen_http = \"{addr}\" sin TLS fuera de 127.0.0.1: solo se admite con behind_proxy = true, detrás de un proxy que termine TLS"
        )));
    }
    if !net.trusted_proxies.is_empty() && !net.behind_proxy {
        return Err(bad(
            "trusted_proxies solo tiene sentido con behind_proxy = true",
        ));
    }
    if net.behind_proxy
        && net.trusted_proxies.is_empty()
        && listen_http.is_some_and(|a| !a.ip().is_loopback())
    {
        return Err(bad(
            "behind_proxy con listen_http fuera de 127.0.0.1 necesita trusted_proxies = [\"<ip del proxy>/32\"]",
        ));
    }
    let proxies = if net.behind_proxy && net.trusted_proxies.is_empty() {
        vec!["127.0.0.0/8".to_string(), "::1/128".to_string()]
    } else {
        net.trusted_proxies.clone()
    };
    let trusted_proxies = proxies
        .iter()
        .map(|t| {
            Cidr::parse(t).ok_or_else(|| {
                bad(format!(
                    "trusted_proxies: \"{t}\" no es una dirección o un bloque CIDR (ni /0)"
                ))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let public_url = match net.public_url {
        Some(url) => {
            if !url.starts_with("https://") && !url.starts_with("http://") {
                return Err(bad("public_url debe empezar por https:// (o http://)"));
            }
            url.trim_end_matches('/').to_string()
        }
        None => {
            let (scheme, addr) = match (listen, tls.is_some()) {
                (Some(addr), true) => ("https", addr),
                (Some(addr), false) => ("http", addr),
                (None, _) => ("http", listen_http.expect("listen_http is set")),
            };
            format!("{scheme}://{addr}")
        }
    };
    let approvers = match file.auth.approvers.as_deref() {
        None | Some("human") => Approvers::Human,
        Some("any") => Approvers::Any,
        Some(other) => {
            return Err(bad(format!(
                "[auth] approvers = \"{other}\": debe ser \"human\" o \"any\""
            )));
        }
    };
    if file.auth.issuers.is_empty() {
        return Err(bad(
            "la red está activada pero no hay ningún emisor: añade [auth.issuers.<nombre>]",
        ));
    }
    let mut issuers = Vec::new();
    let auth_issuers = file.auth.issuers;
    for (name, i) in auth_issuers {
        let what = format!("[auth.issuers.{name}]");
        let source = if let Some(path) = i.jwks.strip_prefix("file://") {
            if path.is_empty() {
                return Err(bad(format!("{what}: jwks = \"file://\" no trae una ruta")));
            }
            KeySource::JwksFile(resolve(base, PathBuf::from(path)))
        } else if i.jwks.starts_with("https://") {
            jwks::check_url(&i.jwks).map_err(|e| bad(format!("{what}: jwks: {e}")))?;
            if i.jwks_timeout_s == 0 || i.jwks_max_bytes == 0 {
                return Err(bad(format!(
                    "{what}: jwks_timeout_s y jwks_max_bytes deben ser mayores que 0"
                )));
            }
            KeySource::JwksUrl(JwksUrl {
                url: i.jwks.clone(),
                ca_file: i.jwks_ca_file.clone().map(|p| resolve(base, p)),
                timeout: Duration::from_secs(i.jwks_timeout_s),
                max_bytes: i.jwks_max_bytes,
            })
        } else {
            return Err(bad(format!(
                "{what}: jwks debe ser una URL https:// o file://<ruta>"
            )));
        };
        if i.jwks_ca_file.is_some() && !matches!(source, KeySource::JwksUrl(_)) {
            return Err(bad(format!(
                "{what}: jwks_ca_file solo tiene sentido con jwks = \"https://…\""
            )));
        }
        if i.iss.is_empty() || i.audience.is_empty() {
            return Err(bad(format!(
                "{what}: iss y audience no pueden estar vacíos"
            )));
        }
        let dpop = match i.dpop.as_deref() {
            None | Some("required") => DpopMode::Required,
            Some("optional") => DpopMode::Optional,
            Some("off") => DpopMode::Off,
            Some(other) => {
                return Err(bad(format!(
                    "{what}: dpop = \"{other}\" debe ser required, optional u off"
                )));
            }
        };
        if i.max_lifetime_s == 0 || i.dpop_window_s == 0 {
            return Err(bad(format!(
                "{what}: max_lifetime_s y dpop_window_s deben ser mayores que 0"
            )));
        }
        issuers.push(IssuerConfig {
            algs: parse_algs(&format!("{what} algs"), &i.algs)?,
            dpop_algs: parse_algs(&format!("{what} dpop_algs"), &i.dpop_algs)?,
            name,
            iss: i.iss,
            audience: i.audience,
            source,
            dpop,
            dpop_window_s: i.dpop_window_s,
            typ: i.typ.iter().map(|t| normalize_typ(t)).collect(),
            max_lifetime_s: i.max_lifetime_s,
            leeway_s: i.leeway_s,
            scope_claim: i.scope_claim,
            require_client_id: i.require_client_id,
            jwks_cache_s: i.jwks_cache_s,
            jwks_min_refresh_s: i.jwks_min_refresh_s,
            revoked_file: i.revoked_file.map(|p| resolve(base, p)),
            max_token_bytes: i.max_token_bytes,
        });
    }
    let login_issuer = match &net.login_issuer {
        Some(name) => Some(
            issuers
                .iter()
                .find(|i| &i.name == name)
                .ok_or_else(|| bad(format!("login_issuer: no hay [auth.issuers.{name}]")))?
                .iss
                .clone(),
        ),
        None if issuers.len() == 1 => Some(issuers[0].iss.clone()),
        None => None,
    };
    let max_connections = net.max_connections.max(1);
    let max_in_flight = net.max_in_flight.max(1);
    let max_sse_streams = net.max_sse_streams.max(1);
    let limits = limits_of(
        net.limits,
        &issuers,
        max_in_flight,
        max_sse_streams,
        max_connections,
    )?;
    Ok(Some(NetConfig {
        login_issuer,
        listen,
        tls,
        listen_http,
        public_url,
        max_connections,
        max_in_flight,
        max_sse_streams,
        max_dpop_proofs: net.max_dpop_proofs.max(1),
        max_concurrent_streams: net.max_concurrent_streams.max(1),
        max_header_bytes: net.max_header_bytes.max(1024),
        idle_timeout: Duration::from_secs(net.idle_timeout_s.max(1)),
        request_timeout: Duration::from_secs(net.request_timeout_s.max(1)),
        sse_keepalive: Duration::from_secs(net.sse_keepalive_s.max(1)),
        approvers,
        trusted_proxies,
        limits,
        public: PublicLimits {
            rate_per_min: file.public.rate_per_min.max(1),
            burst: file.public.burst.max(1),
            subnet_factor: file.public.subnet_factor.max(1),
            max_response_bytes: file.public.max_response_bytes.max(1024),
        },
        issuers,
    }))
}

/// The longest `copy_wait_s`: a request waiting holds its place and a thread.
const MAX_COPY_WAIT_S: u64 = 60;

/// The places of `[net.limits]`. With exceptions, each one has its own and the rest share what is
/// left of the total, never less than the reserve: neither side can leave the other out.
fn limits_of(
    section: LimitsSection,
    issuers: &[IssuerConfig],
    max_in_flight: usize,
    max_sse_streams: usize,
    max_connections: usize,
) -> Result<Limits> {
    let quarter = |total: usize| (total / 4).max(1);
    let per_identity_requests = section
        .per_identity_requests
        .unwrap_or_else(|| quarter(max_in_flight))
        .max(1);
    let per_identity_streams = section
        .per_identity_streams
        .unwrap_or_else(|| quarter(max_sse_streams))
        .max(1);
    let reserve_requests = section
        .reserve_requests
        .unwrap_or_else(|| quarter(max_in_flight))
        .max(1);
    let reserve_streams = section
        .reserve_streams
        .unwrap_or_else(|| quarter(max_sse_streams))
        .max(1);
    let defaults = CopyCaps::default();
    // A cap of zero would refuse every copy: it is said, not raised behind the administrator's back.
    let cap = |value: Option<usize>, key: &str, default: usize| match value {
        Some(0) => Err(bad(format!("{key} no puede ser 0"))),
        other => Ok(other.unwrap_or(default)),
    };
    let copies = CopyCaps {
        total: cap(section.copies, "[net.limits] copies", defaults.total)?,
        per_identity: cap(
            section.copies_per_identity,
            "[net.limits] copies_per_identity",
            defaults.per_identity,
        )?,
        wait: section.copy_wait_s.map_or(defaults.wait, |s| {
            Duration::from_secs(s.min(MAX_COPY_WAIT_S))
        }),
    };
    // A service leaves a place for the others (unless there is only one in all).
    let service_copies = copies.total.saturating_sub(1).max(1);
    let projects_per_identity = section.projects_per_identity.unwrap_or(20);
    let projects_quota_gb = section.projects_quota_gb.unwrap_or(200);
    let mut exempt: Vec<Exempt> = Vec::new();
    for i in section.identity {
        let names: Vec<String> = issuers
            .iter()
            .filter(|c| c.iss == i.issuer)
            .map(|c| c.name.clone())
            .collect();
        if names.is_empty() {
            return Err(bad(format!(
                "[[net.limits.identity]]: ningún [auth.issuers.*] tiene iss = \"{}\"",
                i.issuer
            )));
        }
        if i.client_id.is_empty() || i.sub.is_empty() {
            return Err(bad(
                "[[net.limits.identity]]: client_id y sub no pueden estar vacíos",
            ));
        }
        if exempt
            .iter()
            .any(|e| e.sub == i.sub && e.client_id == i.client_id && e.issuers == names)
        {
            return Err(bad(format!(
                "[[net.limits.identity]]: {} está dos veces",
                i.sub
            )));
        }
        exempt.push(Exempt {
            issuers: names,
            client_id: i.client_id,
            sub: i.sub,
            requests: i.requests.unwrap_or(per_identity_requests).max(1),
            streams: i.streams.unwrap_or(per_identity_streams).max(1),
            copies: cap(i.copies, "[[net.limits.identity]] copies", service_copies)?
                .min(service_copies),
            read_units_per_min: i.read_units_per_min.map(|n| n.max(1)),
            per_org_requests: i.per_org_requests.map(|n| n.max(1)),
            per_org_streams: i.per_org_streams.map(|n| n.max(1)),
            projects_per_identity: i.projects_per_identity.unwrap_or(projects_per_identity),
            projects_quota_gb: i.projects_quota_gb.unwrap_or(projects_quota_gb),
        });
    }
    // A stream holds its connection: half of those stay for everything else.
    let most_streams = (max_connections / 2).max(1);
    let (requests, streams) = if exempt.is_empty() {
        (max_in_flight, max_sse_streams.min(most_streams))
    } else {
        let (own_requests, own_streams) = exempt.iter().fold((0usize, 0usize), |(r, s), e| {
            (r.saturating_add(e.requests), s.saturating_add(e.streams))
        });
        let requests = max_in_flight
            .saturating_sub(own_requests)
            .max(reserve_requests);
        let streams = max_sse_streams
            .saturating_sub(own_streams)
            .max(reserve_streams);
        let all = own_streams.saturating_add(streams);
        if all > most_streams {
            return Err(bad(format!(
                "los flujos de [net.limits] suman {all}: sube max_connections a {} o más",
                all.saturating_mul(2)
            )));
        }
        (requests, streams)
    };
    Ok(Limits {
        copies,
        requests,
        streams,
        per_identity_requests,
        per_identity_streams,
        per_ip_public: section.per_ip_public.unwrap_or(16).max(1),
        per_ip_requests: section.per_ip_requests.unwrap_or(requests / 2).max(1),
        per_ip_streams: section.per_ip_streams.unwrap_or(streams / 2).max(1),
        per_ip_connections: section
            .per_ip_connections
            .unwrap_or_else(|| (max_connections / 4).max(16).min(max_connections))
            .max(1),
        per_org_requests: section.per_org_requests.unwrap_or(requests / 2).max(1),
        per_org_streams: section.per_org_streams.unwrap_or(streams / 2).max(1),
        read_units_per_min: section.read_units_per_min.unwrap_or(6000).max(1),
        projects_per_identity,
        projects_quota_gb,
        projects_per_org: section.projects_per_org.unwrap_or(50),
        projects_per_org_quota_gb: section.projects_per_org_quota_gb.unwrap_or(500),
        projects_total: section.projects_total.unwrap_or(500),
        projects_total_quota_gb: section.projects_total_quota_gb.unwrap_or(2000),
        exempt,
    })
}

/// `typ` values compare without the optional `application/` prefix and without case (RFC 9068 §2.1).
pub(crate) fn normalize_typ(typ: &str) -> String {
    let lower = typ.to_ascii_lowercase();
    lower
        .strip_prefix("application/")
        .map_or(lower.clone(), str::to_string)
}

#[cfg(test)]
mod agent_reads_tests {
    use super::{AgentReads, load_agent_reads, load_allow_landlock_only};

    #[test]
    fn the_home_of_a_servers_clones_reads_the_persons_setting() {
        let dir = tempfile::tempdir().unwrap();
        let clone = dir.path().join("remotes/host:1");
        std::fs::create_dir_all(&clone).unwrap();
        std::fs::write(dir.path().join("jigd.toml"), "agent_reads = \"own\"\n").unwrap();
        assert_eq!(
            load_agent_reads(&clone, None),
            AgentReads::Word("own".into())
        );
        assert_eq!(
            load_agent_reads(dir.path(), None),
            AgentReads::Word("own".into())
        );
    }

    #[test]
    fn landlock_alone_is_off_until_jigd_toml_says_so() {
        let home = tempfile::tempdir().unwrap();
        assert!(!load_allow_landlock_only(home.path(), None).unwrap());
        let file = home.path().join("jigd.toml");
        std::fs::write(&file, "[resolver]\nallow_landlock_only = true\n").unwrap();
        assert!(load_allow_landlock_only(home.path(), None).unwrap());
        std::fs::write(&file, "[resolver]\nallow_landlock = true\n").unwrap();
        assert!(load_allow_landlock_only(home.path(), None).is_err());
    }

    #[test]
    fn only_the_projects_jigd_toml_names_may_run_unconfined() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            super::load_unconfined(home.path(), None)
                .unwrap()
                .is_empty()
        );
        let file = home.path().join("jigd.toml");
        std::fs::write(
            &file,
            "[projects.a.sandbox]\nunconfined = true\n[projects.b.sandbox]\nunconfined = false\n",
        )
        .unwrap();
        let found = super::load_unconfined(home.path(), None).unwrap();
        assert_eq!(found.into_iter().collect::<Vec<_>>(), ["a"]);
        std::fs::write(&file, "[projects.a.sandbox]\nunconfine = true\n").unwrap();
        assert!(super::load_unconfined(home.path(), None).is_err());
    }

    #[test]
    fn an_explicit_net_config_is_where_agent_reads_comes_from() {
        let home = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let file = other.path().join("net.toml");
        std::fs::write(&file, "agent_reads = \"own\"\n").unwrap();
        std::fs::write(home.path().join("jigd.toml"), "agent_reads = \"all\"\n").unwrap();
        let own = AgentReads::Word("own".into());
        assert_eq!(load_agent_reads(home.path(), Some(&file)), own);
        let missing = other.path().join("missing.toml");
        assert_eq!(load_agent_reads(home.path(), Some(&missing)), own);
    }
}
