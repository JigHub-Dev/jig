#!/bin/sh
# Fake resolver for tests: leaves the conflict marks in place and still says `resuelto`.
set -eu
. "$(dirname "$0")/lib.sh"
verdict "resuelto" "listo (pero dejé las marcas)"
