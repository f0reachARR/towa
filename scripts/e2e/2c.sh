#!/usr/bin/env bash
# Stage 2c's completion, on a KVM host as root, through the API only: the real towa-api,
# towa-node, kanata, towa-broker and towa-mcp, with machines of both classes.
#
# - An agent's machine (gVisor) calls towa-mcp through kanata with a placeholder; kanata puts
#   in the machine's own token, which never enters the guest.
# - With it, the agent makes a Firecracker machine from another template and runs commands in
#   it; what its policy or its own egress does not give is refused.
# - The child's work goes on while the parent is suspended, and is read once it is back.
# - Deleting the parent deletes the child.
# - Stage 2d's approval flow, seen from the agent through towa-mcp: a refusal it may ask a grant
#   for, the grant in effect, the retry passing, and the grant's expiry.
# - Stage 2g's login outside the machine, against a fake GitHub: `towa credential login` prints
#   the code, the fake approves it, the token reaches the upstream from inside a machine bound to
#   the Credential (and is in no process's environment nor in the files the agent can write), and
#   after a refresh the new token does; neither is in the logs nor in the database as sent (SQLite
#   or PostgreSQL).
#   The tokens live 30 s, under kanata's 60 s margin, so kanata does not cache them here: the
#   ttl cut to the expiry is tested in crates/towa-broker/tests/transport.rs only.
#
# Env: BIN (towa-api, towa-node, towa, towa-broker, towa-guest-agent, initramfs.cpio.gz, kanata),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local registry; its
#      net:test sibling has curl), DB (optional database URL; default SQLite).
set -euo pipefail
P=twe$(( $$ % 100000 )); D=/var/tmp/towa-e2e-$P
PA=$(( 20000 + $$ % 10000 )); PN=$(( PA + 10000 )); PD=$(( PA + 20000 ))
# kanata's listeners and the upstream, apart for each run.
KB=$(( 1700 + $$ % 100 )); PU=$(( 50000 + $$ % 10000 ))
api_pid=; node_pid=; kanata_pid=; up_pid=; broker_pid=; mcp_pid=; hook_pid=; gh_pid=; PM=$(( PU + 1 ))
log() { echo "[$(date +%T)] $*"; }

