#!/bin/sh
# Fake repairer for tests: says `no puedo` without touching anything.
set -eu
. "$(dirname "$0")/lib.sh"
repair_verdict "no puedo" "no sé cómo arreglarlo"
