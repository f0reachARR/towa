#!/usr/bin/env bash
# Item 4: a Firecracker VM and a gVisor sandbox on the same node at the same
# time, each isolated from the other, from the host and from the node's networks.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
f=40; g=41
pool_up; host_net_up
o=$(origin_id)
ft=$(thin_snap "$o"); thin_activate "$ft"; netns_up $f; netns_tap $f "$(fc_uid $f)"
fc_jail_start $f 1536M; fc_boot $f "$ft" 1024; wait_ssh $f
gt=$(thin_snap "$o"); thin_activate "$gt"; netns_up $g; netns_gvisor $g
runsc_ delete -force gv$g || true; gv_umount $g; gv_bundle $g "$gt"
runsc_ run --detach --bundle "$RUN/gv/vm$g" gv$g; wait_ssh $g
host_lan=$(ip -4 -o addr show scope global | awk '$2 !~ /^(tw|docker|br-|veth|pterodactyl|tailscale)/ {print $4}' | head -1 | cut -d/ -f1)
ts=$(ip -4 -o addr show tailscale0 2>/dev/null | awk '{print $4}' | cut -d/ -f1)
probe() { # probe <machine> <label> <host> <port>
  local r; r=$(guest_ssh "$1" "timeout 3 bash -c 'exec 3<>/dev/tcp/$3/$4' 2>/dev/null && echo OPEN || echo blocked")
  printf '%-4s -> %-28s %s\n' "$1" "$2 ($3:$4)" "$r"
}
for m in $f $g; do
  other=$([ $m = $f ] && echo $g || echo $f)
  probe $m "other machine node-side addr" "$NET_PREFIX.$other.2" 22
  probe $m "other machine host-side addr" "$NET_PREFIX.$other.1" 22
  probe $m "own host-side addr (sshd)" "$NET_PREFIX.$m.1" 22
  probe $m "host LAN addr (sshd)" "$host_lan" 22
  [ -n "$ts" ] && probe $m "host tailscale addr" "$ts" 22
  probe $m "docker0 gateway" 172.17.0.1 22
  probe $m "chloe range" 10.250.0.1 22
  probe $m "internet example.com" 93.184.215.14 443
  guest_ssh $m 'curl -s -m5 -o /dev/null -w "     egress https://example.com: %{http_code}\n" https://example.com'
done
fc_kill $f; runsc_ delete -force gv$g || true; gv_umount $g
