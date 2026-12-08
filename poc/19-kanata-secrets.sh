#!/usr/bin/env bash
# Item 9: change a running client's secret assignments; watch its placeholders,
# new connections and an already open keep-alive connection.
source "$(dirname "$0")/env.sh"; source "$(dirname "$0")/lib.sh"
n=62
pool_up; host_net_up; kanata_up
# A second slot that the profile does not assign.
kapi PUT /v1/rulesets/poc2 '{"slots":{"token2":{"placeholder":"tk2_{id}"}},"inject":[{"slot":"token2","hosts":["postman-echo.com"],"header":"x-token2"}]}' | head -c 200; echo
o=$(origin_id); t=$(thin_snap "$o"); thin_activate "$t"; netns_up $n; netns_tap $n "$(fc_uid $n)"
fc_jail_start $n 1536M; fc_boot $n "$t" 1024; wait_ssh $n
kapi DELETE /v1/clients/vm$n >/dev/null
client() { kapi PUT /v1/clients/vm$n "{\"name\":\"vm$n\",\"source\":\"$NET_PREFIX.$n.2\",\"profile\":\"poc\",\"rulesets\":[\"poc2\"]$1}" | head -c 300; echo; }
client ''
guest_trust_kanata $n
cat > /tmp/towa-ka.py <<'PY'
import http.client, json, ssl, sys, time
# One HTTPS connection reused for every request (keep-alive).
c = http.client.HTTPSConnection("postman-echo.com", context=ssl.create_default_context())
def req(tag, tok):
    c.request("GET", "/headers", headers={"x-token2": tok})
    r = c.getresponse(); body = r.read().decode()
    try: v = json.loads(body)["headers"].get("x-token2")
    except Exception: v = body[:120]
    print(f"{tag}: status={r.status} x-token2={v}", flush=True)
tok = sys.argv[1]
for i in range(int(sys.argv[2])):
    req(f"keepalive#{i}", tok); time.sleep(4)
PY
guest_ssh $n 'cat > /root/ka.py' < /tmp/towa-ka.py
ph() { guest_ssh $n 'curl -s http://proxy.internal/v1/placeholders' | python3 -c 'import json,sys; print([(p["slot"],p["placeholder"]) for p in json.load(sys.stdin)["placeholders"]])'; }
echo "placeholders (token2 unassigned): $(ph)"
client ',"secrets":{"poc2.token2":"poc-token"}'
echo "placeholders (token2 assigned):   $(ph)"
tok2=$(guest_ssh $n 'curl -s http://proxy.internal/v1/placeholders' | python3 -c 'import json,sys; print([p["placeholder"] for p in json.load(sys.stdin)["placeholders"] if p["slot"]=="poc2.token2"][0])')
# Keep-alive connection open across removal of the assignment.
guest_ssh $n "python3 /root/ka.py $tok2 4" > /tmp/towa-ka.out 2>&1 &
sleep 6
echo "removing the assignment (client secrets token2 = [])"
client ',"secrets":{"poc2.token2":[]}'
wait
cat /tmp/towa-ka.out
echo "new connection after removal: $(guest_ssh $n "curl -s -m5 -H 'x-token2: $tok2' https://postman-echo.com/headers | head -c 200")"
echo "placeholders (token2 removed):    $(ph)"
client ',"secrets":{"poc2.token2":"poc-token"}'
echo "placeholders (token2 re-assigned): $(ph)"
echo "old token2 after re-assign: $(guest_ssh $n "curl -s -m5 -H 'x-token2: $tok2' https://postman-echo.com/headers | grep -o '\"x-token2\":\"[^\"]*\"'")"
fc_kill $n; kapi DELETE /v1/clients/vm$n >/dev/null; kapi DELETE /v1/rulesets/poc2 >/dev/null
