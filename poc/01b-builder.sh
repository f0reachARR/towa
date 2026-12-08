#!/usr/bin/env bash
# Build the builder rootfs (guest + Docker) as ext4, like 01-rootfs.sh.
source "$(dirname "$0")/env.sh"
SCRIPTS=$(cd "$(dirname "$0")" && pwd)
docker build -q -t towa-poc-builder -f "$SCRIPTS/rootfs/Dockerfile.builder" "$SCRIPTS/rootfs"
cid=$(docker create towa-poc-builder /sbin/towa-init)
docker export "$cid" > "$IMG/builder.tar"; docker rm "$cid" >/dev/null
sudo rm -rf "$IMG/builder.dir" && sudo mkdir "$IMG/builder.dir"
sudo tar -xf "$IMG/builder.tar" -C "$IMG/builder.dir" --numeric-owner
rm -f "$IMG/builder.ext4"; truncate -s 6G "$IMG/builder.ext4"
sudo mkfs.ext4 -q -F -d "$IMG/builder.dir" "$IMG/builder.ext4"; sudo chown "$(id -u):$(id -g)" "$IMG/builder.ext4"
sudo rm -rf "$IMG/builder.dir"
ls -lh "$IMG/builder.tar"; du -h "$IMG/builder.ext4"
