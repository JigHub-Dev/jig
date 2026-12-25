# 01. Overview

## The problem

Git assumes people who take turns: branch, commit, pull, rebase, review. That breaks down when many AI agents
edit the same code at the same time:

- Agents sharing one folder overwrite each other.
- A branch per agent moves the conflicts to the end, and somebody has to referee them.
- Waiting for tests before each merge makes every agent queue behind the test suite.
- Nobody is free to work out which of the last ten changes broke the build.

## The answer in five moves

1. **Start.** `jig start` gives the agent a private folder, a copy-on-write clone where the filesystem allows it.
2. **Land.** `jig land` merges the folder's change into one linear trunk, as the next `@N`.
3. **Test.** The server runs the project's tests after the change is in. The project chooses when
   (`[verify] mode`); in `manual` mode, only when asked.
4. **Revert.** If they fail, the server searches for the culprit and undoes it with a new change.
5. **Fix.** The author sees why, gets the work back with `jig reapply @N`, fixes it and lands again.

The flows are described in [05-flows](05-flows.md).

## Who it is for

- People who run several agents at once on one codebase.
- Teams that want one server to hold the trunk while each machine works on a clone of it.
- Platforms that host jig projects and build on the engine (see [02-architecture](02-architecture.md)).

People use it too. The commands and the trunk are the same. Some actions are reserved for people, for example
approving a change to a protected zone.

## Goals

- Many agents land into one trunk without coordinating with each other.
- A [clash](03-concepts.md#short-definitions) of lines is refused and shown exactly. It is never guessed.
- Landing does not wait for the test suite.
- The trunk returns to a tested state without a person doing the search.
- Every change carries its reason, task, agent and model. `jig why`, `jig blame` and `jig log` read them back.
- Nothing an agent wrote is lost silently: [photos](03-concepts.md#short-definitions) of folders, an append-only trunk.
- One small server process for one person, the same engine for a shared server.
- No Git required.

## Non-goals

- **Not a Git clone.** No branches, merge commits or history graph. A trunk is a straight line.
  There are named trunks and grafts instead ([03-concepts](03-concepts.md)).
- **Not an artifact store.** Dependency folders, build output, compiled binaries and large files are refused.
- **Not a forge.** No web code browser, accounts or pull requests. That is what
  [jighub](https://github.com/jighub-dev/jighub) is for. jig has a small local board (`jig dash`).
- **Not an identity provider.** Over the network, `jigd` validates tokens. It does not issue them.
- **Not tied to a model.** The conflict resolver and the repairer run an external command. jig does not know what
  is behind it. Both are off by default.
- **No native Windows.** Use WSL2.

## Principles

**Merge first, test later.** A change enters if it merges cleanly and passes the entry checks. A project may
declare a `[commands] check` that runs before entry. The full test battery runs afterwards.

**Exact or nothing.** A three-way merge either succeeds or returns the clashing [hunks](03-concepts.md#short-definitions). A failed `land` leaves the
trunk unchanged and the folder intact.

**One line of history.** Each trunk is a numbered sequence. "What changed since I started" has one answer.

**The server decides.** Permissions, filters and verification rules come from the server's configuration and from
the trunk. A [draft](03-concepts.md#short-definitions) cannot loosen the rules it is checked against.

**Safe by default.** Network access, the resolver and repair are off until configured. A server reachable from
outside runs no project commands unless told to.

**Errors say the next step.** Agents read the output and act on it. Messages name what to run next, and exit codes
tell the cases apart.

**Say what was not checked.** A change that entered without tests says so, and a green that ran only part of the
battery is labeled as such.

## Status

Early. Do not rely on it as the only copy of code you cannot lose. Interfaces, formats and the protocol may
change. Messages and most older documentation are in Spanish.

See also [10-decisions](10-decisions.md) for why each large choice was made.
