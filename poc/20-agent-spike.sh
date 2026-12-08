#!/usr/bin/env bash
# PoC item 10 (stage 1a spike): the guest agent as PID 1 from an initramfs on top of a
# plain ubuntu:24.04 Image (no ip, no sshd), exec over vsock, and the same after a
# snapshot restore into a fresh jail. No network device at all (no egress in 1a).
# Needs on the host: $S/vmlinux (images/guest/kernel/build.sh) and $S/towa-spike-agent.
set -euo pipefail
S=$HOME/towa-spike; BIN=$HOME/towa-poc/bin; J=$S/jail; ID=spike; U=30001; NS=towa-spike
now() { date +%s.%N; }
since() { echo "$(now) - $1" | bc; }

# initramfs: just the agent as /init and the mount points it uses.
rm -rf "$S/initramfs"; mkdir -p "$S"/initramfs/{dev,proc,sys,newroot}
cp "$S/towa-spike-agent" "$S/initramfs/init"
(cd "$S/initramfs" && find . | cpio -o -H newc --quiet | gzip -9) > "$S/initramfs.cpio.gz"
echo "initramfs: $(stat -c %s "$S/initramfs.cpio.gz") bytes"

# A plain ubuntu:24.04 Image, flattened with docker export.
if [ ! -f "$S/ubuntu.ext4" ]; then
  docker pull -q ubuntu:24.04 >/dev/null; cid=$(docker create ubuntu:24.04)
  docker export "$cid" > "$S/ubuntu.tar"; docker rm "$cid" >/dev/null
  sudo rm -rf "$S/u"; sudo mkdir "$S/u"; sudo tar -xf "$S/ubuntu.tar" -C "$S/u" --numeric-owner
  truncate -s 2G "$S/ubuntu.ext4"; sudo mkfs.ext4 -q -F -d "$S/u" "$S/ubuntu.ext4"
  sudo chown "$(id -u)" "$S/ubuntu.ext4"; sudo rm -rf "$S/u" "$S/ubuntu.tar"
fi
sudo rm -f "$S/disk.ext4"; cp --sparse=always "$S/ubuntu.ext4" "$S/disk.ext4"

