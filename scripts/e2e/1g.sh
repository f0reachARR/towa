#!/usr/bin/env bash
# Stage 1g's completion, on a KVM host as root, through the API only: the real towa-api,
# towa-node, kanata and the towa CLI, with machines of both classes going out through kanata.
#
# - An image committed from a stopped machine gives machines with the disk, but a new
#   machine-id, new SSH host keys and their own egress identity: kanata takes them as
#   themselves, with placeholders of their own, and the original's placeholder (left in a file)
#   is not replaced for them.
# - A tag moved by a commit: a template that follows it gives the next machine the new image.
# - An image a Firecracker guest wrote is refused for gVisor.
#
# Env: BIN (towa-api, towa-node, towa, towa-guest-agent, initramfs.cpio.gz, kanata),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local registry; its
#      net:test sibling has curl and ssh-keygen), DB (optional database URL; default SQLite).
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
disk_gib = 64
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

running() { await "$1 running" '.observed.phase == "running" and .observed.generation == .generation' 180 machine show $1; }
stopped() { await "$1 stopped" '.observed.phase == "stopped" and .observed.generation == .generation' 180 machine show $1; }
in_machine() { local m=$1; shift; towa exec $m -- sh -c "$*; true" 2>/dev/null; }
# The machine's hostname, as the kernel, /etc/hostname and /etc/hosts have it: the one towa-api
# decided (its name here).
hostname_is() { local m=$1 want; want=$(towa machine show $m | jq -r .hostname)
  local got; got=$(towa exec $m -- sh -c 'echo $(cat /proc/sys/kernel/hostname) $(cat /etc/hostname) $(getent hosts "$(cat /proc/sys/kernel/hostname)" | cut -d" " -f1); grep -c "# towa: this machine" /etc/hosts' 2>/dev/null | tr '\n' ' ')
  [ "$got" = "$want $want 127.0.1.1 1 " ] || { echo "FAIL: $m ($2): hostname, /etc/hostname, its address, marked lines: $got (want $want)"; exit 1; }; }
latest() { await "the node at the latest egress version" \
  '.egress.applied_version == .egress.latest_version and .egress.error == null' 60 node show n1; }

f=$(towa machine create e2e --template fc --name f --credential web.token=$cred | jq -r .id)
g=$(towa machine create e2e --template gv --name g --credential web.token=$cred | jq -r .id)
running $f; running $g; latest
declare -A MID TOKEN
for m in $f $g; do
  log "$m: what a machine leaves on its disk"
  in_machine $m "[ -s /etc/machine-id ] || echo 0123456789abcdef0123456789abcdef > /etc/machine-id; \
    mkdir -p /etc/ssh && echo old-key > /etc/ssh/ssh_host_test_key; \
    printenv TOKEN > /root/token; echo kept > /root/made-in-src; sync" >/dev/null
  MID[$m]=$(in_machine $m 'cat /etc/machine-id')
  TOKEN[$m]=$(in_machine $m 'printenv TOKEN')
  case "${TOKEN[$m]}" in tok_*) ;; *) fail "$m: TOKEN=${TOKEN[$m]}";; esac
  towa machine stop $m >/dev/null
done
stopped $f; stopped $g

log "commit, with a tag each"
f1=$(towa machine commit $f --name f-1 --tag fx | jq -r .image.id)
# The machine stays as it is until the image is ready.
if towa machine start $f > $D/start.out 2>&1; then
  [ "$(towa image show $f1 | jq -r .state)" = ready ] || fail "f started while committing"
  towa machine stop $f >/dev/null; stopped $f
else
  grep -q committed $D/start.out || fail "f: $(cat $D/start.out)"
fi
g1=$(towa machine commit $g --name g-1 --tag gx | jq -r .image.id)
await "f-1 ready" '.state == "ready"' 120 image show $f1
await "g-1 ready" '.state == "ready"' 120 image show $g1
[ "$(towa image show $f1 | jq -r .guest_written)" = true ] || fail "f-1 is not marked as written by its guest"
[ "$(towa image show $g1 | jq -r .guest_written)" = false ] || fail "g-1 is marked as written by its guest"
[ "$(towa image show $f1 | jq -r .source_machine)" = $f ] || fail "f-1's source"
towa image tags e2e | jq -e '[.tags[].tag] == ["fx", "gx"]' >/dev/null || fail "tags: $(towa image tags e2e)"

log "templates that follow the tags; gVisor refuses what a Firecracker guest wrote"
towa template create e2e fc-child --image-tag fx --class firecracker --memory-mib 512 --disk-gib 6 --network egress >/dev/null
towa template create e2e gv-child --image-tag gx --class gvisor --memory-mib 512 --disk-gib 6 --network egress >/dev/null
towa template create e2e cross-fc --image-tag gx --class firecracker --memory-mib 512 --disk-gib 6 --network egress >/dev/null
towa template create e2e cross-gv --image f-1 --class gvisor --memory-mib 512 --disk-gib 6 --network egress > $D/cross.out 2>&1 \
  && fail "a gVisor template on f-1 was taken"
