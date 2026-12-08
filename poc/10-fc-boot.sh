#!/usr/bin/env bash
# Smoke test: boot one Firecracker VM under jailer from a thin snapshot and ssh in.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
n=${1:-1}
pool_up; host_net_up
o=$(origin_id); tid=$(thin_snap "$o"); thin_activate "$tid"
netns_up "$n"; netns_tap "$n" "$(fc_uid "$n")"
t0=$(date +%s.%N)
fc_jail_start "$n" 2G
fc_boot "$n" "$tid" 1024
wait_ssh "$n"; t1=$(date +%s.%N)
echo "boot_to_ssh_s: $(echo "$t1 - $t0" | bc)"
guest_ssh "$n" 'uname -r; cat /etc/machine-id; ip -br a; curl -s -o /dev/null -w "egress:%{http_code}\n" https://example.com; ps -o pid,comm -p 1'
echo "thin_id: $tid"