cleanup() {
  set +e
  for p in $api_pid $node_pid $kanata_pid $up_pid $broker_pid $mcp_pid $hook_pid $gh_pid; do kill -9 $p 2>/dev/null; done
  pkill -9 -f -- "[-]-id $P-m"
  for c in /sys/fs/cgroup/$P/$P-g*/; do echo 1 > $c/cgroup.kill; done 2>/dev/null
  sleep 1
  awk '{print $2}' /proc/mounts | grep "^$D/" | sort -r | xargs -r -n1 umount
  for d in $(dmsetup ls | awk '{print $1}' | grep "^$P-t"); do dmsetup remove --retry $d; done
  dmsetup remove --retry $P-pool 2>/dev/null
  for f in $D/meta.img $D/data.img; do for l in $(losetup -j $f | cut -d: -f1); do losetup -d $l; done; done 2>/dev/null
  for n in $(ip netns list | awk '{print $1}' | grep "^$P-"); do ip netns del $n; done
  for l in $(ip -o link show | awk -F': ' '{print $2}' | cut -d@ -f1 | grep "^$P"); do ip link del $l; done 2>/dev/null
  nft delete table inet $P-egress 2>/dev/null; nft delete table inet kanata 2>/dev/null
  for c in /sys/fs/cgroup/$P/*/; do rmdir $c; done 2>/dev/null; rmdir /sys/fs/cgroup/$P 2>/dev/null
  rm -rf $D
}
trap cleanup EXIT

mkdir -p $D/log $D/kanata
truncate -s 64M $D/meta.img; truncate -s 16G $D/data.img
meta=$(losetup -f --show $D/meta.img); data=$(losetup -f --show --direct-io=on $D/data.img)
dmsetup create $P-pool --table "0 $((16*1024*1024*2)) thin-pool $meta $data 128 0"

# An upstream on the loopback that answers with the request's head as it arrived.
cat > $D/echo.py <<'PY'
import socketserver, sys
class H(socketserver.StreamRequestHandler):
    def handle(self):
        head = b""
        while b"\r\n\r\n" not in head:
            b = self.request.recv(4096)
            if not b:
                return
            head += b
        self.request.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\nconnection: close\r\n\r\n" % len(head) + head)
socketserver.ThreadingTCPServer.allow_reuse_address = True
socketserver.ThreadingTCPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
setsid python3 $D/echo.py $PU >$D/echo.log 2>&1 < /dev/null & up_pid=$!
# The upper layer's webhook receiver (stage 2e): each body on a line of its own.
PW=$(( PU + 2 ))
cat > $D/hook.py <<'PY'
import http.server, sys
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        with open(sys.argv[2], "ab") as f:
            f.write(body + b"\n")
        self.send_response(204); self.end_headers()
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
PY
setsid python3 $D/hook.py $PW $D/hooks.jsonl >$D/hook.log 2>&1 < /dev/null & hook_pid=$!
# A fake GitHub (stage 2g): the device flow and the refresh grant, as GitHub answers them (errors
# with 200). Access tokens live argv[2] seconds; each refresh replaces the refresh token.
# POST /approve (user_code=...) stands for the user entering the code; GET /state tells what it gave.
PG=$(( PU + 3 ))
cat > $D/fakegh.py <<'PY'
import http.server, json, sys, threading, urllib.parse
PORT, LIFE = int(sys.argv[1]), int(sys.argv[2])
lock = threading.Lock()
st = {"n": 0, "devices": {}, "refresh": set(), "issued": [], "refreshes": 0}
def issue():
    st["n"] += 1; n = st["n"]
    st["refresh"].add("ghr_e2e_%d" % n); st["issued"].append("gho_e2e_%d" % n)
    return {"access_token": "gho_e2e_%d" % n, "expires_in": LIFE, "refresh_token": "ghr_e2e_%d" % n,
            "refresh_token_expires_in": 15897600, "token_type": "bearer", "scope": ""}
class H(http.server.BaseHTTPRequestHandler):
    def reply(self, v, status=200):
        b = json.dumps(v).encode()
        self.send_response(status); self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_GET(self):
        with lock:
            return self.reply({"issued": st["issued"], "refreshes": st["refreshes"]})
    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        f = {k: v[0] for k, v in urllib.parse.parse_qs(self.rfile.read(n).decode()).items()}
        with lock:
            if self.path == "/approve":
                for d in st["devices"].values():
                    if d["user_code"] == f.get("user_code"):
                        d["approved"] = True
                        return self.reply({})
                return self.reply({"error": "no such code"}, 404)
            if self.headers.get("accept") != "application/json" or f.get("client_id") != "Iv1.e2e":
                return self.reply({"error": "incorrect_client_credentials"})
            if self.path == "/login/device/code":
                st["n"] += 1
                dc, uc = "dc_e2e_%d" % st["n"], "E2E-%04d" % st["n"]
                st["devices"][dc] = {"user_code": uc, "approved": False, "used": False}
                return self.reply({"device_code": dc, "user_code": uc, "expires_in": 900, "interval": 1,
                                   "verification_uri": "http://127.0.0.1:%d/login/device" % PORT})
            g = f.get("grant_type")
            if g == "urn:ietf:params:oauth:grant-type:device_code":
                d = st["devices"].get(f.get("device_code"))
                if not d or d["used"]:
                    return self.reply({"error": "incorrect_device_code"})
                if not d["approved"]:
                    return self.reply({"error": "authorization_pending"})
                d["used"] = True
                return self.reply(issue())
            if g == "refresh_token":
                st["refreshes"] += 1
                if f.get("refresh_token") not in st["refresh"]:
                    return self.reply({"error": "bad_refresh_token"})
                st["refresh"].discard(f.get("refresh_token"))
                return self.reply(issue())
            return self.reply({"error": "unsupported_grant_type"})
    def log_message(self, *a): pass
http.server.ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
PY
setsid python3 $D/fakegh.py $PG 30 >$D/fakegh.log 2>&1 < /dev/null & gh_pid=$!

# kanata, as the operator runs it: a service of its own, in managed mode.
cat > $D/kanata/kanata.toml <<TOML
state_dir = "$D/kanata/state"
mode = "managed"
internal_host = "proxy.internal"
[listen]
http = ["0.0.0.0:${KB}0"]
https = ["0.0.0.0:${KB}1"]
transparent = ["0.0.0.0:${KB}2"]
interception = "redirect"
[admin]
socket = "$D/kanata/admin.sock"
[dns]
mode = "fake-ip"
listen = ["0.0.0.0:${KB}3"]
[private]
allow = ["127.0.0.0/8"]
own = ["10.77.0.0/16"]
[upstream]
connect_to = ["echo.test:80=127.0.0.1:$PU", "towa-mcp.test:80=127.0.0.1:$PM"]
[log]
file = "$D/kanata/requests.jsonl"
TOML
setsid $BIN/kanata run -s $D/kanata/kanata.toml >$D/kanata.log 2>&1 < /dev/null & kanata_pid=$!
for _ in $(seq 100); do [ -S $D/kanata/admin.sock ] && [ -f $D/kanata/state/ca.pem ] && break; sleep 0.1; done
[ -S $D/kanata/admin.sock ] || { echo "FAIL: kanata did not start"; cat $D/kanata.log; exit 1; }

DATA_PUB=$($BIN/towa-api keygen $D/data.key)
cat > $D/towa-node.toml <<TOML
state_dir = "$D/node"
listen = "127.0.0.1:$PN"
data_listen = "127.0.0.1:$PD"
data_public_keys = ["$DATA_PUB"]
prefix = "$P"
[capacity]
vcpus = 8
memory_mib = 8192
disk_gib = 16
machines = 8
[thin]
pool = "$P-pool"
[firecracker]
firecracker = "$FC_BIN/firecracker"
jailer = "$FC_BIN/jailer"
kernel = "$KERNEL"
initramfs = "$BIN/initramfs.cpio.gz"
chroot_base = "$D/jail"
log_dir = "$D/log"
uid_base = 41000
[gvisor]
runsc = "$FC_BIN/runsc"
agent = "$BIN/towa-guest-agent"
base_dir = "$D/gvisor"
log_dir = "$D/log"
[egress]
kanata_socket = "$D/kanata/admin.sock"
kanata_ca = "$D/kanata/state/ca.pem"
kanata = "$BIN/kanata"
kanata_settings = "$D/kanata/kanata.toml"
kanata_ports = [${KB}0, ${KB}1, ${KB}2, ${KB}3]
internal_host = "proxy.internal"
link_prefix = "$P"
TOML
cat > $D/towa-api.toml <<TOML
listen = "127.0.0.1:$PA"
database_url = "${DB:-sqlite://$D/api.db?mode=rwc}"
resync_secs = 2
data_signing_key_file = "$D/data.key"
[egress]
dns_mode = "fake-ip"
interception = true
[broker]
source = "towa"
key_files = ["$D/credential.key"]
machine_token_slot = "towa.token"
[webhooks]
allow_private = true
[logins]
allow_http = true
refresh_before_secs = 20
TOML
$BIN/towa-api credential-keygen $D/credential.key
cat > $D/towa-broker.toml <<TOML
listen = "unix:$D/broker.sock"
database_url = "${DB:-sqlite://$D/api.db?mode=rwc}"
ttl_secs = 5
[broker]
source = "towa"
key_files = ["$D/credential.key"]
TOML

start_node() { setsid $BIN/towa-node $D/towa-node.toml >>$D/node.log 2>&1 < /dev/null & node_pid=$!; }
start_api() { setsid $BIN/towa-api serve $D/towa-api.toml >>$D/api.log 2>&1 < /dev/null & api_pid=$!; }
TOK=$($BIN/towa-api bootstrap $D/towa-api.toml admin 2>/dev/null)
start_node; start_api
towa() { $BIN/towa --url http://127.0.0.1:$PA --token "$TOK" "$@"; }
await() { local what=$1 filter=$2 secs=$3; shift 3
  for _ in $(seq $(( secs * 5 ))); do
    if towa "$@" 2>/dev/null | jq -e "$filter" >/dev/null 2>&1; then return 0; fi
    sleep 0.2
  done
  echo "FAIL: timed out waiting for $what"; towa "$@" || true
  echo "--- api"; tail -20 $D/api.log; echo "--- node"; tail -20 $D/node.log
  echo "--- kanata"; tail -20 $D/kanata.log; exit 1; }
fail() { echo "FAIL: $*"; echo "--- node"; tail -20 $D/node.log; echo "--- kanata"; tail -20 $D/kanata.log; echo "--- broker"; tail -20 $D/broker.log; echo "--- mcp"; tail -20 $D/mcp.log; exit 1; }
for _ in $(seq 50); do curl -s http://127.0.0.1:$PA/ >/dev/null && break; sleep 0.2; done
setsid $BIN/towa-broker $D/towa-broker.toml >$D/broker.log 2>&1 < /dev/null & broker_pid=$!
for _ in $(seq 50); do [ -S $D/broker.sock ] && break; sleep 0.1; done
[ -S $D/broker.sock ] || { echo "FAIL: towa-broker did not start"; cat $D/broker.log; exit 1; }
cat > $D/towa-mcp.toml <<TOML
listen = "127.0.0.1:$PM"
api_url = "http://127.0.0.1:$PA"
allowed_hosts = ["towa-mcp.test", "127.0.0.1"]
TOML
setsid $BIN/towa-mcp $D/towa-mcp.toml >$D/mcp.log 2>&1 < /dev/null & mcp_pid=$!

towa node add n1 http://127.0.0.1:$PN >/dev/null
await "the node's hello with egress" '.hello.capabilities | index("egress") != null' 30 node show n1
NET=${REF/\/caps:/\/net:}
towa registry allow "${NET%%/*}"
towa project create e2e >/dev/null
towa image import e2e "$NET" --name net >/dev/null
await "the image" '.images[0].state == "ready"' 600 image list e2e

log "egress for agents: towa-mcp through kanata, with the machine's token"
echo "{\"type\": \"grpc\", \"endpoint\": \"unix:$D/broker.sock\"}" > $D/towa.json
cat > $D/towa.toml <<'TOML'
[slots.token]
placeholder = "towa_m_{id}"
hints = { env = ["TOWA_TOKEN"] }
[[allow]]
hosts = ["towa-mcp.test"]
allow_private = true
[[inject]]
slot = "token"
hosts = ["towa-mcp.test"]
ports = [80]
plaintext = true
header = "authorization"
TOML
echo '{"rulesets": ["towa"]}' > $D/profile.json
towa egress put secret-sources towa $D/towa.json >/dev/null
towa egress put rulesets towa $D/towa.toml >/dev/null
towa egress put profiles agent $D/profile.json >/dev/null
towa project default-profile e2e agent >/dev/null
towa image import e2e "$REF" --name caps >/dev/null
await "the second image" '[.images[] | select(.state == "ready")] | length == 2' 600 image list e2e
towa template create e2e light --image net --class gvisor --memory-mib 512 --disk-gib 4 --network egress >/dev/null
towa template create e2e harness --image caps --class firecracker --memory-mib 512 --disk-gib 4 >/dev/null

log "alice's agent machine, which may make one Firecracker machine from harness"
created=$(towa principal create alice)
ATOK=$(echo "$created" | jq -r .token.token); alice_id=$(echo "$created" | jq -r .principal.id)
towa project member e2e $alice_id member >/dev/null
alice() { $BIN/towa --url http://127.0.0.1:$PA --token "$ATOK" "$@"; }
cat > $D/parent.json <<'JSON'
{"name": "light", "template": "light",
 "spawn": {"classes": ["firecracker"], "templates": ["harness"], "max_children": 1}}
JSON
parent=$(curl -sS -H "authorization: Bearer $ATOK" -H 'content-type: application/json' -H "idempotency-key: p-$$" \
  --data @$D/parent.json http://127.0.0.1:$PA/v1/projects/e2e/machines | jq -r .id)
sibling=$(alice machine create e2e --template light --name sibling | jq -r .id)
running() { await "$1 running" '.observed.phase == "running"' 180 machine show $1; }
running $parent; running $sibling
latest() { await "the node at the latest egress version" \
  '.egress.applied_version == .egress.latest_version and .egress.error == null' 60 node show n1; }
latest

# A command in a machine, its stdout. The command's own status is ignored (`; true`), so a
# non-zero status is the exec's failure: the script fails then, with the exec's stderr and the
# output so far. It is often called in $(...) or a pipeline, where `fail` would end only a
# subshell: it stops the script by TERM instead (the EXIT trap cleans up).
trap 'exit 1' TERM
in_machine() { local m=$1 out; shift
  if ! out=$(towa exec $m -- sh -c "$*; true" 2>$D/exec.err); then
    { echo "FAIL: exec in $m failed: $*"; echo "--- output"; echo "$out"; echo "--- stderr"; cat $D/exec.err; } >&2
    kill -TERM $$; exit 1
  fi
  printf '%s\n' "$out"; }
# Stops the script from inside $(...) or a pipeline, as in_machine does.
stop() { echo "FAIL: $*" >&2; kill -TERM $$; exit 1; }
# Whether the extended regex $2 is anywhere in machine $1 an agent can reach: every process's
# environment, and the files under the paths it can write. Prints where. Each read must show it
# looked (or the script stops): PID 1's environment read and a variable of the reader's own
# found; a canary file in /tmp found by the same grep. Captured before grep, so that an early
# exit of grep -q cannot hide a match (SIGPIPE under pipefail).
in_guest() { local m=$1 re=$2 env files canary=/tmp/towa-canary
  env=$(in_machine $m 'cat /proc/1/environ >/dev/null && echo towa_read_pid1; TOWA_CANARY_ENV=1 sh -c "cat /proc/*/environ 2>/dev/null" | tr "\0" "\n"')
  grep -qx towa_read_pid1 <<<"$env" && grep -qx TOWA_CANARY_ENV=1 <<<"$env" \
    || stop "the environments in $m were not read: $env"
  in_machine $m "echo towa_canary_q > $canary" >/dev/null
  files=$(in_machine $m "grep -rlaE '$re|towa_canary_q' /tmp /var/tmp /root /home /run /etc /opt /srv 2>/dev/null")
  grep -qx "$canary" <<<"$files" || stop "the files in $m were not searched (no canary): $files"
  files=$(grep -vx "$canary" <<<"$files" || true)
  if grep -qE "$re" <<<"$env"; then echo "an environment"; return 0; fi
  [ -n "$files" ] && { echo "$files"; return 0; }
  return 1; }
