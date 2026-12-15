#!/usr/bin/env bash
# Stage 1c's completion (and 1d's, in 1d.sh), on a KVM host as root: the real towa-api, towa-node
# and towa CLI. Machines of both classes keep running across SIGKILLs of
# towa-api and of towa-node, and their states converge to what is declared.
# Env: BIN (towa-api, towa-node, towa, towa-guest-agent, initramfs.cpio.gz),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local
#      registry), DB (optional database URL; default SQLite).
set -euo pipefail
P=twe$(( $$ % 100000 )); D=/var/tmp/towa-e2e-$P
PA=$(( 20000 + $$ % 10000 )); PN=$(( PA + 10000 )); PD=$(( PA + 20000 ))
api_pid=; node_pid=
log() { echo "[$(date +%T)] $*"; }

cleanup() {
  set +e
  [ -n "$api_pid" ] && kill -9 $api_pid 2>/dev/null
  [ -n "$node_pid" ] && kill -9 $node_pid 2>/dev/null
  pkill -9 -f -- "[-]-id $P-m"
  for c in /sys/fs/cgroup/$P/$P-g*/; do echo 1 > $c/cgroup.kill; done 2>/dev/null
  sleep 1
  awk '{print $2}' /proc/mounts | grep "^$D/" | sort -r | xargs -r -n1 umount
  for d in $(dmsetup ls | awk '{print $1}' | grep "^$P-t"); do dmsetup remove --retry $d; done
  dmsetup remove --retry $P-pool 2>/dev/null
  for f in $D/meta.img $D/data.img; do for l in $(losetup -j $f | cut -d: -f1); do losetup -d $l; done; done 2>/dev/null
  for n in $(ip netns list | awk '{print $1}' | grep "^$P-"); do ip netns del $n; done
  for c in /sys/fs/cgroup/$P/*/; do rmdir $c; done 2>/dev/null; rmdir /sys/fs/cgroup/$P 2>/dev/null
  rm -rf $D
}
trap cleanup EXIT

mkdir -p $D/log
truncate -s 64M $D/meta.img; truncate -s 16G $D/data.img
meta=$(losetup -f --show $D/meta.img); data=$(losetup -f --show --direct-io=on $D/data.img)
dmsetup create $P-pool --table "0 $((16*1024*1024*2)) thin-pool $meta $data 128 0"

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
TOML
cat > $D/towa-api.toml <<TOML
listen = "127.0.0.1:$PA"
database_url = "${DB:-sqlite://$D/api.db?mode=rwc}"
resync_secs = 2
data_signing_key_file = "$D/data.key"
TOML

start_node() { setsid $BIN/towa-node $D/towa-node.toml >>$D/node.log 2>&1 < /dev/null & node_pid=$!; }
start_api() { setsid $BIN/towa-api serve $D/towa-api.toml >>$D/api.log 2>&1 < /dev/null & api_pid=$!; }
TOK=$($BIN/towa-api bootstrap $D/towa-api.toml admin 2>/dev/null)
start_node; start_api
towa() { $BIN/towa --url http://127.0.0.1:$PA --token "$TOK" "$@"; }
# Waits until `towa ARGS` printed JSON satisfies the jq filter.
await() { local what=$1 filter=$2 secs=$3; shift 3
  for _ in $(seq $(( secs * 5 ))); do
    if towa "$@" 2>/dev/null | jq -e "$filter" >/dev/null 2>&1; then return 0; fi
    sleep 0.2
  done
  echo "FAIL: timed out waiting for $what"; towa "$@" || true
  echo "--- api"; tail -20 $D/api.log; echo "--- node"; tail -20 $D/node.log; exit 1; }
for _ in $(seq 50); do curl -s http://127.0.0.1:$PA/ >/dev/null && break; sleep 0.2; done

towa node add n1 http://127.0.0.1:$PN >/dev/null
await "the node's hello" '.hello != null' 30 node show n1
towa registry allow "${REF%%/*}"
towa project create e2e >/dev/null
# Another project first, with a default user of its own: the image's alone, not the content's,
# which the next import of the same reference takes its blocks (and its user) from.
towa project create e2e-other >/dev/null
towa image import e2e-other "$REF" --name caps --user ubuntu >/dev/null
await "the other project's image" '.images[0].state == "ready"' 600 image list e2e-other
# The same reference in this project: one copy of its blocks on the node.
pool_used() { dmsetup status $P-pool | awk '{print $6}' | cut -d/ -f1; }
before=$(pool_used)
towa image import e2e "$REF" --name caps >/dev/null
await "the image" '.images[0].state == "ready"' 600 image list e2e
[ "$(towa image list e2e-other | jq -r '.images[0].digest')" = "$(towa image list e2e | jq -r '.images[0].digest')" ] \
  || { echo "FAIL: the same reference has another digest"; exit 1; }
grew=$(( $(pool_used) - before ))
[ "$grew" -lt 16 ] || { echo "FAIL: the second project's image took $grew blocks of its own"; exit 1; }
log "the same reference in another project shares its blocks (+$grew)"
[ "$(towa image list e2e-other | jq -c '.images[0] | [.user, .user_override]')" = '["ubuntu","ubuntu"]' ] \
  || { echo "FAIL: the user named at import"; towa image list e2e-other; exit 1; }
[ "$(towa image list e2e | jq -c '.images[0] | [.user, .user_override]')" = '["nobody:nogroup",null]' ] \
  || { echo "FAIL: the shared image took the other's user"; towa image list e2e; exit 1; }
towa template create e2e fc --image caps --class firecracker --memory-mib 512 --disk-gib 4 >/dev/null
towa template create e2e gv --image caps --class gvisor --memory-mib 512 --disk-gib 4 >/dev/null
f=$(towa machine create e2e --template fc --name f | jq -r .id)
g=$(towa machine create e2e --template gv --name g | jq -r .id)
running() { await "$1 running at generation $2" ".observed.phase == \"running\" and .observed.generation == $2" 120 machine show $1; }
# The machine's hostname, as the kernel, /etc/hostname and /etc/hosts have it: the one towa-api
# decided (its name here).
hostname_is() { local m=$1 want; want=$(towa machine show $m | jq -r .hostname)
  local got; got=$(towa exec $m -- sh -c 'echo $(cat /proc/sys/kernel/hostname) $(cat /etc/hostname) $(getent hosts "$(cat /proc/sys/kernel/hostname)" | cut -d" " -f1); grep -c "# towa: this machine" /etc/hosts' 2>/dev/null | tr '\n' ' ')
  [ "$got" = "$want $want 127.0.1.1 1 " ] || { echo "FAIL: $m ($2): hostname, /etc/hostname, its address, marked lines: $got (want $want)"; exit 1; }; }
running $f 1; running $g 1
hostname_is $f "first start"; hostname_is $g "first start"
# Exec without a user: the image's default, the config's here, the one named at import there.
towa template create e2e-other gv --image caps --class gvisor --memory-mib 512 --disk-gib 4 >/dev/null
u=$(towa machine create e2e-other --template gv --name u | jq -r .id)
running $u 1
hostname_is $u "first start"
[ "$(towa exec $u -- sh -c 'echo $(id -un) $HOME')" = "ubuntu /home/ubuntu" ] \
  || { echo "FAIL: exec in the image with a user: $(towa exec $u -- sh -c 'id; echo $HOME')"; exit 1; }
[ "$(towa exec $g -- id -un)" = "nobody" ] || { echo "FAIL: exec in the image without one: $(towa exec $g -- id)"; exit 1; }
log "exec runs as the image's user: ubuntu where the import named it, nobody (the config's) where not"
towa machine rm $u >/dev/null
await "u forgotten" '.forgotten == true' 120 machine show $u
for t in $(towa template list e2e-other | jq -r '.templates[].id'); do towa template rm $t >/dev/null; done
fpid() { pgrep -f -- "[-]-id $P-m" || true; }
gpid() { pgrep -f -- "[r]unsc-sandbox.*$D/" || true; }
F=$(fpid); G=$(gpid)
log "running: firecracker $F, gvisor sentry $G"
same() { [ "$(fpid)" = "$F" ] && [ "$(gpid)" = "$G" ] || { echo "FAIL: $1: machines restarted ($(fpid) $(gpid) vs $F $G)"; exit 1; }; }

log "SIGKILL towa-api"
kill -9 $api_pid; wait $api_pid 2>/dev/null || true; same "after towa-api died"
start_api; sleep 5; running $f 1; running $g 1; same "after towa-api came back"

log "SIGKILL towa-node"
kill -9 $node_pid; wait $node_pid 2>/dev/null || true; same "after towa-node died"
# A change while the node is away: accepted, done when it is back.
towa machine stop $f >/dev/null
start_node
await "f stopped" '.observed.phase == "stopped" and .observed.generation == 2' 120 machine show $f
running $g 1
[ "$(gpid)" = "$G" ] || { echo "FAIL: g restarted with towa-node"; exit 1; }

log "SIGKILL both"
towa machine start $f >/dev/null; running $f 3; F=$(fpid)
kill -9 $api_pid $node_pid; wait 2>/dev/null || true; same "after both died"
start_node; start_api; sleep 5
running $f 3; running $g 1; same "after both came back"
hostname_is $f "started again"; hostname_is $g "kept across restarts of towa-node"
log "hostnames: the machines' names, after a start again too"

# Stage 1d: terminals, files, exec, Leases.
. "$(dirname "$0")/1d.sh"

log "idle"
# A quiet session stays up: nothing (a request timeout, say) ends it.
ended() { grep -c "node session ended" $D/api.log || true; }
before=$(ended)
# towa-node went down twice with towa-api up: the line is there to count.
[ "$before" -ge 1 ] || { echo "FAIL: no session end was logged"; exit 1; }
sleep 40
[ "$(ended)" = "$before" ] || { echo "FAIL: the node session ended while idle"; grep "node session ended" $D/api.log | tail -3; exit 1; }

log "delete"
towa machine rm $f >/dev/null; towa machine rm $g >/dev/null
await "f forgotten" '.forgotten == true' 120 machine show $f
await "g forgotten" '.forgotten == true' 120 machine show $g
[ -z "$(fpid)$(gpid)" ] || { echo "FAIL: machines still run"; exit 1; }
img=$(towa image list e2e | jq -r '.images[0].id')
# Templates use the image: it cannot go before them.
towa image rm $img >/dev/null 2>&1 && { echo "FAIL: an image in use was deleted"; exit 1; }
for t in $(towa template list e2e | jq -r '.templates[].id'); do towa template rm $t; done
towa image rm $img >/dev/null
await "the image deleted" '.state == "deleted"' 60 image show $img
# The other project's image still holds the blocks, and lets them go with it.
[ "$(pool_used)" -gt 16 ] || { echo "FAIL: the blocks went with the first image"; exit 1; }
other=$(towa image list e2e-other | jq -r '.images[0].id')
towa image rm $other >/dev/null
await "the other image deleted" '.state == "deleted"' 60 image show $other
used=$(pool_used)
[ "$used" = 0 ] || { echo "FAIL: the pool holds $used blocks"; exit 1; }
towa events | jq -r '.events[].kind' | sort | uniq -c | sort -rn | head -20
log "PASS"
