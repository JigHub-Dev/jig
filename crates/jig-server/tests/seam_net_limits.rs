//! `Server::set_net_limits`: the disk cap holds for a transport outside this crate.

use std::sync::Arc;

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

fn create(server: &Server, name: &str) -> Value {
    call(
        server,
        0,
        "project_create",
        json!({"project": name, "over_network": true,
               "files": [{"path": "a.txt", "content": "uno\n"}]}),
    )
}

#[test]
fn a_hosting_server_refuses_creation_past_the_total_quota() {
    let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let server = hosting(&home, &work);
    let before = create(&server, "antes");
    assert_eq!(before["ok"], true, "{before}");

    server.set_net_limits(limits(0, Vec::new()));
    let after = create(&server, "despues");
    assert_eq!(after["ok"], false, "{after}");
    assert_eq!(after["error"]["code"], "QuotaExceeded", "{after}");
    assert!(server.project("despues").is_err());
}
