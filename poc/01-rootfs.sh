#!/usr/bin/env bash
# Build the guest rootfs: docker build -> docker export -> ext4 image.
source "$(dirname "$0")/env.sh"
SCRIPTS=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$POC/ssh" "$IMG"
[ -f "$POC/ssh/id" ] || ssh-keygen -q -t ed25519 -N '' -f "$POC/ssh/id"
ctx=$(mktemp -d); trap 'rm -rf "$ctx"' EXIT
cp "$SCRIPTS/rootfs/Dockerfile" "$SCRIPTS/rootfs/towa-init" "$ctx/"
cp "$POC/ssh/id.pub" "$ctx/authorized_keys"
docker build -q -t towa-poc-rootfs "$ctx"
cid=$(docker create towa-poc-rootfs /sbin/towa-init)
docker export "$cid" > "$IMG/rootfs.tar"
docker inspect --format '{{json .Config}}' towa-poc-rootfs > "$IMG/rootfs.config.json"
docker rm "$cid" >/dev/null
# tar -> directory -> ext4 (root keeps file ownership)
sudo rm -rf "$IMG/rootfs.dir" && sudo mkdir "$IMG/rootfs.dir"
sudo tar -xf "$IMG/rootfs.tar" -C "$IMG/rootfs.dir" --numeric-owner
rm -f "$IMG/rootfs.ext4"
truncate -s 4G "$IMG/rootfs.ext4"
sudo mkfs.ext4 -q -F -d "$IMG/rootfs.dir" "$IMG/rootfs.ext4"
sudo chown "$(id -u):$(id -g)" "$IMG/rootfs.ext4"
ls -lh "$IMG/rootfs.tar" "$IMG/rootfs.ext4"; du -h "$IMG/rootfs.ext4"
