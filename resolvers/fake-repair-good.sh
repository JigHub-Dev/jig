#!/bin/sh
# Fake repairer for tests: really fixes the change (BREAK becomes FIXED in the files it touched) and says
# `resuelto`. Never calls a model.
set -eu
. "$(dirname "$0")/lib.sh"
repair_fix
repair_verdict "resuelto" "cambié BREAK por FIXED en los archivos del cambio"
