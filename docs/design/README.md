# jig: design documents

What jig is, how it is built and why. Written against trunk change `@622`.
If the code and a chapter disagree, the code is right: please fix the chapter.

Each file covers one topic. Load only what you need.

| Chapter | What it answers |
| --- | --- |
| [01-overview](01-overview.md) | The problem, who it is for, goals, non-goals, principles. |
| [02-architecture](02-architecture.md) | Processes, crates and their dependencies, the boundary with jighub. |
| [03-concepts](03-concepts.md) | Trunk, `@N`, folder, photo, land, conflict, verify, revert, graft; Spanish to English glossary. |
| [04-storage](04-storage.md) | What is on disk, and what survives a crash or a power cut. |
| [05-flows](05-flows.md) | `start`, `sync`, `land`, verify and revert, `clone`, `push`, step by step with their errors. |
| [06-protocol](06-protocol.md) | Socket, network, sessions, permissions and notifications. |
| [07-security](07-security.md) | Who is trusted, what is checked and where, secret filtering, running other people's tests. |
| [08-performance](08-performance.md) | What stays in memory, limits and how they are measured. |
| [09-testing](09-testing.md) | What is tested, what is not, and what a contribution is expected to bring. |
| [10-decisions](10-decisions.md) | The large decisions: context, choice, what was rejected and what it costs. |

## Reading order

- **New to the project:** 01, 03, 02. Then 05.
- **About to change code:** «How a change goes in» in [AGENTS.md](../../AGENTS.md), then 02, the chapter of your
  area, and 09.
- **Running a server:** 02, 07, and [PUESTA-EN-SERVICIO.md](../PUESTA-EN-SERVICIO.md) (Spanish).
- **Writing a client:** 06, then [PROTOCOLO.md](../PROTOCOLO.md) (Spanish).

## Related documents

- [README.md](../../README.md): install, quick start, features.
- [AGENTS.md](../../AGENTS.md): the short entry point for agents.
- [PROTOCOLO.md](../PROTOCOLO.md): every operation, argument, error and limit.
- [LINUX.md](../LINUX.md): Linux requirements and differences.
- [resolvers/README.md](../../resolvers/README.md): plugging in a conflict resolver.
- [jighub](https://github.com/jighub-dev/jighub): the sibling project for hosting and a web UI. It has its own design documents.
