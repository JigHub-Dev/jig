#!/bin/sh
# Fake repairer that undoes the whole change: the result equals the trunk (nothing left to enter).
set -eu
. "$(dirname "$0")/lib.sh"
repair_paths | while IFS= read -r path; do rm -f "$path"; done
repair_verdict "resuelto" "quité el cambio"
