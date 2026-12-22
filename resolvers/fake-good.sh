#!/bin/sh
# Fake resolver for tests: keeps both sides of every conflict (the trunk's lines, then the author's),
# without marks, and says `resuelto`. Never calls a model.
set -eu
. "$(dirname "$0")/lib.sh"
resolve_marks both
verdict "resuelto" "conservé las líneas del tronco y las del autor"
