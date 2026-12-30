# 02. Architecture

## Processes

```
 one machine

  agent / person                       jig home (~/.jig)
        |                                   |
     [ jig ] --- Unix socket ----------> [ jigd ] ---- store, trunk logs
        |          <home>/jigd.sock         |  |
        |                                   |  +---- working folders (~/jig-work)
        +--- edits files in its folder -----+  +---- project commands, resolver (child processes)
                                               +---- board on 127.0.0.1 (with --dash)

 other machines

     [ jig ]        ---- HTTPS, token ----> [ jigd with a [net] table ]
     [ jig runner ] ---- HTTPS, token ----> [ jigd ]     (runs test jobs elsewhere)
```

### `jig`, the client

One binary per command run. It finds the project and folder from the current directory or its flags, sends one
JSON request, prints the answer and sets the exit code (`crates/jig/src/main.rs`, `crates/jig/src/render.rs`).

- If the socket does not answer, it starts `jigd` with a clean environment, so the server does not inherit the
  caller's secrets (`Client` in `crates/jig/src/client.rs`). It only does so for known homes
  (`crates/jig/src/discover.rs`).
- A request that gets no answer is repeated with the same id, so it is not applied twice.
- Some commands work on the store directly, for example `backup` and `restore`
  (`crates/jig/src/ops_cmd.rs`).
- Called as `git-remote-jig`, the same binary is a Git remote helper (`crates/jig/src/remote_helper.rs`).
- It does not depend on `jig-server`. Client and server share types, not code paths.

### `jigd`, the server

One long-running process per jig home. It takes a lock on the home, recovers every project, then serves the
socket (`Server::open_with` in `crates/jig-server/src/server.rs`). `crates/jigd/src/main.rs` only reads flags and
`jigd.toml` and calls the library.

Inside it:

- connections on the socket, and on HTTPS when `[net]` is set;
- the engine of each trunk: folders, the land queue, the verifier, approvals, the event diary;
- background work on shared threads, in lanes for verification, approvals and search indexing
  (`crates/jig-server/src/background.rs`). The number of threads does not grow with the number of trunks;
- event subscribers, which are woken by appends to a diary instead of polling
  (`crates/jig-server/src/events.rs`, `crates/jig-server/src/net/all_events.rs`);
- automatic garbage collection (`crates/jig-server/src/autogc.rs`).

On a termination signal it finishes what it is serving, within a grace period, then exits.
It can run in the foreground or as a launchd or systemd service (`jig service install`).

### A clone of a server

`jig clone https://server/project` makes a local replica under `~/.jig/remotes/<server>/`. That directory is a
jig home of its own, with its own `jigd`, which `jig` starts when needed and which stops after 900 seconds with
nobody connected.

- The server owns the trunk. The replica only pulls what entered there.
- `start`, `status`, `sync` and `release` work locally. `land` sends the change and the server merges it.
- The folder given to `clone` is the copy's [main folder](03-concepts.md#main-folder).
- History is not copied: `log`, `diff` and similar ask the server.

The logic is in `crates/jig-server/src/replica.rs` and `crates/jig/src/clone_cmd.rs`.

### Other processes

| Process | Started by | Purpose |
| --- | --- | --- |
| project commands (`check`, tests, regeneration) | `jigd` or `jig runner` | one executor, `crates/jig-runner` |
| `jig runner` | a person, on another machine | takes verification jobs from a server |
| resolver / repair command | `jigd`, only if enabled | external command in a sandbox, `crates/jig-resolver` |
| `jig-embed` | `jigd`, only if installed | embedding model for search, built from `embed` |
| `git` | the Git bridge and Git imports | `crates/jig-git` |

## Crate map

Dependencies are the `[dependencies]` of each `Cargo.toml`, workspace crates only. Dev-dependencies are left out.

| Crate | Depends on | Role |
| --- | --- | --- |
| `jig-types` | none | types, names, paths, errors, limits |
| `jig-fs` | none | OS and filesystem calls; the only `unsafe` |
| `jig-agentkit` | none | agent instructions and hooks, as pure functions over text |
| `jig-search` | none | chunking, vectors, on-disk index |
| `jig-affected` | none | crate selection for this repository's own verification |
| `jig-core` | types | diff, merge, land and sync plans; no I/O |
| `jig-dash` | types | the local web board |
| `jig-store` | types, fs | content store, manifests, trunk logs, backups |
| `jig-net` | types, fs | TLS, HTTP serving, tokens, DPoP, scopes |
| `jig-scan` | types, fs, store | ignore rules, folder photos, apply, cloning |
| `jig-git` | types, fs, store | Git mirror and import |
| `jig-heal` | types, core | culprit search, revert, reapply; no I/O |
| `jig-resolver` | types, core, fs | conflict package, sandbox, acceptance checks |
| `jig-runner` | types, core, fs, heal, net | runs project commands, locally or remotely |
| `jig-server` | types, fs, store, scan, core, git, dash, heal, net, agentkit, resolver, runner, search | the engine |
| `jigd` | fs, resolver, server (with `person`) | the server program |
| `jig` | types, fs, store, scan, core, git, agentkit, runner | the client |
| `jig-sim` | types, fs, store | swarm and crash simulation; drives the built binaries |