grep -q UNSUPPORTED $D/cross.out || fail "no UNSUPPORTED: $(cat $D/cross.out)"

fc1=$(towa machine create e2e --template fc-child --name fc1 --credential web.token=$cred | jq -r .id)
gv1=$(towa machine create e2e --template gv-child --name gv1 --credential web.token=$cred | jq -r .id)
xf1=$(towa machine create e2e --template cross-fc --name xf1 --credential web.token=$cred | jq -r .id)
running $fc1; running $gv1; running $xf1; latest
declare -A SRC=([$fc1]=$f [$gv1]=$g [$xf1]=$g)
for m in $fc1 $gv1 $xf1; do
  src=${SRC[$m]}
  log "$m (from $src): the disk, but its own identity"
  [ "$(in_machine $m 'cat /root/made-in-src')" = kept ] || fail "$m: the source's file is not there"
  mid=$(in_machine $m 'cat /etc/machine-id')
  [ ${#mid} = 32 ] && [ "$mid" != "${MID[$src]}" ] || fail "$m: machine-id $mid (the source's: ${MID[$src]})"
  keys=$(in_machine $m 'cat /etc/ssh/ssh_host_test_key 2>&1; ls /etc/ssh')
  echo "$keys" | grep -q old-key && fail "$m: the source's host key: $keys"
  echo "$keys" | grep -q ssh_host_ed25519_key || fail "$m: no new host keys: $keys"
  who=$(in_machine $m 'curl -sS -m 10 https://proxy.internal/v1/whoami')
  echo "$who" | grep -q "$m" || fail "$m: kanata took it as: $who"
  tok=$(in_machine $m 'printenv TOKEN')
  case "$tok" in tok_*) ;; *) fail "$m: TOKEN=$tok";; esac
  [ "$tok" != "${TOKEN[$src]}" ] || fail "$m: the source's placeholder"
  [ -z "$(in_machine $m "grep -rl '${TOKEN[$src]}' /run 2>/dev/null")" ] || fail "$m: the source's placeholder under /run"
  seen=$(in_machine $m 'curl -sS -m 10 -H "authorization: Bearer $TOKEN" http://echo.test/')
  echo "$seen" | grep -q "Bearer $SECRET" || fail "$m: its own placeholder was not replaced: $seen"
  seen=$(in_machine $m 'curl -sS -m 10 -H "authorization: Bearer $(cat /root/token)" http://echo.test/')
  echo "$seen" | grep -q "$SECRET" && fail "$m: the source's placeholder was replaced: $seen"
  hostname_is $m "made from $src's image"
  kb=$(in_machine $m 'df -k --output=size / | tail -1')
  [ "$kb" -gt $(( 5 * 1024 * 1024 )) ] || fail "$m: the root filesystem is $kb KiB"
done

log "the source is still itself"
towa machine start $f >/dev/null; running $f
[ "$(in_machine $f 'cat /etc/machine-id')" = "${MID[$f]}" ] || fail "f's machine-id changed"

log "a second commit moves the tag; the next machine takes the new image, the first keeps its own"
in_machine $f 'echo second > /root/second; sync' >/dev/null
towa machine stop $f >/dev/null; stopped $f
f2=$(towa machine commit $f --name f-2 --tag fx | jq -r .image.id)
await "f-2 ready" '.state == "ready"' 120 image show $f2
await "fx moved" ".tags[] | select(.tag == \"fx\") | .image == \"$f2\"" 30 image tags e2e
fc2=$(towa machine create e2e --template fc-child --name fc2 --credential web.token=$cred | jq -r .id)
[ "$(towa machine show $fc2 | jq -r .image)" = "$f2" ] || fail "fc2 is not on f-2"
[ "$(towa machine show $fc1 | jq -r .image)" = "$f1" ] || fail "fc1 moved"
running $fc2
[ "$(in_machine $fc2 'cat /root/second')" = second ] || fail "fc2 lacks what f wrote before the second commit"
[ "$(in_machine $fc1 'cat /root/second 2>/dev/null')" = "" ] || fail "fc1 has what f wrote after its image"

log "delete; an image goes once nothing uses it"
for m in $f $g $fc1 $gv1 $xf1 $fc2; do towa machine rm $m >/dev/null; done
for m in $f $g $fc1 $gv1 $xf1 $fc2; do await "$m forgotten" '.forgotten == true' 120 machine show $m; done
towa image rm $f2 > $D/rm.out 2>&1 && fail "f-2 went while the tag names it"
towa image untag e2e fx >/dev/null
# f-1: no tag, and the template that followed fx does not hold it.
towa image rm $f1 >/dev/null
await "f-1 deleted" '.state == "deleted"' 60 image show $f1
[ -z "$(ip netns list | awk '{print $1}' | grep "^$P-")" ] || fail "netns left: $(ip netns list)"
towa events | jq -r '.events[].kind' | sort | uniq -c | sort -rn | head -20
log "PASS"
