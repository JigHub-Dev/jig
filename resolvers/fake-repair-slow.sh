#!/bin/sh
# Fake repairer for tests: takes far longer than any deadline and leaves a background process.
# `$1` is how long it sleeps (the test passes a number only it uses).
sleep "$1" &
sleep "$1"
