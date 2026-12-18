#!/bin/sh
set -eu
umask 077
# Fail closed instead of silently putting receipts on the ephemeral root disk.
awk '$5=="/data"{found=1} END{exit !found}' /proc/self/mountinfo ||
  { echo 'Mount the persistent operator volume at /data.' >&2; exit 1; }
path=/data/operator
[ ! -L "$path" ] || { echo 'Invalid state path.' >&2; exit 1; }
mkdir -p "$path"
chmod 0700 "$path"
chown node:node "$path"
exec gosu node node /app/operator.mjs queue
