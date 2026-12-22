#!/bin/sh
# resolvers/local-llama.sh — OPTIONAL and OFF by default. Resolves a jig conflict package with a LOCAL
# model through `llama-cli` (installed with llama.cpp in /opt/homebrew/bin). It downloads nothing: you
# give it the path to a model you already have. Nothing in the test suite runs it.
#
#   [resolver]
#   enabled = true
#   command = "sh /ABSOLUTE/PATH/resolvers/local-llama.sh"
#   timeout_s = 1800
#   env_passthrough = ["JIG_LLAMA_MODEL", "JIG_LLAMA_BIN", "JIG_LLAMA_TOKENS"]
#
# Variables: JIG_LLAMA_MODEL (required: path to the .gguf), JIG_LLAMA_BIN (default llama-cli),
# JIG_LLAMA_TOKENS (most tokens to generate per file, default 4096).
#
# A small local model cannot drive tools, so this script does the file handling itself: for each
# conflicted text file it shows the model the three versions and both sides' intent and asks for the
# final file between <<<FINAL and FINAL>>> lines; a file the model does not answer cleanly is left as
# is, and the verdict is then `no puedo` (jig refuses marks and failing tests anyway).
set -eu
: "${JIG_CONFLICT_DIR:?run this from jig: JIG_CONFLICT_DIR is not set}"
: "${JIG_LLAMA_MODEL:?set JIG_LLAMA_MODEL to the path of a .gguf model}"
BIN="${JIG_LLAMA_BIN:-/opt/homebrew/bin/llama-cli}"
TOKENS="${JIG_LLAMA_TOKENS:-4096}"
WORK="${TMPDIR:-$JIG_CONFLICT_DIR}"
n=0
printf '%s\n' "$JIG_RESOLVE_PATHS" | while IFS= read -r path; do
  [ -n "$path" ] || continue
  prompt="$WORK/prompt.$n.txt"
  {
    echo "Resuelve un choque de dos cambios simultáneos a un archivo."
    echo "Instrucciones completas del proyecto:"
    cat "$JIG_CONFLICT_DIR/RESOLVER.md"
    echo
    echo "Archivo: $path"
    echo "--- VERSION BASE ---";    cat "$JIG_CONFLICT_DIR/files/$n/base" 2>/dev/null || true
    echo "--- VERSION DEL AUTOR (mine) ---";  cat "$JIG_CONFLICT_DIR/files/$n/mine" 2>/dev/null || true
    echo "--- VERSION DEL TRONCO (theirs) ---"; cat "$JIG_CONFLICT_DIR/files/$n/theirs" 2>/dev/null || true
    echo "--- FIN ---"
    echo "Responde SOLO con el archivo final completo, que cumpla la intención de los dos cambios y no tenga marcas de choque,"
    echo "entre una línea <<<FINAL y una línea FINAL>>>."
  } > "$prompt"
  out="$WORK/answer.$n.txt"
  "$BIN" -m "$JIG_LLAMA_MODEL" -f "$prompt" -n "$TOKENS" --temp 0.1 --no-display-prompt --log-disable -st > "$out" 2>/dev/null || true
  if awk '/^<<<FINAL$/ { on = 1; next } /^FINAL>>>$/ { on = 0; found = 1; next } on { print } END { exit !found }' "$out" > "$WORK/final.$n.txt"; then
    cat "$WORK/final.$n.txt" > "$path"
  else
    echo "local-llama: sin respuesta usable para $path" >&2
    echo "$path" >> "$WORK/failed.txt"
  fi
  n=$((n + 1))
done
if [ -s "$WORK/failed.txt" ]; then
  printf '{"verdict": "no puedo", "explanation": "el modelo local no dio una respuesta usable para algún archivo"}\n' > "$JIG_VERDICT_FILE"
else
  printf '{"verdict": "resuelto", "explanation": "resuelto con el modelo local; jig comprueba marcas, check y pruebas"}\n' > "$JIG_VERDICT_FILE"
fi