placeholder=$(in_machine $parent 'printenv TOWA_TOKEN')
case "$placeholder" in towa_m_*) ;; *) fail "TOWA_TOKEN=$placeholder";; esac
# A tool call from inside the parent: curl to towa-mcp through kanata, with the placeholder.
rpc=0
from_parent() {
  rpc=$((rpc + 1))
  jq -cn --arg n "$1" --argjson a "$2" --argjson id $rpc \
    '{jsonrpc: "2.0", id: $id, method: "tools/call", params: {name: $n, arguments: $a}}' > $D/req.json
  towa file put $parent /tmp/req.json < $D/req.json >/dev/null
  in_machine $parent 'curl -sS -m 120 -H "authorization: Bearer $TOWA_TOKEN" -H "content-type: application/json" -H "accept: application/json, text/event-stream" -H "mcp-protocol-version: 2025-06-18" --data @/tmp/req.json http://towa-mcp.test/mcp'
}
ok() { local r; r=$(from_parent "$1" "$2")
  echo "$r" | jq -e '.result != null and .result.isError != true' >/dev/null || fail "from the parent: $1 $2: $r"
  echo "$r" | jq -r '.result.content[0].text'; }
refused() { local r; r=$(from_parent "$1" "$2")
  echo "$r" | jq -e '.result.isError == true' >/dev/null || fail "from the parent, not refused: $1 $2: $r"; }

