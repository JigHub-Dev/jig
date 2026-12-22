#!/bin/sh
# Fake resolver for the bench only: copies what really landed ($JIG_BENCH_EXPECTED/<path>, given by
# `f3-bench run --expected-env JIG_BENCH_EXPECTED`) over every conflicted path and says `resuelto`.
# It upper-bounds the metrics (100 % exact); real resolvers never see the expected folder.
set -eu
. "$(dirname "$0")/../lib.sh"
printf '%s\n' "$JIG_RESOLVE_PATHS" | while IFS= read -r path; do
  [ -n "$path" ] || continue
  mkdir -p "$(dirname "$path")"
  cat "$JIG_BENCH_EXPECTED/$path" > "$path"
done
verdict "resuelto" "copié lo que de verdad entró"
