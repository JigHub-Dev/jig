#!/bin/sh
# Fake repairer for tests: fixes the failing tests (so the server accepts the repair) but brings a new test
# the repaired tree fails once the whole battery runs: the verifier then reverts the repair itself.
set -eu
. "$(dirname "$0")/lib.sh"
repair_fix
printf 'POISON\n' > src/poison.txt
printf 'if grep -q POISON src/poison.txt; then exit 1; fi\n' > tests/poison_test.sh
repair_verdict "resuelto" "arreglado, con una sorpresa"
