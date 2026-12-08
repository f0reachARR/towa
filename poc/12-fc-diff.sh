#!/usr/bin/env bash
# Item 2: after restoring from a Full snapshot, a Diff snapshot holds only the
# pages written since the load; rebasing it onto the Full one restores correctly.
# Usage: 12-fc-diff.sh <n> <mem MiB> <MiB to write after restore>
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
n=${1:-6}; mem=${2:-1024}; write=${3:-100}
now() { date +%s.%N; }
pool_up; host_net_up
o=$(origin_id); tid=$(thin_snap "$o"); thin_activate "$tid"
netns_up "$n"; netns_tap "$n" "$(fc_uid "$n")"
fc_jail_start "$n" "$((mem + 512))M"; fc_boot "$n" "$tid" "$mem"; wait_ssh "$n"
guest_ssh "$n" 'cat /sys/devices/system/clocksource/clocksource0/current_clocksource' | sed 's/^/guest_clocksource: /'
guest_ssh "$n" 'tmux new -d -s dev "cd /tmp && python3 -m http.server 8000"'
S=$RUN/snap/vm$n; sudo rm -rf "$S"; sudo mkdir -p "$S"
snap() { # snap <type> <name>: pause, snapshot into the jail, link out to $S, kill
  local r; r=$(fc_root "$n")
  fc_api "$n" PATCH /vm '{"state":"Paused"}' >/dev/null
  local t0; t0=$(now)
  fc_api "$n" PUT /snapshot/create "{\"snapshot_type\":\"$1\",\"snapshot_path\":\"/$2.snap\",\"mem_file_path\":\"/$2.mem\"}" >/dev/null
  echo "$2_create_s: $(echo "$(now)-$t0"|bc) size: $(sudo stat -c %s "$r/$2.mem") allocated_KiB: $(sudo du -k "$r/$2.mem"|cut -f1)"
  sudo ln "$r/$2.snap" "$S/$2.snap"; sudo ln "$r/$2.mem" "$S/$2.mem"
  fc_kill "$n"
}
restore() { # restore <snap name> <mem name>
  fc_jail_start "$n" "$((mem + 512))M"; local r; r=$(fc_root "$n")
  sudo ln "$S/$1.snap" "$r/vm.snap"; sudo ln "$S/$2.mem" "$r/vm.mem"
  jail_blockdev "$n" "$(thin_dev "$tid")" rootfs
  fc_api "$n" PUT /snapshot/load '{"snapshot_path":"/vm.snap","mem_backend":{"backend_type":"File","backend_path":"/vm.mem"},"track_dirty_pages":true,"resume_vm":true}' >/dev/null
  wait_ssh "$n"
}
snap Full base
restore base base
# Write known data into guest memory (tmpfs), keep its hash.
h1=$(guest_ssh "$n" "dd if=/dev/urandom of=/run/blob bs=1M count=$write status=none; md5sum /run/blob | cut -d' ' -f1")
pid1=$(guest_ssh "$n" 'pgrep -f "http[.]server"')
snap Diff diff
# Rebase onto a copy of base (base stays reusable), then restore from it.
sudo cp --sparse=always "$S/base.mem" "$S/merged.mem"
t0=$(now); sudo "$BIN/snapshot-editor" edit-memory rebase --memory-path "$S/merged.mem" --diff-path "$S/diff.mem"
echo "rebase_s: $(echo "$(now)-$t0"|bc)"
sudo chown "$(fc_uid "$n")" "$S/merged.mem"
restore diff merged
h2=$(guest_ssh "$n" "md5sum /run/blob | cut -d' ' -f1"); pid2=$(guest_ssh "$n" 'pgrep -f "http[.]server"')
echo "written_MiB: $write"
[ "$h1" = "$h2" ] && echo "BLOB_SAME" || echo "BLOB_DIFFER $h1 $h2"
[ "$pid1" = "$pid2" ] && echo "PID_SAME" || echo "PID_DIFFER"
guest_ssh "$n" 'curl -s -o /dev/null -w "devserver:%{http_code}\n" http://127.0.0.1:8000/'
fc_kill "$n"
