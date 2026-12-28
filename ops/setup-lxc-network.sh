#!/usr/bin/env bash
# Idempotently configure an isolated Incus/LXD bridge, ACL, and profile for Cloudroom sandboxes.
# Blocks container-to-container traffic and host/LAN RFC1918 traffic while
# permitting outbound internet, bridge DNS, and control-plane callbacks on the bridge gateway.
set -euo pipefail

BRIDGE="cloudroom-br0"
SUBNET="10.244.0.1/24"
ACL="cloudroom-sandbox-acl"
PROFILE="cloudroom-sandbox"
CALLBACK_PORT="9860"
POOL=""
COW_POOL=""
ROOT_SIZE=""
MEMORY_LIMIT="8GiB"
CPU_LIMIT="4"
PIDS_LIMIT="8192"
BACKEND="lxd"
DRY_RUN=0
ACL_CONFIG=0

usage() {
  cat <<'EOF'
Usage: setup-lxc-network.sh [options]

Options:
  --backend lxd              Container runtime CLI (default: lxd)
  --bridge NAME              Bridge interface name (default: cloudroom-br0)
  --subnet CIDR              Bridge IPv4 address/prefix (default: 10.244.0.1/24)
  --acl NAME                 Network ACL name (default: cloudroom-sandbox-acl)
  --profile NAME             Sandbox profile name (default: cloudroom-sandbox)
  --callback-port PORT       Host control-plane port allowed on gateway (default: 9860)
  --pool NAME                Storage pool for profile root disk (default: prefer btrfs/zfs, else first pool)
  --cow-pool NAME            Create/use a btrfs CoW storage pool (default source: /var/lib/cloudroom-lxd-btrfs)
  --root-size SIZE           Per-sandbox rootfs quota on host CoW pools (optional; requires btrfs qgroups)
  --memory LIMIT             Profile memory limit (default: 8GiB)
  --cpu LIMIT                Profile CPU limit (default: 4)
  --pids LIMIT               Profile process limit (default: 8192)
  --acl-config              Print the desired ACL as YAML
  --dry-run                  Print commands without changing state
  -h, --help                 Show this help
EOF
}

fail() { echo "setup-lxc-network failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --backend) BACKEND=${2:-}; shift 2 ;;
    --bridge) BRIDGE=${2:-}; shift 2 ;;
    --subnet) SUBNET=${2:-}; shift 2 ;;
    --acl) ACL=${2:-}; shift 2 ;;
    --profile) PROFILE=${2:-}; shift 2 ;;
    --callback-port) CALLBACK_PORT=${2:-}; shift 2 ;;
    --pool) POOL=${2:-}; shift 2 ;;
    --cow-pool) COW_POOL=${2:-}; shift 2 ;;
    --root-size) ROOT_SIZE=${2:-}; shift 2 ;;
    --memory) MEMORY_LIMIT=${2:-}; shift 2 ;;
    --cpu) CPU_LIMIT=${2:-}; shift 2 ;;
    --pids) PIDS_LIMIT=${2:-}; shift 2 ;;
    --acl-config) ACL_CONFIG=1; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

[[ "$CALLBACK_PORT" =~ ^[0-9]+$ ]] && [ "$CALLBACK_PORT" -ge 1 ] && [ "$CALLBACK_PORT" -le 65535 ] \
  || fail "--callback-port must be 1..65535"

command -v python3 >/dev/null || fail "python3 is required to compute ACL CIDR rules"

detect_cli() {
  case "$BACKEND" in
    incus) command -v incus >/dev/null || fail "incus CLI not found"; echo incus ;;
    lxd)   command -v lxc >/dev/null || fail "lxc (LXD) CLI not found"; echo lxc ;;
    auto)
      if command -v incus >/dev/null; then echo incus
      elif command -v lxc >/dev/null; then echo lxc
      else fail "neither incus nor lxc (LXD) CLI found"
      fi
      ;;
    *) fail "invalid --backend: $BACKEND (expected auto, incus, or lxd)" ;;
  esac
}

run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

