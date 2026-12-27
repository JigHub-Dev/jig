# 07. Security

Who jig trusts, what it checks and where. Wire details are in [06-protocol.md](06-protocol.md) and
[`docs/PROTOCOLO.md`](../PROTOCOLO.md). The land flow is in [05-flows.md](05-flows.md).

## Trust model

| Actor | Trusted for | Not trusted for |
|---|---|---|
| The system user that owns `jigd` and its home | Everything | |
| Processes running as that user, agents included | Same as the user | |
| A network client | Only what its token grants | Saying who it is: identity comes from the token |
| A server you cloned from | The history it sends | Running commands on your machine without approval |
| Whoever can `land` in a project with server execution on | Running code where its commands run | |
| A project a runner serves | As much as the runner's system user | |
| Text written by other agents | Data | Instructions |

The last three rows are the ones to think about before you connect machines.

## The local socket

- The default transport is a Unix socket. The network is off unless `jigd.toml` has a `[net]` table.
- The home is `0700` and state files are `0600` (`enforce_permissions` in `crates/jig-server/src/server.rs`).
- When the socket path does not fit in the home, it goes to a `0700` directory under `/tmp`, checked before use
  (`crates/jig-fs/src/socket.rs`).
- The caller is the system user the kernel reports, not what the request says (`crates/jig-server/src/caller.rs`).
  Anything a client writes in `args["caller"]` is thrown away.
- `jigd` refuses requests from processes that descend from a resolver it started (`crates/jig-fs/src/peer.rs`).

## The network

- HTTPS with rustls. Plain HTTP is for loopback or for a proxy that terminates TLS.
- `jigd` only validates tokens. It never issues them. Tokens are JWT access tokens (RFC 9068), bound to a key
  with DPoP (RFC 9449), with a short maximum lifetime (`crates/jig-net/src/auth.rs`).
- Every operation belongs to a class. A scope grants a class or an operation, on one project or on all
  (`crates/jig-server/src/net/scope.rs`; the grammar is in `crates/jig-net/src/scope.rs`). A scope can also limit which trunk is written, and token claims can limit
  paths, changes per hour and files per change.
- Who may write a trunk, freeze windows and path limits are checked where the record is appended, so every
  way in passes through them.
- Tokens can be revoked (`token_revoke`, `revoked_file`).
- Reading without a token is possible only for projects declared public, from a closed list of operations,
  with rate limits (`crates/jig-server/src/net/anonymous.rs`, `crates/jig-server/src/net/limit.rs`).
- `access.log` records who did what and with what result, never a token or a proof (`crates/jig-server/src/net/audit.rs`).
- Errors sent over the network have server paths and the server's own environment secrets replaced
  (`crates/jig-runner/src/redact.rs`). This is a convenience, not a protection.

## What is checked when a change enters

The server checks, not the client. In order of where to look:

1. **Ignore rules** (`.gitignore`, `.ignore`, `.jigignore`): ignored files are not photographed. A rule file
   over its size or pattern limit is an error, never partly applied (`crates/jig-scan/src/rules.rs`).
   The exception is a new project made from Git (`git import`, a first upload): what a commit holds arrives
   even if `.gitignore` covers it (`.ignore` and `.jigignore` still count). And, as in Git, what a folder's
   base holds stays versioned there: its changes and its deletion are seen whatever a rule file says.
2. **Paths**: `.jig` and `.git` never enter. A symlink must stay inside the project (`link_stays_inside`).
3. **Source only** (`crates/jig-server/src/landfilter.rs`): build directories, compiled binaries and oversized files
   are refused. `[land] allow` lists exceptions.
4. **Secret and personal data filter**: `[scan]`, below.
5. **Private words**: a list in the file `words`, in the `private` directory of the server's jig home. It never leaves the machine.
6. **Approval zones** (`crates/jig-server/src/approval.rs`): a change that touches a zone, or a sensitive command in
   `jig.toml`, waits for approval. The author cannot approve their own change. Over the network, the default
   (`approvers = "human"`) requires a token that names a person.
7. **`[commands] check`**, when the project declares one and this server may run it.

## The secret filter

The rules are the `[scan]` table of the trunk's `jig.toml`, never the draft's. One engine serves `land` and
`push` (`crates/jig-core/src/review.rs`, `crates/jig-core/src/find.rs`, `crates/jig-core/src/secrets.rs`,
`crates/jig-core/src/personal.rs`).

