//! The runner side of the protocol: who a runner is, what it may ask, and the shape of each answer. The
//! program that owns the queue implements [`RunnerHost`]; [`answer`] is the one reading of the requests and
//! the one writing of the answers, for the socket and for the network.

// lang:file

use jig_types::{msg, tr};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use jig_types::{ErrorCode, JigError, Manifest};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::jwt;

/// The longest signed result accepted.
const MAX_SIGNED_BYTES: usize = 2 * 1024 * 1024;

/// The operations of a runner, as `POST /v1/<op>`.
pub const OPERATIONS: [&str; 5] = [
    "runner_claim",
    "runner_heartbeat",
    "job_tree",
    "blob_get",
    "runner_result",
];

/// Who a runner is, as its verified token says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerId {
    /// The `iss` of its token.
    pub issuer: String,
    pub sub: String,
    /// The thumbprint of the key the token is bound to; results are signed with it.
    pub jkt: Option<String>,
    /// Opaque, already checked against the issuer: compared, never read.
    pub group: Option<String>,
    pub name: Option<String>,
    pub human: Option<String>,
    pub human_id: Option<String>,
    /// Whose it is (`responsible` and its kind), to tell apart two runners of one owner.
    pub responsible: Option<String>,
    pub responsible_kind: Option<String>,
    pub scopes: Vec<String>,
}

impl RunnerId {
    /// Reads what a transport writes of a runner (the `runner` object of a request). `Forbidden` when it
    /// names nobody.
    pub fn from_value(who: &Value) -> Result<RunnerId, JigError> {
        let text = |v: &Value| v.as_str().map(str::to_string);
        let sub = who["sub"]
            .as_str()
            .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
            .ok_or_else(|| {
                JigError::new(
                    ErrorCode::Forbidden,
                    msg!(
                        es: "esta operación es de runners: exige un token con el alcance run, por la red",
                        en: "this operation is for runners: it requires a token with the run scope, over the network"
                    ).get(),
                )
            })?;
        // `responsible` is an object with `id` and `kind`, or just the id.
        let responsible = &who["responsible"];
        Ok(RunnerId {
            issuer: text(&who["issuer"]).unwrap_or_default(),
            sub: sub.to_string(),
            jkt: text(&who["jkt"]),
            group: text(&who["group"]),
            name: text(&who["name"]),
            human: text(&who["human"]),
            human_id: text(&who["human_id"]),
            responsible: text(&responsible["id"]).or_else(|| text(responsible)),
            responsible_kind: text(&responsible["kind"]),
            scopes: strings(&who["scopes"]),
        })
    }
}

impl RunnerId {
    /// What [`RunnerId::from_value`] reads.
    pub fn to_value(&self) -> Value {
        let responsible = self.responsible.as_ref().map(
            |id| json!({"id": id, "kind": self.responsible_kind.as_deref().unwrap_or("person")}),
        );
        json!({
            "sub": self.sub, "jkt": self.jkt, "scopes": self.scopes, "issuer": self.issuer,
            "responsible": responsible, "name": self.name, "human": self.human,
            "group": self.group, "human_id": self.human_id,
        })
    }
}

/// What a runner asks for.
#[derive(Debug, Clone, Default)]
pub struct Claim {
    pub labels: Vec<String>,
    /// Only these projects, when not empty.
    pub projects: Vec<String>,
    /// How long to wait for a job; the host may wait less.
    pub wait: Duration,
}

/// The job a request is about and the lease it is held by.
#[derive(Debug, Clone, Copy)]
pub struct Lease<'a> {
    pub job_id: &'a str,
    pub token: &'a str,
}

/// A piece of one content of the job's tree.
#[derive(Debug, Clone)]
pub struct BlobChunk {
    pub hash: String,
    pub data: Vec<u8>,
    /// Where to ask on, when the content was cut short.
    pub next: Option<usize>,
}

/// The answer to a claim.
#[derive(Debug, Clone)]
pub enum Claimed<J> {
    Job {
        job: J,
        lease: String,
        lease_s: u64,
    },
    Empty {
        /// The projects it could be given a job of.
        projects: Vec<String>,
        /// No project is of its group: said, so that it is never mistaken for an empty queue.
        no_group_match: bool,
    },
}

/// The answer to a heartbeat.
#[derive(Debug, Clone, Copy)]
pub struct Beat {
    pub lease_s: u64,
    /// The job was cancelled.
    pub cancel: bool,
}

