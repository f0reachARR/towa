#!/usr/bin/env bash
# Stage 2b's completion, on a KVM host as root: the real towa-api, towa-node and towa-mcp, with
# an MCP client spoken with curl (Streamable HTTP, JSON-RPC). A service holds a token
# delegated by alice; with it, through towa-mcp, it makes machines of both classes, runs
# commands in them, reads and writes files, and commits one. towa-mcp has no authority of its
# own: without a token it refuses, and the events name alice and the service.
# Env: BIN (towa-api, towa-node, towa, towa-mcp, towa-guest-agent, initramfs.cpio.gz),
#      FC_BIN (firecracker, jailer, runsc), KERNEL, REF (an image in a local
#      registry), DB (optional database URL; default SQLite).
set -euo pipefail
P=twe$(( $$ % 100000 )); D=/var/tmp/towa-e2e-$P
PA=$(( 20000 + $$ % 10000 )); PN=$(( PA + 10000 )); PD=$(( PA + 20000 )); PM=$(( PA + 30000 ))
api_pid=; node_pid=; mcp_pid=
log() { echo "[$(date +%T)] $*"; }

cleanup() {
  set +e
  [ -n "$api_pid" ] && kill -9 $api_pid 2>/dev/null
  [ -n "$node_pid" ] && kill -9 $node_pid 2>/dev/null
  [ -n "$mcp_pid" ] && kill -9 $mcp_pid 2>/dev/null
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
towa image import e2e "$REF" --name caps >/dev/null
await "the image" '.images[0].state == "ready"' 600 image list e2e
towa template create e2e fc --image caps --class firecracker --memory-mib 512 --disk-gib 4 >/dev/null
towa template create e2e gv --image caps --class gvisor --memory-mib 512 --disk-gib 4 >/dev/null

cat > $D/towa-mcp.toml <<TOML
listen = "127.0.0.1:$PM"
api_url = "http://127.0.0.1:$PA"
TOML
setsid $BIN/towa-mcp $D/towa-mcp.toml >$D/mcp.log 2>&1 < /dev/null & mcp_pid=$!
MCP=http://127.0.0.1:$PM/mcp
for _ in $(seq 50); do curl -s -o /dev/null $MCP && break; sleep 0.2; done
fail() { echo "FAIL: $*"; echo "--- mcp"; tail -20 $D/mcp.log; echo "--- api"; tail -20 $D/api.log; echo "--- node"; tail -20 $D/node.log; exit 1; }

log "alice delegates to a service"
created=$(towa principal create alice)
ATOK=$(echo "$created" | jq -r .token.token); alice_id=$(echo "$created" | jq -r .principal.id)
towa project member e2e $alice_id member >/dev/null
svc_id=$(towa principal create agent-svc --kind service | jq -r .principal.id)
DTOK=$($BIN/towa --url http://127.0.0.1:$PA --token "$ATOK" token create --project e2e --holder $svc_id \
  --scope machines:read --scope machines:write --scope machines:exec --scope images:write \
  | jq -r '.token | if type == "object" then .token else . end')
case "$DTOK" in towa_*) ;; *) fail "no delegated token: $DTOK";; esac

# A request to towa-mcp; prints the JSON-RPC message that answers it (from JSON or SSE).
SID=; PV=; rpc=0
mcp_post() {
  curl -sS -D $D/mcp.h -H "authorization: Bearer $DTOK" -H 'content-type: application/json' \
    -H 'accept: application/json, text/event-stream' ${SID:+-H "mcp-session-id: $SID"} \
    ${PV:+-H "mcp-protocol-version: $PV"} --data "$1" $MCP \
    | sed -n -e 's/^data: //p' -e '/^{/p' | jq -c 'select(.id != null)' | tail -1
}
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'content-type: application/json' --data '{}' $MCP)
[ "$code" = 401 ] || fail "towa-mcp without a token answered $code"
init=$(mcp_post '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}')
PV=$(echo "$init" | jq -r .result.protocolVersion)
[ -n "$PV" ] && [ "$PV" != null ] || fail "initialize: $init"
grep -qi '^mcp-session-id:' $D/mcp.h && fail "towa-mcp made a session"
mcp_post '{"jsonrpc":"2.0","method":"notifications/initialized"}' >/dev/null || true
# tool NAME ARGS-JSON: prints the tool's answer (its JSON text); fails on a tool error.
tool() {
  rpc=$((rpc + 1))
  local r; r=$(mcp_post "$(jq -cn --arg n "$1" --argjson a "$2" --argjson id $rpc \
    '{jsonrpc: "2.0", id: $id, method: "tools/call", params: {name: $n, arguments: $a}}')")
  echo "$r" | jq -e '.result != null and .result.isError != true' >/dev/null || fail "$1 $2: $r"
  echo "$r" | jq -r '.result.content[0].text'
}
tool_error() {
  rpc=$((rpc + 1))
  mcp_post "$(jq -cn --arg n "$1" --argjson a "$2" --argjson id $rpc \
    '{jsonrpc: "2.0", id: $id, method: "tools/call", params: {name: $n, arguments: $a}}')" \
    | jq -e '.result != null and .result.isError == true' >/dev/null || fail "$1 $2 did not fail"
}

