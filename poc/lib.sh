# Helpers for the PoC: dm-thin, netns, Firecracker under jailer.
# Source env.sh first. All functions use sudo where root is needed.

# ---------- dm-thin ----------
POOL_DIR=${POOL_DIR:-$POC/pool}
POOL_DEV=/dev/mapper/$THIN_POOL
THIN_SECTORS=$((8 * 1024 * 1024 * 2))   # 8 GiB virtual size per thin volume

pool_up() {
  [ -e "$POOL_DEV" ] && return 0
  mkdir -p "$POOL_DIR"
  [ -f "$POOL_DIR/data" ] || truncate -s 120G "$POOL_DIR/data"
  [ -f "$POOL_DIR/meta" ] || { truncate -s 2G "$POOL_DIR/meta"; local fresh=1; }
  local d m
  d=$(sudo losetup -f --show --direct-io=on "$POOL_DIR/data")
  m=$(sudo losetup -f --show "$POOL_DIR/meta")
  [ -n "${fresh:-}" ] && sudo dd if=/dev/zero of="$m" bs=4096 count=1 status=none
  local sectors=$(( $(sudo blockdev --getsz "$d") ))
  # 64 KiB blocks, low water mark 32768 blocks (2 GiB)
  sudo dmsetup create "$THIN_POOL" --table "0 $sectors thin-pool $m $d 128 32768 1 skip_block_zeroing"
}

# Pool metadata operations are serialised with a lock: concurrent create_snap
# with a racing id counter once sent a malformed message, the metadata commit
# failed and the whole pool switched to read-only with needs_check (item 5).
pool_lock() { exec {POOL_LOCK_FD}>>"$POOL_DIR/lock"; flock "$POOL_LOCK_FD"; }
pool_unlock() { flock -u "$POOL_LOCK_FD"; exec {POOL_LOCK_FD}>&-; }
thin_next_id() { local f=$POOL_DIR/next_id n; n=$(cat "$f" 2>/dev/null || echo 1); [ -n "$n" ] || { echo "empty id counter" >&2; return 1; }; echo $((n + 1)) > "$f"; echo "$n"; }
thin_name() { echo "towa-poc-t$1"; }
thin_dev() { echo "/dev/mapper/$(thin_name "$1")"; }

thin_create() { # -> id of a new empty thin volume (inactive)
  local id; pool_lock; id=$(thin_next_id)
  sudo dmsetup message "$POOL_DEV" 0 "create_thin $id"; pool_unlock; echo "$id"
}
thin_activate() { local id=$1
  [ -e "$(thin_dev "$id")" ] || sudo dmsetup create "$(thin_name "$id")" --table "0 $THIN_SECTORS thin $POOL_DEV $id"
}
thin_deactivate() { local id=$1 i  # the VMM may still hold the device for a moment after a kill
  for i in $(seq 1 25); do [ -e "$(thin_dev "$id")" ] || return 0; sudo udevadm settle 2>/dev/null; sudo dmsetup remove --retry "$(thin_name "$id")" 2>/dev/null && return 0; sleep 0.2; done
  echo "thin_deactivate $id: still busy" >&2; return 1; }
thin_snap() { # thin_snap origin_id -> new id. Suspends the origin if active.
  local o=$1 id; pool_lock; id=$(thin_next_id)
  if [ -e "$(thin_dev "$o")" ]; then
    sudo dmsetup suspend "$(thin_name "$o")"
    sudo dmsetup message "$POOL_DEV" 0 "create_snap $id $o"
    sudo dmsetup resume "$(thin_name "$o")"
  else
    sudo dmsetup message "$POOL_DEV" 0 "create_snap $id $o"
  fi
  pool_unlock; echo "$id"
}
thin_delete() { local id=$1; thin_deactivate "$id"; pool_lock; sudo dmsetup message "$POOL_DEV" 0 "delete $id"; pool_unlock; }
pool_usage() { sudo dmsetup status "$THIN_POOL"; }
# Tear the pool down completely (PoC data is disposable).
pool_destroy() {
  local d; for d in $(sudo dmsetup ls | awk '/^towa-poc-t/ {print $1}'); do sudo dmsetup remove "$d" || true; done
  sudo dmsetup remove "$THIN_POOL" 2>/dev/null || true
  for d in $(losetup -j "$POOL_DIR/data" | cut -d: -f1) $(losetup -j "$POOL_DIR/meta" | cut -d: -f1); do sudo losetup -d "$d"; done
  rm -f "$POOL_DIR/data" "$POOL_DIR/meta" "$POOL_DIR/next_id" "$POOL_DIR/origin"
}

