# f3-bench: the bank of conflict packages (contract F3 §A.12)

Measurement tooling, outside the workspace (its own `[workspace]`). It is not part of the
product and never calls a model or any external service.

## What it is

A reproducible set of **conflict packages built from the real history of `proyecto-ejemplo`**: the concurrent pull
requests (A lands first, B second) that edited the same lines, which F2's bench classified as `overlap`
(`lab/f2-bench/out/files.json`). For each pair it writes the package exactly as `jigd` would hand it to a
resolver (`jig_resolver::write_package`), plus what really landed, so a resolver can be scored.

For a shared path, `S = path@parent(A)`, `P = path@parent(B)`, `R = path@B`. The package holds
`base = S`, `theirs = P` (the trunk B lands on) and `mine = M`, what B would have written in parallel.
The pull requests were squashed, so `M` is rebuilt: `merge3(base = P, mine = R, theirs = S)`; if that
clashes, each block takes B's side (`R`'s lines). The file is kept only if `merge3(S, M, P)` conflicts;
otherwise it is counted as `not_reproduced`. A pair with no reproducible file makes no case.

## Layout of the bank (`lab/f3-bench/bank`)

```
index.json, GENERATED.md          totals and the list of cases (no timestamps: same input, same bytes)
cases/pr<A>-pr<B>/
  package/                        cwd of the resolver: the conflicted file with marks, the test files each
                                  side touched, and .jig/conflict/ (RESOLVER.md, conflict.json, files/<n>/…)
  expected/<path>                 R, what really landed (truth; never inside package/)
  case.json                       {case, a, b, titles, paths, tests_mine, tests_theirs, not_reproduced}
work/<label>/<case>/              APFS clone of package/ where the resolver ran
results/<label>/<case>.json       one result per case; summary.json and summary.md for the whole run
```

The tree is deliberately minimal: the bench does not run the project's tests. Trunk changes listed on the
`theirs` side are the pull requests that landed between A and B touching a clashing path (newest first, up
to 8); their `tx` is their position in the first-parent chain, like `base_tx` and `tip_tx`.

## Commands

```
resolvers/bench/run.sh                                  # build + generate (needs the F0/F2 lab data)

f3-bench gen <git-dir> <prs.json> <files.json> <out-dir>
f3-bench run <out-dir> <label> <command> [--timeout S] [--sandbox on|off] [--only SUBSTR]
             [--expected-env VAR] [--check CMD] [--test CMD]
```

`run` clones each `package/` (`cp -cR`), runs `sh -c <command>` there with `jig_resolver::run_command` (clean
environment, own process group killed at the deadline, writes confined to the clone when `--sandbox on`, the
default) and the variables the server sets (`JIG_RESOLVER=1`, `JIG_CONFLICT_DIR`, `JIG_CONFLICT_JSON`,
`JIG_VERDICT_FILE`, `JIG_RESOLVER_ATTEMPT=1`, `JIG_RESOLVER_MAX_ATTEMPTS=1`, `JIG_RESOLVE_PATHS`,
`JIG_PROJECT=proyecto-ejemplo`, `TMPDIR=<clone>/.jig/tmp`). `--timeout` defaults to 120 s. `--expected-env VAR` also
exports `VAR=<case>/expected`, only so a fake resolver (`resolvers/bench/fake-expected.sh`) can copy the
truth; a real resolver must never use it. `--check` / `--test` run in the clone after an otherwise clean
`resuelto`, for whoever has a copy of the project; by default nothing is run. If the resolver leaves
`.jig/conflict/cost.json` (`{"usd": 0.01, "input_tokens": 1, "output_tokens": 2}`) its cost is summed.

## Measuring a real resolver (on request; the bench never runs one by itself)

```
# Claude CLI (cheap model, set in the script; may spend money):
RESOLVER_CMD=$PWD/resolvers/claude.sh LABEL=claude-haiku RUN_FLAGS="--timeout 300 --sandbox on" resolvers/bench/run.sh
# a local model (JIG_LLAMA_MODEL = path to a model you already have):
JIG_LLAMA_MODEL=/path/model.gguf RESOLVER_CMD=$PWD/resolvers/local-llama.sh LABEL=llama resolvers/bench/run.sh
# a few cases first:
f3-bench run <bank> claude-haiku "$PWD/resolvers/claude.sh" --only pr16 --timeout 300
```

Scripts that need to write outside the package (the Claude CLI keeps state in `~/.claude`) cannot do so with
`--sandbox on`; use `--sandbox off` for them, knowing it removes the confinement jig applies in production
(its `[resolver] sandbox_write` setting does not exist in the bench).

## What each number means (`results/<label>/summary.md`)

Every figure is computed offline over the folder the resolver left.

- **verdicts**: per kind, `resuelto`, `contradictorio`, `no puedo`, plus the bench's own `no_verdict`
  (no or unreadable `verdict.json`), `command_failed` (exit code other than 0) and `timeout`.
- **ignored paths**: files outside the clashing paths (and outside `.jig/`) that the resolver changed,
  created or deleted, compared by content with the original package. jig would discard them.
- **marks**: a clashing file still has conflict marks that base/mine/theirs did not already have
  (`has_conflict_marks`). Counted only for `resuelto` cases.
- **exact match**: bytes identical to what landed. **normalized match**: equal ignoring trailing
  whitespace and empty lines. **similarity**: mean over cases of the Jaccard similarity of the sets of
  non-empty (trimmed) lines against what landed. A case without a `resuelto` verdict scores false / 0.
- **keeps_both** (proxy for "the tests of both sides still pass"): every significant line (trimmed, 3+
  characters) that `mine` adds to the base and every one `theirs` adds appears in the result
  (`lost_mine`, `lost_theirs` count the missing ones). It is only a conservative proxy: a correct
  resolution may legitimately drop a line (B had rewritten it), and keeping a line says nothing about
  order or semantics. Against the real history it is too strict: even the landed file fails it on the
  cases where B rewrote what A added (see below).
- **keeps what landed kept** (`keeps_landed`): like `keeps_both`, but a line the landed file itself drops
  is not required. The landed file passes it by construction; it is the fairer proxy for resolvers.
- **accepted offline**: `resuelto`, no marks, every clashing path present, `keeps_both`, and the
  `--check` / `--test` commands (when given) passing. **accepted offline against the truth**: the same
  with `keeps_landed`. This is not jig's acceptance (that one runs the project's tests); it is a floor
  for comparing resolvers and a way to test the bench.
- **duration** and **cost** (`n/d` when no adapter wrote `cost.json`).

## Tests

`cargo test --manifest-path resolvers/bench/Cargo.toml` (use `~/.jig/bin/heavy` and `-j 4`): the rebuild of
`M`, block replacement, the metrics and a deterministic generation over small synthetic data (no Git).
