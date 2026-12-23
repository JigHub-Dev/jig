//! The network sections of `health`, filled by a transport outside this crate.

use std::sync::Arc;

use jig_net::dpop::Replay;
use jig_server::{CopyCaps, EngineConfig, NetExempt, NetLimits, Server};
use serde_json::{Value, json};

fn call(server: &Server, id: usize, op: &str, args: Value) -> Value {
    server.handle_value(json!({"id": format!("seam-{id}"), "op": op, "args": args}))
}

fn hosting(home: &tempfile::TempDir, work: &tempfile::TempDir) -> Arc<Server> {
    let cfg = EngineConfig::new(home.path().to_path_buf(), work.path().to_path_buf());
    let server = Server::open_hosting(cfg).unwrap();
    server.start();
    server
}

fn limits(total_gb: u64, exempt: Vec<NetExempt>) -> NetLimits {
    NetLimits {
        requests: 8,
        streams: 8,
        per_identity_requests: 2,
        per_identity_streams: 2,
        per_ip_public: 4,
        per_ip_requests: 4,
        per_ip_streams: 4,
        copies: CopyCaps::default(),
        copy_reads_per_identity: None,
        per_ip_connections: 16,
        per_org_requests: 4,
        per_org_streams: 4,
        read_units_per_min: 6000,
        projects_per_identity: 20,
        projects_quota_gb: 200,
        projects_per_org: 50,
        projects_per_org_quota_gb: 500,
        projects_total: 500,
        projects_total_quota_gb: total_gb,
        jobs: Default::default(),
        per_ip_outsider_reads: 4,
        per_ip_outsider_units: 8000,
        exempt,
    }
}

fn said(server: &Server) -> String {
    let health = call(server, 0, "health", json!({}));
    assert_eq!(health["ok"], true, "{health}");
    health["result"]["problems"].to_string()
}

#[test]
fn health_shows_what_the_transport_says_of_the_network() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    assert!(!said(&server).contains("net.limits"));

    let entry = NetExempt {
        issuers: vec!["a".into()],
        client_id: "web".into(),
        sub: "servicio".into(),
        requests: 2,
        streams: 2,
        copies: 1,
        read_units_per_min: None,
        per_org_requests: None,
        per_org_streams: None,
        projects_per_identity: 20,
        projects_quota_gb: 200,
    };
    server.set_net_limits(limits(2000, vec![entry]));
    server.set_net_issuers(vec![("a".into(), "https://i.test".into())]);
    server.note_net_identity(("a", "https://i.test"), Some("otro"), "servicio");
    let replay = Replay::default();
    let notice = replay.clock_notice();
    server.set_dpop_clock(notice.clone());
    let calm = said(&server);
    replay.set_back_for_test(&notice, 100);

    assert!(
        calm.contains("https://i.test") && calm.contains("otro"),
        "{calm}"
    );
    let now = said(&server);
    assert!(now.len() > calm.len() && now.contains("reloj"), "{now}");
}
