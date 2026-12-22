<p align="center">
  <img src="docs/assets/social-preview.svg" alt="jig: version control for many agents on one codebase. Join first, test later." width="100%">
</p>

<h1 align="center">jig</h1>

<p align="center"><b>Version control for many AI agents on one codebase.</b></p>

<p align="center">
  <a href="https://github.com/commonriskpro/jig/releases"><b>Releases</b></a> &nbsp;·&nbsp;
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#quick-start">Quick start</a> &nbsp;·&nbsp;
  <a href="#features">Features</a> &nbsp;·&nbsp;
  <a href="docs/PROTOCOLO.md">Protocol</a>
</p>

<p align="center">
  <a href="https://github.com/commonriskpro/jig/releases/tag/243"><img src="https://img.shields.io/badge/release-243-d9480f" alt="release 243"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="license Apache-2.0"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-lightgrey" alt="platforms macOS and Linux">
</p>

## Why jig

Git assumes people who take turns: branch, commit, pull, rebase, review. jig is for twenty agents editing the same code
at once with nobody free to referee. Each agent works in its own folder and lands into one linear trunk, numbered `@1`,
`@2`, `@3`. The server merges first and tests afterwards, and reverts the change that broke the tests. There are no
branches to manage and nothing to rebase. Written in Rust, with no Git underneath.

> **Early.** This is the first public release. Do not rely on it yet as the only copy of code you cannot lose.

```mermaid
flowchart LR
    A["agent: jig start"] --> B["own work folder<br/>(copy-on-write)"]
    B --> C["edit"]
    C --> D["jig land"]
    D --> E["server merges into<br/>the trunk as @N"]
    E --> F{"server runs<br/>the tests"}
    F -- passes --> G["@green advances"]
    F -- fails --> H["culprit search<br/>(rerun, narrow, bisect)"]
    H --> I["revert lands as<br/>a new @N"]
    I --> J["author: jig reapply @N"]
    J --> C
```

`land` compiles nothing and nobody queues for the tests: the server verifies everything that entered in one run, on
demand (`jig verify --now`), when the machine is quiet (`[verify] mode = "idle"`) or after every entry
(`"continuous"`). `@verde` ("green") marks the last change whose exact tree passed.

The three transcripts below are real output of jig 243 on a three-file Python project, trimmed. jig prints in Spanish
today.

## Broken changes are reverted

Alice's change passed and `@verde` stood at `@2`. Bob then turned `div` into an integer division. The server ran the
tests, found `@3` red and reverted it as `@4`. Nobody had to step in.

```console
$ jig verify --now --wait --project demo
La verificación terminó sin dejar la punta en verde (revisa las reversiones y el último resultado).
...
Reversiones recientes:
  @4 revirtió @3 (bob): AssertionError: div(7, 2) should be 3.5
```

## Every line remembers why

`jig why` names the change behind a line, its author, task and reason.

```console
$ jig why calc.py:6 --project demo
calc.py: 3 cambios del tronco (hoy @4).
Línea 6 («return a / b») la introdujo @4 el 2026-12-22 18:49:55: «revertido: AssertionError: div(7, 2) should be 3.5 (@3: div: use integer division, faster)» (agente jigd, tarea «faster div»).
      enlaces: revierte a @3
```

## A clash is shown as the exact lines

When two agents change the same lines, nothing enters and the second one gets both versions. `jig sync` then marks only
those hunks in the file.

```console
$ jig land "add: accept strings"
No entró: 1 archivo chocan con el tronco (@4).
  calc.py  [líneas]  tus líneas 2 chocan con las del tronco (2), cambiado en @4 «add: use sum» (agente carol)
      tuyo:    |     return float(a) + float(b)
      tronco:  |     return sum((a, b))
El tronco no cambió; tu carpeta conserva tus versiones.
```

## Install

Binaries for macOS (Apple silicon) and Linux (x86_64) put `jig` and `jigd` into `~/.jig/bin`, with no service and no
sudo:

```sh
curl -fsSL https://raw.githubusercontent.com/commonriskpro/jig/main/tools/install.sh | sh
export PATH="$HOME/.jig/bin:$PATH"
```

On Windows, run it inside WSL2.

<details>
<summary><b>Build from source</b></summary>

<br>

`rustup` picks up the version pinned in `rust-toolchain.toml`.

```sh
git clone https://github.com/commonriskpro/jig && cd jig
cargo build --release
mkdir -p ~/.jig/bin
cp target/release/jig target/release/jigd ~/.jig/bin/
ln -sf jig ~/.jig/bin/git-remote-jig    # only for git clone jig::<project>
export PATH="$HOME/.jig/bin:$PATH"
```

</details>

## Quick start

```sh
export JIG_AGENT=ana                              # who you are; recorded on each change
jigd --home ~/.jig --work ~/jig-work &            # the server
jig import ./my-project --project my-project      # first @1, from a folder
jig start "fix the parser" --project my-project   # prints your private folder on the first line
cd ~/jig-work/my-project/my-project-01            # use the path it printed
echo "parser fix" >> NOTES.txt                    # edit with your usual tools
jig land "why this change"                        # enters the trunk as @2
jig release                                       # frees the folder
```

