#!/usr/bin/env bash
# The towa image's entrypoint (docs/docker.md), under tini. Prepares the host side in the
# container (cgroups, loop devices, the dm-thin pool), writes the settings from TOWA_*
# variables, makes the keys and the operator on the first start, and runs kanata, towa-api,
# towa-node, towa-broker and towa-mcp. When one of them ends, or on SIGTERM, it stops the others,
# kills the machines, takes the pool down and exits.
set -euo pipefail

V=/var/lib/towa
RUN=/run/towa
BIN=/opt/towa/bin
MARK="# Written by the entrypoint at each start from TOWA_* variables. Delete this line to keep your own edits."

PREFIX=${TOWA_PREFIX:-towa}
POOL=${TOWA_POOL:-$PREFIX-pool}
POOL_GIB=${TOWA_POOL_SIZE_GIB:-32}
POOL_META_MIB=${TOWA_POOL_META_MIB:-128}
DB_URL=${TOWA_DATABASE_URL:-sqlite://$V/api/towa.db?mode=rwc}
DATA_ENDPOINT=${TOWA_DATA_ENDPOINT:-http://127.0.0.1:7441}
# The data plane listens on the endpoint's port, so that the one address works both from the
# host (published at the same port) and from inside the container (`docker exec ... towa exec`).
DATA_PORT=${DATA_ENDPOINT#*://}; DATA_PORT=${DATA_PORT%%/*}; DATA_PORT=${DATA_PORT##*:}
ADMIN=${TOWA_ADMIN_NAME:-admin}
NODE=${TOWA_NODE_NAME:-n1}
KERNEL=${TOWA_KERNEL:-/opt/towa/guest/kernel/vmlinux}
LINK_PREFIX=${TOWA_LINK_PREFIX:-tw}
# towa-api listens on the loopback only (no TLS yet); socat takes 0.0.0.0:7400 to it.
API_INNER=127.0.0.1:17400
# kanata's listeners: HTTP, HTTPS, transparent, DNS.
KPORTS=(15080 15443 15000 15353)

export DM_DISABLE_UDEV=1   # no udev in the container: libdevmapper makes /dev/mapper nodes itself
export NO_COLOR=1          # plain logs

log() { echo "[entrypoint] $*"; }
die() { echo "[entrypoint] error: $*" >&2; exit 1; }
on() { case "${1,,}" in 1 | true | yes | on) return 0 ;; *) return 1 ;; esac; }
# A TOML basic string.
q() { local s=${1//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }
# A TOML array of strings from a comma-separated list.
qlist() { local IFS=, out="" x; for x in $1; do x=${x# }; x=${x% }; [ -n "$x" ] && out+="${out:+, }$(q "$x")"; done; printf '[%s]' "$out"; }
# Writes stdin to $1 unless the operator took the file over (its first line is not $MARK).
settings() {
  local f=$1 body; body=$(cat)
  if [ -f "$f" ] && [ "$(head -n1 "$f")" != "$MARK" ]; then
    log "$f: kept (edited by the operator)"; return
  fi
  (umask 077; printf '%s\n%s\n' "$MARK" "$body" > "$f.tmp") && mv "$f.tmp" "$f"
}

# ---- the container as a host ------------------------------------------------------------------

# cgroup v2: towa-node enables memory, cpu and pids for the machines' cgroups, which a cgroup with
# processes of its own cannot (the no-internal-process rule). Everything here moves to a leaf.
setup_cgroups() {
  local cg=/sys/fs/cgroup c p
  [ -f $cg/cgroup.controllers ] || die "no cgroup v2 at $cg (the host needs cgroup v2; run with --cgroupns=private)"
  for c in memory cpu pids; do
    grep -qw $c $cg/cgroup.controllers || die "the $c cgroup controller is not available in the container"
  done
  mkdir -p $cg/init
  for _ in 1 2 3; do
    for p in $(cat $cg/cgroup.procs); do echo "$p" > $cg/init/cgroup.procs 2>/dev/null || true; done
  done
  echo "+memory +cpu +pids" > $cg/cgroup.subtree_control \
    || die "cannot enable cgroup controllers (is the container privileged with its own cgroup namespace?)"
}

# A privileged container's /dev is a copy made at its start: loop devices the host makes later
# have no node here. Nodes for the first 256 and 64 past the highest the host has.
loop_nodes() {
  local hi=255 n
  for n in /sys/block/loop*; do [ -e "$n" ] || continue; n=${n##*loop}; [ "$n" -gt "$hi" ] && hi=$n; done
  for n in $(seq 0 $((hi + 64))); do [ -e /dev/loop$n ] || mknod -m 0660 /dev/loop$n b 7 "$n"; done
}

# The loop devices whose backing file is $1, by its device and inode as the kernel keeps them.
loops_of() {
  local id; id="$(stat -c '%Hd:%Ld %i' "$1")"
  losetup -nl -O NAME,BACK-MAJ:MIN,BACK-INO 2>/dev/null | awk -v id="$id" '$2 " " $3 == id { print $1 }'
}

# The dm devices whose table is a thin device of the pool with major:minor $1.
thins_of() {
  dmsetup table 2>/dev/null | awk -v pool="$1" '$4 == "thin" && $5 == pool { sub(":$", "", $1); print $1 }'
}

pool_majmin() { dmsetup info -c --noheadings -o major,minor "$POOL" 2>/dev/null | tr -d ' ' | tr , :; }

# Takes the pool down: its thin devices first, then the pool, then the loops of this volume.
# Only a pool this entrypoint set up (or found to be this volume's).
POOL_OURS=0
pool_down() {
  local mm d f l
  [ $POOL_OURS = 1 ] || return 0
  if dmsetup info "$POOL" >/dev/null 2>&1; then
    mm=$(pool_majmin)
    for d in $(thins_of "$mm"); do dmsetup remove --retry "$d" || log "dmsetup remove $d failed"; done
    dmsetup remove --retry "$POOL" || log "dmsetup remove $POOL failed"
  fi
  for f in $V/pool/meta.img $V/pool/data.img; do
    [ -f "$f" ] || continue
    for l in $(loops_of "$f"); do losetup -d "$l" || log "losetup -d $l failed"; done
  done
}

# The dm-thin pool on two files of the volume (64 KiB blocks). After an unclean stop the host
# still has the pool and its loops (device-mapper and loop devices are not namespaced): they are
# taken down and set up again from the same files, whose metadata keeps the machines' disks.
pool_up() {
  local meta=$V/pool/meta.img data=$V/pool/data.img want have m d mine devs l
  mkdir -p $V/pool
  [ -f $meta ] || truncate -s "${POOL_META_MIB}M" $meta
  want=$((POOL_GIB * 1024 * 1024 * 1024)); have=$(stat -c %s $data 2>/dev/null || echo 0)
  [ "$have" -ge "$want" ] || truncate -s "$want" $data   # grows only; the pool takes the new size
  if dmsetup info "$POOL" >/dev/null 2>&1; then
    # Ours only if its metadata and data devices are loops of these files.
    mine=" $(for l in $(loops_of $meta) $(loops_of $data); do lsblk -dno MAJ:MIN "$l"; done | tr -d ' ' | tr '\n' ' ')"
    devs=$(dmsetup table "$POOL" | awk '$3 == "thin-pool" { print $4, $5 }')
    [ -n "$devs" ] || die "$POOL exists on the host and is not a thin pool: set TOWA_PREFIX (or TOWA_POOL)"
    for l in $devs; do
      case "$mine" in *" $l "*) ;; *) die "a device-mapper device named $POOL exists on the host and is not this volume's pool: set TOWA_PREFIX (or TOWA_POOL) to a name of its own" ;; esac
    done
    # The volume's lock is ours, so no container runs on it; still, never take down a disk in use.
    for l in $(thins_of "$(pool_majmin)"); do
      [ "$(dmsetup info -c --noheadings -o open "$l" | tr -d ' ')" = 0 ] \
        || die "$l, a disk of this volume's pool, is open: is another container running on this volume?"
    done
    log "the pool $POOL is left from an unclean stop: setting it up again"
  fi
  POOL_OURS=1
  pool_down
  m=$(losetup -f --show $meta) || die "losetup $meta (is the loop module loaded on the host?)"
  d=$(losetup -f --show --direct-io=on $data) || die "losetup $data"
  dmsetup create "$POOL" --table "0 $(( $(stat -c %s $data) / 512 )) thin-pool $m $d 128 0" \
    || die "dmsetup create $POOL (is dm_thin_pool loaded on the host? modprobe dm_thin_pool)"
  log "pool $POOL: $(( $(stat -c %s $data) >> 30 )) GiB on $d, metadata on $m"
}

# ---- settings ---------------------------------------------------------------------------------

FIRECRACKER=0; GVISOR=0; EGRESS=0; BROKER=0; MCP=0
features() {
  case "${TOWA_FIRECRACKER:-auto}" in
    auto) [ -c /dev/kvm ] && [ -f "$KERNEL" ] && FIRECRACKER=1 ;;
    *) on "$TOWA_FIRECRACKER" && FIRECRACKER=1 ;;
  esac
  if [ $FIRECRACKER = 1 ]; then
    [ -c /dev/kvm ] || die "TOWA_FIRECRACKER is on but /dev/kvm is missing"
    [ -f "$KERNEL" ] || die "TOWA_FIRECRACKER is on but there is no kernel at $KERNEL (TOWA_KERNEL)"
  elif [ ! -f "$KERNEL" ]; then
    log "no guest kernel at $KERNEL: Firecracker is off"
  elif [ ! -c /dev/kvm ]; then
    log "no /dev/kvm: Firecracker is off"
  fi
  on "${TOWA_GVISOR:-1}" && GVISOR=1
  [ $FIRECRACKER = 1 ] || [ $GVISOR = 1 ] || die "neither Firecracker nor gVisor is on"
  on "${TOWA_EGRESS:-1}" && EGRESS=1
  on "${TOWA_BROKER:-1}" && BROKER=1
  on "${TOWA_MCP:-1}" && MCP=1
  return 0
}

# The guest files, on the volume: Firecracker's jails hard-link them, so they must be on the
# jails' filesystem. Copied anew (a new inode) only when they changed.
guest_files() {
  local src dst
  mkdir -p $V/guest
  for src in /opt/towa/guest/initramfs.cpio.gz /opt/towa/guest/towa-guest-agent "$KERNEL"; do
    dst=$V/guest/${src##*/}
    [ "$src" = "$KERNEL" ] && dst=$V/guest/vmlinux
    [ -f "$src" ] || continue
    cmp -s "$src" "$dst" || { cp "$src" "$dst.tmp" && mv "$dst.tmp" "$dst"; }
  done
}

keys() {
  mkdir -p $V/keys; chmod 0700 $V/keys
  [ -f $V/keys/data.key ] || $BIN/towa-api keygen $V/keys/data.key > $V/keys/data.pub
  [ -f $V/keys/credential.key ] || $BIN/towa-api credential-keygen $V/keys/credential.key >/dev/null
  [ -s $V/keys/data.pub ] || die "$V/keys/data.pub is missing: delete $V/keys/data.key to make a new pair"
}

write_settings() {
  local mem vcpus
  mkdir -p $V/etc $V/api $V/node $V/kanata $V/jail $V/gvisor $V/log/machines $RUN
  vcpus=${TOWA_CAPACITY_VCPUS:-$(nproc)}
  mem=${TOWA_CAPACITY_MEMORY_MIB:-$(( $(awk '/^MemTotal:/ {print $2}' /proc/meminfo) / 1024 / 2 ))}

  [ $EGRESS = 0 ] || settings $V/etc/kanata.toml <<EOF
state_dir = "$V/kanata/state"
mode = "managed"
internal_host = "proxy.internal"
[listen]
http = ["0.0.0.0:${KPORTS[0]}"]
https = ["0.0.0.0:${KPORTS[1]}"]
transparent = ["0.0.0.0:${KPORTS[2]}"]
interception = "redirect"
[admin]
socket = "$RUN/kanata.sock"
[dns]
mode = "fake-ip"
listen = ["0.0.0.0:${KPORTS[3]}"]
[private]
allow = $(qlist "${TOWA_KANATA_PRIVATE_ALLOW:-}")
own = ["10.77.0.0/16"]
[upstream]
connect_to = $(qlist "${TOWA_KANATA_CONNECT_TO:-}")
EOF

  {
    cat <<EOF
listen = "$API_INNER"
database_url = $(q "$DB_URL")
data_signing_key_file = "$V/keys/data.key"
[egress]
dns_mode = "fake-ip"
interception = true
[webhooks]
allow_private = $(on "${TOWA_WEBHOOKS_ALLOW_PRIVATE:-0}" && echo true || echo false)
[logins]
allow_http = $(on "${TOWA_LOGINS_ALLOW_HTTP:-0}" && echo true || echo false)
EOF
    if [ $BROKER = 1 ]; then
      printf '[broker]\nsource = %s\nkey_files = ["%s"]\n' "$(q "${TOWA_BROKER_SOURCE:-towa}")" "$V/keys/credential.key"
      [ -z "${TOWA_MACHINE_TOKEN_SLOT:-}" ] || echo "machine_token_slot = $(q "$TOWA_MACHINE_TOKEN_SLOT")"
    fi
    if [ -n "${TOWA_SOURCE_API_LISTEN:-}" ]; then
      printf '[source_api]\nlisten = %s\n' "$(q "$TOWA_SOURCE_API_LISTEN")"
      [ -z "${TOWA_SOURCE_API_TLS_CERT:-}" ] || printf '[source_api.tls]\ncert = %s\nkey = %s\nclient_ca = %s\n' \
        "$(q "$TOWA_SOURCE_API_TLS_CERT")" "$(q "${TOWA_SOURCE_API_TLS_KEY:-}")" "$(q "${TOWA_SOURCE_API_TLS_CLIENT_CA:-}")"
    fi
  } | settings $V/etc/towa-api.toml

  {
    cat <<EOF
state_dir = "$V/node"
listen = "127.0.0.1:7440"
data_listen = "0.0.0.0:$DATA_PORT"
data_endpoint = $(q "$DATA_ENDPOINT")
data_public_keys = [$(q "$(cat $V/keys/data.pub)")]
prefix = $(q "$PREFIX")
[capacity]
vcpus = $vcpus
vcpu_ratio = ${TOWA_CAPACITY_VCPU_RATIO:-1.0}
memory_mib = $mem
disk_gib = ${TOWA_CAPACITY_DISK_GIB:-$POOL_GIB}
machines = ${TOWA_CAPACITY_MACHINES:-16}
[thin]
pool = $(q "$POOL")
min_free_percent = ${TOWA_POOL_MIN_FREE_PERCENT:-10}
EOF
    [ $FIRECRACKER = 0 ] || cat <<EOF
[firecracker]
firecracker = "$BIN/firecracker"
jailer = "$BIN/jailer"
snapshot_editor = "$BIN/snapshot-editor"
kernel = "$V/guest/vmlinux"
initramfs = "$V/guest/initramfs.cpio.gz"
chroot_base = "$V/jail"
log_dir = "$V/log/machines"
uid_base = ${TOWA_UID_BASE:-100000}
EOF
    [ $GVISOR = 0 ] || cat <<EOF
[gvisor]
runsc = "$BIN/runsc"
agent = "$V/guest/towa-guest-agent"
base_dir = "$V/gvisor"
log_dir = "$V/log/machines"
EOF
    [ $EGRESS = 0 ] || cat <<EOF
[egress]
kanata_socket = "$RUN/kanata.sock"
kanata_ca = "$V/kanata/state/ca.pem"
kanata = "$BIN/kanata"
kanata_settings = "$V/etc/kanata.toml"
kanata_ports = [${KPORTS[0]}, ${KPORTS[1]}, ${KPORTS[2]}, ${KPORTS[3]}]
internal_host = "proxy.internal"
link_prefix = $(q "$LINK_PREFIX")
EOF
  } | settings $V/etc/towa-node.toml

  [ $BROKER = 0 ] || settings $V/etc/towa-broker.toml <<EOF
listen = "unix:$RUN/broker.sock"
database_url = $(q "$DB_URL")
[broker]
source = $(q "${TOWA_BROKER_SOURCE:-towa}")
key_files = ["$V/keys/credential.key"]
EOF

  [ $MCP = 0 ] || settings $V/etc/towa-mcp.toml <<EOF
listen = "0.0.0.0:8090"
api_url = "http://$API_INNER"
allowed_hosts = $(qlist "${TOWA_MCP_ALLOWED_HOSTS:-localhost,127.0.0.1,::1}")
EOF
  return 0
}

# kanata's listeners are on 0.0.0.0 (the interception sends each machine's traffic to its own
# link's address): nothing but the machines' links and the loopback reaches them.
guard() {
  local ports; ports=$(IFS=,; echo "${KPORTS[*]}")
  nft -f - <<EOF
table inet $PREFIX-guard
delete table inet $PREFIX-guard
table inet $PREFIX-guard {
  chain input {
    type filter hook input priority 0; policy accept;
    iifname != "lo" iifname != "$LINK_PREFIX*" meta l4proto { tcp, udp } th dport { $ports } drop
  }
}
EOF
}

# ---- processes --------------------------------------------------------------------------------

declare -A PIDS=()
# Starts a process with its output on ours, each line headed by its name.
start() {
  local name=$1; shift
  "$@" > >(sed -u "s/^/[$name] /") 2>&1 < /dev/null &
  PIDS[$name]=$!
}
alive() { kill -0 "${PIDS[$1]}" 2>/dev/null; }
# Waits up to $2 seconds for the command $3... to succeed while process $1 lives.
await() {
  local name=$1 secs=$2; shift 2
  for _ in $(seq $((secs * 5))); do
    "$@" >/dev/null 2>&1 && return 0
    alive "$name" || die "$name ended while starting"
    sleep 0.2
  done
  die "$name did not come up in $secs seconds"
}
# The token in the environment, not on the command line (which every user on the host can read).
cli() { TOWA_TOKEN="$(cat $V/admin.token)" $BIN/towa --url "http://$API_INNER" "$@"; }

STOPPING=0
stop_all() {
  local n p
  [ $STOPPING = 1 ] && return; STOPPING=1
  trap '' TERM INT   # a second signal must not cut the teardown short
  set +e
  log "stopping"
  for n in socat towa-mcp towa-broker towa-api towa-node; do
    p=${PIDS[$n]:-}; [ -n "$p" ] && kill -TERM "$p" 2>/dev/null
  done
  for _ in $(seq 50); do
    p=0; for n in socat towa-mcp towa-broker towa-api towa-node; do [ -n "${PIDS[$n]:-}" ] && alive $n && p=1; done
    [ $p = 0 ] && break; sleep 0.2
  done
  # The machines die with the container; killed here so that their disks can be taken down.
  [ -f /sys/fs/cgroup/$PREFIX/cgroup.kill ] && echo 1 > /sys/fs/cgroup/$PREFIX/cgroup.kill
  pkill -KILL -f "$BIN/(jailer|runsc)|runsc-(sandbox|gofer)" 2>/dev/null
  pkill -KILL -x firecracker 2>/dev/null
  if [ -n "${PIDS[kanata]:-}" ]; then
    kill -TERM "${PIDS[kanata]}" 2>/dev/null
    for _ in $(seq 25); do alive kanata || break; sleep 0.2; done
  fi
  for n in "${!PIDS[@]}"; do alive "$n" && kill -KILL "${PIDS[$n]}" 2>/dev/null; done
  sleep 1
  # Mounts under the volume and the machines' netns; then the disks and the pool.
  awk '{print $5}' /proc/self/mountinfo | grep -E "^($V/|/run/netns/)" | sort -r | xargs -r -n1 umount -l
  for n in $(ip netns list 2>/dev/null | awk '{print $1}' | grep "^$PREFIX-"); do ip netns del "$n"; done
  pool_down
  find /sys/fs/cgroup/$PREFIX -depth -type d -exec rmdir {} \; 2>/dev/null
  log "stopped"
}
# ---- start ------------------------------------------------------------------------------------

# Checked before the teardown is armed: it kills the machines' cgroup and processes by name, which
# must be this container's own.
[ "$(id -u)" = 0 ] || die "run as root in a privileged container"
[ "$(cat /proc/self/cgroup)" = "0::/" ] \
  || die "the container needs a cgroup namespace of its own (cgroup v2, --cgroupns=private); /proc/self/cgroup: $(cat /proc/self/cgroup | tr '\n' ' ')"
[ "$(cat /proc/1/comm)" = tini ] || die "the container needs a PID namespace of its own (not --pid=host), with tini as PID 1"
case "$DATA_PORT" in '' | *[!0-9]*) die "TOWA_DATA_ENDPOINT needs an explicit port (http://HOST:PORT): $DATA_ENDPOINT" ;; esac
mkdir -p $V; chmod 0711 $V
# One container per volume: the lock lasts as long as this process (and its children).
exec 9> $V/.lock
flock -n 9 || die "$V is in use by another container"

trap 'stop_all; exit 0' TERM INT
trap 'stop_all' EXIT

features
setup_cgroups
loop_nodes
# Left in the container's layer by a `docker restart`: no mount or process behind them now.
rm -f /run/netns/* $RUN/kanata.sock $RUN/broker.sock 2>/dev/null || true
pool_up
guest_files
keys
write_settings

if [ $EGRESS = 1 ]; then
  guard
  start kanata $BIN/kanata run -s $V/etc/kanata.toml
  await kanata 30 test -S $RUN/kanata.sock -a -f $V/kanata/state/ca.pem
fi

first=0
if [ ! -s $V/admin.token ]; then
  tok=$($BIN/towa-api bootstrap $V/etc/towa-api.toml "$ADMIN") \
    || die "towa-api bootstrap failed (if the database has the operator already but $V/admin.token is lost, make a token with the CLI elsewhere and write it there)"
  umask 077; printf '%s\n' "$tok" > $V/admin.token.tmp && mv $V/admin.token.tmp $V/admin.token; umask 022
  first=1
  log "the operator $ADMIN's token (also in $V/admin.token; shown once): $tok"
fi

start towa-node $BIN/towa-node $V/etc/towa-node.toml
start towa-api $BIN/towa-api serve $V/etc/towa-api.toml
await towa-api 60 curl -s -o /dev/null http://$API_INNER/
start socat socat TCP-LISTEN:7400,fork,reuseaddr TCP:$API_INNER
if [ $BROKER = 1 ]; then
  start towa-broker $BIN/towa-broker $V/etc/towa-broker.toml
  await towa-broker 30 test -S $RUN/broker.sock
fi
[ $MCP = 1 ] && start towa-mcp $BIN/towa-mcp $V/etc/towa-mcp.toml

# The node, and towa-broker's secret source, when they are not registered yet. Nothing is
# allowed: no registry, ruleset nor profile.
if ! cli node show "$NODE" >/dev/null 2>&1; then
  cli node add "$NODE" http://127.0.0.1:7440 >/dev/null || die "towa node add failed"
  log "node $NODE registered"
fi
if [ $BROKER = 1 ]; then
  src=${TOWA_BROKER_SOURCE:-towa}
  if ! cli egress list secret-sources | jq -e --arg n "$src" '.items | any(.name == $n)' >/dev/null; then
    echo "{\"type\": \"grpc\", \"endpoint\": \"unix:$RUN/broker.sock\"}" > $RUN/broker-source.json
    cli egress put secret-sources "$src" $RUN/broker-source.json >/dev/null \
      || die "registering towa-broker's secret source failed"
    log "secret source $src (towa-broker) registered"
  fi
fi
hello() { cli node show "$NODE" | jq -e '.hello != null'; }
await towa-node 60 hello
classes=
[ $FIRECRACKER = 0 ] || classes+="firecracker "
[ $GVISOR = 0 ] || classes+="gvisor"
note=; [ $first = 0 ] || note="; first start"
log "ready: classes $classes; egress $EGRESS, broker $BROKER, mcp $MCP$note"

# Any process ending ends the container. Polled: `wait -n` misses a process that ended before
# it was called (bash has reaped it). `wait $!` on the sleep keeps SIGTERM prompt.
set +e
who=
while [ -z "$who" ]; do
  for n in "${!PIDS[@]}"; do alive "$n" || { who=$n; break; }; done
  [ -n "$who" ] || { sleep 1 & wait $!; }
done
wait "${PIDS[$who]}"; status=$?
log "$who ended (status $status)"
stop_all
exit 1
