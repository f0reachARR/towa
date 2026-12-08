#!/usr/bin/env bash
# Item 6: kanata intercepts interfaces created after it started, keeps the same
# client across suspend/restore, and takes over placeholders after the client
# is recreated (POST /v1/placeholders).
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
f=60; g=61
pool_up; host_net_up; kanata_up
o=$(origin_id)
# Machines are created after kanata started (hot-added veths).
ft=$(thin_snap "$o"); thin_activate "$ft"; netns_up $f; netns_tap $f "$(fc_uid $f)"
fc_jail_start $f 1536M; fc_boot $f "$ft" 1024; wait_ssh $f
gt=$(thin_snap "$o"); thin_activate "$gt"; netns_up $g; netns_gvisor $g
runsc_ delete -force gv$g || true; gv_umount $g; gv_bundle $g "$gt"
runsc_ run --detach --bundle "$RUN/gv/vm$g" gv$g; wait_ssh $g

check() { local n=$1 label=$2
  echo "--- vm$n: $label"
  guest_ssh "$n" '
    curl -s -m5 -o /dev/null -w "allowed example.com: %{http_code}\n" https://example.com
    curl -s -m5 -w "\n" https://www.google.com/ | head -c 200; echo " <- not allowed www.google.com"
    P=$(cat /run/poc_token 2>/dev/null)
    curl -s -m5 -H "Authorization: Bearer $P" https://postman-echo.com/headers | grep -o "\"authorization\": *\"[^\"]*\"" | sed "s/^/injected: /"
    curl -s -m5 -o /dev/null -w "placeholder to unbound host: %{http_code}\n" -H "Authorization: Bearer $P" https://example.com' 2>&1
}
for n in $f $g; do
  echo "unregistered vm$n: $(guest_ssh $n 'curl -s -m5 http://example.com/ | head -c 120')"
  kanata_client $n
  guest_trust_kanata $n
  echo "whoami vm$n: $(guest_ssh $n 'curl -s http://proxy.internal/v1/whoami' | head -c 200)"
  # The guest reads its placeholders from kanata (what towa-guest-agent will do) into tmpfs.
  guest_ssh $n 'curl -s http://proxy.internal/v1/placeholders > /run/placeholders.json; \
    python3 -c "import json;d=json.load(open(\"/run/placeholders.json\"));print(d)" | head -c 300; echo; \
    python3 -c "import json;d=json.load(open(\"/run/placeholders.json\"));items=d if isinstance(d,list) else d.get(\"placeholders\",d);print([i[\"placeholder\"] for i in items][0])" > /run/poc_token; echo "placeholder: $(cat /run/poc_token)"'
  check $n "after registering"
done

# Suspend/restore the Firecracker VM in the same netns: same client, same placeholder.
r=$(fc_root $f)
fc_api $f PATCH /vm '{"state":"Paused"}' >/dev/null
fc_api $f PUT /snapshot/create '{"snapshot_type":"Full","snapshot_path":"/vm.snap","mem_file_path":"/vm.mem"}' >/dev/null
S=$RUN/snap/k$f; sudo rm -rf "$S"; sudo mkdir -p "$S"; sudo ln "$r/vm.snap" "$S/"; sudo ln "$r/vm.mem" "$S/"
fc_kill $f; sleep 3
fc_jail_start $f 1536M; r=$(fc_root $f)
sudo ln "$S/vm.snap" "$r/"; sudo ln "$S/vm.mem" "$r/"; jail_blockdev $f "$(thin_dev "$ft")" rootfs
fc_api $f PUT /snapshot/load '{"snapshot_path":"/vm.snap","mem_backend":{"backend_type":"File","backend_path":"/vm.mem"},"resume_vm":true}' >/dev/null
wait_ssh $f; guest_ssh $f "date -s @$(date +%s) >/dev/null"
check $f "after suspend/restore (same client)"

# gVisor checkpoint/restore in the same netns.
runsc_ checkpoint --image-path "$RUN/gv/kimg$g" gv$g; runsc_ delete -force gv$g || true
gv_net_reset $g; runsc_ restore --detach --bundle "$RUN/gv/vm$g" --image-path "$RUN/gv/kimg$g" gv$g; wait_ssh $g
check $g "after checkpoint/restore (same client)"
sudo rm -rf "$RUN/gv/kimg$g"

# Recreate the client and register the old placeholder before the first request.
old=$(guest_ssh $f 'cat /run/poc_token')
kapi DELETE /v1/clients/vm$f >/dev/null; kanata_client $f
echo "register old placeholder: $(kapi POST /v1/placeholders "{\"client\":\"vm$f\",\"slot\":\"poc.token\",\"placeholder\":\"$old\"}")"
check $f "after recreating the client + POST /v1/placeholders"
echo "--- blocked log (last 3)"
kapi GET "/v1/logs?decision=blocked&limit=3" | cut -c1-300
fc_kill $f; runsc_ delete -force gv$g || true; gv_umount $g
