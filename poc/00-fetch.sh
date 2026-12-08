#!/usr/bin/env bash
# Fetch pinned binaries and the guest kernel, and record versions and hashes.
source "$(dirname "$0")/env.sh"
mkdir -p "$BIN" "$IMG"
cd "$POC"
if [ ! -x "$BIN/firecracker" ]; then
  t=firecracker-$FC_VERSION-x86_64.tgz
  curl -fsSLO "https://github.com/firecracker-microvm/firecracker/releases/download/$FC_VERSION/$t"
  curl -fsSLO "https://github.com/firecracker-microvm/firecracker/releases/download/$FC_VERSION/$t.sha256.txt"
  sha256sum -c "$t.sha256.txt"
  tar -xzf "$t"
  d=release-$FC_VERSION-x86_64
  for b in firecracker jailer snapshot-editor; do install -m755 "$d/$b-$FC_VERSION-x86_64" "$BIN/$b"; done
  rm -rf "$t" "$t.sha256.txt" "$d"
fi
if [ ! -x "$BIN/runsc" ]; then
  curl -fsSLO "$GVISOR_URL/gvisor.tar.zstd"
  curl -fsSLO "$GVISOR_URL/gvisor.tar.zstd.sha512"
  sha512sum -c gvisor.tar.zstd.sha512
  tar --zstd -xf gvisor.tar.zstd -C "$BIN"
  rm -f gvisor.tar.zstd gvisor.tar.zstd.sha512
fi
[ -f "$IMG/vmlinux" ] || curl -fsSL -o "$IMG/vmlinux" "$FC_KERNEL_URL"
{
  echo "date: $(date -Is)"
  echo "host: $(hostname) $(uname -r) $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2)"
  echo "firecracker: $("$BIN/firecracker" --version | head -1)"
  echo "jailer: $("$BIN/jailer" --version | head -1)"
  echo "runsc: $("$BIN/runsc" --version | head -1)"
  echo "kernel_url: $FC_KERNEL_URL"
  sha256sum "$BIN"/firecracker "$BIN"/jailer "$BIN"/runsc "$IMG"/vmlinux
} > "$POC/versions.txt"
cat "$POC/versions.txt"
