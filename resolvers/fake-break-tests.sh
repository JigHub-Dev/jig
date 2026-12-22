#!/bin/sh
# Fake resolver for tests: resolves without marks but throws one side away, so the tests of that
# side fail. Usage: fake-break-tests.sh [mine|theirs]   (the side it drops; default mine)
set -eu
. "$(dirname "$0")/lib.sh"
drop="${1:-mine}"
if [ "$drop" = "mine" ]; then resolve_marks theirs; else resolve_marks mine; fi
verdict "resuelto" "descarté el lado $drop"