log "the parent makes a Firecracker machine from another template"
child=$(ok create_machine '{"project": "e2e", "template": "harness", "name": "heavy"}' | jq -r .id)
running $child
[ "$(towa machine show $child | jq -r .parent)" = $parent ] || fail "the child's parent: $(towa machine show $child)"
[ "$(towa machine show $child | jq -r .runtime_class)" = firecracker ] || fail "the child's class"
r=$(ok exec "{\"machine\": \"$child\", \"command\": \"echo hello-from-child; cat /proc/1/comm\"}")
echo "$r" | jq -e '.exit_code == 0 and (.stdout.text | startswith("hello-from-child"))' >/dev/null || fail "exec in the child: $r"

log "what the parent's policy and reach do not give"
refused create_machine '{"project": "e2e", "template": "light"}'
refused create_machine '{"project": "e2e", "template": "harness"}'
refused get_machine "{\"machine\": \"$sibling\"}"
refused exec "{\"machine\": \"$sibling\", \"command\": \"true\"}"
refused set_machine_state "{\"machine\": \"$parent\", \"state\": \"stopped\"}"

log "the token is not in the guest"
# /tmp/req.json, which the parent's requests were written to, is among the files.
where=$(in_guest $parent 'towa_tok') && fail "a token is in the parent: $where"
grep -q "resolved.*machine=$parent" $D/broker.log || fail "towa-broker did not answer for the parent"

