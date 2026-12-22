#!/bin/sh
# Fake resolver for tests: takes far longer than any deadline and leaves a background process.
sleep 7331 &
sleep 7331
