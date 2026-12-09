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
# An older agent, for the compatibility test: TOWA_OLD_AGENT_REF=<git ref>.
old_env=""
if [ -n "${TOWA_OLD_AGENT_REF:-}" ]; then
  old_tree=$root/target/old-agent-tree
  git -C "$root" worktree remove --force "$old_tree" 2>/dev/null || true
  git -C "$root" worktree add --detach "$old_tree" "$TOWA_OLD_AGENT_REF" >/dev/null
  CARGO_TARGET_DIR=$root/target/old-agent "$root/images/guest/initramfs/build.sh" "$root/target/initramfs-old.cpio.gz" "$old_tree" >/dev/null
  git -C "$root" worktree remove --force "$old_tree"
  old_env="TOWA_FC_INITRAMFS_OLD=\$HOME/towa-test/initramfs-old.cpio.gz"
fi
test_bin=$(cargo test -p towa-node --test firecracker --no-run --message-format=json --manifest-path "$root/Cargo.toml" 2>/dev/null \
  | jq -r 'select(.reason=="compiler-artifact" and .target.name=="firecracker" and .executable!=null) | .executable')
ssh "$HOST" mkdir -p towa-test
rsync -a "$root/scripts/fc-test/registry.sh" "$HOST:towa-test/registry.sh"
# A throwaway registry with an image that has a file capability and a user.
registry_image=$(ssh "$HOST" bash towa-test/registry.sh up)
trap 'ssh "$HOST" bash towa-test/registry.sh down' EXIT
cargo build -q --release -p towa-node --bin towa-node --manifest-path "$root/Cargo.toml"
# kanata for the egress test (stage 1e): a checkout beside this one, or TOWA_KANATA_DIR.
kanata_dir=${TOWA_KANATA_DIR:-$root/../kanata}
kanata_env=""
if [ -d "$kanata_dir" ]; then
  cargo build -q --release -p kanata --manifest-path "$kanata_dir/Cargo.toml"
  rsync -a "$kanata_dir/target/release/kanata" "$HOST:towa-test/kanata"
  kanata_env="TOWA_KANATA_BIN=\$HOME/towa-test/kanata"
fi
rsync -a "$test_bin" "$HOST:towa-test/firecracker-test"
rsync -a "$root/target/release/towa-node" "$HOST:towa-test/towa-node"
rsync -a "$root/target/initramfs.cpio.gz" "$HOST:towa-test/initramfs.cpio.gz"
# The same agent, for gVisor (bind-mounted as the sandbox's PID 1).
rsync -a "$root/target/x86_64-unknown-linux-musl/release/towa-guest-agent" "$HOST:towa-test/towa-guest-agent"
[ -n "$old_env" ] && rsync -a "$root/target/initramfs-old.cpio.gz" "$HOST:towa-test/initramfs-old.cpio.gz"
ssh "$HOST" "cd towa-test && sudo env TOWA_FC_TEST=1 ${TOWA_FC_REPEAT:+TOWA_FC_REPEAT=$TOWA_FC_REPEAT} \
  TOWA_FC_BIN=$REMOTE_BIN TOWA_FC_KERNEL=$REMOTE_KERNEL TOWA_FC_IMAGE=$REMOTE_IMAGE \
  TOWA_FC_INITRAMFS=\$HOME/towa-test/initramfs.cpio.gz TOWA_FC_REGISTRY_IMAGE=$registry_image TOWA_NODE_BIN=\$HOME/towa-test/towa-node TOWA_GV_RUNSC=\$HOME/towa-poc/bin/runsc TOWA_GV_AGENT=\$HOME/towa-test/towa-guest-agent $old_env $kanata_env RUST_BACKTRACE=${RUST_BACKTRACE:-0} \
  ./firecracker-test --nocapture --test-threads=1 ${1:-}"
