#!/bin/sh
# Fake ai-control-updater for sandboxed GNOME Shell E2E tests.
set -eu
SC="$HOME/scenarios"
printf 'start %s\n' "$*" >> "$SC/updater-runs.log"

scen=$(cat "$SC/current" 2>/dev/null || echo healthy)
delay=$(cat "$SC/delay" 2>/dev/null || echo 0.15)

if [ "$scen" = "locked" ]; then
    sleep "$delay"
    exit 3
fi

if [ "$scen" = "empty" ]; then
    sleep "$delay"
    exit 0
fi

if [ "$scen" = "garbage" ]; then
    sleep "$delay"
    printf 'not valid json {{{ broken\n'
    exit 0
fi

if [ -f "$SC/$scen.ndjson" ]; then
    while IFS= read -r line; do
        printf '%s\n' "$line"
        sleep "$delay"
    done < "$SC/$scen.ndjson"
    [ "$scen" = "dies" ] && exit 1
    exit 0
fi

sleep "$delay"
if [ -f "$SC/$scen.json" ]; then
    cat "$SC/$scen.json"
    printf '\n'
    exit 0
fi

echo "unknown scenario: $scen" >&2
exit 1
