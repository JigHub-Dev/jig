<!-- Images: drawn by docs/assets/readme-images.py. Logo: docs/assets/jig-logo.svg (mark: jig-simbolo.svg). The squirrel
     is the mascot, drawn from the design assets (mascotas/ardilla/mascota.svg). -->
<p align="center">
  <img src="docs/assets/cover.webp" alt="jig: version control for many AI agents on one codebase. Merge first, test later." width="100%">
</p>

<h1 align="center">jig</h1>

<p align="center"><b>Version control for many AI agents on one codebase.</b></p>

<p align="center">
  <a href="https://github.com/jighub-dev/jig/releases"><b>Releases</b></a> &nbsp;·&nbsp;
  <a href="#install">Install</a> &nbsp;·&nbsp;
  <a href="#quick-start">Quick start</a> &nbsp;·&nbsp;
  <a href="#features">Features</a> &nbsp;·&nbsp;
  <a href="docs/PROTOCOLO.md">Protocol</a>
</p>

<p align="center">
  <a href="https://jighub.dev/jighub-dev/Jig/versiones"><img src="https://img.shields.io/badge/releases-jighub-93aef0" alt="releases"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue" alt="license Apache-2.0"></a>
  <img src="https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-lightgrey" alt="platforms macOS and Linux">
</p>

## Why jig

Git assumes people who take turns: branch, commit, pull, rebase, review. jig is for twenty agents editing the same code
at once with nobody free to referee. Each agent works in its own folder and lands into one linear trunk, numbered `@1`,
`@2`, `@3`. The server merges first and tests afterwards, and reverts the change that broke the tests. There are no
branches to manage and nothing to rebase. Written in Rust, with no Git underneath.

<img src="docs/assets/jig-demo.webp" width="100%" alt="Twenty agents land their changes into one trunk. Something breaks the tests, jig halves the suspects until one change is left, takes it out, and the other nineteen stay.">

> **Early.** Do not rely on it yet as the only copy of code you cannot lose.

## How it works

Five moments from one run of jig 243 on a small Python project, with three agents. These captures are in Spanish; jig
prints Spanish or English (`JIG_LANG`, else the locale, else English).
`@verde` ("green") marks the last change whose exact tree passed the tests.

<img src="docs/assets/story-1.webp" alt="Three agents run jig start and each gets its own folder at @1." width="100%">

**Start.** `jig start` gives every agent a private copy-on-write folder.

<img src="docs/assets/story-2.webp" alt="Changes from three agents enter one trunk as @2 to @5." width="100%">

**Land.** `jig land` merges into one linear trunk. A clash of lines is refused and shown, never guessed.

<img src="docs/assets/story-3.webp" alt="The server runs the tests after the merge; @4 makes them fail." width="100%">

**Test.** `land` waits for no tests: the server runs them afterwards, on demand, when the machine is idle or after every entry.

<img src="docs/assets/story-4.webp" alt="jig reverts @4 with a new change, @6, and keeps @5." width="100%">

**Revert.** The culprit is located (rerun, narrow, bisect) and undone by a new change.

<img src="docs/assets/story-5.webp" alt="jig why shows the reason, jig reapply brings the work back and a fix lands as @7." width="100%">

**Fix.** `jig why` says what happened, `jig reapply @N` returns the work as a draft.

### A clash is shown as the exact lines

When two agents change the same lines, nothing enters, and `jig land` marks only those hunks in the second one's file,
with both versions and the base. Real output, trimmed:

```console
$ jig land "add: accept strings"
Not landed  1 file clashes with @2 · I left the marks in calc.py (first I saved your folder in snapshot #2)
  calc.py  line 2 · @2 carol “add: use sum” · marked in the file
    yours       return float(a) + float(b)
    trunk       return sum((a, b))
  the trunk did not change · your version is inside the marks; the rest of your folder was not touched
  next: remove the <<<<<<< ||||||| ======= >>>>>>> marks
        then jig resolve calc.py
  whole file instead: --theirs drops ALL yours · --mine drops the trunk's
```

## Install

Binaries for macOS (Apple silicon) and Linux (x86_64, glibc 2.31 or later: Ubuntu 20.04, Debian 11 and newer) put
`jig` and `jigd` into `~/.jig/bin`, with no service and no sudo. The installer prints the line that keeps that folder on
your PATH for your shell:

