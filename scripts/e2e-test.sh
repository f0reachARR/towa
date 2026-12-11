#!/usr/bin/env bash
# Builds towa-api, towa-node and the CLI here and runs an end-to-end test on a KVM host
# (sagit) as root: stages 1c and 1d (scripts/e2e/1c.sh, which sources 1d.sh), or with
# TOWA_E2E=1e stage 1e (scripts/e2e/1e.sh, with kanata built from TOWA_KANATA_DIR, default
# ../kanata), or TOWA_E2E=1f / 1g stages 1f and 1g (scripts/e2e/1f.sh, 1g.sh, with kanata too),
# or TOWA_E2E=2a stage 2a (scripts/e2e/2a.sh, with kanata and towa-broker), or TOWA_E2E=2b
# stage 2b (scripts/e2e/2b.sh, with towa-mcp), or TOWA_E2E=2c stages 2c to 2g (scripts/e2e/2c.sh, with
# kanata, towa-broker, towa-mcp, and a fake GitHub for stage 2g's login).
# Usage: scripts/e2e-test.sh [postgres]   (postgres: towa-api on PostgreSQL
#        in a container on the host instead of SQLite)
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
HOST=${TOWA_TEST_HOST:-sagit}
"$root/images/guest/initramfs/build.sh" "$root/target/initramfs.cpio.gz" >/dev/null
cargo build -q --release -p towa-node -p towa-api -p towa-cli -p towa-broker -p towa-mcp --manifest-path "$root/Cargo.toml"
ssh "$HOST" mkdir -p towa-test
rsync -a "$root/target/release/towa-node" "$root/target/release/towa-api" "$root/target/release/towa" "$root/target/release/towa-broker" "$root/target/release/towa-mcp" \
  "$root/target/initramfs.cpio.gz" "$root/target/x86_64-unknown-linux-musl/release/towa-guest-agent" \
  "$root/scripts/e2e/1c.sh" "$root/scripts/e2e/1d.sh" "$root/scripts/e2e/1e.sh" "$root/scripts/e2e/1f.sh" "$root/scripts/e2e/1g.sh" "$root/scripts/e2e/2a.sh" "$root/scripts/e2e/2b.sh" "$root/scripts/e2e/2c.sh" \
  "$root/scripts/fc-test/registry.sh" "$root/scripts/pg.sh" "$HOST:towa-test/"
stage=${TOWA_E2E:-1c}
if [ "$stage" = 1e ] || [ "$stage" = 1f ] || [ "$stage" = 1g ] || [ "$stage" = 2a ] || [ "$stage" = 2c ]; then
  kanata_dir=${TOWA_KANATA_DIR:-$root/../kanata}
  cargo build -q --release -p kanata --manifest-path "$kanata_dir/Cargo.toml"
  rsync -a "$kanata_dir/target/release/kanata" "$HOST:towa-test/kanata"
fi
ref=$(ssh "$HOST" bash towa-test/registry.sh up)
cleanup() {
  ssh "$HOST" bash towa-test/registry.sh down
  if [ "${1:-}" = postgres ]; then ssh "$HOST" bash towa-test/pg.sh down; fi
}
trap 'cleanup ${1:-}' EXIT
db=""
if [ "${1:-}" = postgres ]; then
  url=$(ssh "$HOST" bash towa-test/pg.sh up)
  db="DB=$url"
fi
ssh "$HOST" "cd towa-test && sudo env BIN=\$HOME/towa-test FC_BIN=\$HOME/towa-poc/bin KERNEL=\$HOME/towa-spike/vmlinux REF=$ref $db bash $stage.sh"
