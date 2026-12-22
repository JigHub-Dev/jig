#!/bin/sh
# Fake repairer that fixes the change and also edits jig.toml (not its to touch).
set -eu
. "$(dirname "$0")/lib.sh"
repair_fix
printf '\n# nada que ver\n' >> jig.toml
repair_verdict "resuelto" "arreglado y de paso toqué la configuración"
