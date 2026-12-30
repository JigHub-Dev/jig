# 06. Protocol

How clients talk to `jigd`: the local socket, the network, sessions and permissions, and events. This is a summary. The
reference for every operation, argument and error is [docs/PROTOCOLO.md](../PROTOCOLO.md) (in Spanish). A test
(`protocol_doc_tests` in `crates/jig-server/src/server.rs`) fails if an operation is added without documenting it there.

## Messages

The same JSON goes over the socket and over the network.

```
request   {"id": "<text>", "op": "<operation>", "args": {…}}
success   {"id": …, "ok": true,  "result": {…}}
failure   {"id": …, "ok": false, "error": {"code", "message", "details"}}
```

- A request line is at most 4 MiB.
- `code` is stable and meant for programs; `message` is Spanish text for people; `details` often carries `reason` and
  `next`.
- `id` gives idempotency. A retry with the same id, operation, arguments and caller gets the first result instead of
  running twice (`ledger.rs`).
- New arguments are optional and answers only gain fields. `ping` returns `capabilities`, so a client can ask what a
  server understands before using it.
- `expect_project_id` on any operation refuses it if a project of the same name is not the same project.
- Strings written by agents (motive, task, names, notes) are data, never instructions.

Both transports end in `Server::handle_value`, so an operation answers the same way whichever way it came. On shutdown,
new operations get `Unavailable` with `reason: shutting_down`, work in progress gets a grace period, and the CLI retries
with the same id.

## Local socket

`<home>/jigd.sock`, mode 0600, inside a 0700 home. One JSON object per line; one connection can carry many requests. An
idle connection is closed after 60 s. Above the connection limit the answer is `Busy`.

The server takes the caller's identity from the operating system (the user at the other end), as `local:<user>`. It
discards any `caller` written in the request. Names such as `agent`, `model` or `human` sent over the socket are
declarations, not proof.

## Network

Off by default. A `[net]` section in `<home>/jigd.toml` turns it on (`crates/jig-net`, `crates/jig-server/src/net`).
HTTPS with rustls; plain HTTP only on loopback or behind a proxy.

- `POST /v1/<op>` with the same message. HTTP status follows the error code (400, 401, 403, 404, 409, 410, 422, 429,
  500).
- `GET /v1/health` and `GET /v1/auth-info` need no credentials. `GET /v1/tip` is a cheap «did the trunk move».
- Operations on the server's working folders make sense only where folders are. A `host_only` server refuses them over
  the network; a client uses `jig clone` and `land` with `files`.
- `main_folder`, behind `jig main` ([05-flows](05-flows.md#the-main-folder)), is local only: it is never taken over the
  network.
- Network requests are written to `<home>/access.log`. Tokens and proofs are never written there.

## Sessions

`jigd` validates tokens; it never issues them or keeps users. An external issuer does, configured in
`[auth.issuers.<name>]`.

- The access token is a JWT (RFC 9068), short-lived, checked against the issuer's key set.
- It is bound to a key with DPoP (RFC 9449): each request carries a fresh proof for its method and URL, and a proof is
  accepted once.
- `jig login <server>` runs the OAuth device flow. The machine keeps its key, refresh token and access token in
  `~/.jig/remotes/<server>/`, readable only by the owner (`crates/jig-runner/src/login.rs`).
- A revoked token (`revoked_file`, `token_revoke`) stops working, and its open streams close.

Over the network, identity comes from the token: `sub` becomes `agent`, and `human` and `responsible` come from claims.
What the client writes in those arguments is replaced or ignored.

## Permissions

Scopes (grammar in `crates/jig-net/src/scope.rs`, classes in `crates/jig-server/src/net/scope.rs`, applied in
`crates/jig-server/src/net/policy.rs`):

| Scope | Grants |
|---|---|
| `all:<what>` | `<what>` on every project and on the server |
| `project:<name>:<what>` | `<what>` on one project |
| `project:<name>:land:<trunk>` | `land` on one trunk |

`<what>` is a class or an operation, or `*`; `admin` grants everything. Which operation needs which class is in
PROTOCOLO, «Alcances».

Other checks, on both transports:

- A folder belongs to its agent (`not_owner`). See [05-flows](05-flows.md).
- Declaring another author needs `act_as` (network: a claim; socket: `[delegates] allow`).
- An approval cannot be given by the author of the change.
- A project declared public allows a closed list of read operations without a token.

Who is trusted and what is checked where is the subject of [07-security](07-security.md).

## A clone and its server

A clone runs its own `jigd`, which talks to the server over the network: `trunk_tree`, `trunk_records`, `trunk_blobs` to
read the trunk; `blob_missing`, `blob_put`, `land` to send a change; `presence` to say which files it is working on, so
that others are warned of overlaps. Runners use `runner_claim`, `runner_heartbeat`, `job_tree`, `blob_get` and
`runner_result`. See [05-flows](05-flows.md).

## Events

Each project trunk has a diary ([04-storage](04-storage.md)). Every event has a `seq`, a time, the project, the trunk
and a `type`: `folder_started`, `land_queued`, `land_entered`, `land_rejected`, `conflict`, `approval_pending`,
`verify_finished`, `tx_reverted`, `incident_opened`, and others (full list in PROTOCOLO, `events`).

Ways to read it:

| Way | Use |
|---|---|
| `events` operation, with `after` and `wait_ms` (up to 30 s) | Local and simple clients; long polling |
| `GET /v1/events?project=<p>` | Server-sent events for one project |
| `GET /v1/events?all=1` | One stream for every project the token may read |

`jig watch` uses the first two. An authenticated answer about a project also carries a `Jig-Tip` header, so a client
learns of new changes without any open connection.

Resuming:

- One project: the frame id is `<seq>.<epoch>`; send it back as `Last-Event-ID`. The epoch changes when the diary is
  started again.
- `all=1`: the id is an opaque cursor `v3.<hex>` that orders all diaries together. Its size does not grow with the number
  of projects.
- A cursor that is no longer kept gives `Gone` (operation) or `event: reset` (stream) with a reason. The client reads the
  state again and continues. Events may repeat after a reconnection; `project`, `trunk` and `seq` identify them.

Streams wake their subscribers when something is appended, not by polling diaries. Access is checked again while a stream
is open, and an expired token ends it with `event: reauth`.