R=$J/firecracker/$ID/root
start_jail() { # start_jail <label>: an empty Firecracker in a fresh jail, console to a log
  sudo pkill -9 -f "^/firecracker --id $ID " || true; sleep 0.2
  sudo rm -rf "$J/firecracker/$ID"; sudo mkdir -p "$J"
  ip netns list | grep -qw "$NS" || sudo ip netns add "$NS"
  sudo setsid "$BIN/jailer" --id "$ID" --exec-file "$BIN/firecracker" --uid $U --gid $U \
    --chroot-base-dir "$J" --netns "/var/run/netns/$NS" --cgroup-version 2 --cgroup memory.max=1G \
    -- --api-sock /run/firecracker.socket > "$S/console-$1.log" 2>&1 < /dev/null &
  for _ in $(seq 1 100); do sudo test -S "$R/run/firecracker.socket" && return 0; sleep 0.05; done
  echo "no API socket"; cat "$S/console-$1.log"; exit 1
}
api() {
  local out code; out=$(sudo curl -s -w '\n%{http_code}' --unix-socket "$R/run/firecracker.socket" \
    -X "$1" "http://localhost$2" -H 'Content-Type: application/json' ${3:+-d "$3"})
  code=${out##*$'\n'}; [ "${code:0:1}" = 2 ] || { echo "API $1 $2 -> $code ${out%$'\n'*}"; exit 1; }
}
put_in_jail() { sudo cp --sparse=always "$1" "$R/$2"; sudo chown $U:$U "$R/$2"; }
link_in_jail() { sudo ln -f "$1" "$R/$2"; sudo chown $U:$U "$R/$2"; }
agent() { # agent <request>: one request over vsock (host dials the guest's port 52)
  sudo python3 - "$R/v.sock" "$1" <<'PY'
import socket, sys
s = socket.socket(socket.AF_UNIX); s.settimeout(5); s.connect(sys.argv[1])
s.sendall(b"CONNECT 52\n"); f = s.makefile("rb")
ack = f.readline()
if not ack.startswith(b"OK"): sys.exit(f"no agent: {ack!r}")
s.sendall(sys.argv[2].encode() + b"\n"); sys.stdout.write(f.read().decode())
PY
}
wait_agent() { for _ in $(seq 1 200); do agent info >/dev/null 2>&1 && return 0; sleep 0.05; done; echo "agent did not answer"; tail -20 "$S/console-$1.log"; exit 1; }

echo "== cold boot"
start_jail boot
put_in_jail "$S/vmlinux" vmlinux; put_in_jail "$S/initramfs.cpio.gz" initrd; link_in_jail "$S/disk.ext4" disk.ext4
api PUT /boot-source '{"kernel_image_path":"/vmlinux","initrd_path":"/initrd","boot_args":"console=ttyS0 reboot=k panic=1 pci=off rdinit=/init"}'
api PUT /drives/vda '{"drive_id":"vda","path_on_host":"/disk.ext4","is_root_device":false,"is_read_only":false,"io_engine":"Sync","discard":true}'
api PUT /machine-config '{"vcpu_count":1,"mem_size_mib":512,"track_dirty_pages":true}'
api PUT /entropy '{}'
api PUT /vsock '{"guest_cid":3,"uds_path":"/v.sock"}'
t0=$(now); api PUT /actions '{"action_type":"InstanceStart"}'; wait_agent boot
echo "start_to_agent_s: $(since "$t0")"
agent info
echo "-- /etc/os-release:"; agent "exec cat /etc/os-release" | sed -n 1,3p
echo "-- tools in the Image:"; agent "sh for t in ip sshd systemctl getcap; do command -v \$t >/dev/null && echo \$t:yes || echo \$t:no; done"
echo "-- network devices:"; agent "exec ls /sys/class/net"
echo "-- rng and vmgenid:"; agent "sh echo rng=\$(cat /sys/class/misc/hw_random/rng_current); echo vmgenid_driver_bound=\$(ls /sys/bus/acpi/drivers/vmgenid 2>/dev/null | grep -c :)"
sleeper=$(agent "sh sleep 100000 >/dev/null 2>&1 & echo \$!" | sed -n 2p)
echo "background sleep pid: $sleeper"
boot_id=$(agent info | sed -n 's/^boot_id=//p')

echo "== snapshot, then restore into a fresh jail"
api PATCH /vm '{"state":"Paused"}'
api PUT /snapshot/create '{"snapshot_type":"Full","snapshot_path":"/vm.snap","mem_file_path":"/vm.mem"}'
sudo rm -rf "$S/snap"; sudo mkdir -p "$S/snap"; sudo ln "$R/vm.snap" "$R/vm.mem" "$S/snap/"
sudo pkill -9 -f "^/firecracker --id $ID " || true; sleep 2
start_jail restore
link_in_jail "$S/snap/vm.snap" vm.snap; link_in_jail "$S/snap/vm.mem" vm.mem
link_in_jail "$S/disk.ext4" disk.ext4; link_in_jail "$S/disk.ext4" disk-restored.ext4
t0=$(now)
api PUT /snapshot/load '{"snapshot_path":"/vm.snap","mem_backend":{"backend_type":"File","backend_path":"/vm.mem"},"track_dirty_pages":true,"resume_vm":false}'
api PATCH /drives/vda '{"drive_id":"vda","path_on_host":"/disk-restored.ext4"}'
sudo rm -f "$R/disk.ext4"
api PATCH /vm '{"state":"Resumed"}'
wait_agent restore
echo "resume_to_agent_s: $(since "$t0")"
agent info
[ "$(agent info | sed -n 's/^boot_id=//p')" = "$boot_id" ] && echo "SAME_BOOT" || echo "DIFFERENT_BOOT"
agent "sh kill -0 $sleeper && echo background_sleep_alive || echo background_sleep_gone"
agent "exec cat /etc/hostname" >/dev/null && echo "exec_after_restore: ok"
sudo pkill -9 -f "^/firecracker --id $ID " || true
