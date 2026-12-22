#!/bin/sh
# Reproduces the F3 bank of conflict packages (contract F3 §A.12) and, optionally, runs a resolver over it.
#   resolvers/bench/run.sh                                   # build + generate the bank
#   RESOLVER_CMD=resolvers/fake-good.sh LABEL=fake-good resolvers/bench/run.sh
# Data (outside the trunk, read-only inputs): $F2 is the F2 bench lab (a copy of the object store of the
# real project, and out/files.json); $PRS is the F0 list of pull requests. Output: $LAB (never in the trunk).
set -eu
LAB=${LAB:-$HOME/jig-lab/f3-bench}
F2=${F2:-$HOME/jig-lab/f2-bench}
PRS=${PRS:?set PRS to the prs.json list of pull requests}
HEAVY=${HEAVY:-$HOME/.jig/bin/heavy}
HERE=$(cd "$(dirname "$0")" && pwd)
BANK="$LAB/bank"
mkdir -p "$LAB"
CARGO_TARGET_DIR="$LAB/target" "$HEAVY" cargo build --release -j 4 --offline --manifest-path "$HERE/Cargo.toml"
BIN="$LAB/target/release/f3-bench"
"$BIN" gen "$F2/example.git" "$PRS" "$F2/out/files.json" "$BANK"
if [ -n "${RESOLVER_CMD:-}" ]; then
  # Extra flags (--timeout, --sandbox, --only, --expected-env, --check, --test) go in RUN_FLAGS.
  # shellcheck disable=SC2086
  "$BIN" run "$BANK" "${LABEL:-resolver}" "$RESOLVER_CMD" ${RUN_FLAGS:-}
fi
