# 05. Flows

The main operations, step by step, with their errors. Error messages are in Spanish in the code; each is quoted as
written, with an English gloss. `{…}` marks a value filled in at run time. Error codes and exit codes are listed in
[PROTOCOLO.md](../PROTOCOLO.md), «Códigos de error». Terms: [03-concepts](03-concepts.md). Storage:
[04-storage](04-storage.md).

## Common to all requests

- The CLI sends one JSON request to `jigd` and starts `jigd` if nothing listens (`crates/jig/src/client.rs`).
- A lost connection or a restarting server is retried with the **same request id**. `start`, `sync`, `release` and others
  replay a remembered answer; `land` also checks the trunk (`ledger.rs`).
- A folder belongs to one agent. Another caller gets «la carpeta {id} ya no es tuya: es de {owner} (tarea: {task}) y tú
  eres {agent}. Usa jig start para tener la tuya» (*the folder is no longer yours*; `details.reason = not_owner`).

## start

`jig start "task"` gives the caller a working folder (`folder_ops.rs`, `Project::start_as`).

1. A copy of a server project first pulls the server's tip. Offline, it starts from what it has and adds a warning.
2. Validate the agent name and apply the project's policy for an agent that already holds another task.
3. Reserve under the allocation lock (`Project::reserve`), in this order:
   - the busy folder with the same explicit agent and task: returned as `existing` (recreated if it was deleted);
   - else a free folder, reset to the tip: `reused`;
   - else a new folder `<project>-NN` with the next slot (and port range): `created`.
4. Fill the folder. A clone from a template uses copy-on-write where possible; `relocate` or `setup` commands run if
   configured and allowed.
5. Answer with path, `base_tx`, tip, how far behind, ports, and which paths other folders are changing.

The slow part runs outside the allocation lock, so starts run in parallel.

Errors: «la tarea no puede estar vacía» (*empty task*); «nombre de agente no válido: …» (*invalid agent name*); «ya tienes
la carpeta {id} ocupada con otra tarea: …» (*you already hold a folder*, only if the policy refuses); «el proyecto ya
tiene {N} carpetas y todas están ocupadas» (*all folders busy*, `Busy`); «{path} ya existe y no es una carpeta de jig»
(*the path exists and is not a jig folder*). A failed creation removes the folder and its card.

## The main folder

