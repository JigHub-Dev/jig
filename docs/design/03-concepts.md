# 03. Concepts

The words jig uses, what each one means, and the Spanish terms you will meet. The steps are in
[05-flows](05-flows.md).

## Project and trunk

A **project** is one codebase on a server. It has at least one **trunk**, called `principal`.

A trunk is a straight, append-only line of changes. Each change has a number, written `@N`, starting at `@1`.
`@0` is the empty tree. There are no branches and no merge commits.

A project may have more **named trunks** (for example `v1`), each with its own numbering, queue, verification
and folders. They share stored content, so creating one copies no data. A change of another trunk is written
`v1@12`. Names are checked in `crates/jig-types/src/trunk.rs`; the engine side is
`crates/jig-server/src/trunks.rs`.

**Tip** is the last change of a trunk.

A **marker** is a name for a change, such as `@v1.4`. It is server metadata, not a change. `@punta` (tip),
`@verde` and `@verde-completo` are reserved and kept by the server (`crates/jig-server/src/markers.rs`).

## Manifest and change

A **manifest** is the list of files of one state: path, kind, content hash and size. Content is stored by hash.
A **record** is one entry of the trunk log: its number, its manifest, what changed, the author and why
(`TxRecord` in `crates/jig-types/src/model.rs`). Kinds: import, origin of a named trunk, land, revert.

## Working folder

`jig start "task"` gives an agent a **folder**, named `<project>-NN`. It holds a copy of the tree at one `@N`,
its **base**. The agent edits there with any tool. Folders are made with copy-on-write clones where the
filesystem allows it, and get their own slot number and port base so that agents do not collide.

The **draft** is what differs between the base and the folder now.

The `.jig/` directory inside a folder is jig's own. It never enters the trunk.

`jig release` frees the folder for another task. It refuses while there is work that did not land, unless you
pass `--discard`.

## Main folder

The **main folder** is the person's own folder of a project: the one where `jig init` created it, or the one
`jig clone` made. The person edits there and lands from it. Agents still get one folder per task with
`jig start`. A project has at most one, named `<project>-00`, on the principal trunk. It is never handed out by
`start` and cannot be released. jig does not delete, move, rename or empty it.

- **Kept up to date.** While it is clean (no draft, no conflict marks, nothing queued or half written), what
  enters the trunk is written into it, the same way `sync` does. If it has anything unfinished, it is left as it
  is and `jig sync` brings the new changes. `jig main --follow off` turns this off.
- **History is elsewhere.** It lives in the jig home (`~/.jig`). Deleting the folder loses what had not landed
  and what jig does not keep (for example `.env`, when `[scan]` blocks it), not the history.
- **Adopting.** `jig main <folder> --project P` makes a folder you already had the main one without changing
  any of its files. Differences become the draft.