/// The queue of jobs and the rules of who may take them. Every method checks the group and the scopes of
/// `who` itself, on every call, so that no transport can skip them.
pub trait RunnerHost: Send + Sync + 'static {
    type Job: Serialize + Send;
    type Report: DeserializeOwned + Send;

    /// One request that came over the network, answered in the shape of every answer. A program with
    /// its own log and upkeep of requests runs it through them.
    fn run(&self, who: &RunnerId, op: &str, args: &Value, id: &Value) -> Value
    where
        Self: Sized,
    {
        match answer(self, who, op, args) {
            Ok(result) => json!({"id": id, "ok": true, "result": result}),
            Err(e) => json!({"id": id, "ok": false,
                "error": {"code": e.code, "message": e.message, "details": e.details}}),
        }
    }

    /// Blocks up to `req.wait`.
    fn claim(&self, who: &RunnerId, req: &Claim) -> Result<Claimed<Self::Job>, JigError>;
    fn heartbeat(&self, who: &RunnerId, lease: Lease<'_>) -> Result<Beat, JigError>;
    fn tree(&self, who: &RunnerId, lease: Lease<'_>) -> Result<Arc<Manifest>, JigError>;
    /// Contents of the job's tree, from `offset` into the first of `hashes`, as many as fit one answer.
    fn blobs(
        &self,
        who: &RunnerId,
        lease: Lease<'_>,
        hashes: &[String],
        offset: usize,
    ) -> Result<Vec<BlobChunk>, JigError>;
    /// `signed` is already verified against `who.jkt`; it is the proof to keep. The job is the one
    /// `report` names, held by the lease `token`.
    fn report(
        &self,
        who: &RunnerId,
        token: &str,
        report: Self::Report,
        signed: &str,
    ) -> Result<(), JigError>;
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn text<'a>(args: &'a Value, key: &str) -> Result<&'a str, JigError> {
    args[key]
        .as_str()
        .ok_or_else(|| JigError::missing_argument(key))
}

fn lease(args: &Value) -> Result<Lease<'_>, JigError> {
    Ok(Lease {
        job_id: text(args, "job_id")?,
        token: text(args, "lease")?,
    })
}

/// The payload of a result a runner signed: a compact JWS with its Ed25519 key in the header, which must be
/// the key its token is bound to (`jkt`).
pub fn signed_payload(signed: &str, jkt: &str) -> Result<Value, String> {
    let parts = jwt::split(signed, MAX_SIGNED_BYTES).map_err(|e| e.0)?;
    if parts.header.get("alg").and_then(Value::as_str) != Some("Ed25519") {
        return Err(
            msg!(es: "se firma con Ed25519", en: "signatures use Ed25519")
                .get()
                .into(),
        );
    }
    let jwk = parts
        .header
        .get("jwk")
        .ok_or(msg!(es: "falta jwk en la cabecera", en: "jwk is missing from the header").get())?;
    let key = jwt::Jwk::parse(jwk).map_err(|e| e.0)?.key;
    if key.thumbprint != jkt {
        return Err(
            msg!(es: "la clave no es la del token", en: "the key is not the token's")
                .get()
                .into(),
        );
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

/// Runs the runner operation `op` (one of [`OPERATIONS`]) with `args` for `who`, and writes its answer.
pub fn answer<H: RunnerHost>(
    host: &H,
    who: &RunnerId,
    op: &str,
    args: &Value,
) -> Result<Value, JigError> {
    match op {
        "runner_claim" => {
            let req = Claim {
                labels: strings(&args["labels"]),
                projects: strings(&args["projects"]),
                wait: Duration::from_millis(args["wait_ms"].as_u64().unwrap_or(0)),
            };
            Ok(match host.claim(who, &req)? {
                Claimed::Job {
                    job,
                    lease,
                    lease_s,
                } => json!({"job": job, "lease": lease, "lease_s": lease_s}),
                Claimed::Empty {
                    projects,
                    no_group_match,
                } => {
                    let mut answer = json!({"job": null, "projects": projects});
                    if no_group_match {
                        answer["reason"] = json!("no_group_match");
                        answer["group"] = json!(who.group);
                    }
                    answer
                }
            })
        }
        "runner_heartbeat" => {
            let beat = host.heartbeat(who, lease(args)?)?;
            Ok(json!({"lease_s": beat.lease_s, "cancel": beat.cancel}))
        }
        "job_tree" => Ok(json!({"manifest": *host.tree(who, lease(args)?)?})),
        "blob_get" => {
            let offset = usize::try_from(args["offset"].as_u64().unwrap_or(0)).unwrap_or(0);
            let chunks = host.blobs(who, lease(args)?, &strings(&args["hashes"]), offset)?;
            let blobs: Vec<Value> = chunks
                .into_iter()
                .map(|c| json!({"hash": c.hash, "data": STANDARD.encode(&c.data), "next": c.next}))
                .collect();
            Ok(json!({"blobs": blobs}))
        }
        "runner_result" => {
            let signed = text(args, "signed")?;
            let bad = |why: String| {
                JigError::new(
                    ErrorCode::Forbidden,
                    tr!(es: "firma del resultado: {why}", en: "result signature: {why}"),
                )
                .with_details(json!({"reason": "bad_signature"}))
            };
            let jkt = who.jkt.as_deref().ok_or_else(|| {
                bad(
                    msg!(es: "el token no trae cnf.jkt", en: "the token has no cnf.jkt")
                        .get()
                        .into(),
                )
            })?;
            let payload = signed_payload(signed, jkt).map_err(bad)?;
            let report: H::Report = serde_json::from_value(payload).map_err(|e| {
                JigError::invalid(tr!(es: "resultado ilegible: {e}", en: "unreadable result: {e}"))
            })?;
            host.report(who, text(args, "lease")?, report, signed)?;
            Ok(json!({"accepted": true}))
        }
        _ => Err(JigError::invalid(
            tr!(es: "'{op}' no es de runners", en: "'{op}' is not a runner operation"),
        )),
    }
}
