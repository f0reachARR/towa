#!/usr/bin/env bash
# Fails if proto/ breaks compatibility with AGAINST (a git ref; default:
# master). Within v1 nothing may break: a breaking change goes into v2.
# Uses buf if installed, else its container image.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
against=${1:-master}
BUF_IMAGE=bufbuild/buf:1.50.0
cd "$root"
if command -v buf >/dev/null; then
  buf breaking --against ".git#ref=$against,subdir=proto"
else
  docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$root:/workspace" -w /workspace "$BUF_IMAGE" \
    breaking --against ".git#ref=$against,subdir=proto"
fi
echo "proto: compatible with $against"
