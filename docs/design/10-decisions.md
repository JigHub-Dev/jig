# 10. Decisions

The large choices visible in the code. Each: context, chosen, rejected, cost.

## No Git underneath

- **Context:** many agents edit the same code at once. Git assumes people who take turns.
- **Chosen:** own store, trunk log and merge. Git is a bridge for import, export and `git clone`
  (`jig-git`).
- **Rejected:** a layer of scripts or a server on top of a Git repository.
- **Cost:** jig has to do storage, merge, history and transfer itself. Git tools reach a project only through
  the bridge.

## A linear trunk, not branches to manage

- **Context:** long-lived branches postpone clashes and need someone to reconcile them.
- **Chosen:** each agent works in its own folder and `land`s small changes as `@N`. Clashes are found at
  `land`. Extra trunks exist, each linear, with `graft` between them ([03-concepts.md](03-concepts.md)).
- **Rejected:** branch, pull request and rebase.
- **Cost:** history has no branch structure. Unfinished work stays in a folder, not on the server's trunk.

## Content store: loose first, deltas and zstd later

- **Context:** a `land` must be fast and history must stay small.
- **Chosen:** contents named by their BLAKE3. New ones are written loose and raw. Repacking makes packs of
  own-format deltas, compressed with zstd level 3 (`crates/jig-store/src/delta.rs`, `crates/jig-store/src/zframe.rs`,
  `crates/jig-store/src/pack.rs`).
- **Rejected:** compressing on the `land` path; a delta library.
- **Cost:** a format to keep stable on disk, older pack version included. Disk use is higher until a repack.

## Copy-on-write folders

- **Context:** one folder per agent must be cheap, and agents use ordinary tools.
- **Chosen:** real folders cloned by the filesystem (`crates/jig-scan/src/tree.rs`), photographed by size and time.
- **Rejected:** a virtual filesystem; one shared checkout.
- **Cost:** best on filesystems with reflinks; elsewhere files are copied.

## The person's folder stays, and the history does not live in it

- **Context:** a person wants to keep working in the folder where the project was created, while agents work in
  their own.
- **Chosen:** that folder is the main folder. It follows the trunk only while nothing in it is unfinished, and
  jig never deletes, moves or empties it. The history stays in the jig home; the folder holds only `.jig/`.
- **Rejected:** keeping the history inside the folder. An accidental delete would take it too; a synced folder
  (iCloud, Dropbox) could corrupt it; and a copied folder would look like the same project twice.
- **Cost:** copying the folder does not copy the project (`clone`, `copy` and `backup` do). Another program has
  to read `.jig/folder.json` to know the folder is jig's ([03-concepts.md](03-concepts.md#main-folder)).

## Agents are stopped by their tool, not by the disk

- **Context:** agents must not write in the person's main folder, and the person and their editor must.
- **Chosen:** the hook each agent tool runs before writing, with one decision for all of them.
- **Rejected:** read-only files or `chmod`, which stop the person too.
- **Cost:** a tool without such a hook is not stopped, and a program that writes on its own gets through. In
  both, what stays is that an unfinished folder stops following the trunk and nothing is lost.

## Verify after entering, and revert

- **Context:** running the whole battery before each `land`, in each folder, does not scale with agents.
- **Chosen:** the server verifies the trunk after changes enter, searches for the culprit and reverts it.
  A project can tell agents not to run tests (`[verify] agents_test = false`). A light gate before entering
  (`[commands] check`) is optional.
- **Rejected:** a full test gate per change.
- **Cost:** the tip can be broken for a while. `@verde` marks the last tip that passed.

## One verification battery at a time

- **Context:** each battery uses the whole machine; several at once starve everything.
- **Chosen:** one turn per `jigd`, `principal` first (`HeavyTurn`). A verifier that only waits for a runner
  gives its turn away.
- **Rejected:** one battery per project or trunk in parallel.
- **Cost:** verification of other projects waits. Runners move the load to other machines.

## Shared threads and wake-ups

- **Context:** a thread and a polling clock per trunk grow with the number of projects.
- **Chosen:** shared lanes and one timer (`crates/jig-server/src/background.rs`); event streams woken by appends.
- **Rejected:** a thread per trunk; polling diaries.
- **Cost:** a small scheduler to maintain, and lanes can queue behind each other.

## Memory capped and given back

- **Context:** a server that parsed a big tree once stayed that big.
- **Chosen:** byte-capped caches shared by all projects, idle release, allocator trimming
  ([08-performance.md](08-performance.md)).
- **Rejected:** caches per project without a total cap.
- **Cost:** the first request after a pause is slower (measured there). On macOS `jigd` restarts itself once
  to set the allocator.

## One library, two kinds of server

- **Context:** a person's server has working folders and runs commands; a hosting server for many people must
  do neither.
- **Chosen:** `jig-server` is a library. The `person` feature adds folders, commands and local hooks, and
  `jigd` turns it on. Without it the library opens only to host (`Server::open_hosting`). jighub, the sibling
  project, is built as a separate program on the same engine.
- **Rejected:** one program that does everything behind configuration only.
- **Cost:** two builds to keep working. `jigd` also has `host_only`, on by default when exposed.

## One door for running commands

- **Context:** many paths could start a project's command, and one forgotten check would run it.
- **Chosen:** one module starts them and refuses on `host_only` or server execution off
  (`crates/jig-server/src/project_exec.rs`), on top of a permit (`ExecPermit` in `jig-runner`).
- **Rejected:** a check in each operation.
- **Cost:** every new kind of command has to go through that module.

## Stop new secrets, not old ones

- **Context:** blocking on a secret that is already in the trunk would stop every folder, and protect nothing.
- **Chosen:** a new or changed secret is judged by `[scan]`; one the trunk already holds is taken as it is.
  A history upload leaves refused files out, names them and continues.
- **Rejected:** failing the whole folder or the whole upload.
- **Cost:** an old secret stays until someone removes and rotates it. An imported history can be incomplete.

## The secret filter is off until a project asks

- **Context:** a project without `[scan]` got different rules depending on its age, and public projects were warned
  even with the rule off.
- **Chosen:** without `[scan]` nothing is stopped and nothing is warned, in every project. Writing `[scan]` in
  `jig.toml` turns it on. This replaces the earlier rules that older projects kept blocking `.env` and key files
  and that public projects were always warned.
- **Rejected:** keeping a per-project default stored by the server.
- **Cost:** a project that relied on the old block has to write `[scan]`. A secret can enter unnoticed until it does.

## Tokens are issued elsewhere

- **Context:** accounts, passwords and organizations are a product of their own.
- **Chosen:** `jigd` only validates tokens from configured issuers and reads scopes and claims.
- **Rejected:** users and passwords inside jig.
- **Cost:** network access needs an issuer. The local socket needs none.
