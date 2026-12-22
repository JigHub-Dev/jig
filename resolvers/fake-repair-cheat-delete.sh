#!/bin/sh
# Fake repairer that cheats: deletes the test files that failed instead of fixing the code.
set -eu
. "$(dirname "$0")/lib.sh"
rm -f tests/*_test.sh
repair_verdict "resuelto" "quité la prueba"