| Class | Finds |
|---|---|
| `env` | `.env` and `.env.*` files, by name |
| `keys` | Key files by name; private key blocks, known token shapes and `name = value` credentials inside files and texts |
| `email`, `ip`, `home` | E-mail addresses, public IPv4 addresses, home folder paths |
| `people` | Names of the people of the change, in its texts |
| `out` | Paths that must not enter |
| `[[scan.pattern]]` | The project's own expressions |

- Each class is `off`, `warn` or `block`. `[[scan.allow]]` is a permanent exception with a written reason.
- The motive, task and notes of a change are scanned too.
- The value found is never kept or repeated back: the answer names the file, the line and the class.
- The filter is off by default. A project with a `[scan]` section that states rules gets exactly those rules;
  one without blocks nothing.
- The public project warning is off unless `[scan]` asks for it: `env` or `keys` set to `warn` or `block`, or
  `public_warning = true`. `public_warning = false` turns it off.
- While a `jig.toml` cannot be read, `.env` and key files are stopped by name.
- To turn the filter on, write this in `jig.toml` (`jig help claves`):

  ```toml
  [scan]
  env = "block"
  keys = "block"
  ```
- A `.env` or key file the trunk already holds does not stop a folder. A new or changed one is judged as any
  other (`StatCache::set_held_secrets`).
- Importing or uploading a history leaves refused files out, names them and goes on.

The filter refuses what it recognises, not everything. Treat it as a safety net. A secret that already
entered must be rotated.

`jig export` and `jig git export` have a separate content check whose rules live on the server, outside every
project tree (`crates/jig-server/src/exportscan.rs`).

## Running project commands

All commands a `jigd` runs for a project start in one place: `crates/jig-server/src/project_exec.rs`. It refuses
when the server is `host_only` or the project's server execution is off.

- `host_only` is on by default when the configuration says the server is reachable from outside (non-loopback
  listen address, proxy, or a public URL on another host).
- A project created or cloned over the network starts with server execution off.
- Commands get a cleared environment with an allow-list, their own process group and a time limit
  (`crates/jig-runner/src/shell.rs`). They are **not sandboxed**: they can do what the `jigd` user can do.

### Cloned projects

The `jig.toml` of a clone comes from the server. Its commands run on your machine only after a person
approves that exact set (`jig trust`). The approval is stored outside working folders and asked again when
the set changes. It covers the command lines, not the scripts they call (`crates/jig-server/src/trust.rs`).

## Running other people's tests: `jig runner`

A runner is another machine that takes verification jobs (`jig-runner`).

- It works for projects of its own group, or ones an administrator allowed (`crates/jig-server/src/runner_access.rs`).
- Each project gets its own working folders, `HOME`, `RUSTUP_HOME` and temporary directory
  (`crates/jig-runner/src/area.rs`).
- **This separation is not a sandbox.** A job runs as the runner's user. Connect a runner only on a dedicated
  user or machine, and only to projects you trust.
- The command of a job comes from the trunk, never from the request that asked for it.
- `[tasks]` jobs need `--tasks`, and the runner refuses to start with it unless the owner also passes
  `--tasks-unconfined`: they run with that user's permissions.
- Job secrets come from the requester's outbox, not through `jigd`. They live in memory and in the command's
  environment, and are masked in logs. Masking does not stop a command from sending a secret elsewhere.

## The conflict resolver and repairer

These run an external command, often a model, over text written by other agents. Both are off by default.

- Sandbox: `sandbox-exec` on macOS, bubblewrap on Linux (`crates/jig-resolver/src/exec.rs`, `crates/jig-resolver/src/sandbox_linux.rs`).
  Writes are confined to the conflict package, the network is off unless the project asks for it, and the jig
  home, its socket and the usual credential directories are unreadable.
- If a sandbox is wanted and none works, the command is not run.
- `sandbox = false` in `jig.toml` counts only if the owner also allows it in `jigd.toml`.
- What it leaves must pass the checks before it enters.

## Importing from Git

`git` runs without hooks and without the source's configuration, under resource limits
(`crates/jig-git/src/confine.rs`, `crates/jig-fs/src/childcaps.rs`). Over the network, addresses that are not public are
refused unless the owner allows them.
