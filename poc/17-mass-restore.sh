#!/usr/bin/env bash
# Item 7: suspend M machines (each with its own Full snapshot), then restore
# batches of 1, 5, 10 and M at once from a cold page cache.
# Usage: 17-mass-restore.sh <M> <mem MiB> <MiB touched per guest>
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
M=${1:-20}; mem=${2:-512}; touch=${3:-200}; base=100
now() { date +%s.%N; }
pool_up; host_net_up
o=$(origin_id)
psi() { awk '/^some/ {print $2}' /proc/pressure/$1 | cut -d= -f2; }
declare -A TID
echo "== suspending $M machines (${mem} MiB, ${touch} MiB touched each)"
t0=$(now)
for i in $(seq 0 $((M-1))); do n=$((base+i))
  t=$(thin_snap "$o"); thin_activate "$t"; TID[$n]=$t; echo "$t" > "$RUN/tid-$n"
  netns_up $n; netns_tap $n "$(fc_uid $n)"
  fc_jail_start $n "$((mem+256))M"; fc_boot $n "$t" "$mem"; wait_ssh $n
  guest_ssh $n "dd if=/dev/urandom of=/run/blob bs=1M count=$touch status=none; tmux new -d -s dev 'python3 -m http.server 8000'"
  r=$(fc_root $n)
  fc_api $n PATCH /vm '{"state":"Paused"}' >/dev/null
  fc_api $n PUT /snapshot/create '{"snapshot_type":"Full","snapshot_path":"/vm.snap","mem_file_path":"/vm.mem"}' >/dev/null
  S=$RUN/snap/m$n; sudo rm -rf "$S"; sudo mkdir -p "$S"; sudo ln "$r/vm.snap" "$S/"; sudo ln "$r/vm.mem" "$S/"
  fc_kill $n
done
sync
echo "suspend_all_s: $(echo "$(now)-$t0"|bc)"
drop_cache() { sudo python3 -c '
import os,sys
for p in sys.argv[1:]:
    fd=os.open(p,os.O_RDONLY); os.posix_fadvise(fd,0,0,os.POSIX_FADV_DONTNEED); os.close(fd)' "$RUN"/snap/m*/vm.mem; }
restore_one() { local n=$1 t0 r; t0=$(now)
  fc_jail_start $n "$((mem+256))M"; r=$(fc_root $n); local S=$RUN/snap/m$n
  sudo ln "$S/vm.snap" "$r/"; sudo ln "$S/vm.mem" "$r/"; jail_blockdev $n "$(thin_dev "$(cat "$RUN/tid-$n")")" rootfs
  fc_api $n PUT /snapshot/load '{"snapshot_path":"/vm.snap","mem_backend":{"backend_type":"File","backend_path":"/vm.mem"},"resume_vm":true}' >/dev/null
  wait_ssh $n; local t1; t1=$(now)
  guest_ssh $n 'cat /run/blob > /dev/null; curl -s -o /dev/null http://127.0.0.1:8000/'; local t2; t2=$(now)
  echo "$(echo "$t1-$t0"|bc) $(echo "$t2-$t0"|bc)" > "$RUN/rt-$n"
}
for B in 1 5 10 $M; do
  drop_cache
  io0=$(psi io); t0=$(now)
  for i in $(seq 0 $((B-1))); do restore_one $((base+i)) & done
  # sample pressure while restoring
  maxio=0; maxmem=0
  while [ "$(jobs -r | wc -l)" -gt 0 ]; do
    a=$(awk '/^some/ {split($2,x,"="); print x[2]}' /proc/pressure/io); b=$(awk '/^some/ {split($2,x,"="); print x[2]}' /proc/pressure/memory)
    maxio=$(echo "if ($a>$maxio) $a else $maxio" | bc); maxmem=$(echo "if ($b>$maxmem) $b else $maxmem" | bc); sleep 0.5
  done; wait
  wall=$(echo "$(now)-$t0"|bc)
  ssh_times=$(for i in $(seq 0 $((B-1))); do cut -d' ' -f1 "$RUN/rt-$((base+i))"; done | sort -n)
  ready_times=$(for i in $(seq 0 $((B-1))); do cut -d' ' -f2 "$RUN/rt-$((base+i))"; done | sort -n)
  echo "batch=$B wall_s=$wall ssh_s[min/max]=$(echo "$ssh_times" | head -1)/$(echo "$ssh_times" | tail -1) touched_s[min/max]=$(echo "$ready_times" | head -1)/$(echo "$ready_times" | tail -1) max_psi_io_avg10=$maxio max_psi_mem_avg10=$maxmem"
  for i in $(seq 0 $((B-1))); do fc_kill $((base+i)); done
done
free -m | head -2
for i in $(seq 0 $((M-1))); do netns_down $((base+i)); done
sudo rm -rf "$RUN"/snap/m*