- **Agents stay out.** The hook an agent tool runs before writing refuses it there, sends it to `jig start`
  and leaves paths jig ignores alone. It exists only in tools with such a hook ([05-flows](05-flows.md#the-main-folder));
  it is not a file lock. `jig main --guard off`, typed by a person, turns it off for the folder.
- **Empty directories.** One the person has there and the trunk does not is no change: it is not listed or
  counted, `jig land` leaves it out, and it stays on disk. In an agent's folder a new empty directory is a change.
  Where the trunk brings a file or link of the same name, a directory holding only directories gives way to it.
  One holding anything else, ignored or not, stays: `sync` and `status` name what is missing, and the folder does
  not count as up to date.
- **Separating.** `jig main --forget` removes `.jig/` and what the agent kit added, and nothing else.

### Telling that a folder is jig's

From another program: look for the nearest `.jig/folder.json`, going up from the path. It has `project` and
`folder`; the main folder also has `"main": true`.

## Photo

A **photo** (snapshot) is a saved state of one folder. jig takes them on its own at risky moments, and
`jig status` takes one unless told not to. `jig photos` lists them; `jig undo <photo>` goes back.
`jig discard` returns files to the base, after taking a photo.

## Land

`jig land "why"` asks the server to merge the draft onto the tip. If it enters, it becomes the next `@N`.
The server does a three-way merge per file: base, mine, trunk's tip.

It can also end as:

- a **conflict**: nothing enters;
- **pending approval**: it touches a protected zone and waits for a person;
- **refused**: blocked content, a failed check, or a draft that deletes or replaces too much;
- **nothing to land**: the trunk already has it.

Changes waiting at the same time may enter as one **batch**, with one check, as consecutive numbers
(`crates/jig-server/src/batch.rs`).

A change carries a **change card** (`ficha`): reason, task, agent, model, notes, links to other changes, and what the server
checked, kept apart from what the agent only declared (`crates/jig-types/src/dossier.rs`).

## Short definitions

| Term | Meaning |
| --- | --- |
| draft | What differs between a folder's base and the folder now. |
| clash | Two sides changed the same thing and no rule can combine them. Also called a conflict. |
| hunk | One stretch of lines that clashes. `sync` marks each one. |
| photo | A saved state of one folder. |
| gate | A check a change must pass before it enters: the content filters and brakes before it is queued, then `[commands] check` and zone commands on the batch. (In garbage collection, the "gate" of a project is the door `gc` closes while it deletes: `crates/jig-server/src/gate.rs`.) |
| brake | A guard that stops something costly or destructive: mass delete, overwriting most of a file (`Clobber`), or relaunching the resolver on the same clash. |
| incident | The record that a verification failed and the verifier could not settle it alone. It closes with a green, or when a person dismisses it (`jig verify --dismiss`). |
| server execution | Whether a server runs a project's commands. Off for one project (`server_exec`), or for all on a `host_only` server. |
| trust | A person's approval, on their own machine, of the commands a cloned project wants to run (`jig trust`). |
| change card | What a change records about itself: reason, task, agent, notes, links and what the server checked. |
| folder card | The server's state of one working folder: owner, task, base, photos (`crates/jig-server/src/card.rs`). |

## Conflict

A conflict happens when both sides changed the same thing and no rule can combine them. The default rule is a
merge by lines. Other rules depend on the path: `keys` (JSON by key), `set-lines`, `union`, `regenerate` (lock
files and generated code) and renumbering of migration files (`crates/jig-core/src/rules.rs`,
`crates/jig-core/src/merge.rs`).

### `union`: files that grow at the end

When two changes add lines at the same point, such as the end of a file, the default rule refuses the second:
it cannot know which goes first. The `union` rule keeps both, the trunk's first. It is not the default. Declare
it for files where the order between two additions does not matter much: registries, lists of entries,
a CHANGELOG.

```toml
[[merge.rules]]
paths = ["CHANGELOG.md", "src/registry.ts"]
rule = "union"
```

Do not use it for code where order changes behaviour, or for structured text where two appended blocks can
break the syntax. Changes to the same existing line still clash. A new rule counts once it is in the trunk, so
land `jig.toml` first (`jig land --paths jig.toml "..."`). The first rule that matches a path wins. A refused
`land` whose clash is two additions at the end of a file says which block to add.

A refused `land` leaves the marks in the clashing files and says so. `jig sync` brings the trunk into the folder and
marks only the clashing hunks, with `mine`, `base` and `theirs`
sections. `jig resolve <path>` closes each file. A project may enable a **resolver**, an external command that
tries first ([resolvers/README.md](../../resolvers/README.md)).

### Renamed files

An edit to a file that somebody else renamed lands on the new name, and a rename takes with it the edits others
made to the old one. A rename is followed only when it is exact: one file removed and one added with the same
content, and the file not empty. The trunk is read change by change, so a chain of renames is followed; a file
renamed and edited in the same change is not.

Disagreements about a name are conflicts: two different new names, delete against rename, a new file inside a
folder somebody else moved, and two files that end with one name. When both sides removed a file and the pairing
is not clear (at least half of the lines in common counts), it is a conflict too, never two copies. The note of
the conflict has the two names, the change of the trunk and the `jig resolve --theirs` or `--mine` command; one
`resolve` closes every path the conflict holds. Undoing and grafting do not follow renames.

A server that does this lists `follow_renames` in `ping`; a copy follows them only when its server does.

## Verify and green

**Verification** runs the project's tests on a state of the trunk after changes entered. `[verify] mode` in
`jig.toml` says when: `manual` (only when asked), `idle` (when the machine is quiet) or `continuous` (after
every change). The runs happen in `jigd` or on a runner.

A **green** is a state that passed. It has a level: `check`, `affected` (only what the change touches) or
`full`. `@verde` is the last green the verifier recorded. `@verde-completo` is the last one that passed the whole
battery. A green says what it did not run.

## Culprit and revert

When a run fails, the server looks for the **culprit** among the changes since the last green. It reruns to
detect flaky tests, narrows to what failed, and tries subsets of the changes
(`crates/jig-heal/src/search.rs`, `crates/jig-server/src/verify/runner.rs`).

A **revert** is a new change that undoes an earlier one. History is not rewritten. The verifier does it on its
own; `jig revert @N --reason "..."` does it by hand. If the search cannot pin one change, or the undo is not
clean, nothing is reverted and the change is reported.

`jig reapply @N` brings a reverted change back as a draft. A project may enable a **repairer** that retries it
(`crates/jig-server/src/repair.rs`).

## Graft

A **graft** carries a change, or a range, from one trunk to another: `jig graft v1@12 "why"`. It is a normal
three-way merge onto the destination plus a link to the origin. It is not a parent edge
(`crates/jig-server/src/graft.rs`).

## Zone and approval

A **zone** (`[[zones]]` in `jig.toml`) is a protected part of the tree ([07-security](07-security.md)). A change that touches it waits for a
person (`jig approvals`, `jig approve`, `jig reject`). `jig reclaim` brings back a rejected one. A **freeze** is
a time window in which a trunk takes no change.

## Versions and releases

Two different things:

- `jig release` frees a working folder. It does not publish anything.
- A **version** of jig itself is identified by the trunk number it was built from, such as a release `243`.
  `jigd --version` shows the program version and that number when the build recorded it, as
  `jigd 0.1.0 (trunk @243)` in every language; scripts can also ask with `--json`.

For your own project, name a release point with a marker (`jig mark create`), or export the tree with
`jig export` (also `--green`).

## Copies

- **Clone** (`jig clone`): a replica of a server's project, to work on it from another machine.
- **Copy** or **derivative** (`jig copy`): a new project with the history of another.
- **Push** (`jig push`): send a project and its history to another jig server.
- **Export** (`jig export`): write one tree to a plain folder.

## Glossary: Spanish to English

Messages, help topics and some names are in Spanish.

| Spanish | English | Where you see it |
| --- | --- | --- |
| aprobación, aprobar, rechazar | approval, approve, reject | `jig approvals` |
| aviso | notice, warning | `status`, `land` |
| borrador | draft | `status`, `diff` |
| buscar | search | help topic |
| carpeta | working folder | `start`, `folders` |
| carpeta principal | main folder | `init`, `main`, `folders` |
| choque, conflicto | clash, conflict | `land`, `sync` |
| ciclo | the daily cycle | help topic |
| códigos | exit codes | help topic |
| cola | land queue | `queue` |
| copia | clone or copy | `clone`, `copy` |
| corrida | a test run | `runs`, `verify` |
| culpable | culprit | `verify` |
| derivado | derivative | `derivatives` |
| entrar, entró | to land, landed | "Entró @7" |
| esperando aprobación | waiting for approval | `trust`, `land` |
| ficha | change card | `show` |
| foto | photo (folder snapshot) | `photos`, `undo` |
| freno | brake (refusal of a risky change) | `land` |
| hogar | jig home | `--home`, server messages |
| injerto, injertar | graft | `graft` |
| lote | batch | `land` |
| marcador | marker | `mark` |
| motivo | reason | `land`, `log` |
| no entró | did not land | `land` |
| nota | note | `note` |
| órdenes | a project's commands | `trust` |
| pendiente | pending | `land`, `board` |
| pruebas | tests | help topic |
| punta | tip | `status`, `@punta` |
| reaplicar | reapply | `reapply` |
| reparador | repairer | `repair` |
| resolutor | conflict resolver | `[resolver]` |
| respaldo | backup | `backup`, `restore` |
| retenido | held, not reverted or not yet entered | `status`, `land` |
| revertido, reversión | reverted, revert | `status`, `show` |
| sin probar | untested | "Entró @7 sin probar" |
| soltar, liberar | release a folder | `release` |
| subir | push, upload | `push` |
| tablero | board | `dash`, `board` |
| tarea | task | `start` |
| tope, cupo | limit, quota | errors |
| tronco | trunk | everywhere |
| tropiezos | recorded errors ("paper cuts") | `cuts` |
| unir | merge | `land` |
| verde, verde completo | green, full green | `verify`, `@verde` |
| verificar | verify (run the tests on the trunk) | `verify` |
| zona | protected zone | `zones` |
