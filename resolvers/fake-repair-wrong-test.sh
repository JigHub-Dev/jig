#!/bin/sh
# Fake repairer for tests: says the test is objectively wrong (`contradictorio`) and touches nothing.
set -eu
. "$(dirname "$0")/lib.sh"
repair_verdict "contradictorio" "la prueba exige lo contrario de lo que pide el cambio"
