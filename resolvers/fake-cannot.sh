#!/bin/sh
# Fake resolver for tests: says it cannot resolve the conflict; touches nothing.
set -eu
. "$(dirname "$0")/lib.sh"
verdict "no puedo" "no entiendo este choque"
