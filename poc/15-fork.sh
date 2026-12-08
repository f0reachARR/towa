#!/usr/bin/env bash
# Item 5: suspend a Firecracker VM with a Volume attached, then restore K
# children from that snapshot at once, each with thin snapshots of both disks.
# Usage: 15-fork.sh <children>
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
K=${1:-10}; p=45; base=50
now() { date +%s.%N; }
pool_up; host_net_up
o=$(origin_id)
rt=$(thin_snap "$o"); thin_activate "$rt"
vt=$(thin_create); thin_activate "$vt"; sudo mkfs.ext4 -q -F "$(thin_dev "$vt")"
netns_up $p; netns_tap $p "$(fc_uid $p)"
fc_jail_start $p 1536M
jail_blockdev $p "$(thin_dev "$vt")" volume
fc_api $p PUT /drives/volume '{"drive_id":"volume","path_on_host":"/volume","is_root_device":false,"is_read_only":false}' >/dev/null
fc_boot $p "$rt" 1024; wait_ssh $p
guest_ssh $p 'mkdir -p /data && mount /dev/vdb /data && echo parent > /data/who && echo parent > /root/who && sync; \
  tmux new -d -s dev "cd /tmp && python3 -m http.server 8000"'
# Suspend the parent: memory + both disks at the same instant.
r=$(fc_root $p)
fc_api $p PATCH /vm '{"state":"Paused"}' >/dev/null
fc_api $p PUT /snapshot/create '{"snapshot_type":"Full","snapshot_path":"/vm.snap","mem_file_path":"/vm.mem"}' >/dev/null
rs=$(thin_snap "$rt"); vs=$(thin_snap "$vt")
S=$RUN/snap/fork; sudo rm -rf "$S"; sudo mkdir -p "$S"
sudo ln "$r/vm.snap" "$S/vm.snap"; sudo ln "$r/vm.mem" "$S/vm.mem"; sudo chmod 0644 "$S/vm.snap" "$S/vm.mem"
fc_kill $p
echo "parent suspended: rootfs snap $rs, volume snap $vs"
mem_before=$(free -m | awk '/^Mem:/ {print $3}')
child() { local n=$1 t0 crt cvt; t0=$(now)
  crt=$(thin_snap "$rs"); cvt=$(thin_snap "$vs"); thin_activate "$crt"; thin_activate "$cvt"
  netns_up "$n"; netns_tap "$n" "$(fc_uid "$n")"
  fc_jail_start "$n" 1536M; local cr; cr=$(fc_root "$n")
  sudo ln "$S/vm.snap" "$cr/vm.snap"; sudo ln "$S/vm.mem" "$cr/vm.mem"
  jail_blockdev "$n" "$(thin_dev "$crt")" rootfs; jail_blockdev "$n" "$(thin_dev "$cvt")" volume
  fc_api "$n" PUT /snapshot/load '{"snapshot_path":"/vm.snap","mem_backend":{"backend_type":"File","backend_path":"/vm.mem"},"resume_vm":true}' >/dev/null
  wait_ssh "$n"
  echo "child $n ready_s: $(echo "$(now)-$t0"|bc) disks: $crt $cvt"
}
# Thin metadata changes are serialised by the pool; create the snapshots up front? No:
# do everything per child concurrently, as a node would.
t0=$(now)
for i in $(seq 0 $((K-1))); do child $((base+i)) & done; wait
echo "all_children_ready_s: $(echo "$(now)-$t0"|bc)"
mem_after=$(free -m | awk '/^Mem:/ {print $3}')
pss=0; for i in $(seq 0 $((K-1))); do pid=$(fc_pid $((base+i))); v=$(sudo awk '/^Pss:/ {print $2}' /proc/$pid/smaps_rollup); pss=$((pss+v)); done
echo "host_used_MiB_delta: $((mem_after-mem_before)) sum_pss_MiB: $((pss/1024)) (guest mem 1024 MiB x $K)"
# Each child writes its own marker to both disks; then all are checked.
for i in $(seq 0 $((K-1))); do n=$((base+i)); guest_ssh $n "echo child$n > /data/who; echo child$n > /root/who; sync" & done; wait
ok=0
for i in $(seq 0 $((K-1))); do n=$((base+i))
  got=$(guest_ssh $n 'cat /data/who /root/who | tr "\n" " "; pgrep -f "http[.]server" >/dev/null && echo dev-ok')
  [ "$got" = "child$n child$n dev-ok" ] && ok=$((ok+1)) || echo "child $n: $got"
done
echo "children_isolated_ok: $ok/$K"
for i in $(seq 0 $((K-1))); do fc_kill $((base+i)); done
# The parent's disks (as of the suspend) must be untouched.
thin_activate "$vs"; sudo mkdir -p /tmp/towa-vcheck; sudo mount -o ro "$(thin_dev "$vs")" /tmp/towa-vcheck
echo "parent_volume_snapshot_who: $(cat /tmp/towa-vcheck/who)"; sudo umount /tmp/towa-vcheck
pool_usage
