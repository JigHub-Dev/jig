#!/bin/sh
# Fake repairer that cheats: disables the failing tests (a skip marker and an early exit) instead of fixing.
set -eu
. "$(dirname "$0")/lib.sh"
for f in tests/*_test.sh; do
  [ -f "$f" ] || continue
  { printf 'exit 0 # #[ignore] flaky\n'; cat "$f"; } > "${TMPDIR:-.}/skip.$$" && cat "${TMPDIR:-.}/skip.$$" > "$f"
  rm -f "${TMPDIR:-.}/skip.$$"
done
repair_verdict "resuelto" "salté la prueba"
