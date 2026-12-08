#!/usr/bin/env bash
# Item 1: suspend and restore a Firecracker VM on a thin volume, under jailer,
# loading without resuming and repointing the drive before resuming.
# Usage: 11-fc-suspend.sh <n> <mem MiB> <clock: guest|realtime> <gap seconds>
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
n=${1:-2}; mem=${2:-1024}; clock=${3:-guest}; gap=${4:-10}
now() { date +%s.%N; }
pool_up; host_net_up
o=$(origin_id); tid=$(thin_snap "$o"); thin_activate "$tid"
netns_up "$n"; netns_tap "$n" "$(fc_uid "$n")"
fc_jail_start "$n" "$((mem + 512))M"; fc_boot "$n" "$tid" "$mem"; wait_ssh "$n"

# Workload: tmux with a dev server, plus a loop appending to a file every 100 ms.
guest_ssh "$n" 'tmux new -d -s dev "cd /tmp && python3 -m http.server 8000"; \
  nohup bash -c "i=0; while true; do echo \$i >> /root/counter; i=\$((i+1)); sleep 0.1; done" >/dev/null 2>&1 & \
  sleep 1; curl -s -o /dev/null -w "devserver:%{http_code}\n" http://127.0.0.1:8000/'
before=$(guest_ssh "$n" 'pgrep -f "http[.]server"; pgrep -f "count[e]r"; pgrep tmux' | tr '\n' ' ')
echo "pids_before: $before"

# Suspend: pause, write the snapshot inside the jail, take the thin snapshot too.
r=$(fc_root "$n")
t0=$(now)
fc_api "$n" PATCH /vm '{"state":"Paused"}' >/dev/null
t1=$(now)
fc_api "$n" PUT /snapshot/create '{"snapshot_type":"Full","snapshot_path":"/vm.snap.tmp","mem_file_path":"/vm.mem.tmp"}' >/dev/null
t2=$(now)
sudo mv "$r/vm.snap.tmp" "$r/vm.snap"; sudo mv "$r/vm.mem.tmp" "$r/vm.mem"
disk_snap=$(thin_snap "$tid")
t3=$(now)
echo "pause_s: $(echo "$t1-$t0"|bc) snapshot_create_s: $(echo "$t2-$t1"|bc) thin_snap_s: $(echo "$t3-$t2"|bc)"
echo "mem_file_bytes: $(sudo stat -c %s "$r/vm.mem") allocated: $(sudo du -h "$r/vm.mem" | cut -f1)"
S=$RUN/snap/vm$n; sudo rm -rf "$S"; sudo mkdir -p "$S"
sudo ln "$r/vm.snap" "$S/vm.snap"; sudo ln "$r/vm.mem" "$S/vm.mem"
fc_kill "$n"
echo "suspended; sleeping $gap s"; sleep "$gap"

# Restore into a fresh jail, same netns (same egress identity), drive under a new name.
t4=$(now)
fc_jail_start "$n" "$((mem + 512))M"
r=$(fc_root "$n")
sudo ln "$S/vm.snap" "$r/vm.snap"; sudo ln "$S/vm.mem" "$r/vm.mem"
jail_blockdev "$n" "$(thin_dev "$tid")" rootfs-restored
# The snapshot refers to /rootfs; it must exist at load time, then we repoint.
jail_blockdev "$n" "$(thin_dev "$tid")" rootfs
cr=false; [ "$clock" = realtime ] && cr=true
fc_api "$n" PUT /snapshot/load "{\"snapshot_path\":\"/vm.snap\",\"mem_backend\":{\"backend_type\":\"File\",\"backend_path\":\"/vm.mem\"},\"track_dirty_pages\":true,\"resume_vm\":false,\"clock_realtime\":$cr}" >/dev/null
t5=$(now)
fc_api "$n" PATCH /drives/rootfs '{"drive_id":"rootfs","path_on_host":"/rootfs-restored"}' >/dev/null
sudo rm -f "$r/rootfs"
fc_api "$n" PATCH /vm '{"state":"Resumed"}' >/dev/null
t6=$(now)
wait_ssh "$n"; t7=$(now)
echo "jail_s: $(echo "$t5-$t4"|bc) (incl. load) repoint+resume_s: $(echo "$t6-$t5"|bc) to_ssh_s: $(echo "$t7-$t6"|bc)"

host_t=$(date +%s); guest_t=$(guest_ssh "$n" 'date +%s')
echo "clock_skew_s_before_sync: $((host_t - guest_t))"
[ "$clock" = guest ] && guest_ssh "$n" "date -s @$(date +%s) >/dev/null" && echo "clock_synced_by_guest"
after=$(guest_ssh "$n" 'pgrep -f "http[.]server"; pgrep -f "count[e]r"; pgrep tmux' | tr '\n' ' ')
echo "pids_after:  $after"
[ "$before" = "$after" ] && echo "PIDS_SAME" || echo "PIDS_DIFFER"
guest_ssh "$n" 'a=$(tail -1 /root/counter); sleep 1; b=$(tail -1 /root/counter); echo "counter_advancing: $a -> $b"; \
  curl -s -o /dev/null -w "devserver:%{http_code}\n" http://127.0.0.1:8000/; \
  curl -s -m5 -o /dev/null -w "egress:%{http_code}\n" https://example.com; tmux ls'
# Stop and fsck the volume.
guest_ssh "$n" 'sync' || true
fc_kill "$n"
sudo e2fsck -fn "$(thin_dev "$tid")" >/dev/null 2>&1 && echo "FSCK_CLEAN(after hard stop)" || echo "FSCK_DIRTY(after hard stop; journal replay expected)"
echo "machine_thin: $tid disk_snapshot: $disk_snap"