log "approval: refused, seen by the agent and the upper layer (webhook), granted, in effect, retried, expired"
secret=$(towa webhook create e2e http://127.0.0.1:$PW/hook --kind 'machine.egress_*' | jq -r .secret)
case "$secret" in whsec_*) ;; *) fail "the webhook's secret: $secret";; esac
hooked() { local i; for i in $(seq 1 60); do
    [ -f $D/hooks.jsonl ] && jq -e -s "$2" $D/hooks.jsonl >/dev/null 2>&1 && return; sleep 1; done
  fail "the webhook did not bring $1: $(cat $D/hooks.jsonl 2>/dev/null)"; }
web() { in_machine $parent "curl -s -o /dev/null -w '%{http_code}' -m 10 http://blocked.test/"; }
[ "$(web)" = 403 ] || fail "blocked.test was not refused"
# The agent waits on what it sees through towa-mcp (egress_status), with its own token.
agent_sees() { local what=$1 filter=$2 args=$3 i r
  for i in $(seq 1 90); do
    r=$(ok egress_status "$args")
    echo "$r" | jq -e "$filter" >/dev/null && { echo "$r"; return; }
    sleep 1
  done
  fail "the agent did not see $what: $r"; }
r=$(agent_sees "its refusal" '[.events[] | select(.kind == "machine.egress_denied" and .data.host == "blocked.test" and .data.grantable)] | length >= 1' "{\"machine\": \"$parent\"}")
cursor=$(echo "$r" | jq .cursor)
hooked "the refusal" "[.[] | select(.type == \"machine.egress_denied\" and .data.subject == \"$parent\" and .data.data.grantable)] | length >= 1"
towa grant create $parent --host blocked.test --port 80 --expires-in-secs 90 >/dev/null
agent_sees "the grant in effect" '[.events[] | select(.kind == "machine.egress_grant_applied")] | length == 1' \
  "{\"machine\": \"$parent\", \"after\": $cursor}" >/dev/null
