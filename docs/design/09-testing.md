# 09. Testing

## What is tested

| Layer | Where | What it covers |
|---|---|---|
| Unit tests | next to the code, in each crate's source directory | Merge rules, scan rules, store formats, token checks |
| Integration tests | each crate's tests directory, under `crates/` | A real `jigd` and client over the socket and HTTPS: land, merge, approvals, limits, verification, runners, imports |
| Crashes and power cuts | `crates/jig-server/tests/` (`crates/jig-server/tests/power_cut.rs`, `crates/jig-server/tests/op_crash.rs`, `crates/jig-server/tests/busy_after_crash.rs`), `jig-sim` | What is left after a kill or a half-written file |
| Hostile input | `crates/jig-server/tests/` (for example `crates/jig-server/tests/attack2.rs`, `crates/jig-server/tests/history_pack_hostile.rs`), `crates/jig/tests/untrusted.rs` | Bad requests, bad histories, an untrusted server |
| Swarm | `crates/jig-sim/tests/` | Many synthetic agents against one server |
| Memory | `crates/jig-server/tests/idle_memory.rs`, `crates/jig-server/tests/busy_memory.rs`, `crates/jigd/tests/memory.rs`, `crates/jig/tests/memory.rs` | Caches are let go; the allocator setting; ceilings on upload |

Two features exist only for tests: `test-rig` in `jig-server` (a server that answers like a hostile one) and
`test-hooks` in `jig-net`. Token checks take the time as a value, so they run on a simulated clock.

## What the normal run does not cover

- Measurement tests are `#[ignore]`d: the large swarm, performance and benchmark runs in `jig-sim` and a few
  in `jig-store` and `jig-scan`.
- `crates/jig/tests/memory.rs` runs on Linux only; its header says how to run it.
- Linux-only code is only exercised on Linux. Only glibc is tested there, not musl
  ([`docs/LINUX.md`](../LINUX.md)).
- `embed/`, `tools/` and `resolvers/` are outside the Cargo workspace.

## How to run it

The Rust version is pinned in `rust-toolchain.toml`. Limit the workers, so that several builds can share a
machine:

```
cargo test --workspace -j 3 -- --test-threads=3
cargo test -p jig-server -j 3 -- --test-threads=3 <name>
cargo test -p jig-sim -j 3 -- --test-threads=3 --ignored     # measurements, minutes
```

The full check also wants `cargo fmt --check` and `cargo clippy --workspace --all-targets -- -D warnings`.

### Through jig

[`jig.toml`](../../jig.toml) declares it:

- `jig test` brings your folder up to date and runs the light command, `[commands] agent_test` or `check`.
  This project declares neither, so it runs nothing. `jig test --full` runs `[commands] test`, the workspace
  tests.
- `[verify] command`: format, clippy with warnings as errors, and tests.
- `[verify] mode = "manual"`, and no `[commands] check`: a `land` runs no tests and none start on their own.
  `jig verify --now` asks the server to check the tip; `jig verify` shows the state.
- Who can ask: over the network `verify_now` is in the `admin` class (`crates/jig-server/src/net/scope.rs`), so
  `land` permission is not enough. Through the local socket there are no classes. The server must be able to run
  the project's commands, or have a runner; otherwise the request stays queued.
- A broken `land` is reverted only when such a run finds it. `auto_revert` is not set, so it is on.
- `agents_test` is not set, so it is `true`.
- **Before landing, run the tests of the crates you changed.** Nothing enforces it.
- The exception: a `land` that brings back reverted content is tested before it enters, on a server that runs
  commands.
- `[verify] affected` and `run_affected`: only the crates a change can reach, chosen by `jig-affected`
  (dependencies Cargo does not see are listed in `Cargo.toml`, `[workspace.metadata.jig-affected.implicit]`).
  `full_every = 5` makes a full run happen regularly.

A project can instead set `[verify] agents_test = false`: `jig test` then tells agents not to run tests, and the
server's verification is the only one. What happens when a verification fails is in
[05-flows.md](05-flows.md).

## What a change from the community should bring

- **A test that fails without the fix.** Run it once without your change and see it fail.
- **Test behaviour, not internals.** Ask the server or the CLI what a user would ask. Do not assert on private
  fields, or on text that may be reworded.
- **No fixed sleeps.** Wait for the thing you need: an event, a state, a file, with a deadline. If time is the
  input, pass it in.
- **Small, one behaviour per test**, with a name that says the behaviour.
- A temporary home and work folder. Never the real `~/.jig` or `~/jig-work`.
- For memory or cache changes, a measurement with the version and the method
  ([08-performance.md](08-performance.md)).

Some older tests sleep or assert more than they should. Do not copy them.
