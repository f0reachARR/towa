#!/usr/bin/env bash
# Build the guest kernel (vmlinux): Firecracker's CI config for the kernel series with
# towa.config merged on top, compiled in a container. Output: build/guest/kernel/.
# Adapted from chloe's images/guest/kernel/build.sh.
set -euo pipefail

KERNEL_VERSION="${KERNEL_VERSION:-6.18.57}"
FIRECRACKER_VERSION="${FIRECRACKER_VERSION:-v1.18.0}"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../../.." && pwd)"
out="$root/build/guest/kernel"
cache="$root/build/cache"
src="$cache/kernel-$KERNEL_VERSION"
mkdir -p "$out" "$cache"

major="${KERNEL_VERSION%%.*}"
tarball="linux-$KERNEL_VERSION.tar.xz"
base_config="microvm-kernel-ci-x86_64-${KERNEL_VERSION%.*}.config"

echo "==> download Linux $KERNEL_VERSION" >&2
if [[ ! -f "$cache/$tarball" ]]; then
    curl -fL --output "$cache/$tarball.part" "https://cdn.kernel.org/pub/linux/kernel/v$major.x/$tarball"
    curl -fsSL --output "$cache/sha256sums.asc" "https://cdn.kernel.org/pub/linux/kernel/v$major.x/sha256sums.asc"
    expected="$(awk -v f="$tarball" '$2 == f { print $1 }' "$cache/sha256sums.asc")"
    actual="$(sha256sum "$cache/$tarball.part" | cut -d' ' -f1)"
    [[ -n "$expected" && "$expected" == "$actual" ]] || { echo "checksum mismatch for $tarball" >&2; exit 1; }
    mv "$cache/$tarball.part" "$cache/$tarball"
fi

echo "==> base configuration (Firecracker $FIRECRACKER_VERSION)" >&2
curl -fsSL --output "$cache/$base_config" \
    "https://raw.githubusercontent.com/firecracker-microvm/firecracker/$FIRECRACKER_VERSION/resources/guest_configs/$base_config"

echo "==> build container" >&2
docker build -q -t towa-kernel-builder -f "$here/builder.Dockerfile" "$here" >/dev/null

builder() {
    local workdir="/cache/kernel-$KERNEL_VERSION"
    [[ -d "$src" ]] || workdir=/cache
    docker run --rm --user "$(id -u):$(id -g)" \
        -v "$cache:/cache" -v "$here:/towa:ro" -v "$out:/out" \
        -e KERNEL_VERSION="$KERNEL_VERSION" -e BASE_CONFIG="$base_config" \
        -w "$workdir" towa-kernel-builder bash -euo pipefail -c "$1"
}

echo "==> extract and configure" >&2
if [[ ! -f "$src/Makefile" ]]; then
    rm -rf "$src"
    builder 'tar -xf "linux-$KERNEL_VERSION.tar.xz" && mv "linux-$KERNEL_VERSION" "kernel-$KERNEL_VERSION"'
fi
builder '
    cp "/cache/$BASE_CONFIG" .config
    scripts/kconfig/merge_config.sh -m .config /towa/towa.config >/dev/null
    make olddefconfig >/dev/null
    # Every line of towa.config must survive dependency resolution.
    missing=0
    while IFS= read -r line; do
        [[ "$line" =~ ^CONFIG_ ]] || continue
        grep -qxF "$line" .config || { echo "not applied: $line" >&2; missing=1; }
    done < /towa/towa.config
    # And the features towa relies on from the base config.
    for c in CONFIG_VSOCKETS=y CONFIG_VIRTIO_VSOCKETS=y CONFIG_BLK_DEV_INITRD=y CONFIG_RD_GZIP=y \
             CONFIG_HW_RANDOM_VIRTIO=y CONFIG_VMGENID=y CONFIG_EXT4_FS=y CONFIG_DEVTMPFS=y; do
        grep -qxF "$c" .config || { echo "missing from the merged config: $c" >&2; missing=1; }
    done
    [[ "$missing" == 0 ]]
'

echo "==> compile (log: $out/build.log)" >&2
builder 'make -j"$(nproc)" vmlinux && cp vmlinux /out/vmlinux && cp .config /out/config' > "$out/build.log" 2>&1
sha256sum "$out/vmlinux" | tee "$out/vmlinux.sha256"
echo "kernel: $out/vmlinux" >&2
