#!/bin/sh
# The CLI in the towa image: towa-api in this container, as the operator, unless TOWA_URL and
# TOWA_TOKEN say otherwise (docs/docker.md).
: "${TOWA_URL:=http://127.0.0.1:7400}"
if [ -z "${TOWA_TOKEN:-}" ] && [ -r /var/lib/towa/admin.token ]; then
  TOWA_TOKEN=$(cat /var/lib/towa/admin.token)
fi
export TOWA_URL TOWA_TOKEN
exec /opt/towa/bin/towa "$@"
