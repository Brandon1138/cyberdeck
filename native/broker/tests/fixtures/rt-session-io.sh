#!/bin/sh
# One raw PTY. The banner is the barrier before tests send input or TERM.
set -eu
/bin/stty raw -echo
printf 'Fixture ready\r\n'
exec /bin/cat