# kanata lets it through now (blocked.test has no upstream here: not a refusal of kanata's).
code=$(web)
case "$code" in 4??|5??) ;; *) fail "the retry after the grant: '$code'";; esac
[ "$code" != 403 ] || fail "the retry after the grant was refused"
hooked "the grant in effect" '[.[] | select(.type == "machine.egress_grant_applied")] | length >= 1'
agent_sees "the grant expired" '[.events[] | select(.kind == "machine.egress_grant_expired")] | length == 1' \
  "{\"machine\": \"$parent\", \"after\": $cursor}" >/dev/null
for i in $(seq 1 30); do [ "$(web)" = 403 ] && break; sleep 1; done
[ "$(web)" = 403 ] || fail "blocked.test passed after the grant expired"

log "the child works while the parent is suspended"
r=$(ok exec "{\"machine\": \"$child\", \"command\": \"sleep 20; echo finished\", \"wait_secs\": 1}")
echo "$r" | jq -e '.running == true' >/dev/null || fail "the long exec: $r"
exec_id=$(echo "$r" | jq -r .exec_id)
towa machine suspend $parent >/dev/null
await "parent suspended" '.observed.phase == "suspended"' 120 machine show $parent
sleep 25
towa machine show $child | jq -e '.observed.phase == "running"' >/dev/null || fail "the child stopped with its parent"
towa machine start $parent >/dev/null
running $parent
r=$(ok exec_output "{\"machine\": \"$child\", \"exec_id\": \"$exec_id\", \"stdout_offset\": 0, \"stderr_offset\": 0, \"wait_secs\": 10}")
echo "$r" | jq -e '.running == false and .exit_code == 0 and .stdout.text == "finished\n"' >/dev/null || fail "after the suspend: $r"

