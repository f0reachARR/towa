# syntax=docker/dockerfile:1.7
# towa on one host, in one privileged container: towa-api, towa-node (Firecracker and gVisor),
# kanata, towa-broker and towa-mcp, with the guest kernel and initramfs (docs/docker.md).
#
# From the towa checkout, with kanata's checkout as the named context `kanata`:
#   docker buildx build --build-context kanata=../kanata -f docker/Dockerfile -t towa:dev .
#
# Build arguments:
#   KERNEL=build (default) compiles the guest kernel as images/guest/kernel/build.sh does;
#     KERNEL=none leaves it out (gVisor only, or a vmlinux given at run time).
#     `--build-context guest-kernel=DIR` takes DIR/vmlinux instead (e.g. build/guest/kernel).
#   KERNEL_VERSION, FIRECRACKER_VERSION: default to those in images/guest/kernel/build.sh.
#   FIRECRACKER_SHA256: the release tarball's, for the default FIRECRACKER_VERSION; empty takes
#     the release's published checksum alone.
#   GVISOR_RELEASE, GVISOR_SHA512: the gVisor release (yyyymmdd.n) and its tarball's sha512.

ARG UBUNTU=ubuntu:24.04
ARG KERNEL=build

# ---- the Rust toolchain, as rust-toolchain.toml names it -----------------------------------
FROM ${UBUNTU} AS rust
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        binutils build-essential ca-certificates cmake cpio curl gzip libprotobuf-dev pkg-config protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN set -eu; \
    base=https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu; \
    curl -fsSLO "$base/rustup-init"; \
    echo "$(curl -fsSL "$base/rustup-init.sha256" | cut -d' ' -f1)  rustup-init" | sha256sum -c -; \
    chmod +x rustup-init; \
    ./rustup-init -y --no-modify-path --profile minimal --default-toolchain none; \
    rm rustup-init
WORKDIR /src/towa
COPY rust-toolchain.toml ./
# Installs the toolchain the file names, with its components and the musl target.
RUN rustup toolchain install && rustc --version

# ---- towa and kanata ------------------------------------------------------------------------
FROM rust AS build
# Only kanata's sources: its target/ is not part of the context. towa-api's kanata-policy comes
# from them too, in place of the commit that Cargo.toml names: kanata's repository is private,
# and the build has no credentials for it. The checkout should be at that commit.
COPY --from=kanata Cargo.toml Cargo.lock rust-toolchain.toml /src/kanata/
COPY --from=kanata crates /src/kanata/crates
COPY --from=kanata proto /src/kanata/proto
COPY Cargo.toml Cargo.lock rust-toolchain.toml /src/towa/
COPY crates /src/towa/crates
COPY proto /src/towa/proto
COPY images/guest/initramfs /src/towa/images/guest/initramfs
RUN set -eu; mkdir -p /src/towa/.cargo; \
    printf '%s\n' '[patch."https://github.com/f0reachARR/kanata"]' \
        'kanata-policy = { path = "/src/kanata/crates/kanata-policy" }' > /src/towa/.cargo/config.toml; \
    sed -i '/^source = "git+https:\/\/github.com\/f0reachARR\/kanata/d' /src/towa/Cargo.lock
