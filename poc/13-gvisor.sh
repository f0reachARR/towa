#!/usr/bin/env bash
# Item 3: runsc checkpoint/restore with the rootfs on a host-mounted thin volume.
# Usage: 13-gvisor.sh <n> <overlay2: root:self|none> <gap seconds> [same|snap]
# "snap" restores on the thin snapshot taken at checkpoint time (fork-like).
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
n=${1:-20}; ov=${2:-root:self}; gap=${3:-5}; from=${4:-same}; cid=gv$n
now() { date +%s.%N; }
RF=(--overlay2="$ov")
pool_up; host_net_up
o=$(origin_id); tid=$(thin_snap "$o"); thin_activate "$tid"
netns_up "$n"; netns_gvisor "$n"
runsc_ delete -force "$cid" >/dev/null 2>&1 || true
gv_umount "$n"; gv_bundle "$n" "$tid"
B=$RUN/gv/vm$n
t0=$(now); runsc_ "${RF[@]}" run --detach --bundle "$B" "$cid"; wait_ssh "$n"
echo "boot_to_ssh_s: $(echo "$(now)-$t0"|bc) overlay2: $ov"
guest_ssh "$n" 'tmux new -d -s dev "cd /tmp && python3 -m http.server 8000"; \
  nohup bash -c "i=0; while true; do echo \$i >> /root/counter; i=\$((i+1)); sleep 0.1; done" >/dev/null 2>&1 & \
  dd if=/dev/urandom of=/root/blob bs=1M count=50 status=none; sync; sleep 1; \
  curl -s -m5 -o /dev/null -w "egress:%{http_code}\n" https://example.com'
h1=$(guest_ssh "$n" "md5sum /root/blob | cut -d' ' -f1")
before=$(guest_ssh "$n" 'pgrep -f "http[.]server"; pgrep -f "count[e]r"; pgrep tmux' | tr '\n' ' ')
echo "pids_before: $before"
echo "host_sees_blob_on_ext4: $(sudo test -f "$B/rootfs/root/blob" && echo yes || echo no)"
sudo ls -la "$B/rootfs" | grep -i -E "gvisor|filestore" | sed 's/^/rootfs_entry: /' || true
P=$RUN/gv/img$n; sudo rm -rf "$P"
t1=$(now); runsc_ "${RF[@]}" checkpoint --image-path "$P" "$cid"; t2=$(now)
disk_snap=$(thin_snap "$tid")
echo "checkpoint_s: $(echo "$t2-$t1"|bc) image_size: $(sudo du -sh "$P" | cut -f1)"
sudo ls -la "$P" | sed 's/^/image_entry: /'
runsc_ delete -force "$cid" >/dev/null 2>&1 || true
sleep "$gap"
if [ "$from" = snap ]; then
  gv_umount "$n"; thin_activate "$disk_snap"; sudo mount "$(thin_dev "$disk_snap")" "$B/rootfs"
  echo "restoring_on: thin $disk_snap"
  # The snapshot carries the running sandbox's overlay filestore; runsc refuses
  # to create it again. Its contents are in the checkpoint's pages, so drop it.
  [ "${DROP_FILESTORE:-1}" = 1 ] && sudo rm -f "$B/rootfs"/.gvisor.filestore.* && echo "dropped_filestore"
fi
gv_net_reset "$n"
t3=$(now); runsc_ "${RF[@]}" restore --detach --bundle "$B" --image-path "$P" "$cid"; t4=$(now)
wait_ssh "$n" || echo "SSH_FAILED_AFTER_RESTORE"
echo "restore_s: $(echo "$t4-$t3"|bc)"
h2=$(guest_ssh "$n" "md5sum /root/blob | cut -d' ' -f1")
after=$(guest_ssh "$n" 'pgrep -f "http[.]server"; pgrep -f "count[e]r"; pgrep tmux' | tr '\n' ' ')
echo "pids_after:  $after"
[ "$before" = "$after" ] && echo "PIDS_SAME" || echo "PIDS_DIFFER"
[ "$h1" = "$h2" ] && echo "BLOB_SAME" || echo "BLOB_DIFFER"
echo "clock_skew_s: $(( $(date +%s) - $(guest_ssh "$n" 'date +%s') ))"
guest_ssh "$n" 'a=$(tail -1 /root/counter); sleep 1; b=$(tail -1 /root/counter); echo "counter_advancing: $a -> $b"; \
  curl -s -o /dev/null -w "devserver:%{http_code}\n" http://127.0.0.1:8000/; \
  curl -s -m5 -o /dev/null -w "egress:%{http_code}\n" https://example.com'
runsc_ delete -force "$cid" >/dev/null 2>&1 || true
gv_umount "$n"
echo "machine_thin: $tid disk_snapshot: $disk_snap"
