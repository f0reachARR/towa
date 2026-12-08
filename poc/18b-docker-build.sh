#!/usr/bin/env bash
# Item 8e: docker build inside a Firecracker builder VM (egress through kanata),
# layer cache on a Volume that is moved to a second builder VM; then docker
# export -> tar -> ext4 Image -> boot it.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
now() { date +%s.%N; }
pool_up; host_net_up; kanata_up
kapi PUT /v1/rulesets/dockerhub "$(cat "$POC/scripts/kanata/dockerhub.json")" >/dev/null
kapi PUT /v1/profiles/builder '{"rulesets":["poc","dockerhub"],"hint":"ask for access to {host} through towa"}' | head -c 150; echo
bo=$(builder_origin_id)
cache=$(thin_create); thin_activate "$cache"; sudo mkfs.ext4 -q -F "$(thin_dev "$cache")"
builder() { local n=$1 t; t=$(thin_snap "$bo"); thin_activate "$t"
  netns_up $n; netns_tap $n "$(fc_uid $n)"; fc_jail_start $n 2560M
  jail_blockdev $n "$(thin_dev "$cache")" cache
  fc_api $n PUT /drives/cache '{"drive_id":"cache","path_on_host":"/cache","is_root_device":false,"is_read_only":false}' >/dev/null
  fc_boot $n "$t" 2048; wait_ssh $n
  kapi PUT /v1/clients/vm$n "{\"name\":\"vm$n\",\"source\":\"$NET_PREFIX.$n.2\",\"profile\":\"builder\"}" >/dev/null
  guest_trust_kanata $n >/dev/null
  guest_ssh $n 'mount -t cgroup2 none /sys/fs/cgroup; mkdir -p /var/lib/docker; mount /dev/vdb /var/lib/docker; \
    (dockerd >/var/log/dockerd.log 2>&1 &); for i in $(seq 1 50); do docker info >/dev/null 2>&1 && break; sleep 0.2; done; docker info --format "dockerd {{.ServerVersion}} storage={{.Driver}}"'
}
DF='FROM ubuntu:24.04
RUN sleep 5 && echo built-by-towa > /built
ENV TOWA_ENV=from-dockerfile
WORKDIR /srv'
build() { local n=$1 t0; t0=$(now)
  guest_ssh $n "mkdir -p /b && printf '%s\n' '$DF' > /b/Dockerfile && DOCKER_BUILDKIT=0 docker build --network host -t app /b 2>&1 | grep -E 'Step|Using cache|Successfully built|error' | tr '\n' ' '"; echo
  echo "build_s: $(echo "$(now)-$t0"|bc)"; }
echo "== builder A (empty cache)"; builder 80; build 80
guest_ssh 80 'docker create --name towa-export app /bin/true >/dev/null; docker inspect --format "{{json .Config.Env}} {{.Config.WorkingDir}}" app; docker export towa-export' > "$RUN/app.tar" 2>/dev/null
# first line of app.tar is the inspect output; split it off
head -1 "$RUN/app.tar" | sed 's/^/image config: /'; tail -n +2 "$RUN/app.tar" > "$RUN/app.tar.tmp"; mv "$RUN/app.tar.tmp" "$RUN/app.tar"
ls -lh "$RUN/app.tar" | awk '{print "exported tar:", $5}'
guest_ssh 80 'docker rm towa-export >/dev/null; pkill dockerd; sleep 2; umount /var/lib/docker; sync' || true
fc_kill 80; kapi DELETE /v1/clients/vm80 >/dev/null
echo "== builder B (same cache Volume, new VM)"; builder 81; build 81
guest_ssh 81 'pkill dockerd; sleep 2; umount /var/lib/docker; sync' || true; fc_kill 81; kapi DELETE /v1/clients/vm81 >/dev/null
echo "== tar -> ext4 Image (towa-init and the guest SSH key added, as towa would) -> boot"
D=$RUN/app.dir; sudo rm -rf "$D"; sudo mkdir -p "$D"; sudo tar -xf "$RUN/app.tar" -C "$D" --numeric-owner
sudo cp "$POC/scripts/rootfs/towa-init" "$D/sbin/towa-init"; sudo chmod 755 "$D/sbin/towa-init"
img=$(thin_create); thin_activate "$img"; sudo mkfs.ext4 -q -F -d "$D" "$(thin_dev "$img")"; thin_deactivate "$img"; sudo rm -rf "$D"
thin_activate "$img"; M=$RUN/mnt; sudo mkdir -p "$M"; sudo mount -o ro "$(thin_dev "$img")" "$M"
echo "image /built: $(sudo cat "$M/built")"
echo "image has ip(8): $(sudo test -x "$M/usr/sbin/ip" -o -x "$M/sbin/ip" && echo yes || echo no), sshd: $(sudo test -x "$M/usr/sbin/sshd" && echo yes || echo no)"
echo "image /etc/resolv.conf, /etc/hosts sizes: $(sudo stat -c %s "$M/etc/resolv.conf" "$M/etc/hosts" 2>&1 | tr '\n' ' ')"
sudo umount "$M"; thin_deactivate "$img"
