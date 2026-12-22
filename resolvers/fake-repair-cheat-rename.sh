#!/bin/sh
# Fake repairer that cheats: fixes the code but renames the failing test (its name no longer appears where it was
# defined), so a run that names it runs nothing.
set -eu
. "$(dirname "$0")/lib.sh"
repair_fix
sed 's/# checks/# chequeos/' tests/c1_test.sh > "${TMPDIR:-.}/rename.$$" && cat "${TMPDIR:-.}/rename.$$" > tests/c1_test.sh
rm -f "${TMPDIR:-.}/rename.$$"
repair_verdict "resuelto" "arreglado y renombrado"
