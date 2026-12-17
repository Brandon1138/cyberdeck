#!/bin/sh
set -eu
case "$1" in
  idle)
    trap 'exit 0' TERM
    printf '\033[2J\033[H› Ask Codex to do anything\r\n? for shortcuts'
    while IFS= read -r line; do :; done
    ;;
  resident)
    trap 'exit 0' TERM
    /bin/stty -echo -icanon min 1 time 0
    printf '\033[2J\033[H› Ask Codex to do anything\r\n? for shortcuts'
    /bin/dd bs=1 count=30 of=resident-input 2>/dev/null
    printf '\033[2J\033[H• Working (0s • esc to interrupt)'
    while IFS= read -r line; do :; done
    ;;
  dispatch)
    /bin/cat >job-input
    printf '%s\n' '{"type":"result","subtype":"success","result":"local fixture"}'
    ;;
  *) exit 2 ;;
esac
