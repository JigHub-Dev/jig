#!/bin/sh
# Fake repairer for tests (F12): fails with its own (non authentication) error and a cost.json, to check the diagnostic.
set -eu
. "$(dirname "$0")/lib.sh"
echo "primera línea"
echo "boom: no se pudo leer el contexto" >&2
printf '{"usd": 0.37}\n' > "$JIG_REPAIR_DIR/cost.json"
exit 3