# The origin image: thin volume holding rootfs.ext4. Id kept in $POOL_DIR/origin.
origin_id() {
  local f=$POOL_DIR/origin
  if [ ! -f "$f" ]; then
    local id; id=$(thin_create); thin_activate "$id"
    sudo dd if="$IMG/rootfs.ext4" of="$(thin_dev "$id")" bs=4M conv=sparse status=none
    sudo e2fsck -fy "$(thin_dev "$id")" >/dev/null 2>&1 || true
    thin_deactivate "$id"; echo "$id" > "$f"
  fi
  cat "$f"
}

builder_origin_id() {  # like origin_id, for images/builder.ext4
  local f=$POOL_DIR/builder_origin
  if [ ! -f "$f" ]; then
    local id; id=$(thin_create); thin_activate "$id"
    sudo dd if="$IMG/builder.ext4" of="$(thin_dev "$id")" bs=4M conv=sparse status=none
    thin_deactivate "$id"; echo "$id" > "$f"
  fi
  cat "$f"
}

# ---------- network ----------
# Machine n: netns tw-n, veth twNh (host, 10.77.n.1/30) <-> twNn (netns, 10.77.n.2/30).
# Inside the netns, tap0 (Firecracker) has the fixed guest gateway, and the guest's
# fixed address is SNATed to 10.77.n.2, which is the address kanata will see.
host_net_up() {
  sudo sysctl -qw net.ipv4.ip_forward=1
  # Docker sets the iptables FORWARD policy to DROP; let only our interfaces
  # through in DOCKER-USER (the isolation rules are in our nft table, which runs first).
  if sudo iptables -L DOCKER-USER -n >/dev/null 2>&1; then
    sudo iptables -C DOCKER-USER -i "${IFPREFIX}+" -j ACCEPT 2>/dev/null || sudo iptables -I DOCKER-USER -i "${IFPREFIX}+" -j ACCEPT
    sudo iptables -C DOCKER-USER -o "${IFPREFIX}+" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT 2>/dev/null \
      || sudo iptables -I DOCKER-USER -o "${IFPREFIX}+" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
  fi
  sudo nft -f - <<NFT
table inet $NFT_TABLE
delete table inet $NFT_TABLE
table inet $NFT_TABLE {
  chain input { type filter hook input priority filter - 1; policy accept;
    iifname "${IFPREFIX}*" ct state established,related accept
    iifname "${IFPREFIX}*" tcp dport { 15353, 18000, 18080, 18443 } accept
    iifname "${IFPREFIX}*" udp dport 15353 accept
    iifname "${IFPREFIX}*" counter drop
  }
  chain forward { type filter hook forward priority filter - 1; policy accept;
    iifname "${IFPREFIX}*" oifname "${IFPREFIX}*" counter drop
    iifname "${IFPREFIX}*" ip daddr { 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.168.0.0/16 } counter drop
    iifname "${IFPREFIX}*" accept
    oifname "${IFPREFIX}*" ct state established,related accept
    oifname "${IFPREFIX}*" counter drop
  }
  chain postrouting { type nat hook postrouting priority srcnat; policy accept;
    ip saddr $NET_PREFIX.0.0/16 oifname != "${IFPREFIX}*" masquerade
  }
}
NFT
}
netns_up() { local n=$1 ns=tw-$1 h=${IFPREFIX}${1}h g=${IFPREFIX}${1}n
  ip netns list | grep -qw "$ns" && return 0
  sudo ip netns add "$ns"
  sudo ip link add "$h" type veth peer name "$g"
  sudo ip link set "$g" netns "$ns"
  sudo ip addr add "$NET_PREFIX.$n.1/30" dev "$h"; sudo ip link set "$h" up
  sudo ip netns exec "$ns" bash -e <<SH
ip link set lo up
ip addr add $NET_PREFIX.$n.2/30 dev $g; ip link set $g up
ip route add default via $NET_PREFIX.$n.1
sysctl -qw net.ipv4.ip_forward=1
nft -f - <<NFT
table ip guest {
  chain post { type nat hook postrouting priority srcnat; policy accept;
    ip saddr 172.31.255.0/24 oifname "$g" snat to $NET_PREFIX.$n.2
  }
}
NFT
SH
}
netns_tap() { local n=$1 ns=tw-$1 uid=$2
  sudo ip netns exec "$ns" bash -e <<SH
ip link show tap0 >/dev/null 2>&1 || ip tuntap add tap0 mode tap user $uid
ip addr show tap0 | grep -q 172.31.255.1 || ip addr add 172.31.255.1/24 dev tap0
ip link set tap0 up
SH
}
netns_down() { local n=$1; sudo ip netns del "tw-$n" 2>/dev/null || true; sudo ip link del "${IFPREFIX}${n}h" 2>/dev/null || true; }
guest_ssh() { local n=$1; shift
  sudo ip netns exec "tw-$n" ssh -q -i "$POC/ssh/id" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
    -o ConnectTimeout=3 root@"$GUEST_IP" "$@"; }
