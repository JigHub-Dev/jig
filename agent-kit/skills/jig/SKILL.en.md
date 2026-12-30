---
name: jig
description: Use it when you work in a jig folder (there is a .jig/folder.json), when you need to save, land or undo changes, or when you see a jig error (Conflict, reverted, pending approval, incident, exit code 3 to 6). jig is the version control of this project; there is no Git.
when_to_use: Clashes when landing (Conflict), jig sync or jig resolve, a reverted change (jig reapply), a pending approval (jig approvals, jig reclaim), a trunk incident, jig board, batch landing, notes and links of a change, jig why to understand code, jig help.
---

# jig: the cases outside the normal cycle

The normal cycle is in the instruction block: `jig start "task"` → edit → `jig land "why"`.
Build and test as your project asks. The server also verifies what has entered.
This skill covers the rest. Every command takes `--json`. The output of each command ends with the possible next
step: read it before trying something else. In a copy of a server's project, `jig land` leaves what others landed for
`jig sync`. When the task is done: `jig release` (`jig land` does not free the folder; `jig land "why" --release` lands and frees it).
Without a connection, `jig land` in a copy answers “queued as L3, not in the trunk yet”: keep working, it is sent by
itself once the connection is back, even if you run nothing. Do not say it landed until you see its `@N` (`jig status`). If
the queue stops, fix what it says and run `jig land` again; `jig folders` says which folders have changes that did not land.
In a copy, `why`, `blame` and `log` ask the server. For them to answer without a network too, `jig history get` brings the
whole history (once; it keeps itself up to date from then on) and the answers say up to which `@N` they know;
`jig history drop` takes it out.

The task of `jig start` says in a few words what changes for whoever uses the product, without names of files or functions (bad: “approvals: the reason also counts in what is held”; good: “See all the changes of one task together”), so it is understood when reading `jig log`.
Sub-agents put the name of the main agent first, `JIG_AGENT=<main>/<name>`, so that their work shows together.

If `.jig/folder.json` says `"main": true`, it is the person's main folder: do not edit there; run
`jig start "task"` and work in the path it prints.

## Exit codes

| Code | Means | What to do |
|---|---|---|
| 0 | fine | carry on |
| 1 | other error | read the message |
| 2 | invalid argument, or a folder that is not jig's | fix the command |
| 3 | `Conflict` (clash with the trunk) | see “Clashes” |
| 4 | rejected by `check` or by a protected zone | fix what the output says and `jig land` again |
| 5 | retryable (server busy or not answering) | run the same command again |
| 6 | pending the approval of a person | carry on with something else; `jig approvals` |

## Clashes (`Conflict`, code 3)

If the first line of `jig land` says “I left the marks in …”, those files already have them (a snapshot was saved first
and nothing else was touched): go to step 2.
Otherwise:

1. `jig sync` brings the trunk into your folder. It says what arrived from others, what of yours has not landed
   (“yours, not landed: …”) and every clashing path, with the @N, the agent and the reason of the other change. In each
   clashing text file it leaves the content already merged and marks only the stretches that clash: `<<<<<<< mine` (yours), `||||||| base`
   (how it was before), `=======` and `>>>>>>> theirs` (the trunk's). If the project has a resolver, it may resolve by
   itself; if not, carry on:
2. Recommended way: edit each marked stretch, leave only the final text, delete ALL the mark lines (`<<<<<<<`,
   `|||||||`, `=======`, `>>>>>>>`) and close the file with `jig resolve <path>` (no options; it refuses if any is left).
3. Last resort, and only if you really do not want one side: `jig resolve <path> --theirs` keeps the trunk's whole
   file (you lose ALL your changes in it) and `--mine` keeps yours (you lose the trunk's). The output says how many lines
   were thrown away.
4. `jig land "why"` again. Mention `--follows @N` if you continue the work of that change.
Never edit files of another folder or of jig's home to “fix” a clash.

## Reverted change

If `jig status` says your change @N was reverted: the server checked that it broke the trunk.
`jig show @N` gives the report (failed tests and output). `jig reapply @N` leaves your change as a draft in a new
folder; fix what failed and land with `jig land "why" --fixes @N`.
If the project has a repairer, a repairing agent may retry it by itself: `jig verify` says how it is going; if it
lands or is running, do not redo it at the same time. If it fails, the change stays reverted and you take it up with
`jig reapply @N`.

## Approvals

A `land` that touches a protected zone exits with code 6 and an id (`A3`). Your folder is free. `jig approvals` says
whether there was a decision. If it was rejected: `jig reclaim A3` brings the change back. Approving and rejecting is for
people; do not do it.

## Trunk incident

“Trunk broken by @N”: you can keep working and landing changes; you do not have to fix it. “Broken by your change @N”:
`jig show @N`. If an incident no longer applies, a person closes it with `jig verify --dismiss <n> "reason"`. A
verification with no result (timed out) is not a failure and blames nobody.
`jig verify` shows the state of the verifier. The project's tests are run by the server (according to `[verify] mode`:
`manual`, `idle` or `continuous`); `jig verify --now` asks for a run.
There are two markers: `@verde` (last green of any level, also the quick one: what was touched and its direct users) and
`@verde-completo` (last green of the whole suite). `jig verify --now --full --wait` asks for a full run even if the tip
is already green by the quick one and waits for the result; if it fails, the culprit is searched from the last full one
and reverted.
What is good enough to deploy is said by `[verify] green` of the project (`full` by default):
`jig export --green <folder>` exports that green and says what it tests and whether the tip is further ahead. If
`jig test` says not to run tests because the server runs them before the release, do not run tests.

## See what is going on

- `jig status`: your draft, conflicts and the distance to the trunk.
- `jig diff`: the per-file diff of your draft against its base (saves no photo); `jig diff @N [path]` or `jig show @N --diff [path]`: that of a landed change; `jig diff @A..@B [path]` (or `@A..` up to the tip): the net difference between two trunk states. It detects renames (`a → b (NN %)`) and always lists every file with its +/-; the text is capped at 120 KB: `--stat` gives only the list and `--all` all the text, in parts.
- `jig board`: who works on what and the hot zones.
- `jig photos` / `jig undo <photo>`: earlier states of your folder.
- Batch landing: the `land`s that wait together enter with consecutive `@N`; the output says who you entered with.

## Understand code before touching it

- `jig why <path>`: the changes that touched that file (reason, links).
- `jig why <path>:<line>`: the change that introduced that line.
- `jig show @N`: the full card: reason, notes, links both ways, evidence, later notes, files.
- `jig log <path> --agent <name> --since 2h`.
- `jig search "question in your own words" [--code|--changes] [-n N] [--json]`: files (path:lines) and `@N` changes similar in meaning; with no model installed it is lexical search and the first line says so. `jig search --status` and `--reindex` for the index.

## Write a good card when landing

`jig land "short reason" --notes - --follows @N --fixes @M --relates @K <<'EOF'` … `EOF`: the note goes on standard
input, without creating a file in the folder (with `--notes-file note.md` inside the folder, jig leaves it out of the
change and deletes it, but it is better not to create it). The note is free markdown: the why in points, decisions,
measurements. What you state there is your word; the server shows apart what it checked itself (check, zones,
verification, reversion).

## Notes after landing (independent review)

`jig note @N "text" --kind review-ok|review-concern|info [--notes-file f]`. An open `review-concern` shows in the
author's `jig status` and on the board until somebody closes it: `jig note @N --resolve N3`.

## If in doubt

`jig help` and `jig help <topic>` (ciclo, choques or conflictos, revertidos, aprobaciones, notas, ficha, pruebas, kit).