log "machines through towa-mcp"
f=$(tool create_machine '{"project": "e2e", "template": "fc", "name": "f"}' | jq -r .id)
g=$(tool create_machine '{"project": "e2e", "template": "gv", "name": "g"}' | jq -r .id)
for m in $f $g; do
  for _ in $(seq 600); do
    tool get_machine "{\"machine\": \"$m\"}" | jq -e '.observed.phase == "running"' >/dev/null && break
    sleep 0.2
  done
  tool get_machine "{\"machine\": \"$m\"}" | jq -e '.observed.phase == "running"' >/dev/null || fail "$m not running"
done

for m in $f $g; do
  log "$m: exec, files"
  r=$(tool exec "{\"machine\": \"$m\", \"command\": \"cat; echo e >&2; exit 7\", \"stdin\": \"in-$m\"}")
  echo "$r" | jq -e ".exit_code == 7 and .stdout.text == \"in-$m\" and .stderr.text == \"e\\n\"" >/dev/null || fail "$m: exec: $r"
  tool write_file "{\"machine\": \"$m\", \"path\": \"/tmp/note\", \"content\": \"note-$m\"}" | jq -e '.size > 0' >/dev/null
  r=$(tool exec "{\"machine\": \"$m\", \"argv\": [\"cat\", \"/tmp/note\"]}")
  echo "$r" | jq -e ".stdout.text == \"note-$m\"" >/dev/null || fail "$m: the written file: $r"
  # It is the image's user's, as exec is: that user changes it.
  r=$(tool exec "$(jq -cn --arg m $m '{machine: $m, command: "echo more >> /tmp/note && test \"$(stat -c %u /tmp/note)\" = \"$(id -u)\""}')")
  echo "$r" | jq -e '.exit_code == 0' >/dev/null || fail "$m: the written file is not the exec user's: $r"
  r=$(tool read_file "{\"machine\": \"$m\", \"path\": \"/etc/hostname\"}")
  echo "$r" | jq -e '.encoding == "utf8" and (.content | length) > 0' >/dev/null || fail "$m: read_file: $r"
  r=$(tool exec "{\"machine\": \"$m\", \"command\": \"echo one; sleep 3; echo two\", \"wait_secs\": 1}")
  echo "$r" | jq -e '.running == true and .stdout.text == "one\n"' >/dev/null || fail "$m: long exec: $r"
  r2=$(tool exec_output "$(echo "$r" | jq -c --arg m $m '{machine: $m, exec_id, stdout_offset: .stdout.offset, stderr_offset: .stderr.offset, wait_secs: 20}')")
  echo "$r2" | jq -e '.running == false and .exit_code == 0 and .stdout.text == "two\n"' >/dev/null || fail "$m: exec_output: $r2"
done

log "commit f"
tool_error commit_machine "{\"machine\": \"$f\"}"
tool set_machine_state "{\"machine\": \"$f\", \"state\": \"stopped\"}" >/dev/null
for _ in $(seq 300); do
  tool get_machine "{\"machine\": \"$f\"}" | jq -e '.observed.phase == "stopped"' >/dev/null && break; sleep 0.2
done
img=$(tool commit_machine "{\"machine\": \"$f\", \"name\": \"from-mcp\", \"tag\": \"mcp\"}" | jq -r .image.id)
await "the committed image" "[.images[] | select(.id == \"$img\" and .state == \"ready\")] | length == 1" 300 image list e2e
await "the tag on it" "[.tags[] | select(.tag == \"mcp\" and .image == \"$img\")] | length == 1" 60 image tags e2e

log "the events name alice and the service"
towa events --project e2e | jq -e --arg a $alice_id --arg h $svc_id --arg m $f \
  '[.events[] | select(.kind == "machine.created" and .subject == $m and .authority == $a and .holder == $h)] | length == 1' >/dev/null \
  || fail "machine.created does not name alice and the service: $(towa events --project e2e | jq -c '.events[] | select(.kind == "machine.created")')"

log "delete"
tool delete_machine "{\"machine\": \"$f\"}" >/dev/null; tool delete_machine "{\"machine\": \"$g\"}" >/dev/null
await "f forgotten" '.forgotten == true' 120 machine show $f
await "g forgotten" '.forgotten == true' 120 machine show $g
log "PASS"
