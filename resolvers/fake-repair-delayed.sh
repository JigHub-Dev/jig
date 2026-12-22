#!/bin/sh
# Fake repairer for tests: waits a few seconds (so other work can be seen going by) and then fixes the change.
set -eu
. "$(dirname "$0")/lib.sh"
sleep "${1:-4}"
repair_fix
repair_verdict "resuelto" "arreglado despues de esperar"
