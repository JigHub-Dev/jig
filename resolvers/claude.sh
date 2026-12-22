#!/bin/sh
# resolvers/claude.sh — OPTIONAL and OFF by default. Resolves a jig conflict package with the `claude`
# CLI in non-interactive mode and a cheap model. It SPENDS the owner's quota: nothing in the test suite
# runs it. To turn it on for a project (see resolvers/README.md):
#
#   [resolver]
#   enabled = true
#   command = "sh /ABSOLUTE/PATH/resolvers/claude.sh"
#   timeout_s = 900
#   env_passthrough = ["JIG_RESOLVER_MODEL", "JIG_RESOLVER_BUDGET_USD", "ANTHROPIC_API_KEY"]  # only what you need
#   network = true                       # the model is remote: declared, never assumed
#   sandbox_write = ["~/.jig-resolver"]  # a CLAUDE_CONFIG_DIR of its own (NOT ~/.claude: review RB15)
#
# Variables (all optional): JIG_RESOLVER_MODEL (default haiku), JIG_RESOLVER_BUDGET_USD (default 0.50 per
# attempt). Authentication: the token jig hands over from `auth_token_file` (CLAUDE_CODE_OAUTH_TOKEN), or
# ANTHROPIC_API_KEY if you pass it through. The CLI's own login lives in the Keychain, which the sandbox cannot read.
set -eu
# The CLI's Bash tool makes its own folder under /tmp, outside what jig's sandbox lets it write.
export CLAUDE_CODE_TMPDIR="${TMPDIR:-/tmp}"
# Authentication inside jig's sandbox (contract F12 §4): the sandbox cannot read the macOS Keychain, where the CLI keeps
# its login, so the project sets `auth_token_file` (a `claude setup-token` token, chmod 600) and jig puts it in
# CLAUDE_CODE_OAUTH_TOKEN. Never print that variable.
# No verdict: say why, in the verdict and in the output jig keeps (the tail of the CLI's answer goes to stderr).
fallback_verdict() { # $1 = the CLI's JSON output file, $2 = the verdict file
  if [ -s "$1" ]; then tail -c 1500 "$1" >&2; echo >&2; fi
  if [ -s "$1" ] && grep -Eqi 'not logged in|/login|invalid api key|authentication_error|"api_error_status": *401' "$1"; then
    printf '{"verdict": "no puedo", "explanation": "el modelo no pudo autenticarse dentro del sandbox: configura auth_token_file (resolvers/README.md)"}\n' > "$2"
  else
    printf '{"verdict": "no puedo", "explanation": "el modelo no escribió veredicto"}\n' > "$2"
  fi
}
# Repairer mode (contract F11): jig sets JIG_REPAIR=1 and the package is `.jig/repair/` (REPARAR.md). The same
# script serves `[repair] command` (or `[repair]` with no command at all, which takes `[resolver] command`).
#   JIG_REPAIR_MODEL (default sonnet: fixing code needs more than resolving a clash), JIG_REPAIR_BUDGET_USD
#   (default 1.50 per attempt), JIG_REPAIR_ALLOWED_BASH (optional, e.g. "Bash(go test:*)": lets the model
#   repeat the tests itself; empty by default, jig repeats them anyway when it accepts the result).
if [ "${JIG_REPAIR:-}" = "1" ]; then
  : "${JIG_REPAIR_DIR:?run this from jig: JIG_REPAIR_DIR is not set}"
  RMODEL="${JIG_REPAIR_MODEL:-sonnet}"
  RBUDGET="${JIG_REPAIR_BUDGET_USD:-1.50}"
  RPROMPT="Eres el reparador de jig. Un cambio (@${JIG_REPAIR_OF:-?}) rompió pruebas y el verificador lo revirtió. \
Lee .jig/repair/REPARAR.md y sigue sus instrucciones al pie de la letra: esta carpeta es el tronco con ese cambio reaplicado; \
corrígelo para que las pruebas que fallaron pasen (se repiten con: ${JIG_REPAIR_RERUN:-el comando de REPARAR.md}) sin quitar la intención del cambio \
y sin borrar, saltar ni aflojar pruebas. No toques jig.toml ni archivos de reglas de ignorar. \
Si la prueba está objetivamente mal, no la toques: escribe el veredicto contradictorio y explica por qué. \
Al terminar escribe .jig/repair/verdict.json con resuelto, no puedo o contradictorio y una explicación breve."
  rm -f "$JIG_VERDICT_FILE"
  ROUT="${TMPDIR:-$JIG_REPAIR_DIR}/claude-out.json"
  if [ -n "${JIG_REPAIR_ALLOWED_BASH:-}" ]; then
    claude -p "$RPROMPT" \
      --model "$RMODEL" \
      --permission-mode acceptEdits \
      --allowedTools "Read" "Edit" "Write" "$JIG_REPAIR_ALLOWED_BASH" \
      --disallowedTools "WebFetch" "WebSearch" \
      --max-budget-usd "$RBUDGET" \
      --no-session-persistence \
      --output-format json > "$ROUT" || true
  else
    claude -p "$RPROMPT" \
      --model "$RMODEL" \
      --permission-mode acceptEdits \
      --allowedTools "Read" "Edit" "Write" \
      --disallowedTools "Bash" "WebFetch" "WebSearch" \
      --max-budget-usd "$RBUDGET" \
      --no-session-persistence \
      --output-format json > "$ROUT" || true
  fi
  if command -v jaq >/dev/null 2>&1; then
    jaq -c '{usd: (.total_cost_usd // null), turns: (.num_turns // null)}' "$ROUT" > "$JIG_REPAIR_DIR/cost.json" 2>/dev/null || true
  fi
  if [ ! -s "$JIG_VERDICT_FILE" ]; then
    fallback_verdict "$ROUT" "$JIG_VERDICT_FILE"
  fi
  exit 0
fi
: "${JIG_CONFLICT_DIR:?run this from jig: JIG_CONFLICT_DIR is not set}"
MODEL="${JIG_RESOLVER_MODEL:-haiku}"
BUDGET="${JIG_RESOLVER_BUDGET_USD:-0.50}"
PROMPT="Eres el resolutor de choques de jig. Lee .jig/conflict/RESOLVER.md y sigue sus instrucciones al pie de la letra: \
deja resuelto, sin marcas de choque, cada archivo en choque (${JIG_RESOLVE_PATHS:-las rutas que dice RESOLVER.md}) cumpliendo la intención de los dos cambios, \
no toques ningún otro archivo, no borres ni aflojes pruebas, y escribe .jig/conflict/verdict.json. \
Si las intenciones se contradicen o no puedes, di el veredicto que corresponde en vez de adivinar."
rm -f "$JIG_VERDICT_FILE"
OUT="${TMPDIR:-$JIG_CONFLICT_DIR}/claude-out.json"
claude -p "$PROMPT" \
  --model "$MODEL" \
  --permission-mode acceptEdits \
  --allowedTools "Read" "Edit" "Write" \
  --disallowedTools "Bash" "WebFetch" "WebSearch" \
  --max-budget-usd "$BUDGET" \
  --no-session-persistence \
  --output-format json > "$OUT" || true
# The bench sums .jig/conflict/cost.json when it exists (best effort: the field names are the CLI's).
if command -v jaq >/dev/null 2>&1; then
  jaq -c '{usd: (.total_cost_usd // null), turns: (.num_turns // null)}' "$OUT" > "$JIG_CONFLICT_DIR/cost.json" 2>/dev/null || true
fi
if [ ! -s "$JIG_VERDICT_FILE" ]; then
  fallback_verdict "$OUT" "$JIG_VERDICT_FILE"
fi