wait_ssh() { local n=$1 i; for i in $(seq 1 100); do guest_ssh "$n" true 2>/dev/null && return 0; sleep 0.1; done; return 1; }

# ---------- Firecracker under jailer ----------
JAIL_BASE=$RUN/jail
fc_uid() { echo $((20000 + $1)); }
fc_root() { echo "$JAIL_BASE/firecracker/vm$1/root"; }
fc_api() { local n=$1 method=$2 path=$3 body=${4:-}
  local out code
  out=$(sudo curl -s -w '\n%{http_code}' --unix-socket "$(fc_root "$n")/run/firecracker.socket" \
        -X "$method" "http://localhost$path" -H 'Content-Type: application/json' ${body:+-d "$body"})
  code=${out##*$'\n'}
  if [ "${code:0:1}" != 2 ]; then echo "fc_api $method $path -> $code ${out%$'\n'*}" >&2; return 1; fi
  printf '%s' "${out%$'\n'*}"
}
# Put a block device node for /dev/mapper/X into the jail as /<name>.
jail_blockdev() { local n=$1 dev=$2 name=$3 r; r=$(fc_root "$n")
  local mm; mm=$(stat -L -c '%t %T' "$dev")
  sudo rm -f "$r/$name"
  sudo mknod "$r/$name" b $((16#${mm% *})) $((16#${mm#* }))
  sudo chown "$(fc_uid "$n"):$(fc_uid "$n")" "$r/$name"
}
# Start an empty Firecracker in a fresh jail (no VM configured yet).
fc_jail_start() { local n=$1 mem_max=${2:-2G} uid; uid=$(fc_uid "$n")
  fc_kill "$n"
  sudo rm -rf "$JAIL_BASE/firecracker/vm$n"
  sudo mkdir -p "$JAIL_BASE"
  sudo "$BIN/jailer" --id "vm$n" --exec-file "$BIN/firecracker" --uid "$uid" --gid "$uid" \
    --chroot-base-dir "$JAIL_BASE" --netns "/var/run/netns/tw-$n" --cgroup-version 2 \
    --cgroup "memory.max=$mem_max" --cgroup "cpu.max=200000 100000" --daemonize \
    -- --api-sock /run/firecracker.socket
  local i; for i in $(seq 1 50); do sudo test -S "$(fc_root "$n")/run/firecracker.socket" && return 0; sleep 0.05; done
  echo "jailer: no API socket" >&2; return 1
}
fc_pid() { pgrep -f "firecracker --id vm$1 " | head -1; }
fc_kill() { local p; p=$(fc_pid "$1") && sudo kill -9 "$p" 2>/dev/null; sleep 0.2; true; }
# Cold boot machine n from thin volume id (already activated) with mem MiB.
fc_boot() { local n=$1 tid=$2 mem=${3:-1024} r; r=$(fc_root "$n")
  sudo cp "$IMG/vmlinux" "$r/vmlinux"; sudo chown "$(fc_uid "$n")" "$r/vmlinux"
  jail_blockdev "$n" "$(thin_dev "$tid")" rootfs
  fc_api "$n" PUT /boot-source '{"kernel_image_path":"/vmlinux","boot_args":"console=ttyS0 reboot=k panic=1 pci=off init=/sbin/towa-init quiet"}' >/dev/null
  fc_api "$n" PUT /drives/rootfs '{"drive_id":"rootfs","path_on_host":"/rootfs","is_root_device":true,"is_read_only":false}' >/dev/null
  fc_api "$n" PUT /machine-config "{\"vcpu_count\":2,\"mem_size_mib\":$mem,\"track_dirty_pages\":true}" >/dev/null
  fc_api "$n" PUT /network-interfaces/eth0 "{\"iface_id\":\"eth0\",\"host_dev_name\":\"tap0\",\"guest_mac\":\"$GUEST_MAC\"}" >/dev/null
  fc_api "$n" PUT /actions '{"action_type":"InstanceStart"}' >/dev/null
}

# ---------- gVisor ----------
# runsc runs in a nested netns tw-<n>-g whose eth0 has the same fixed guest
# address as a Firecracker guest; tw-<n> SNATs it exactly as for Firecracker.
RUNSC_ROOT=$RUN/runsc
runsc_() { sudo "$BIN/runsc" --root "$RUNSC_ROOT" --debug-log "$RUN/runsc-%COMMAND%.log" "$@" </dev/null >/dev/null 2>&1; }
# runsc takes the address off eth0 into its own netstack, so put it back
# before every run and restore.
gv_net_reset() { local g=tw-$1-g
  sudo ip netns exec "$g" bash -c "ip addr flush dev eth0; ip addr add $GUEST_IP/24 dev eth0; ip link set eth0 up; ip route replace default via $GUEST_GW"
}
netns_gvisor() { local n=$1 ns=tw-$1 g=tw-$1-g a=gv${1}a
  if ip netns list | grep -q "^$g\b"; then gv_net_reset "$n"; return 0; fi
  sudo ip netns add "$g"
  sudo ip netns exec "$ns" ip link add "$a" type veth peer name eth0 netns "$g"
  sudo ip netns exec "$ns" ip addr add "$GUEST_GW/24" dev "$a"
  sudo ip netns exec "$ns" ip link set "$a" up
  sudo ip netns exec "$g" bash -e <<SH
ip link set lo up
ip link set eth0 address $GUEST_MAC
ip addr add $GUEST_IP/24 dev eth0; ip link set eth0 up
ip route add default via $GUEST_GW
SH
}
# gv_bundle <n> <thin id> <overlay2 flag>: mount the thin volume and write the OCI bundle.
gv_bundle() { local n=$1 tid=$2 B=$RUN/gv/vm$1
  sudo mkdir -p "$B/rootfs"
  mountpoint -q "$B/rootfs" || sudo mount "$(thin_dev "$tid")" "$B/rootfs"
  ( cd "$B" && sudo rm -f config.json && sudo "$BIN/runsc" spec -- /sbin/towa-init )
  sudo jq --arg ns "/var/run/netns/tw-$n-g" '
    .process.terminal = false
    | .process.env += ["TOWA_RUNTIME=gvisor"]
    | .root.readonly = false
    | .process.capabilities = {bounding:["CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_FOWNER","CAP_SETUID","CAP_SETGID","CAP_KILL","CAP_NET_BIND_SERVICE","CAP_SYS_CHROOT","CAP_AUDIT_WRITE","CAP_SYS_ADMIN"],
        effective:["CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_FOWNER","CAP_SETUID","CAP_SETGID","CAP_KILL","CAP_NET_BIND_SERVICE","CAP_SYS_CHROOT","CAP_AUDIT_WRITE","CAP_SYS_ADMIN"],
        permitted:["CAP_CHOWN","CAP_DAC_OVERRIDE","CAP_FOWNER","CAP_SETUID","CAP_SETGID","CAP_KILL","CAP_NET_BIND_SERVICE","CAP_SYS_CHROOT","CAP_AUDIT_WRITE","CAP_SYS_ADMIN"]}
    | .linux.namespaces = ([.linux.namespaces[] | select(.type != "network")] + [{type:"network", path:$ns}])
  ' "$B/config.json" | sudo tee "$B/config.json.new" >/dev/null && sudo mv "$B/config.json.new" "$B/config.json"
}
gv_umount() { local B=$RUN/gv/vm$1; mountpoint -q "$B/rootfs" && sudo umount "$B/rootfs" || true; }

# ---------- kanata ----------
KSOCK=$POC/kanata/admin.sock
kapi() { local method=$1 path=$2 body=${3:-}
  curl -s --unix-socket "$KSOCK" -X "$method" "http://kanata$path" -H 'Content-Type: application/json' ${body:+-d "$body"}; }
kanata_up() {
  mkdir -p "$POC/kanata/state"
  sed "s#@POC@#$POC#g" "$POC/scripts/kanata/kanata.toml.in" > "$POC/kanata/kanata.toml"
  if ! curl -s --unix-socket "$KSOCK" http://kanata/readyz >/dev/null 2>&1; then
    KANATA_SECRET_POC=real-secret-value-123 setsid "$BIN/kanata" run -s "$POC/kanata/kanata.toml" \
      </dev/null >"$POC/kanata/kanata.out" 2>&1 &
    local i; for i in $(seq 1 50); do curl -s --unix-socket "$KSOCK" http://kanata/readyz >/dev/null 2>&1 && break; sleep 0.1; done
  fi
  "$BIN/kanata" nft-rules -s "$POC/kanata/kanata.toml" --interface "${IFPREFIX}*" | sudo nft -f -
}
kanata_client() { local n=$1  # register machine n as client vm<n>
  kapi PUT "/v1/clients/vm$n" "{\"name\":\"vm$n\",\"source\":\"$NET_PREFIX.$n.2\",\"profile\":\"poc\"}"; echo; }
guest_trust_kanata() { local n=$1
  guest_ssh "$n" 'curl -s http://proxy.internal/ca.pem -o /usr/local/share/ca-certificates/kanata.crt && update-ca-certificates >/dev/null 2>&1 && echo ca-installed'; }
