#!/usr/bin/env bash
# Run a PoC script on sagit detached, wait for it, print its log.
# Usage: ./remote.sh <script> [args...]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
rsync -a "$here/" sagit:towa-poc/scripts/
name=$(basename "$1" .sh)-$(date +%H%M%S); log=towa-poc/logs/$name.log
ssh -n sagit "bash -c 'mkdir -p towa-poc/logs; setsid nohup bash towa-poc/scripts/$* > $log 2>&1 < /dev/null & echo \$! > towa-poc/logs/$name.pid'"
while ssh -n sagit "bash -c 'kill -0 \$(cat towa-poc/logs/$name.pid) 2>/dev/null'"; do sleep 3; done
ssh -n sagit "cat $log" | grep -v setlocale || true