The layers, from the bottom:

```
types, fs
store, core, net, agentkit, search, dash
scan, git, heal, resolver
runner
server            jig (client)
jigd
```

Two edges are invisible to Cargo: the tests of `jig` run `jigd`, and `jig-sim` runs both programs. They are
declared under `[workspace.metadata.jig-affected.implicit]` in `Cargo.toml`.

`embed` and `resolvers/bench` are outside the workspace, so their dependencies never enter the build of `jig` or
`jigd`.

## Adding a text

jig speaks Spanish and English. Every text a person reads is written in both, with the macros of
`crates/jig-types/src/lang.rs`; one that misses a language does not compile.

```rust
use jig_types::{msg, tr};
let text = tr!(es: "Entró @{tx}.\n", en: "Landed @{tx}.\n");   // a `format!`: a String
const HINT: jig_types::lang::Text = msg!(es: "líneas", en: "lines");   // fixed; `HINT.get()`
```

- Both strings take the same arguments. The Spanish one is what it was before: tests and the hosting
  server read it.
- The language is the one in force in the thread: `jig` sets it for its process (`JIG_LANG`, then
  `jig config lang`, then the locale, then English); `jigd` takes it from the `lang` of each request,
  Spanish when there is none. A thread started for a request enters it again with `lang::enter`.
- Never translate what is stored (a motive and its suffixes, records, approvals, the ledger), codes,
  `details` fields, JSON keys, command names, the line of `--version` or the logs of `jigd`. Nor a
  text that code compares with: give it a `details.reason` first.
- A file, or a part of one, that is already in both languages is marked with `// lang:file`, or
  `// lang:begin` and `// lang:end`. `crates/jig-types/tests/lang_texts.rs` fails on a Spanish text
  there that is outside the macros. Mark what you translate.
- Tests run in Spanish (`.cargo/config.toml`). To test English, use `lang::enter(Some(Lang::En))`,
  never `lang::set_process`, or `"lang": "en"` in the request.
- English: plain and short, sentence case, “quotes”, no «please». Words: trunk (tronco), land,
  change (`@N`), reason (motivo), task, work folder, snapshot (foto), clash, approval, review.

## Adding a command

For a new `jig` command:

| File | What goes there |
| --- | --- |
| `crates/jig/src/cli.rs` | the `Command` variant, its parsing, its flags and the `USAGE` line |
| `crates/jig/src/main.rs` | the match arm that runs it and sends the request |
| `crates/jig/src` | a handler module (`*_cmd.rs`) when it is more than one request |
| `crates/jig/src/render.rs` | the text it prints (verification output is in `crates/jig/src/render_verify.rs`) |
| `crates/jig/src/help.rs` | its row in `COMMANDS`, and a topic if it needs one; a test requires help for every command |

If it needs a new server operation, also:

- add it to the dispatch and to `OPERATIONS` in `crates/jig-server/src/server.rs`;
- give it a class in `class_of` in `crates/jig-server/src/net/scope.rs`, or it cannot be used over the network;
  `crates/jig-server/src/net/policy.rs` applies it and holds per-operation rules;
- document it in [PROTOCOLO.md](../PROTOCOLO.md), in the same order as `OPERATIONS`.

## Boundary with jighub

jig is the engine and the tool a person installs. [jighub](https://github.com/jighub-dev/jighub) is a separate
project that hosts jig projects and adds a web UI. The rule: **jig does not depend on jighub**. No jighub code
is part of `jig` or `jigd`.

What makes hosting possible is that the engine is a library, `jig-server`:

- `Server::open_hosting` opens a server that only hosts: no working folders and no project command, whatever its
  configuration says.
- The cargo feature `person` adds working folders, project commands and local hooks. `jigd` turns it on.
- What differs between programs sits behind traits, with do-nothing implementations for a host
  (`crates/jig-server/src/hooks.rs`): running commands, gating a batch, working folders, repair, who owns a trunk,
  and how a `land` is routed.
- A platform identifies the party answerable for an agent with an opaque id that jig records and never
  interprets (`Responsible` in `crates/jig-types/src/model.rs`).

A `jigd` can also run host-only (`[server] host_only = true` in `jigd.toml`). That is the default when its
network settings say it is reachable from outside. See [07-security](07-security.md).

A platform that needs something from the engine asks for it as a change to jig, usually a new operation or field
in the protocol ([06-protocol](06-protocol.md)).
