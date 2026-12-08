# Guest rootfs for the stage-0 PoC. Built with docker, flattened with
# `docker export`, and turned into ext4 (the path ADR 4 proposes).
FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      tmux python3 curl ca-certificates iproute2 openssh-server procps e2fsprogs fio \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd /root/.ssh && chmod 700 /root/.ssh \
    && rm -f /etc/ssh/ssh_host_*
COPY towa-init /sbin/towa-init
COPY authorized_keys /root/.ssh/authorized_keys
RUN chmod 755 /sbin/towa-init && chmod 600 /root/.ssh/authorized_keys