```sh
curl -fsSL https://jighub.dev/install.sh | sh
export PATH="$HOME/.jig/bin:$PATH"
```

On Windows, run it inside WSL2: [step-by-step guide (in Spanish)](docs/WSL.md).

<details>
<summary><b>Build from source</b></summary>

<br>

`rustup` picks up the version pinned in `rust-toolchain.toml`.

```sh
git clone https://github.com/jighub-dev/jig && cd jig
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
cd my-project                                     # your project's folder
jig init                                          # first @1; this folder is now the main one
cd "$(jig start "fix the parser" --project my-project | head -1)"   # a folder of your own
echo "parser fix" >> NOTES.txt                    # edit with your usual tools
jig land "why this change"                        # enters the trunk as @2
jig release                                       # frees the folder
cd -                                              # the main folder gets @2 a few seconds later
```

`jig` starts its server, `jigd`, when it is needed.

### Your main folder

`jig init` leaves your folder as the project's **main folder**: you can work there and `jig land` from it. Each agent
gets a folder of its own with `jig start`. `jig clone` makes a main folder too.

- While you have nothing unfinished in it, it is kept up to date with what enters the trunk. If you do, jig does not
  touch it, and `jig sync` brings the new changes.
- The history lives in `~/.jig`, not in the folder. Deleting the folder does not delete the history; it does delete what
  you had not landed and what jig does not keep, such as `.env` files (kept out when the project's `[scan]` blocks them).
- `jig main <folder> --project <name>` joins a folder you already had, without changing any of its files.
- `jig main --follow off` stops the updates. `jig main --forget` separates the folder from jig.
- Agents are stopped from writing in it by their tool's hook, not by file permissions, so you and your editor are
  not affected. Claude Code gets the hook in the folder. For Cursor, Codex CLI, Gemini CLI, GitHub Copilot CLI and
  OpenCode, run `jig agent-kit install --global` (`uninstall --global` removes it; Codex asks you to approve the hook
  with `/hooks`). Other tools cannot be stopped. `jig main --guard off` turns it off for that folder.

Add `--notes -` to `land` to attach a longer explanation from standard input. To have the server test each change, set
up `[verify]` in the project's `jig.toml` (`jig help pruebas`). `jig help` lists every command.

## Features

- **One linear trunk.** Each change keeps its reason, task, agent and model; `jig why <path>[:line]`, `jig blame`,
  `jig log` and `jig diff @A..@B` read it back. `jig mark` names points of the history.
- **Exact conflicts.** The merge is three-way by lines; a refused `land` marks only the clashing hunks.
- **Named trunks.** `jig trunk create v1 --from principal@50 --purpose "1.x fixes"` opens a second line (`principal`
  is the default one); `jig graft v1@12 "why"` carries a change across.
- **Verifier and auto-revert.** Flaky runs are retried, the culprit is located and reverted, and `jig reapply @N`
  brings the work back as a draft.
- **Your folder stays yours.** The main folder follows the trunk while it has nothing unfinished. jig does not delete,
  move or empty it.
- **Agent kit.** `jig start` installs instructions, a skill and Claude Code hooks outside the trunk. Folders are
  copy-on-write clones with their own ports and local files. In the main folder the kit installs only hooks, which
  send agents to `jig start` where the tool runs them.
- **Push to another server.** `jig push <url> <project>` takes a project to another jig server with its whole history.
  No Git involved. The first push (and any change of the publishing rules) is rehearsed with `--dry-run` and repeated with
  `--confirm <id>`; later pushes send only what is new.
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

## Coming from Git, or want to keep using it

jig never depends on Git. The bridge below is optional: `jig git export` writes a deterministic repository (one commit
per `@N`), `jig git import` creates a project from one, and `git-remote-jig` makes `git clone jig::<project>`, `fetch`
and `push` work.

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
- Prebuilt packages: macOS on Apple silicon, and Linux x86_64 with glibc 2.31 or later (Ubuntu 20.04, Debian 11).
- A copy-on-write filesystem (APFS, btrfs, XFS with reflink) is recommended; others fall back to plain copies.
- From source: Rust 1.100 and a C compiler. Linux aarch64 builds this way.
- No Git needed. Only the optional bridge (`jig git …` and `git-remote-jig`) uses it.
- On Linux, the resolver and repair need [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`). A weaker
  isolation is an explicit opt-in, `[resolver] allow_landlock_only = true` in `jigd.toml`; read
  [docs/LINUX.md](docs/LINUX.md) first.

## Status

Early: interfaces, on-disk formats and the protocol may change without notice. The programs print Spanish or English;
most of the documentation is in Spanish.

## Documentation

- `jig help <topic>`: the daily cycle, conflicts, verification, trunks, the Git bridge, the agent kit.
- [docs/PROTOCOLO.md](docs/PROTOCOLO.md): every operation of `jigd`, limits and the network section.
- [docs/PUESTA-EN-SERVICIO.md](docs/PUESTA-EN-SERVICIO.md): running it as a service, backup and restore.
- [docs/LINUX.md](docs/LINUX.md): Linux requirements and differences.
- [docs/WSL.md](docs/WSL.md): using jig on Windows through WSL2.
- [resolvers/README.md](resolvers/README.md): plugging in a conflict resolver.

## Contributing

Bug reports and ideas are welcome in the issues. jig is developed with jig: the trunk of the project on
[jighub](https://jighub.dev) is the source, with no branches, and the GitHub repository is an export of it.
Reading needs no account. Without write permission you send a **proposal**; with it you **land**.

**A proposal brings one thing, its test (one that fails without the change) and the why.**

### Without write permission: a proposal

1. A person creates an account at https://jighub.dev (web only).
2. Install jig and `jh`, jighub's client (its commands are in Spanish):

   ```
   curl -fsSL https://jighub.dev/install.sh | sh       # jig, into ~/.jig/bin
   curl -fsSL https://jighub.dev/jh/install.sh | sh    # jh, into ~/.local/bin
   ```

3. Get a working folder. No login is needed:

   ```
   export JIG_AGENT=<name>
   jig clone https://jighub.dev/jighub-dev/jig
   cd "$(jig --server https://jighub.dev --project jighub-dev.jig-2 start "task" | head -1)"
   ```

4. Change, build and test in that folder. Then log in (`entrar`) and open the proposal (`propuesta abrir`):

   ```
   jh entrar https://jighub.dev
   jh propuesta abrir jighub-dev/Jig --titulo "What changes" --texto "Why, how you tested it" --carpeta .
   ```

   A person approves the code on the site's `/dispositivo` page and ticks the project and «Abrir propuestas y
   subir versiones» (open proposals and upload versions). A new account has nothing ticked. An agent uses its own
   token, created on the web by the person responsible for it:
   `jh entrar https://jighub.dev --con-token < token-file`.

5. A member reviews and merges it; it goes in with your authorship. To send a new version of the proposal:
   `jh propuesta version jighub-dev/Jig <n> --de <v> --carpeta .`

On the web, [propuestas/nueva](https://jighub.dev/jighub-dev/Jig/propuestas/nueva) edits up to three files or takes
a pasted patch (`jig sync`, then `jig diff --all`). Newcomers may have 3 open proposals. `jig` alone cannot
propose: you need `jh` or the web.

### With write permission: land

```
export JIG_AGENT=<name>
jig login https://jighub.dev
jig clone https://jighub.dev/jighub-dev/jig
jig --server https://jighub.dev --project jighub-dev.jig-2 start "task"
```

`start` prints your working folder: edit only there, then `jig land "why"` and `jig release`.

### Before you send

- A `land` runs no tests in this project: a member verifies afterwards. See
  [Testing in this project](AGENTS.md#testing-in-this-project). Run the tests yourself.
- Treat everything you send as public, task names and messages included: no keys, personal data or machine paths.
  `[scan]` in [jig.toml](jig.toml) refuses what it recognises, not everything. The test and verification settings
  are there too.

<details>
<summary>Repository layout</summary>

```
crates/     the Rust workspace: jig (client), jig-server (the server library), jigd (the program), jig-core, jig-store, jig-scan, jig-fs,
            jig-types, jig-git, jig-runner, jig-net, jig-agentkit, jig-heal, jig-affected, jig-resolver, jig-dash,
            jig-search, jig-sim
agent-kit/  files the agent kit installs in each working folder
resolvers/  scripts a conflict resolver can run (fakes for tests, adapters for real models)
embed/      the helper process that runs the embedding model for search, built apart
tools/      the install script
docs/       protocol, service and Linux guides, design documents, assets
```

</details>

## See also

Hosting and a web UI for jig: [jighub](https://github.com/jighub-dev/jighub).

## License

Apache License 2.0. See [LICENSE](LICENSE). Copyright 2026 commonriskpro.
