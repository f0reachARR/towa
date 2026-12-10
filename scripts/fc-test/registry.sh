#!/usr/bin/env bash
# On the KVM host: a throwaway registry on 127.0.0.1:5077 with one image that
# carries a file capability and a default user, for the OCI import test.
# Usage: registry.sh up | down
set -euo pipefail
NAME=towa-test-registry
case "${1:-}" in
up)
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker run -d --name "$NAME" -p 127.0.0.1:5077:5000 registry:2 >/dev/null
  dir=$(mktemp -d)
  cat > "$dir/Dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04
RUN apt-get update -qq && apt-get install -y -qq libcap2-bin >/dev/null \
 && cp /bin/sleep /usr/local/bin/capsleep \
 && setcap cap_net_raw+ep /usr/local/bin/capsleep \
 && cp /usr/bin/id /usr/local/bin/suid-id && chmod 4755 /usr/local/bin/suid-id \
 && rm -rf /var/lib/apt/lists/* \
 && mkdir /many && cd /many && seq 1 100000 | xargs touch
USER nobody:nogroup
DOCKERFILE
  docker build -q -t 127.0.0.1:5077/towa/caps:test "$dir" >/dev/null
  # Docker inside the machine (no network in stage 1a: everything local).
  cat > "$dir/Dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04
RUN apt-get update -qq \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq docker.io docker-buildx iptables busybox-static >/dev/null \
 && rm -rf /var/lib/apt/lists/*
DOCKERFILE
  docker build -q -t 127.0.0.1:5077/towa/docker:test "$dir" >/dev/null
  # Egress (stage 1e): curl and the system's trust store, which the agent adds kanata's CA to.
  # Suspend (stage 1f): tmux and a development server (python3).
  # Commit (stage 1g): ssh-keygen, which the agent makes new host keys with.
  cat > "$dir/Dockerfile" <<'DOCKERFILE'
FROM ubuntu:24.04
RUN apt-get update -qq && apt-get install -y -qq curl ca-certificates tmux python3 openssh-client >/dev/null \
 && rm -rf /var/lib/apt/lists/*
DOCKERFILE
  docker build -q -t 127.0.0.1:5077/towa/net:test "$dir" >/dev/null
  for _ in $(seq 1 50); do curl -sf http://127.0.0.1:5077/v2/ >/dev/null && break; sleep 0.2; done
  docker push -q 127.0.0.1:5077/towa/caps:test >/dev/null
  docker push -q 127.0.0.1:5077/towa/docker:test >/dev/null
  docker push -q 127.0.0.1:5077/towa/net:test >/dev/null
  rm -rf "$dir"
  echo "127.0.0.1:5077/towa/caps:test"
  ;;
down)
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker rmi 127.0.0.1:5077/towa/caps:test 127.0.0.1:5077/towa/docker:test 127.0.0.1:5077/towa/net:test >/dev/null 2>&1 || true
  ;;
*) echo "usage: $0 up|down"; exit 2 ;;
esac