log "stage 2g: alice logs in to a fake GitHub outside the machine"
cat > $D/github.toml <<'TOML'
[slots.token]
placeholder = "gho_ph_{id}"
hints = { env = ["GH_TOKEN"] }
[[allow]]
hosts = ["echo.test"]
allow_private = true
[[inject]]
slot = "token"
hosts = ["echo.test"]
ports = [80]
plaintext = true
header = "authorization"
TOML
towa egress put rulesets github $D/github.toml >/dev/null
# alice adds the ruleset herself: the project allows it its members (S47).
towa project allowed e2e --ruleset github >/dev/null
cat > $D/github-app.json <<JSON
{"client_id": "Iv1.e2e", "slot": "github.token",
 "device_authorization_url": "http://127.0.0.1:$PG/login/device/code",
 "token_url": "http://127.0.0.1:$PG/login/oauth/access_token"}
JSON
towa oauth-app put github --file $D/github-app.json >/dev/null
alice credential login github --description e2e >$D/login.json 2>$D/login.err & login_pid=$!
code=
for _ in $(seq 50); do
  code=$(sed -n 's/.*enter the code \([^ ]*\).*/\1/p' $D/login.err); [ -n "$code" ] && break; sleep 0.2
done
[ -n "$code" ] || fail "no code from towa credential login: $(cat $D/login.err)"
grep -q "open http://127.0.0.1:$PG/login/device " $D/login.err || fail "no URL to open: $(cat $D/login.err)"
curl -fsS -X POST --data "user_code=$code" http://127.0.0.1:$PG/approve >/dev/null \
  || fail "the fake GitHub did not approve $code"
for _ in $(seq 150); do kill -0 $login_pid 2>/dev/null || break; sleep 0.2; done
kill -0 $login_pid 2>/dev/null && { kill $login_pid; fail "towa credential login did not end: $(cat $D/login.err)"; }
wait $login_pid || fail "the login: $(cat $D/login.json $D/login.err)"
gh_cred=$(jq -r .credential $D/login.json)
case "$gh_cred" in crd_*) ;; *) fail "the login's Credential: $(cat $D/login.json)";; esac
alice credential show $gh_cred | jq -e '.owner == "'$alice_id'" and .project == null and .login.state == "active"' >/dev/null \
  || fail "alice's personal Credential: $(alice credential show $gh_cred)"
