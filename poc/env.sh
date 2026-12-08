# Common settings for the stage-0 PoC scripts. Source this file.
# Everything lives under $POC; network names and ranges are chosen not to
# collide with what else runs on the host (chloe uses cw*/10.250.0.0/16,
# docker uses 172.16.0.0/12).
set -euo pipefail
POC=${POC:-$HOME/towa-poc}
BIN=$POC/bin
IMG=$POC/images
RUN=$POC/run
FC_VERSION=v1.18.0
FC_KERNEL_URL=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/x86_64/vmlinux-6.1.155
GVISOR_URL=https://storage.googleapis.com/gvisor/releases/release/latest/x86_64
IFPREFIX=tw          # host-side interface names start with this
NET_PREFIX=10.77     # 10.77.<n>.0/30 per machine, node side .1, NAT target .2
GUEST_IP=172.31.255.2   # fixed inside every netns (snapshots restore anywhere)
GUEST_GW=172.31.255.1
GUEST_MAC=06:00:ac:1f:ff:02
NFT_TABLE=towa-poc
THIN_POOL=towa-poc-pool
export POC BIN IMG RUN FC_VERSION IFPREFIX NET_PREFIX GUEST_IP GUEST_GW GUEST_MAC NFT_TABLE THIN_POOL
