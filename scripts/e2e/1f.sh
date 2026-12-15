#!/usr/bin/env bash
# Stage 1f's completion, on a KVM host as root, through the API only: the real towa-api,
# towa-node, kanata and the towa CLI, with machines of both classes going out through kanata.
#
# - Across a suspend and a restore, tmux and a development server keep running, and a process
#   started before keeps going out with the same placeholder (the upstream gets the real value).
# - towa-node restarted while the machines are suspended: they are restored all the same.
# - A machine left idle with no lease is suspended by itself; one with a lease is not.
#
# Env: BIN (towa-api, towa-node, towa, towa-guest-agent, initramfs.cpio.gz, kanata),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local registry; its
#      net:test sibling has curl, tmux and python3), DB (optional database URL; default SQLite).
set -euo pipefail
P=twe$(( $$ % 100000 )); D=/var/tmp/towa-e2e-$P
PA=$(( 20000 + $$ % 10000 )); PN=$(( PA + 10000 )); PD=$(( PA + 20000 ))
# kanata's listeners and the upstream, apart for each run.
KB=$(( 1700 + $$ % 100 )); PU=$(( 50000 + $$ % 10000 ))
SECRET=real-secret-$$-4242
api_pid=; node_pid=; kanata_pid=; up_pid=
log() { echo "[$(date +%T)] $*"; }

