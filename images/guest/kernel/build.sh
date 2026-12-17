#!/usr/bin/env bash
# Build the guest kernel (vmlinux): Firecracker's CI config for the kernel series with
# towa.config merged on top, compiled in a container. Output: build/guest/kernel/.
# Adapted from chloe's images/guest/kernel/build.sh.
set -euo pipefail

KERNEL_VERSION="${KERNEL_VERSION:-6.18.57}"
FIRECRACKER_VERSION="${FIRECRACKER_VERSION:-v1.18.0}"
# The base config's SHA-256, for the defaults above; with other versions, give it (as
# reviewed) in FIRECRACKER_CONFIG_SHA256. A tag can move: the file is checked, not trusted.
default_config_sha256=ba22401a0c7292a4c024ebcd10a562d4a1f1bfd2faed671406d3b159c0cf5215
# kernel.org's checksum autosigner <autosigner@kernel.org>, which signs sha256sums.asc
# (https://www.kernel.org/signature.html; its key fetched by WKD, checked by this fingerprint).
AUTOSIGNER=B8868C80BA62A1FFFAF5FDA9632D3A06589DA6B1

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
    # The checksums count only as signed by the autosigner, and only the signed text is read.
    gnupg="$(mktemp -d)"
    trap 'rm -rf "$gnupg"' EXIT
    GNUPGHOME="$gnupg" gpg --batch --quiet --auto-key-locate clear,wkd --locate-keys autosigner@kernel.org >/dev/null 2>&1 || true
    rm -f "$cache/sha256sums"
    GNUPGHOME="$gnupg" gpg --batch --status-fd 3 --output "$cache/sha256sums" --decrypt "$cache/sha256sums.asc" \
        3>"$cache/sha256sums.status" 2>/dev/null || true
    grep -q "^\[GNUPG:\] VALIDSIG $AUTOSIGNER " "$cache/sha256sums.status" \
        || { echo "sha256sums.asc is not signed by kernel.org's autosigner ($AUTOSIGNER)" >&2; exit 1; }
    expected="$(awk -v f="$tarball" '$2 == f { print $1 }' "$cache/sha256sums")"
    actual="$(sha256sum "$cache/$tarball.part" | cut -d' ' -f1)"
    [[ -n "$expected" && "$expected" == "$actual" ]] || { echo "checksum mismatch for $tarball" >&2; exit 1; }
    mv "$cache/$tarball.part" "$cache/$tarball"
fi

echo "==> base configuration (Firecracker $FIRECRACKER_VERSION)" >&2
curl -fsSL --output "$cache/$base_config.part" \
    "https://raw.githubusercontent.com/firecracker-microvm/firecracker/$FIRECRACKER_VERSION/resources/guest_configs/$base_config"
want_config="${FIRECRACKER_CONFIG_SHA256:-}"
if [[ -z "$want_config" && "$KERNEL_VERSION" == 6.18.* && "$FIRECRACKER_VERSION" == v1.18.0 ]]; then
    want_config="$default_config_sha256"
fi
[[ -n "$want_config" ]] || { echo "set FIRECRACKER_CONFIG_SHA256 for $base_config at $FIRECRACKER_VERSION" >&2; exit 1; }
[[ "$(sha256sum "$cache/$base_config.part" | cut -d' ' -f1)" == "$want_config" ]] \
    || { echo "checksum mismatch for $base_config at $FIRECRACKER_VERSION" >&2; exit 1; }
mv "$cache/$base_config.part" "$cache/$base_config"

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
