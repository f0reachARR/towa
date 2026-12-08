#!/usr/bin/env bash
# Item 8 (part 1): deleting a parent thin volume, deep commit chains, and what a
# naive commit of a machine carries over.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
pool_up; host_net_up; kanata_up
o=$(origin_id)
MNT=$RUN/mnt; sudo mkdir -p "$MNT"
mnt() { thin_activate "$1"; sudo mount "$(thin_dev "$1")" "$MNT"; }
umnt() { sudo umount "$MNT"; thin_deactivate "$1"; }

echo "== 8b: delete the parent while a child exists"
a=$(thin_snap "$o"); mnt "$a"; echo parent-data | sudo tee "$MNT/root/marker" >/dev/null; umnt "$a"
b=$(thin_snap "$a")
thin_delete "$a"
mnt "$b"; echo "child reads: $(sudo cat "$MNT/root/marker")"; umnt "$b"
thin_activate "$b"; sudo e2fsck -fn "$(thin_dev "$b")" >/dev/null 2>&1 && echo "child fsck: clean" || echo "child fsck: ERRORS"; thin_deactivate "$b"
pool_usage | awk '{print "pool:", $0}'

echo "== 8c: 30 commits deep vs 1"
l1=$(thin_snap "$o"); mnt "$l1"; sudo dd if=/dev/urandom of="$MNT/root/fio.dat" bs=1M count=512 status=none; umnt "$l1"
cur=$l1
for k in $(seq 2 30); do nxt=$(thin_snap "$cur"); mnt "$nxt"; sudo dd if=/dev/urandom of="$MNT/root/layer$k" bs=1M count=4 status=none; umnt "$nxt"; cur=$nxt; done
l30=$cur
fio_run() { local n=$1 img=$2 t; t=$(thin_snap "$img"); thin_activate "$t"
  netns_up $n; netns_tap $n "$(fc_uid $n)"; fc_jail_start $n 1536M; fc_boot $n "$t" 1024; wait_ssh $n
  for rw in randread randwrite; do
    guest_ssh $n "fio --name=t --filename=/root/fio.dat --rw=$rw --bs=4k --direct=1 --ioengine=libaio --iodepth=16 --runtime=10 --time_based --output-format=json" \
      | python3 -c "import json,sys; j=json.load(sys.stdin)['jobs'][0]; k='read' if '$rw'=='randread' else 'write'; print(f'  $3 $rw iops={j[k][\"iops\"]:.0f} lat_us={j[k][\"lat_ns\"][\"mean\"]/1000:.0f}')"
  done
  fc_kill $n; thin_delete "$t"
}
fio_run 70 "$l1" "depth=1 "
fio_run 71 "$l30" "depth=30"
fio_run 72 "$l1" "depth=1 "
fio_run 73 "$l30" "depth=30"

echo "== 8d: commit a stopped machine and boot a new one from it"
n=74; t=$(thin_snap "$o"); thin_activate "$t"; netns_up $n; netns_tap $n "$(fc_uid $n)"
fc_jail_start $n 1536M; fc_boot $n "$t" 1024; wait_ssh $n
kapi PUT /v1/clients/vm$n "{\"name\":\"vm$n\",\"source\":\"$NET_PREFIX.$n.2\",\"profile\":\"poc\"}" >/dev/null
guest_trust_kanata $n >/dev/null
guest_ssh $n 'curl -s http://proxy.internal/v1/placeholders > /run/placeholders.json; echo built > /root/env-marker; sync'
orig=$(guest_ssh $n 'cat /etc/machine-id; ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | cut -d" " -f2; cat /run/placeholders.json | head -c 80' | tr '\n' ' ')
echo "original: $orig"
guest_ssh $n 'sync; poweroff -f' >/dev/null 2>&1 || true; fc_kill $n
img=$(thin_snap "$t")    # the commit: a thin snapshot of the stopped machine's rootfs
boot_from() { local m=$1 img=$2 c; c=$(thin_snap "$img"); thin_activate "$c"; netns_up $m; netns_tap $m "$(fc_uid $m)"
  fc_jail_start $m 1536M; fc_boot $m "$c" 1024; wait_ssh $m
  guest_ssh $m 'cat /etc/machine-id; ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub | cut -d" " -f2; cat /root/env-marker; ls /run/placeholders.json 2>&1 | tail -1; ls /usr/local/share/ca-certificates/' | tr '\n' ' '; echo
  fc_kill $m; }
echo "naive commit -> new machine: $(boot_from 75 "$img")"
# Scrubbed commit: clear per-machine identity before freezing the image.
mnt "$img"; sudo truncate -s 0 "$MNT/etc/machine-id"; sudo rm -f "$MNT"/etc/ssh/ssh_host_*; sudo rm -f "$MNT/usr/local/share/ca-certificates/kanata.crt"; umnt "$img"
echo "scrubbed commit -> new machine: $(boot_from 76 "$img")"
kapi DELETE /v1/clients/vm$n >/dev/null
for m in 70 71 72 73 74 75 76; do netns_down $m; done