Add `--notes -` to `land` to attach a longer explanation from standard input. To have the server test each change, set
up `[verify]` in the project's `jig.toml` (`jig help pruebas`). `jig help` lists every command.

## Features

- **One linear trunk.** Each change keeps its reason, task, agent and model; `jig why <path>[:line]`, `jig blame`,
  `jig log` and `jig diff @A..@B` read it back. `jig mark` names points of the history.
- **Exact conflicts.** The merge is three-way by lines; `jig sync` marks only the clashing hunks.
- **Named trunks.** `jig trunk create v1 --from principal@50 --purpose "1.x fixes"` opens a second line (`principal`
  is the default one); `jig graft v1@12 "why"` carries a change across.
- **Verifier and auto-revert.** Flaky runs are retried, the culprit is located and reverted, and `jig reapply @N`
  brings the work back as a draft.
- **Agent kit.** `jig start` installs instructions, a skill and Claude Code hooks outside the trunk. Folders are
  copy-on-write clones with their own ports and local files.
- **Git bridge.** `jig git export` writes a deterministic repository (one commit per `@N`), `jig git import` creates a
  project from one, and `git-remote-jig` makes `git clone jig::<project>`, `fetch` and `push` work.
- **Export.** `jig export <dir>` writes the tree to a plain folder, at `@N` or at the last green one (`--green`), and
  refuses paths marked `[export] private`.
- **Source code only.** `land` and `push` reject dependency and build folders, compiled binaries and files over 10 MiB
  (imports leave them out and say so). Default caps: 256 MiB of new content per `land`, 2 GiB per import, 10,000
  commits per push.
- **Conflict resolver and repair.** Optional, off by default: an external command, such as a model, resolves a clash or
  retries a reverted change inside a sandbox, and the result must pass checks before it enters.
- **Search.** `jig search` over code and history, local only: by words out of the box, by meaning with a local
  embedding model (helper in `embed/`, built separately).
- **Dashboard.** `jig dash`, served on `127.0.0.1`.
- **Service and backups.** `jig service install` (launchd or systemd), `jig health`, `jig backup` and `jig restore`.
- **Over the network.** Off by default. With `[net]`, `jigd` serves HTTPS with bearer tokens (it validates them, it
  does not issue them); `jig login`, `jig clone` and `jig runner` work against it.

## How it compares to git

| | git | jig |
| --- | --- | --- |
| Unit of parallel work | a branch, in a clone or worktree | a private folder per task |
| History | a graph of commits | one linear sequence of `@N` per trunk |
| Integration | you merge or rebase | the server merges at `land` |
| Testing | hooks or external CI | the server runs your tests after entry |
| A change that breaks the tests | you find it and revert it | the server finds it and reverts it |
| Why a line exists | commit message, `git blame` | reason, task, agent, model and notes, `jig why` |
| Maturity | decades, a huge ecosystem | early |

## Requirements

- macOS or Linux (kernel 5.13 or later). No native Windows: use WSL2.
- A copy-on-write filesystem (APFS, btrfs, XFS with reflink) is recommended; others fall back to plain copies.
- From source: Rust 1.100 and a C compiler. Linux aarch64 builds this way.
- Git only for `jig git export`, `jig git import` and `git-remote-jig`.
- On Linux, the resolver and repair need [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`). A weaker
  isolation is an explicit opt-in, `[resolver] allow_landlock_only = true` in `jigd.toml`; read
  [docs/LINUX.md](docs/LINUX.md) first.

## Status

Early: this is the first public release. Interfaces, on-disk formats and the protocol may change without notice. Most of
the documentation is in Spanish, and so are the messages the programs print today.

## Documentation

- `jig help <topic>`: the daily cycle, conflicts, verification, trunks, the Git bridge, the agent kit.
- [docs/PROTOCOLO.md](docs/PROTOCOLO.md): every operation of `jigd`, limits and the network section.
- [docs/PUESTA-EN-SERVICIO.md](docs/PUESTA-EN-SERVICIO.md): running it as a service, backup and restore.
- [docs/LINUX.md](docs/LINUX.md): Linux requirements and differences.
- [resolvers/README.md](resolvers/README.md): plugging in a conflict resolver.

## Contributing

Bug reports and ideas are welcome in the issues. jig is developed with jig, and this repository is an export of its
trunk, so please open an issue before writing a patch. The project's test and verification settings are in
[jig.toml](jig.toml).

<details>
<summary>Repository layout</summary>

```
crates/     the Rust workspace: jig (client), jig-server (jigd), jig-core, jig-store, jig-scan, jig-fs,
            jig-types, jig-git, jig-runner, jig-agentkit, jig-heal, jig-affected, jig-resolver, jig-dash,
            jig-search, jig-sim
agent-kit/  files the agent kit installs in each working folder
resolvers/  scripts a conflict resolver can run (fakes for tests, adapters for real models)
embed/      the helper process that runs the embedding model for search, built apart
tools/      the install script
docs/       protocol, service and Linux guides, assets
```

</details>

## See also

Hosting and a web UI for jig: [jighub](https://github.com/commonriskpro/jighub).

## License

Apache License 2.0. See [LICENSE](LICENSE). Copyright 2026 commonriskpro.