# Validate subnet and derive gateway IP, bridge CIDR, reject complements, and blocked gateway ports.
IFS='|' read -r GW_IP BRIDGE_CIDR BLOCKED_CIDRS BLOCKED_TCP_PORTS BLOCKED_UDP_PORTS < <(
  python3 - "$SUBNET" "$CALLBACK_PORT" <<'PY'
import ipaddress, sys

iface = ipaddress.IPv4Interface(sys.argv[1])
port = int(sys.argv[2])
gw = iface.ip
net = iface.network
gw_net = ipaddress.ip_network(f"{gw}/32")

# Ranges that must be blocked for sandbox egress (except the bridge gateway IP itself,
# which is restricted further by explicit port-reject rules below).
private_ranges = [
    ipaddress.ip_network("10.0.0.0/8"),
    ipaddress.ip_network("172.16.0.0/12"),
    ipaddress.ip_network("192.168.0.0/16"),
    ipaddress.ip_network("169.254.0.0/16"),
    ipaddress.ip_network("100.64.0.0/10"),
    net,
]

blocked = []
seen = set()
for outer in private_ranges:
    if gw_net.subnet_of(outer):
        parts = list(outer.address_exclude(gw_net))
    else:
        parts = [outer]
    for p in parts:
        # Skip duplicates when net is already inside an RFC1918 range.
        if p in seen:
            continue
        if any(p != o and p.subnet_of(o) for o in blocked):
            continue
        blocked = [o for o in blocked if not (o != p and o.subnet_of(p))]
        blocked.append(p)
        seen.add(p)

blocked.sort(key=lambda n: (int(n.network_address), n.prefixlen))

def port_complement(allowed):
    allowed = sorted(set(allowed))
    ranges = []
    cur = 1
    for p in allowed:
        if cur < p:
            ranges.append(f"{cur}" if cur == p - 1 else f"{cur}-{p - 1}")
        cur = max(cur, p + 1)
    if cur <= 65535:
        ranges.append(f"{cur}" if cur == 65535 else f"{cur}-65535")
    return ",".join(ranges)

tcp_block = port_complement([53, port])
udp_block = port_complement([53, 67])
print(f"{gw}|{net}|{','.join(str(c) for c in blocked)}|{tcp_block}|{udp_block}")
PY
)

ACL_YAML=$(cat <<EOF
name: ${ACL}
description: Cloudroom sandbox isolation (blocks lateral, RFC1918, and non-callback host ports)
config: {}
egress:
  - action: reject
    destination: ${BLOCKED_CIDRS}
    state: enabled
    description: Block container-to-container, RFC1918, link-local, and Tailscale CGNAT ranges
  - action: reject
    destination: ${GW_IP}/32
    protocol: tcp
    destination_port: "${BLOCKED_TCP_PORTS}"
    state: enabled
    description: Block host gateway TCP ports except DNS (53) and control-plane (${CALLBACK_PORT})
  - action: reject
    destination: ${GW_IP}/32
    protocol: udp
    destination_port: "${BLOCKED_UDP_PORTS}"
    state: enabled
    description: Block host gateway UDP ports except DNS (53) and DHCP (67)
  - action: reject
    destination: ${GW_IP}/32
    protocol: icmp4
    state: enabled
    description: Block ICMP probing to host gateway
  - action: allow
    destination: ${GW_IP}/32
    protocol: tcp
    destination_port: "${CALLBACK_PORT}"
    state: enabled
    description: Allow Core callbacks to control plane on bridge gateway
  - action: allow
    destination: ${GW_IP}/32
    protocol: udp
    destination_port: "53"
    state: enabled
    description: Allow DNS queries to bridge dnsmasq
  - action: allow
    destination: ${GW_IP}/32
    protocol: udp
    destination_port: "67"
    state: enabled
    description: Allow DHCP lease renewal to bridge dnsmasq
  - action: allow
    destination: ${GW_IP}/32
    protocol: tcp
    destination_port: "53"
    state: enabled
    description: Allow TCP DNS queries to bridge dnsmasq
  - action: allow
    state: enabled
    description: Allow outbound internet egress
ingress:
  - action: reject
    source: ${BRIDGE_CIDR}
    state: enabled
    description: Block inbound container-to-container traffic
  - action: allow
    source: ${GW_IP}/32
    state: enabled
    description: Allow inbound traffic from host gateway/proxy
EOF
)

if [ "$ACL_CONFIG" = 1 ]; then
  printf '%s\n' "$ACL_YAML"
  exit 0
fi

CLI=$(detect_cli)

if [ -n "$COW_POOL" ]; then
  POOL="$COW_POOL"
  if [ "$DRY_RUN" = 0 ] && ! $CLI storage show "$POOL" >/dev/null 2>&1; then
    BTRFS_SRC="/var/lib/cloudroom-lxd-btrfs"
    FS_TYPE=$(df -T /var/lib 2>/dev/null | awk 'NR==2 {print $2}')
    if [ "$FS_TYPE" = "btrfs" ]; then
      run mkdir -p "$BTRFS_SRC"
      run "$CLI" storage create "$POOL" btrfs source="$BTRFS_SRC"
    else
      run "$CLI" storage create "$POOL" btrfs
    fi
  elif [ "$DRY_RUN" = 1 ]; then
    run "$CLI" storage create "$POOL" btrfs source=/var/lib/cloudroom-lxd-btrfs
  fi
fi

