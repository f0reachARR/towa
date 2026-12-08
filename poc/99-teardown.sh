#!/usr/bin/env bash
# Remove everything the PoC put on the host: VMs, sandboxes, kanata, netns,
# nftables tables, the DOCKER-USER rules, thin devices, the pool and its loop files.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
for p in $(pgrep -f "firecracker --id vm" || true); do sudo kill -9 "$p" || true; done
for c in $(sudo "$BIN/runsc" --root "$RUNSC_ROOT" list -quiet 2>/dev/null || true); do runsc_ delete -force "$c" || true; done
for m in $(mount | awk '/towa-poc/ {print $3}'); do sudo umount "$m" || true; done
pkill -f "$BIN/kanata run" || true
for ns in $(ip netns list | awk '/^tw-/ {print $1}'); do sudo ip netns del "$ns"; done
for l in $(ip -o link | awk -F': ' '/: tw[0-9]+h/ {print $2}' | cut -d@ -f1); do sudo ip link del "$l" || true; done
sudo nft delete table inet kanata 2>/dev/null || true
sudo nft delete table inet "$NFT_TABLE" 2>/dev/null || true
sudo iptables -D DOCKER-USER -i "${IFPREFIX}+" -j ACCEPT 2>/dev/null || true
sudo iptables -D DOCKER-USER -o "${IFPREFIX}+" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT 2>/dev/null || true
pool_destroy
sudo rm -rf "$RUN"
echo "teardown done (binaries, images and logs under $POC are kept)"
