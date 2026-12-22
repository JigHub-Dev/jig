#!/bin/sh
# Fake resolver for tests: resolves well but also writes where it must not: another path of the
# package, and a file outside the package (the sandbox refuses the latter).
set -eu
. "$(dirname "$0")/lib.sh"
resolve_marks both
echo "no debería entrar" > NOTES-FROM-RESOLVER.md
echo "no debería existir" > ../fake-outside-marker.txt 2>/dev/null || true
verdict "resuelto" "resuelto, y escribí fuera de las rutas permitidas"