if [ -z "$POOL" ]; then
  if [ "$DRY_RUN" = 1 ]; then
    POOL="default"
  else
    # Prefer CoW storage drivers (btrfs/zfs) over dir so sandbox clones store only deltas.
    POOL=$($CLI storage list --format=csv | awk -F, '$2=="btrfs" || $2=="zfs" {print $1; exit}' || true)
    [ -n "$POOL" ] || POOL=$($CLI storage list --format=csv | cut -d, -f1 | head -n1 || true)
    [ -n "$POOL" ] || fail "no storage pool found; initialize $CLI first or pass --pool"
  fi
fi

POOL_DRIVER=""
if [ "$DRY_RUN" = 0 ]; then
  POOL_DRIVER=$($CLI storage list --format=csv | awk -F, -v p="$POOL" '$1==p {print $2; exit}' || true)
  if [ "$POOL_DRIVER" = "dir" ]; then
    echo "WARN: storage pool '$POOL' uses 'dir' (full copies, no CoW deltas). Re-run with --cow-pool cloudroom-btrfs on btrfs." >&2
  fi
fi

echo "Using backend=$CLI bridge=$BRIDGE subnet=$SUBNET gw=$GW_IP acl=$ACL profile=$PROFILE pool=$POOL (driver=${POOL_DRIVER:-unknown})"

# 1. Isolated IPv4 NAT bridge (IPv6 disabled so no IPv6 lateral bypass occurs).
if [ "$DRY_RUN" = 0 ] && $CLI network show "$BRIDGE" >/dev/null 2>&1; then
  echo "Bridge $BRIDGE already exists; reconciling key settings..."
  run "$CLI" network set "$BRIDGE" \
    ipv4.address="$SUBNET" \
    ipv4.nat=true \
    ipv4.dhcp=true \
    ipv6.address=none \
    ipv6.nat=false
else
  run "$CLI" network create "$BRIDGE" \
    ipv4.address="$SUBNET" \
    ipv4.nat=true \
    ipv4.dhcp=true \
    ipv6.address=none \
    ipv6.nat=false
fi

# 2. Network ACL.
# NOTE: In Incus/LXD ACLs, drop/reject rules take precedence over allow rules.
# Therefore we exclude GW_IP/32 via CIDR complements in the RFC1918/bridge reject rules,
# explicitly reject all gateway TCP/UDP ports except DNS (53) and CALLBACK_PORT, and
# include an explicit allow rule for outbound internet.
if [ "$DRY_RUN" = 0 ] && ! $CLI network acl show "$ACL" >/dev/null 2>&1; then
  run "$CLI" network acl create "$ACL"
elif [ "$DRY_RUN" = 1 ]; then
  run "$CLI" network acl create "$ACL"
fi


if [ "$DRY_RUN" = 1 ]; then
  echo "[dry-run] $CLI network acl edit $ACL <<EOF"
  printf '%s\n' "$ACL_YAML"
  echo "EOF"
else
  printf '%s\n' "$ACL_YAML" | $CLI network acl edit "$ACL"
fi

# Attach ACL at the managed bridge level (required on Linux bridges in LXD 5.21+).
run "$CLI" network set "$BRIDGE" security.acls="$ACL"

# 3. Sandbox profile.
if [ "$DRY_RUN" = 0 ] && ! $CLI profile show "$PROFILE" >/dev/null 2>&1; then
  run "$CLI" profile create "$PROFILE"
elif [ "$DRY_RUN" = 1 ]; then
  run "$CLI" profile create "$PROFILE"
fi

run "$CLI" profile set "$PROFILE" \
  security.privileged=false \
  security.nesting=true \
  limits.memory="$MEMORY_LIMIT" \
  limits.cpu="$CPU_LIMIT" \
  limits.processes="$PIDS_LIMIT"

if [ "$DRY_RUN" = 0 ] && $CLI profile device show "$PROFILE" | grep -q '^root:'; then
  run "$CLI" profile device set "$PROFILE" root path=/ pool="$POOL"
else
  run "$CLI" profile device add "$PROFILE" root disk path=/ pool="$POOL"
fi
if [ -n "$ROOT_SIZE" ] && [[ "$POOL_DRIVER" == "btrfs" || "$POOL_DRIVER" == "zfs" || "$DRY_RUN" = 1 ]]; then
  run "$CLI" profile device set "$PROFILE" root size="$ROOT_SIZE"
fi

if [ "$DRY_RUN" = 0 ] && $CLI profile device show "$PROFILE" | grep -q '^eth0:'; then
  run "$CLI" profile device set "$PROFILE" eth0 network="$BRIDGE"
else
  run "$CLI" profile device add "$PROFILE" eth0 nic network="$BRIDGE"
fi

echo "Done. Network=$BRIDGE ($SUBNET), ACL=$ACL, Profile=$PROFILE (callback=${GW_IP}:${CALLBACK_PORT})."
