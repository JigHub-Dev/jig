# Shared by the fake resolvers (contract F3 §A.11). Source it: `. "$(dirname "$0")/lib.sh"`.
# Needs the variables jig puts in the resolver's environment (JIG_CONFLICT_DIR, JIG_VERDICT_FILE,
# JIG_RESOLVE_PATHS); the working directory is the package root.

# verdict <resuelto|contradictorio|"no puedo"> <explanation>   (no quotes or backslashes in the text)
verdict() {
  printf '{"verdict": "%s", "explanation": "%s"}\n' "$1" "$2" > "$JIG_VERDICT_FILE"
}

# resolve_marks <both|mine|theirs>: rewrites every conflicted path, replacing each block of conflict
# marks by the lines of the chosen side(s) (`both` keeps the trunk's lines, then the author's).
resolve_marks() {
  keep="$1"
  tmp="${TMPDIR:-.}/resolve.$$"
  printf '%s\n' "$JIG_RESOLVE_PATHS" | while IFS= read -r path; do
    [ -n "$path" ] || continue
    [ -f "$path" ] || continue
    awk -v keep="$keep" '
      { raw = $0; chk = raw; sub(/\r$/, "", chk) }
      state == 0 && chk ~ /^<<<<<<< / { state = 1; nm = 0; nt = 0; next }
      state == 1 && chk ~ /^\|\|\|\|\|\|\| / { state = 2; next }
      state == 1 && chk == "=======" { state = 3; next }
      state == 2 && chk == "=======" { state = 3; next }
      state == 3 && chk ~ /^>>>>>>> / {
        state = 0
        if (keep == "both" || keep == "theirs") for (i = 1; i <= nt; i++) print theirs[i]
        if (keep == "both" || keep == "mine") for (i = 1; i <= nm; i++) print mine[i]
        next
      }
      state == 1 { mine[++nm] = raw; next }
      state == 2 { next }
      state == 3 { theirs[++nt] = raw; next }
      { print raw }
    ' "$path" > "$tmp" && cat "$tmp" > "$path"
    rm -f "$tmp"
  done
}

# ---- the repairer's fakes (contract F11) ----
# Needs JIG_REPAIR_DIR and JIG_VERDICT_FILE; the working directory is the package root (the trunk with the
# reverted change laid over it).

# repair_verdict <resuelto|contradictorio|"no puedo"> <explanation>
repair_verdict() {
  verdict "$1" "$2"
}

# repair_paths: the paths the reverted change touched, one per line (from its diff; text files only).
repair_paths() {
  sed -n 's|^+++ b/||p' "$JIG_REPAIR_DIR/change.diff"
}

# repair_fix: the fake's idea of a fix: every BREAK in the files the change touched becomes FIXED (never in tests).
repair_fix() {
  repair_paths | while IFS= read -r path; do
    [ -f "$path" ] || continue
    case "$path" in tests/*|*_test.*) continue ;; esac
    sed 's/BREAK/FIXED/g' "$path" > "${TMPDIR:-.}/fix.$$" && cat "${TMPDIR:-.}/fix.$$" > "$path"
    rm -f "${TMPDIR:-.}/fix.$$"
  done
}
