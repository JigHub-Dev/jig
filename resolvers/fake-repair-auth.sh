#!/bin/sh
# Fake repairer for tests (F12): behaves like `claude.sh` inside the sandbox without a login. It reports how long
# the token it received is (never the token itself, but it also tries to print it, to prove jig strikes it out),
# says the CLI is not logged in, and leaves the fallback verdict `claude.sh` writes.
set -eu
. "$(dirname "$0")/lib.sh"
echo "len=${#CLAUDE_CODE_OAUTH_TOKEN}"
echo "echoed=${CLAUDE_CODE_OAUTH_TOKEN}"
echo '{"result":"Not logged in · Please run /login"}' >&2
repair_verdict "no puedo" "el modelo no escribió veredicto"
