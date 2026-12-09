#!/usr/bin/env bash
# A throwaway PostgreSQL for towa-api's tests, on 127.0.0.1:55432.
# Usage: scripts/pg.sh up|down   (up prints the URL)
set -euo pipefail
name=towa-test-pg
case ${1:-up} in
  up)
    if ! docker ps --format '{{.Names}}' | grep -qx $name; then
      docker run -d --rm --name $name -e POSTGRES_PASSWORD=towa -e POSTGRES_USER=towa \
        -p 127.0.0.1:55432:5432 postgres:17-alpine >/dev/null
    fi
    for _ in $(seq 60); do
      docker exec $name pg_isready -U towa -q 2>/dev/null && break
      sleep 0.5
    done
    echo "postgres://towa:towa@127.0.0.1:55432/towa"
    ;;
  down) docker rm -f $name >/dev/null 2>&1 || true ;;
esac
