#!/usr/bin/env bash
# Builds the initramfs that carries towa-guest-agent as /init (ADR 4).
# Usage: images/guest/initramfs/build.sh [OUT [SOURCE_TREE]]
#   OUT defaults to target/initramfs.cpio.gz; SOURCE_TREE (default: this
#   tree) is where the agent is built from, for an older version's.
set -euo pipefail
root=$(cd "$(dirname "$0")/../../.." && pwd)
out=${1:-$root/target/initramfs.cpio.gz}
root=${2:-$root}
cargo build --release -p towa-guest-agent --target x86_64-unknown-linux-musl --manifest-path "$root/Cargo.toml"
agent=${CARGO_TARGET_DIR:-$root/target}/x86_64-unknown-linux-musl/release/towa-guest-agent
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/{dev,proc,sys,newroot}
install -m 0755 "$agent" "$work/init"
strip "$work/init"
(cd "$work" && find . | sort | cpio -o -H newc --quiet --reproducible | gzip -9n) > "$out"
echo "$out: $(stat -c %s "$out") bytes"