What it is: [03-concepts](03-concepts.md#main-folder).

`jig init` creates the project from the folder (it may be empty) and leaves that folder as the main one. It does
not call `start`.

`jig main <folder> --project P` adopts a folder. An empty or missing one is filled with the tip. In one with
files, only `.jig/` and the agent kit are written:

1. The base is the change `@M` whose tree differs from the folder in the fewest paths (the newest on a tie).
2. A path whose content the trunk once had at that path has that content as its base: it is not unlanded work.
3. Any other difference, a missing file included, is part of the draft, and `sync` merges it three ways.
4. A photo is saved first. Files that `land` would not take and the trunk does not have are listed in
   `.jig/local-ignore` and left alone.

It refuses if the project already has a main folder that exists, and for the home directory, `/`, and folders
inside jig's home, the work root or another jig folder. With `.git` present, jig's files are added to
`.git/info/exclude`.

**Keeping agents out.** The decision is one (`main_guard` in `crates/jig/src/hook_cmd.rs`): by path, less what
jig ignores, and for command lines only what is known to write (`scope::main_write`). Each tool hands its call
over and is told no in its own format (`crates/jig-agentkit/src/agents.rs`, with the page each format comes from):

| Tool | Hook | Where |
| --- | --- | --- |
| Claude Code | `PreToolUse` | `.claude/settings.local.json` of the folder |
| Cursor | `preToolUse` | user `hooks.json`; also the folder's if it has `.cursor/` |
| Codex CLI | `PreToolUse` | user `hooks.json`, once approved with `/hooks` |
| Gemini CLI | `BeforeTool` | user `settings.json` |
| GitHub Copilot CLI | `preToolUse` | user `hooks/jig.json` |
| OpenCode (version 2) | `execute.before` | user plugin `jig-main-folder.js` |

User files are written only by `jig agent-kit install --global`, for the tools whose configuration directory
exists. `jig main`, `init` and `clone` name the ones without the hook, and two that are never counted as
stopped: Codex (the hook waits for the person's approval, which jig cannot see) and an OpenCode whose
`--version` says 1 or nothing. A file write whose path jig cannot read is refused when the session is in a main
folder. The fields a Cursor or Copilot file edit
carries are not in their documentation: jig reads `file_path` and `path`. Other tools have no hook here and can
write. The switch is the file `.jig/guard-off` of the folder.

**Following the trunk.** After a change enters (land, revert, or a pull into a copy) and when `jigd` starts, one
thread waits a few seconds to gather notices, then syncs each main folder that follows and is clean. It does not
poll. If the folder is locked, it tries again on the next notice. A copy of a server learns of other people's
changes only while its `jigd` is running.

**Moved, copied, deleted.** A main folder moved on the same machine is recognized by a token in its marker and
its new path is recorded. A copy made while the original is still there is refused, naming the main one. A
deleted main folder is not created again on its own; `jig main <folder>` fills it.

## sync

`jig sync` brings the trunk into the folder (`Project::sync`, `FolderCtx::sync_at`).

1. In a replica, pull from the server first; without it `sync` fails rather than call a stale folder current.
2. Take a photo (scan) of the folder.
3. Plan a three-way merge: base = what the folder started from, one side = the folder, other = the tip
   (`jig_core::sync_plan`, merge rules of `[merge]`).
4. Write incoming changes into the folder, run `regenerate` commands, and move the base forward. With conflicts, the base
   `@N` stays.
5. Mark conflicts in the files (`conflict_marks.rs`): `<<<<<<< mine`, `||||||| base`, `=======`, `>>>>>>> theirs`.

The answer lists what entered, conflicts, joined and renumbered files, what stays as draft, and files skipped because they
changed while writing. With `--resolve`, a configured resolver tries the conflicts.

Errors: «la carpeta {id} no tiene una tarea activa; usa jig start» (*no active task*).

To close a conflict: edit the marked stretches, then `jig resolve <path>`; or take a whole side with `--mine` or
`--theirs`. Errors: «{path} no tiene un conflicto abierto en la carpeta {id}» (*no open conflict*); «{path} todavía tiene
marcas de choque …» (*marks still there*, `marks_left`); «el tronco volvió a cambiar en {path}, después de marcarlo, …:
jig sync lo marca de nuevo contra lo último …» (*trunk moved again*, `stale_marks`).

## land

`jig land "why"` puts the folder's change on the trunk (`land.rs`, `batch.rs`).

### The order, in one list

For a folder on the server that owns the trunk. Steps 1 to 9 are `FolderCtx::land_once` in `land.rs`; 10 to 14
are the batch in `batch.rs`.

1. The CLI saves the request in `.jig/land-request.json`. If an earlier one got no answer, it asks about that
   one first.
2. Under the folder's lock: check the owner. If this request id already entered, answer as before. Refuse a
   closed trunk.
3. Take a photo of the folder. **The folder card is saved** with it. Refuse if jig's conflict marks remain.
4. Compute the draft (photo against base). `--mine` or `--paths` selects part of it; the rest stays as draft.
5. Gates, before anything is queued (table below). `--dry-run` stops among them and says what would enter.
6. Content that brings back a reverted change is tested now, if this server runs commands.
7. In a clone, the change goes to the server from here (see «land from a clone»).
8. If a zone or a review request needs a person, store it as a **pending approval** and release the folder. The
   answer has `pending: true` and the CLI exits with 6 ([07-security](07-security.md)).
9. Otherwise queue a job and wait.
10. The batch joins each change onto the tip, in queue order (`jig_core::plan_batch`). A change that clashes only
    with an earlier member waits one more pass, because that member might be rejected.
11. It runs `[commands] check` and the commands of touched zones once over the joined tree. If that fails, it
    bisects to find the culprits (`settle`, at most `bisect_max_checks`, default 12) and lets the rest in.
12. Store the manifests, flush the blobs, write the answers to the ledger durably.
13. Take the commit lock. If the tip moved, forget those ledger entries and plan again (up to 50 passes).
    Otherwise **append to the log**: one record per change, consecutive `@N`. The verifier is notified.
14. Each waiting request then updates its own folder: **the card is saved** with a pending write, the files are
    written, and the card gets the new base (`rebase_apply`). The folder stays busy until `release`.

So the card changes before the append only to record the photo (or an approval). Its base moves after the append.
If the server dies between 13 and 14, `finish_interrupted_land` completes the folder.

There is no worker thread. The first waiting `land` leads the batch: if another `land` is in the server, or one
from somebody else arrived or ended lately (the last second, or 20 × `window_ms` if longer), it waits up to
`window_ms` (default 50) for company; a lone `land` does not wait,
and neither does one whose batch runs no `check` or zone command here (a server that only hosts runs none). It takes up to `max_size` (default 32) jobs, runs the batch, and hands the lead to the next waiter.

| Gate | Message (gloss) |
|---|---|
| Empty motive | «el motivo del land no puede estar vacío» (*empty motive*) |
| Marks left | «{paths} todavía tiene marcas de choque de jig sin resolver: …» (*unresolved marks*) |
| Secrets and private content | `screen`, `secret_gate`, `private_gate` in `landfilter.rs`; see [07-security](07-security.md) |
| Size and quota | `QuotaExceeded`: «no cabe: quedan {N} bytes …» (*does not fit*) |
| Overwrite brake | `Clobber`: the change removes most of a file and `replace` does not name it |
| Mass delete | «el borrador pierde {N} archivos … repite con jig land --allow-mass-delete …» (*too many deletions*) |

Where the server runs no project commands (`exec_off`), changes enter without `check` and the answer says `checked:
false` and why.

### Errors

| Code | Message (gloss) |
|---|---|
| `Conflict` | «{N} archivo(s) chocan con el tronco» / «… o con otro cambio del mismo lote» (*files clash with the trunk or with another change of the batch*). `details.conflicts` lists them. |
| `CheckFailed` | «el comando check falló con código {N}» (*check failed*) or «… superó el límite de {N} s y se detuvo» (*timed out*). The folder is synced, so it holds the trunk plus your change. |
| `CheckFailed` | «el comando de la zona «{zone}» falló con código {N}» (*zone command failed*) |
| `Busy` | «lote demasiado roto: se agotaron las corridas de check sin dar un veredicto; vuelve a intentar jig land» (*too many failures in the batch; retry*) |
| `Busy` | «el tronco avanzó demasiado rápido para confirmar el cambio; vuelve a intentar jig land» (*trunk moved too fast*) |
| `InvalidArgument` | «el cambio a jig.toml no se acepta: …» (*invalid jig.toml*) |

If the change entered but the folder could not be updated, the answer is still success, with a warning. After a restart,
`finish_interrupted_land` completes the folder. Nothing to enter is not an error: `landed: false`, exit 7, and if the
content is already in the trunk, its `@N`.

On a conflict, `land` photographs the folder and writes the marks `sync` would write into the files
that clash, and into nothing else: no other file takes anything from the trunk and the base does not move
(`conflict_marks.rs`, `mark_land_clash`). A clone first brings its copy of the trunk up, not the folder. A renamed file is left to `sync`, which moves it first. `details.marked` lists them and `details.photo` is the photo of the folder as it
was; the first line of the output says it. Files with no text to mark (deletions, binaries, names) get none. With a
resolver configured, `land` tries it first (`resolve.rs`, `land_with_resolver`) and, if it fails, the folder is not
touched: run `jig sync`, fix, land again.

`undo` back to before the marks forgets them, so that closing the clash takes an explicit `--mine` or `--theirs`.

A reason over 500 characters is cut by the CLI at a sentence or a word; the rest goes whole at the start of the notes.

### land from a clone

The copy sends the change with its base to the server (`replica.rs`, `land_replica`): upload missing blobs
(`blob_missing`, `blob_put`), then `land`. The request is saved in the folder (`.jig/pending.json`) before sending, so a
lost answer is asked again with the same id («repite jig land: se envía la misma petición y no entra dos veces», *retry:
it cannot enter twice*). A conflict found by the server is marked in the files that clash, as in a local project.

`land` ends once the server confirms the folder's own change; what others landed is not brought into the folder. The
folder's base takes the files that entered, so later edits and `land`s build on them, and the base number stays behind
until `status`, `sync`, `start` or `jig test` brings the rest (the CLI says so in one line, and `--json` carries
`base_tx`). If the server joined, renumbered, regenerated or moved a file of the change, the copy and the folder are
brought up before answering. A copy that does not hold the landed `@N` yet is not joined into the folder (`landed_tx`
in the folder card): that `sync` fails until the server answers.

### land without a connection

A `land` that gets no answer is queued in the folder (`land_queue.rs`, `.jig/queue/L<n>.json`) and answers
`landed: false, queued: true, local: "L3"`. `L` numbers count up per copy, are never reused and are not `@N`.

- The folder's base does not move. Each entry records the tree after it; `status`, `diff`, `discard`, `cat --base` and
  the next `land` measure from the last one. `sync` is refused while the queue waits.
- The first entry is also `.jig/pending.json`, so a jig that does not know the queue sends that same request before
  anything of its own. If such a jig moved the base, the queue is not sent blindly: entries the base already holds are
  dropped, and otherwise the queue stops.
- `status`, `sync`, `start` and `land` send the queues of every folder of the copy, oldest first. A folder that is stuck
  does not hold the others. With something to send they try the server again, even right after a failed connection.
- The minute tick of the copy's `jigd` sends them too, with a session, so nobody has to run anything in the folder. It
  uses the same path under the same folder lock (a folder an order holds waits for the next tick).
- After a reboot the home's `jigd`, when launchd or systemd runs it (`jig service`), starts the `jigd` of each copy
  with a queue waiting for the network (`wake.rs`), as `jig` does: the same binary with
  `--work <copy>/work --idle-exit 900 --home <copy>`. It decides from the index on disk, one copy at a time, a minute
  after starting and 30 s apart. A stopped queue, one of 89 days or more, or a copy with no saved session is not
  woken; one that fails to start is noted in `jigd.err` and left until that `jigd` starts again. Without the service,
  a copy's `jigd` starts with the next command on it.
- Only an order of the folder changes its files: it brings the folder up to date once its queue is empty, and marks a
  clash. The tick, and an order of another folder, change no file of it (no `sync`, no conflict marks) and leave the
  base behind: what entered is in the base and in `landed_tx`, and the next `status`, `start` or `sync` there brings the
  trunk. A try of the tick that fails is repeated after 1, 2, 4 … 30 minutes,
  starting over when the server stops answering and answers again. `jigd` does not exit for idleness while something
  waits.
- What entered or stopped while its owner was not asking is kept (`land-queue-said/<folder>` in the store) and said once
  at the folder's next command.
- A stopped queue (or one too old to be sent by itself) shows outside its folder until it is fixed or dropped: first in
  `jig folders` (`queued`, `queue_stopped`), as one line in `status` and `start` of any folder of the copy, and as a
  count per project in `jig projects`. The folders with a queue are listed in the store (`land-queues/`); for the
  copies of each server, `jig projects` counts that list from disk without starting a `jigd`, waiting and stopped
  together (`queued`).
- Each entry keeps its request id, so a request cut halfway does not enter twice. After 90 days a person is asked first.
- A clash, a refusal or a pending approval at one entry stops that queue: what had entered stays, the rest is draft
  again (clashes are marked, then or by the next `sync` or `land` of the folder) and the next `land` takes it all.
- An expired session or a withdrawn permission keeps the queue: sign in with `jig login`.
- `release` refuses while there is a queue; `jig release --discard --drop-pending` drops it.
- The card lists the queued trees (`queued`), which keeps their contents from garbage collection.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Done. |
| 1 | Any other error (not found, blocked path, I/O, corrupt, internal). |
| 2 | Invalid argument. |
| 3 | Conflict. |
| 4 | Refused by `check` or a zone command. |
| 5 | Retry: busy, shutting down, or too many requests. |
| 6 | `land` is waiting for approval. |
| 7 | Nothing to land. |
| 8 | Unsupported here (also `jig test` where `agents_test = false`). |
| 9 | The events cursor is gone. |
| 10 | Forbidden: a permission is missing. |
| 11 | The trunk is closed. |
| 12 | Too many open trunks. |
| 13 | Over the project's quota. |
| 14 | A cloned project's commands wait for `jig trust`. |
| 15 | `Clobber`: a file would be mostly replaced. |
| 16 | `release` refused: work has not landed. |

## verify and revert

The server can run the project's tests after changes enter (`[verify]` in `jig.toml`, `verify/runner.rs`). `land` does
not wait for this.

Modes: `continuous` (after every change), `idle` (when the machine is quiet), `manual` (`jig verify --now`). The battery
can also run on a registered runner (`jig runner`); `runs_on` names the labels it needs.

With `full_when_idle = true` (off by default; not in `manual` mode) a tip that is green without the full battery
(`green = "affected"`, for one) gets one full run when nothing is being landed, no other run is due and `min_pause_s`
has passed. It is once per tip, also when it ends red or without a result. A change that enters while its battery runs
stops it, blaming nobody, and is verified first: the full run is only for idle time, and it is tried again on the new
tip. Once the battery has failed, the search for the culprit is not interrupted.

While the trunk is red, `jig verify` also prints the stretch of the failing run's output that matters.

One round:

1. Nothing to do if the tip is already green.
2. Run the battery, or the selection given by `affected`, in the `.verify` folder. A change to `jig.toml` cannot weaken
   the rules of its own round.
3. Pass: `@verde` moves to the tip (`mark_green`).
4. Fail: repeat. A pass on repeat marks the test flaky and blames nobody. A timeout or a missing command is
   *no signal*: nobody is blamed.
5. Otherwise search for the culprit among the changes since the last green (`jig-heal`, `investigate`; at most
   `max_search_runs`, default 12). It tries the tip without the suspect.
6. A single reliable culprit is **reverted**: a new record of kind `Revert { of }`, by `jigd`, that undoes only that
   change (`fn revert`). The log is never rewritten.

The search gives up and opens an incident instead when: two or more changes are to blame, two changes only fail together,
the revert would clash with later changes, the failure does not reproduce, the run budget ends, or `auto_revert` is off.
A reversion that cannot be confirmed (for example from a runner's word alone) is **held** for a person.

The author is notified, and the change can be redone on top. `jig revert` does the same by hand, through the `land` queue,
so zones, approvals and `check` apply (`revert.rs`). Errors: «el motivo de la reversión no puede estar vacío» (*empty
reason*); «'tx' es el @N del cambio que se revierte» (*`tx` is the change to revert*).

`jig remove @N` is for what `revert` refuses: an old change with later ones written over it. It is all done in the
client (`remove_cmd.rs`, `jig-core/src/removal.rs`) with `show`, `cat`, `log`, `blame` and `start`. The hunks of
`@N` are inverted and placed on the tip through what changed since; a hunk a later change overlaps or touches is not
applied, only named (`path:lines` of the tip), and migrations and generated files are never touched. Go and Rust
imports follow what stays. The names that go are looked for in the folder's code, comments and strings apart, and a
server that limits reads is waited for. Without `--prepare` it only reports. With it, a folder with the task
`jig remove @N` gets the clean part written and the list of the rest in `.jig/remove.md`; that task is how a later
`jig remove @N` knows it is done. When more lines came later than the change wrote, or more than 20 changes sit on
them, it makes no folder without `--grown`.

## clone

`jig clone https://server/project [folder]` makes a replica on this machine (`clone_cmd.rs`, `replica.rs`).

1. If the path has more than one segment, ask the server which project it is (`/.well-known/jig-project`). Another origin
   is refused.
2. Refuse if the target folder name already exists.
3. Record the server URL in `~/.jig/remotes/<server>/` and start a `jigd` for that home.
4. That `jigd` fetches the tree of the tip and its content (`remote_clone`). **History is not copied**; `log`, `diff` and
   `blame` ask the server. `jig history get` brings the history down afterwards, on request: from then on those reads
   answer without a connection too, saying up to which `@N`.
5. Make `[folder]` (or `./<project>`) the main folder: a real folder, not a link. With no folder given, and no
   terminal or with `JIG_AGENT` set, none is created.

A public project can be cloned without a session; the copy reads and syncs, and `land` is refused until `jig login`. The
copy follows the server on `start`, `status`, `sync` and a tick every minute.

Errors: «sin sesión, {server} no deja leer {project}: no existe, no es público o …» (*cannot read without a session*);
«la sesión de esta máquina en {server} caducó o se revocó: …» (*session expired or revoked*); «{server} no tiene un
proyecto {project}: …» (*no such project*); «{url} va por @{N} y esta copia por @{M}: el servidor volvió atrás; clona de
nuevo en otro hogar» (*the server went back in history*).

## push

`jig push <url> <dest> [--dry-run]` publishes a project's history on another jig server, keeping each `@N`
(`push_cmd.rs`, `history_push.rs`). It sends the principal trunk. What goes out cannot be taken back.
Reading the history writes nothing on this machine besides the walk's own cache: contents and `show`s come in
batches (`read_batch`, one answer held at a time), or with `cat` and `show` from a `jigd` that lacks it, and
neither leaves a copy in `blobs/.cat/`.

1. Walk every `@N`, apply export rules (`<home>/export-scan/<project>.*`, `[scan]`, private paths) on this machine.
2. `--dry-run` sends nothing and writes a report with an id. The first push, and any change of rules, need
   `--confirm <id>` from such a dry run.
3. Ask the destination what it has (`push_state`, `history_missing`), upload missing content in lots (`history_pack`;
   for a destination that does not exist yet only if it says `history_pack_new`, else one `history_put` each, as
   `git upload` and `git import` also do), then `push_apply` in batches.
4. The destination checks everything again. Nothing runs there; the author of each record is whoever uploads.

A destination linked this way only receives until `push_unlink`, which is permanent. An interrupted push is resumed by
repeating the command («la subida se interrumpió; repite la orden y seguirá donde iba»).

| Message (gloss) | Meaning |
|---|---|
| «el destino llega a @{N} y este proyecto a @{M}: no es su continuación» | The destination is ahead. |
| «lo subido no sigue a lo que hay aquí (llega a @{N})» | `non_fast_forward`. |
| «enlazado a otro origen» | Linked to another source. |
| «el destino no está enlazado ni es un proyecto recién creado» | Not linked, and not empty. |
| «apaga antes server_exec» | Turn off server-side execution first. |
| «la punta tiene omisiones (tip_blocked): …» | The tip would be incomplete; fix it or use `--allow-tip-omissions`. |
| «la primera subida, y todo cambio de reglas, pide haber leído el ensayo: …» | Dry run and confirm first. |
| «{url} no admite subidas de este tipo: actualízalo» | The server is too old. |
