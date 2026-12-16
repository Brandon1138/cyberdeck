#!/bin/sh
# The caller supplies a private, pre-created conversation directory.
set -eu
trap '/bin/sleep 0.2; exit 0' TERM
printf '%s\n' '{"type":"assistant","timestamp":"2099-12-16T10:01:00.000Z","message":{"id":"msg_demo","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"Local fixture answer"}]}}' '{"type":"system","subtype":"turn_duration","timestamp":"2099-12-16T10:01:00.000Z"}' > "$TRANSCRIPT"
printf 'Fixture ready\n❯ \nauto mode on (shift+tab to cycle)\n'
while IFS= read -r line; do printf '%s\n' "$line"; done
