#!/usr/bin/env bash
# Stage 2a's completion, on a KVM host as root, through the API only: the real towa-api,
# towa-node, kanata, towa-broker (kanata's grpc secret source, on a Unix socket) and the towa
# CLI, with machines of both classes.
#
# - A member who is no operator registers their own value as their own Credential.
# - The guest holds a placeholder; the upstream gets the value, which is nowhere in the guest
#   nor in towa-api's database as it was sent.
# - towa-broker answers for the machines the Credential is bound to, and only those.
# - A revoked Credential is no longer put in at the next version the node applies.
#
# Env: BIN (towa-api, towa-node, towa, towa-broker, towa-guest-agent, initramfs.cpio.gz, kanata),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local registry; its
#      net:test sibling has curl), DB (optional database URL; default SQLite).
set -euo pipefail
P=twe$(( $$ % 100000 )); D=/var/tmp/towa-e2e-$P
PA=$(( 20000 + $$ % 10000 )); PN=$(( PA + 10000 )); PD=$(( PA + 20000 ))
# kanata's listeners and the upstream, apart for each run.
KB=$(( 1700 + $$ % 100 )); PU=$(( 50000 + $$ % 10000 ))
SECRET=held-secret-$$-4242
api_pid=; node_pid=; kanata_pid=; up_pid=; broker_pid=
log() { echo "[$(date +%T)] $*"; }

cleanup() {
  set +e
  for p in $api_pid $node_pid $kanata_pid $up_pid $broker_pid; do kill -9 $p 2>/dev/null; done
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
connect_to = ["echo.test:80=127.0.0.1:$PU"]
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
fail() { echo "FAIL: $*"; echo "--- node"; tail -20 $D/node.log; echo "--- kanata"; tail -20 $D/kanata.log; echo "--- broker"; tail -20 $D/broker.log; exit 1; }
for _ in $(seq 50); do curl -s http://127.0.0.1:$PA/ >/dev/null && break; sleep 0.2; done
setsid $BIN/towa-broker $D/towa-broker.toml >$D/broker.log 2>&1 < /dev/null & broker_pid=$!
for _ in $(seq 50); do [ -S $D/broker.sock ] && break; sleep 0.1; done
[ -S $D/broker.sock ] || { echo "FAIL: towa-broker did not start"; cat $D/broker.log; exit 1; }

towa node add n1 http://127.0.0.1:$PN >/dev/null
await "the node's hello with egress" '.hello.capabilities | index("egress") != null' 30 node show n1
NET=${REF/\/caps:/\/net:}
towa registry allow "${NET%%/*}"
towa project create e2e >/dev/null
towa image import e2e "$NET" --name net >/dev/null
await "the image" '.images[0].state == "ready"' 600 image list e2e

log "towa-broker as an egress secret source; a ruleset with a slot"
echo "{\"type\": \"grpc\", \"endpoint\": \"unix:$D/broker.sock\"}" > $D/towa.json
cat > $D/web.toml <<'TOML'
[slots.token]
placeholder = "tok_{id}"
hints = { env = ["TOKEN"] }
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
echo '{"rulesets": ["web"]}' > $D/profile.json
towa egress put secret-sources towa $D/towa.json >/dev/null
towa egress put rulesets web $D/web.toml >/dev/null
towa egress put profiles web $D/profile.json >/dev/null
towa project default-profile e2e web >/dev/null
towa template create e2e fc --image net --class firecracker --memory-mib 512 --disk-gib 4 --network egress >/dev/null
towa template create e2e gv --image net --class gvisor --memory-mib 512 --disk-gib 4 --network egress >/dev/null

log "alice, a member, registers her own value"
created=$(towa principal create alice)
ATOK=$(echo "$created" | jq -r .token.token); alice_id=$(echo "$created" | jq -r .principal.id)
towa project member e2e $alice_id member >/dev/null
alice() { $BIN/towa --url http://127.0.0.1:$PA --token "$ATOK" "$@"; }
printf '%s\n' "$SECRET" > $D/value
cred=$(alice credential store --slot web.token --value-file $D/value --description e2e | jq -r .id)
rm -f $D/value
[ "$(alice credential show $cred | jq -r .source)" = towa ] || fail "not towa-broker's: $(alice credential show $cred)"
case "${DB:-}" in
  "") grep -qa "$SECRET" $D/api.db* && fail "the value is in towa-api's database as sent" ;;
esac
f=$(alice machine create e2e --template fc --name f --credential web.token=$cred | jq -r .id)
g=$(alice machine create e2e --template gv --name g --credential web.token=$cred | jq -r .id)
h=$(alice machine create e2e --template gv --name h | jq -r .id)
running() { await "$1 running" '.observed.phase == "running"' 180 machine show $1; }
running $f; running $g; running $h
latest() { await "the node at the latest egress version" \
  '.egress.applied_version == .egress.latest_version and .egress.error == null' 60 node show n1; }
latest

in_machine() { local m=$1; shift; towa exec $m -- sh -c "$*; true" 2>/dev/null; }
for m in $f $g; do
  log "$m: the value through kanata from towa-broker"
  token=$(in_machine $m 'printenv TOKEN')
  case "$token" in tok_*) ;; *) fail "$m: TOKEN=$token";; esac
  seen=$(in_machine $m 'curl -sS -m 10 -H "authorization: Bearer $TOKEN" http://echo.test/ 2>&1')
  echo "$seen" | grep -q "Bearer $SECRET" || fail "$m: the upstream saw: $seen"
  in_machine $m 'cat /proc/1/environ /proc/self/environ | tr "\0" "\n"' | grep -q "$SECRET" \
    && fail "$m: the value is in the guest"
done
grep -qa "$SECRET" $D/api.log $D/broker.log $D/node.log $D/kanata.log $D/kanata/requests.jsonl \
  && fail "the value is in a log"
log "$h: not bound, nothing put in"
seen=$(in_machine $h 'curl -sS -m 10 -H "authorization: Bearer tok_guess" http://echo.test/ 2>&1')
echo "$seen" | grep -q "$SECRET" && fail "h: the value went out: $seen"
for m in $f $g; do grep -q "resolved.*machine=$m" $D/broker.log || fail "towa-broker did not answer for $m"; done
grep -q "machine=$h" $D/broker.log && fail "towa-broker was asked for h"

log "revoked: no longer put in at the next version"
alice credential revoke $cred >/dev/null
latest
for m in $f $g; do
  await "$m without the Credential" '.effective.secrets == {}' 30 machine egress $m
  seen=$(in_machine $m 'curl -sS -m 10 -H "authorization: Bearer $TOKEN" http://echo.test/ 2>&1')
  echo "$seen" | grep -q "$SECRET" && fail "$m: the value still went out: $seen"
  echo "$seen" | grep -q 'Bearer tok_' || fail "$m: the upstream saw: $seen"
done

log "delete"
for m in $f $g $h; do towa machine rm $m >/dev/null; done
for m in $f $g $h; do await "$m forgotten" '.forgotten == true' 120 machine show $m; done
latest
[ -z "$(ip netns list | awk '{print $1}' | grep "^$P-")" ] || fail "netns left: $(ip netns list)"
log "PASS"
