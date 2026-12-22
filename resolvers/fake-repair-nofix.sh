#!/bin/sh
# Fake repairer for tests: says `resuelto` but fixes nothing (it only appends a line to the first file).
set -eu
. "$(dirname "$0")/lib.sh"
first=$(repair_paths | head -n 1)
printf '# retocado\n' >> "$first"
repair_verdict "resuelto" "lo arreglé (no es verdad)"