issued() { curl -sS http://127.0.0.1:$PG/state | jq -r "$1"; }

log "stage 2g: her machine uses the token without holding it"
ghm=$(alice machine create e2e --template light --name gh --egress-ruleset github --credential github.token=$gh_cred | jq -r .id)
running $ghm; latest
case "$(in_machine $ghm 'printenv GH_TOKEN')" in gho_ph_*) ;; *) fail "no GH_TOKEN placeholder in the guest";; esac
gh_seen() { local out
  out=$(in_machine $ghm 'curl -sS -m 10 -H "authorization: Bearer $GH_TOKEN" http://echo.test/ 2>&1')
  { grep -oE 'Bearer gho_e2e_[0-9]+' <<<"$out" || true; } | sed -n '1s/^Bearer //p'; }
# The token the fake gave last (a refresh may have come while the machine booted).
got=$(gh_seen)
[ -n "$got" ] && issued '.issued' | jq -e --arg t "$got" 'index($t) != null' >/dev/null \
  || fail "the upstream did not get a token the fake gave: '$got' ($(issued .issued))"
where=$(in_guest $ghm 'gho_e2e|ghr_e2e|dc_e2e') && fail "a token or the device code is in the guest: $where"

log "stage 2g: refreshed before it expires (every 15 s here); the new token arrives"
for _ in $(seq 60); do [ "$(issued '.issued[-1]')" != "$got" ] && break; sleep 1; done
[ "$(issued '.issued[-1]')" != "$got" ] || fail "no refresh in 60 seconds: $(alice credential show $gh_cred)"
# The latest token, read again each time (another refresh may come meanwhile).
for _ in $(seq 20); do
  seen=$(gh_seen); newer=$(issued '.issued[-1]')
  [ "$seen" = "$newer" ] && [ "$seen" != "$got" ] && break; sleep 1
done
[ "$seen" = "$newer" ] && [ "$seen" != "$got" ] || fail "after the refresh, the upstream got '$seen' (wanted $newer)"
alice credential show $gh_cred | jq -e '.login.state == "active"' >/dev/null || fail "the login after the refresh"
grep -qa -E 'gho_e2e|ghr_e2e|dc_e2e' $D/api.log $D/broker.log $D/node.log $D/kanata.log $D/kanata/requests.jsonl \
  && fail "a token or the device code is in a log"
# towa-api's database, every table as stored: SQLite's files, or PostgreSQL's dump from inside its
# container (scripts/pg.sh), which must not fail nor be empty.
case "${DB:-}" in
  "") cat $D/api.db* > $D/db.dump ;;
  postgres://*) pg_db=${DB##*/}; pg_db=${pg_db%%\?*}
    docker exec towa-test-pg pg_dump -U towa --data-only "$pg_db" > $D/db.dump 2>$D/db.err \
      || fail "pg_dump of $pg_db: $(cat $D/db.err)" ;;
  *) fail "DB is neither SQLite (unset) nor postgres://: $DB" ;;
esac
[ -s $D/db.dump ] || fail "towa-api's database read empty"
grep -qa 'credential_logins\|lgn_' $D/db.dump || fail "towa-api's database read without the logins"
grep -qa -E 'gho_e2e|ghr_e2e|dc_e2e' $D/db.dump && fail "a token or the device code is in towa-api's database as sent"
alice machine rm $ghm >/dev/null
await "gh forgotten" '.forgotten == true' 120 machine show $ghm

log "deleting the parent deletes the child"
alice machine rm $parent >/dev/null
await "child forgotten" '.forgotten == true' 180 machine show $child
await "parent forgotten" '.forgotten == true' 180 machine show $parent
towa machine show $sibling | jq -e '.desired_state == "running"' >/dev/null || fail "the sibling went too"
alice machine rm $sibling >/dev/null
await "sibling forgotten" '.forgotten == true' 120 machine show $sibling
log "PASS"
