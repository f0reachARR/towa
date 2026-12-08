# Builder rootfs for item 8e: the PoC guest plus Docker. The guest kernel has no
# nf_tables, so Docker's iptables uses the legacy backend.
FROM towa-poc-rootfs
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends docker.io iptables \
    && rm -rf /var/lib/apt/lists/* \
    && update-alternatives --set iptables /usr/sbin/iptables-legacy \
    && update-alternatives --set ip6tables /usr/sbin/ip6tables-legacy
