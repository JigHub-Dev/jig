#!/bin/sh
# Fake repairer for tests: fixes the change only when the file given as $1 exists; otherwise it fixes nothing
# (it says `resuelto` anyway, like a model that is wrong would).
set -eu
. "$(dirname "$0")/lib.sh"
if [ -f "${1:-/nonexistent}" ]; then
  repair_fix
else
  first=$(repair_paths | head -n 1)
  printf '# retocado\n' >> "$first"
fi
repair_verdict "resuelto" "intento"