cleanup() {
  set +e
  for p in $api_pid $node_pid $kanata_pid $up_pid; do kill -9 $p 2>/dev/null; done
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
[secrets]
env_refs = ["KANATA_SECRET_"]
[log]
file = "$D/kanata/requests.jsonl"
TOML
KANATA_SECRET_TOKEN=$SECRET setsid $BIN/kanata run -s $D/kanata/kanata.toml >$D/kanata.log 2>&1 < /dev/null & kanata_pid=$!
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
snapshot_editor = "$FC_BIN/snapshot-editor"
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
env_refs = ["KANATA_SECRET_"]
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
fail() { echo "FAIL: $*"; echo "--- node"; tail -20 $D/node.log; echo "--- kanata"; tail -20 $D/kanata.log; exit 1; }
for _ in $(seq 50); do curl -s http://127.0.0.1:$PA/ >/dev/null && break; sleep 0.2; done

towa node add n1 http://127.0.0.1:$PN >/dev/null
await "the node's hello with egress" '.hello.capabilities | index("egress") != null' 30 node show n1
NET=${REF/\/caps:/\/net:}
towa registry allow "${NET%%/*}"
towa project create e2e >/dev/null
towa image import e2e "$NET" --name net >/dev/null
await "the image" '.images[0].state == "ready"' 600 image list e2e

log "egress resources from files, checked with kanata's library"
echo '{"type": "env"}' > $D/env.json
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
towa egress put secret-sources env $D/env.json >/dev/null
towa egress put rulesets web $D/web.toml >/dev/null
towa egress put profiles web $D/profile.json >/dev/null
echo '{"rulesets": ["nope"]}' > $D/bad.json
towa egress put profiles bad $D/bad.json > $D/bad.out 2>&1 && fail "a profile with a missing ruleset was taken"
grep -q EGRESS_INVALID $D/bad.out || fail "no EGRESS_INVALID: $(cat $D/bad.out)"
towa project default-profile e2e web >/dev/null
towa template create e2e fc --image net --class firecracker --memory-mib 512 --disk-gib 4 --network egress >/dev/null
towa template create e2e gv --image net --class gvisor --memory-mib 512 --disk-gib 4 --network egress >/dev/null
me=$(towa whoami | jq -r .authority)
cred=$(towa credential create --owner $me --source env --ref KANATA_SECRET_TOKEN --slot web.token | jq -r .id)

f=$(towa machine create e2e --template fc --name f --credential web.token=$cred | jq -r .id)
g=$(towa machine create e2e --template gv --name g --credential web.token=$cred | jq -r .id)
running() { await "$1 running" '.observed.phase == "running"' 180 machine show $1; }
running $f; running $g
latest() { await "the node at the latest egress version" \
  '.egress.applied_version == .egress.latest_version and .egress.error == null' 60 node show n1; }
latest

in_machine() { local m=$1; shift; towa exec $m -- sh -c "$*; true" 2>/dev/null; }
# The machine's hostname, as the kernel, /etc/hostname and /etc/hosts have it: the one towa-api
# decided (its name here).
hostname_is() { local m=$1 want; want=$(towa machine show $m | jq -r .hostname)
  local got; got=$(towa exec $m -- sh -c 'echo $(cat /proc/sys/kernel/hostname) $(cat /etc/hostname) $(getent hosts "$(cat /proc/sys/kernel/hostname)" | cut -d" " -f1); grep -c "# towa: this machine" /etc/hosts' 2>/dev/null | tr '\n' ' ')
  [ "$got" = "$want $want 127.0.1.1 1 " ] || { echo "FAIL: $m ($2): hostname, /etc/hostname, its address, marked lines: $got (want $want)"; exit 1; }; }
declare -A PIDS
for m in $f $g; do
  log "$m: tmux, a development server and a process that goes out"
  in_machine $m "tmux new-session -d -s dev 'python3 -m http.server 8000'; \
    setsid -f sh -c 'echo \$\$ > /tmp/loop.pid; while true; do curl -sS -m 5 -H \"authorization: Bearer \$TOKEN\" http://echo.test/ > /tmp/seen.new 2>&1 && mv /tmp/seen.new /tmp/seen; sleep 1; done' </dev/null >/dev/null 2>&1" >/dev/null
  for _ in $(seq 50); do
    pids=$(in_machine $m "echo \$(tmux display -p -t dev '#{pid}') \$(tmux list-panes -t dev -F '#{pane_pid}') \$(cat /tmp/loop.pid 2>/dev/null)")
    [ "$(echo $pids | wc -w)" -ge 3 ] && break; sleep 0.2
  done
  [ "$(echo $pids | wc -w)" -ge 3 ] || fail "$m: pids $pids"
  PIDS[$m]=$pids
  seen=
  for _ in $(seq 50); do seen=$(in_machine $m 'cat /tmp/seen 2>/dev/null'); [ -n "$seen" ] && break; sleep 0.2; done
  echo "$seen" | grep -q "Bearer $SECRET" || fail "$m: before: the upstream saw: $seen"
done

log "suspend"
towa machine suspend $f >/dev/null; towa machine suspend $g >/dev/null
for m in $f $g; do await "$m suspended" '.observed.phase == "suspended" and .observed.generation == .generation' 180 machine show $m; done
towa exec $f -- true >/dev/null 2>&1 && fail "f: an exec reached a suspended machine"

log "towa-node restarted while they are suspended"
kill -9 $node_pid; sleep 1; start_node
await "the node back" '.hello != null' 30 node show n1
sleep 3

log "restore"
towa machine start $f >/dev/null; towa machine start $g >/dev/null
for m in $f $g; do
  await "$m restored" '.observed.phase == "running" and .observed.generation == .generation and .last_restore.cold_boot == false' 180 machine show $m
done
for m in $f $g; do
  hostname_is $m "restored"
  alive=$(in_machine $m "for p in ${PIDS[$m]}; do kill -0 \$p && echo alive; done" | grep -c alive)
  [ "$alive" = "$(echo ${PIDS[$m]} | wc -w)" ] || fail "$m: processes went (${PIDS[$m]}: $alive alive)"
  [ "$(in_machine $m 'tmux has-session -t dev && echo yes')" = yes ] || fail "$m: the tmux session went"
  code=$(in_machine $m "curl -s -o /dev/null -w '%{http_code}' -m 5 http://127.0.0.1:8000/")
  [ "$code" = 200 ] || fail "$m: the development server answered $code"
  in_machine $m 'rm -f /tmp/seen' >/dev/null
  seen=
  for _ in $(seq 50); do seen=$(in_machine $m 'cat /tmp/seen 2>/dev/null'); [ -n "$seen" ] && break; sleep 0.2; done
  echo "$seen" | grep -q "Bearer $SECRET" || fail "$m: after the restore the upstream saw: $seen"
  skew=$(( $(in_machine $m 'date +%s') - $(date +%s) ))
  [ ${skew#-} -le 2 ] || fail "$m: the clock is ${skew}s off"
done
towa events --project e2e | jq -e '[.events[] | select(.kind == "machine.restored")] | length >= 2' >/dev/null \
  || fail "no machine.restored events"

log "idle: f with no lease is suspended by itself, g holds a lease"
towa lease create $g --ttl-secs 600 >/dev/null
towa machine set-suspend $f --idle-suspend-secs 60 >/dev/null
towa machine set-suspend $g --idle-suspend-secs 60 >/dev/null
await "f suspended for being idle" '.observed.phase == "suspended"' 120 machine show $f
towa events --project e2e | jq -e "[.events[] | select(.kind == \"machine.auto_suspended\" and .subject == \"$f\")] | length == 1" >/dev/null \
  || fail "no machine.auto_suspended for f"
[ "$(towa machine show $g | jq -r .desired_state)" = running ] || fail "g was suspended under a lease"

log "delete (one of them suspended)"
towa machine rm $f >/dev/null; towa machine rm $g >/dev/null
await "f forgotten" '.forgotten == true' 120 machine show $f
await "g forgotten" '.forgotten == true' 120 machine show $g
left=$(find $D/jail/suspended $D/gvisor/suspended -mindepth 1 2>/dev/null)
[ -z "$left" ] || fail "images left: $left"
[ -z "$(ip netns list | awk '{print $1}' | grep "^$P-")" ] || fail "netns left: $(ip netns list)"
towa events | jq -r '.events[].kind' | sort | uniq -c | sort -rn | head -20
log "PASS"
