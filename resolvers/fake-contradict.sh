#!/bin/sh
# Fake resolver for tests: declares that the two intents contradict each other; touches nothing.
set -eu
. "$(dirname "$0")/lib.sh"
verdict "contradictorio" "un cambio quiere A y el otro quiere lo contrario"