RUN --mount=type=cache,id=towa-docker-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=towa-docker-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=towa-docker-target,target=/src/towa/target \
    --mount=type=cache,id=towa-docker-kanata-target,target=/src/kanata/target \
    set -eu; \
    mkdir -p /out/bin /out/guest; \
    cargo build --locked --release -p towa-api -p towa-node -p towa-cli -p towa-broker -p towa-mcp; \
    images/guest/initramfs/build.sh /out/guest/initramfs.cpio.gz; \
    (cd /src/kanata && cargo build --locked --release -p kanata); \
    for b in towa-api towa-node towa towa-broker towa-mcp; do install -m 0755 target/release/$b /out/bin/; done; \
    install -m 0755 /src/kanata/target/release/kanata /out/bin/; \
    install -m 0755 target/x86_64-unknown-linux-musl/release/towa-guest-agent /out/guest/; \
    strip /out/bin/* /out/guest/towa-guest-agent

# ---- the guest kernel, as images/guest/kernel/build.sh builds it ---------------------------
FROM ${UBUNTU} AS kernel-compile
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        bc bison build-essential ca-certificates cpio curl flex gawk kmod \
        libelf-dev libssl-dev python3 xz-utils \
    && rm -rf /var/lib/apt/lists/*
COPY images/guest/kernel/build.sh images/guest/kernel/towa.config /towa/
ARG KERNEL_VERSION FIRECRACKER_VERSION
WORKDIR /build
# The versions: the build arguments, or build.sh's defaults.
RUN --mount=type=cache,id=towa-docker-kernel-dl,target=/dl \
    set -eu; \
    eval "$(grep -E '^(KERNEL_VERSION|FIRECRACKER_VERSION)=' /towa/build.sh)"; \
    major="${KERNEL_VERSION%%.*}"; \
    tarball="linux-$KERNEL_VERSION.tar.xz"; \
    base_config="microvm-kernel-ci-x86_64-${KERNEL_VERSION%.*}.config"; \
    if [ ! -f "/dl/$tarball" ]; then \
        curl -fsSL -o "/dl/$tarball.part" "https://cdn.kernel.org/pub/linux/kernel/v$major.x/$tarball"; \
        curl -fsSL -o /dl/sha256sums.asc "https://cdn.kernel.org/pub/linux/kernel/v$major.x/sha256sums.asc"; \
        expected="$(awk -v f="$tarball" '$2 == f { print $1 }' /dl/sha256sums.asc)"; \
        actual="$(sha256sum "/dl/$tarball.part" | cut -d' ' -f1)"; \
        [ -n "$expected" ] && [ "$expected" = "$actual" ] || { echo "checksum mismatch for $tarball" >&2; exit 1; }; \
        mv "/dl/$tarball.part" "/dl/$tarball"; \
    fi; \
    curl -fsSL -o "/build/$base_config" \
        "https://raw.githubusercontent.com/firecracker-microvm/firecracker/$FIRECRACKER_VERSION/resources/guest_configs/$base_config"; \
    tar -xf "/dl/$tarball"; \
    cd "linux-$KERNEL_VERSION"; \
    cp "/build/$base_config" .config; \
    scripts/kconfig/merge_config.sh -m .config /towa/towa.config >/dev/null; \
    make olddefconfig >/dev/null; \
    missing=0; \
    while IFS= read -r line; do \
        case "$line" in CONFIG_*) ;; *) continue ;; esac; \
        grep -qxF "$line" .config || { echo "not applied: $line" >&2; missing=1; }; \
    done < /towa/towa.config; \
    for c in CONFIG_VSOCKETS=y CONFIG_VIRTIO_VSOCKETS=y CONFIG_BLK_DEV_INITRD=y CONFIG_RD_GZIP=y \
             CONFIG_HW_RANDOM_VIRTIO=y CONFIG_VMGENID=y CONFIG_EXT4_FS=y CONFIG_DEVTMPFS=y; do \
        grep -qxF "$c" .config || { echo "missing from the merged config: $c" >&2; missing=1; }; \
    done; \
    [ "$missing" = 0 ]; \
    make -j"$(nproc)" vmlinux >/build/build.log 2>&1 || { tail -50 /build/build.log >&2; exit 1; }; \
    mkdir -p /out; cp vmlinux /out/vmlinux; cp .config /out/config; \
    cd /build; rm -rf "linux-$KERNEL_VERSION"; \
    sha256sum /out/vmlinux

FROM scratch AS kernel-build
COPY --from=kernel-compile /out/vmlinux /out/config /

# No kernel: Firecracker needs one given at run time (TOWA_KERNEL). Not an empty stage: BuildKit
# answered a COPY from an empty stage with the cached COPY from kernel-build.
FROM scratch AS kernel-none
COPY <<EOF /NO-KERNEL
Built with KERNEL=none: mount a vmlinux at /opt/towa/guest/kernel/vmlinux (docs/docker.md).
EOF

# Overridden by `--build-context guest-kernel=DIR` (a directory with vmlinux).
FROM kernel-${KERNEL} AS guest-kernel

# ---- Firecracker and gVisor -----------------------------------------------------------------
FROM ${UBUNTU} AS vmm
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends bzip2 ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY images/guest/kernel/build.sh /towa/
ARG FIRECRACKER_VERSION
# For v1.18.0, the default.
ARG FIRECRACKER_SHA256=1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd
ARG GVISOR_RELEASE=20261207.0
ARG GVISOR_SHA512=86e599206c619ff299c0d1ea8d415820b60332757112285a6773c28257d369ecb6372d0eed71a5d8e938be8f8c2a47ef5ceaefc69c6e3ed68ce438df4c13cca2
WORKDIR /dl
RUN set -eu; \
    eval "$(grep -E '^FIRECRACKER_VERSION=' /towa/build.sh)"; \
    v="$FIRECRACKER_VERSION"; tgz="firecracker-$v-x86_64.tgz"; \
    base="https://github.com/firecracker-microvm/firecracker/releases/download/$v"; \
    curl -fsSLO "$base/$tgz"; curl -fsSLO "$base/$tgz.sha256.txt"; \
    sha256sum -c "$tgz.sha256.txt"; \
    if [ -n "$FIRECRACKER_SHA256" ]; then echo "$FIRECRACKER_SHA256  $tgz" | sha256sum -c -; fi; \
    tar -xzf "$tgz"; \
    mkdir -p /out/bin; \
    for b in firecracker jailer snapshot-editor; do \
        install -m 0755 "release-$v-x86_64/$b-$v-x86_64" "/out/bin/$b"; \
    done; \
    /out/bin/firecracker --version | head -1
# gVisor: the tarball and its .sha512, as gvisor.dev/docs/user_guide/install documents; runsc
# runs the sidecars in gvisor-bin/ beside it.
RUN set -eu; \
    base="https://storage.googleapis.com/gvisor/releases/release/$GVISOR_RELEASE/x86_64"; \
    curl -fsSLO "$base/gvisor.tar.bz2"; curl -fsSLO "$base/gvisor.tar.bz2.sha512"; \
    sha512sum -c gvisor.tar.bz2.sha512; \
    if [ -n "$GVISOR_SHA512" ]; then echo "$GVISOR_SHA512  gvisor.tar.bz2" | sha512sum -c -; fi; \
    mkdir gvisor; tar -xjf gvisor.tar.bz2 -C gvisor; \
    install -m 0755 gvisor/runsc /out/bin/runsc; \
    cp -a gvisor/gvisor-bin /out/bin/gvisor-bin; \
    /out/bin/runsc --version | head -1

# ---- the image --------------------------------------------------------------------------------
FROM ${UBUNTU}
# What the processes run: dmsetup (the thin pool), losetup and mount (util-linux, mount),
# mkfs.ext4, e2fsck and resize2fs (e2fsprogs), ip (iproute2), nft (nftables, with netbase's
# /etc/protocols for the protocol names in kanata's rules), sysctl (procps);
# tini as PID 1, socat in front of towa-api (it listens on loopback only), curl and jq for the
# entrypoint and the CLI's output.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl dmsetup e2fsprogs iproute2 jq mount netbase nftables procps socat \
        tini util-linux \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/bin/ /opt/towa/bin/
COPY --from=build /out/guest/ /opt/towa/guest/
COPY --from=vmm /out/bin/ /opt/towa/bin/
COPY --from=guest-kernel / /opt/towa/guest/kernel/
COPY docker/entrypoint.sh /opt/towa/entrypoint.sh
COPY docker/towa-cli.sh /usr/local/bin/towa
# After /usr/local/bin, where `towa` is the wrapper that reads the operator's token.
ENV PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/opt/towa/bin
VOLUME /var/lib/towa
# towa-api (through socat), the data plane, towa-mcp.
EXPOSE 7400 7441 8090
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/bin/tini", "--", "/opt/towa/entrypoint.sh"]
