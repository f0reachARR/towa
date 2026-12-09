#!/usr/bin/env bash
# Builds the Firecracker tests here and runs them on a KVM host (sagit) as
# root. The host needs firecracker and jailer, the guest kernel and an ext4
# image; see crates/towa-node/tests/firecracker.rs.
# Usage: scripts/fc-test.sh [test filter]
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
HOST=${TOWA_TEST_HOST:-sagit}
REMOTE_BIN=${TOWA_FC_BIN:-'$HOME/towa-poc/bin'}
REMOTE_KERNEL=${TOWA_FC_KERNEL:-'$HOME/towa-spike/vmlinux'}
REMOTE_IMAGE=${TOWA_FC_IMAGE:-'$HOME/towa-spike/ubuntu.ext4'}

"$root/images/guest/initramfs/build.sh" "$root/target/initramfs.cpio.gz" >/dev/null
test_bin=$(cargo test -p towa-node --test firecracker --no-run --message-format=json --manifest-path "$root/Cargo.toml" 2>/dev/null \
  | jq -r 'select(.reason=="compiler-artifact" and .target.name=="firecracker" and .executable!=null) | .executable')
ssh "$HOST" mkdir -p towa-test
rsync -a "$root/scripts/fc-test/registry.sh" "$HOST:towa-test/registry.sh"
# A throwaway registry with an image that has a file capability and a user.
registry_image=$(ssh "$HOST" bash towa-test/registry.sh up)
trap 'ssh "$HOST" bash towa-test/registry.sh down' EXIT
cargo build -q --release -p towa-node --bin towa-node --manifest-path "$root/Cargo.toml"
rsync -a "$test_bin" "$HOST:towa-test/firecracker-test"
rsync -a "$root/target/release/towa-node" "$HOST:towa-test/towa-node"
rsync -a "$root/target/initramfs.cpio.gz" "$HOST:towa-test/initramfs.cpio.gz"
ssh "$HOST" "cd towa-test && sudo env TOWA_FC_TEST=1 \
  TOWA_FC_BIN=$REMOTE_BIN TOWA_FC_KERNEL=$REMOTE_KERNEL TOWA_FC_IMAGE=$REMOTE_IMAGE \
  TOWA_FC_INITRAMFS=\$HOME/towa-test/initramfs.cpio.gz TOWA_FC_REGISTRY_IMAGE=$registry_image TOWA_NODE_BIN=\$HOME/towa-test/towa-node RUST_BACKTRACE=0 \
  ./firecracker-test --nocapture --test-threads=1 ${1:-}"
