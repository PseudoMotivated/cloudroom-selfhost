#!/usr/bin/env bash
# Pure blackbox E2E test runner across two real LXD containers (cr-e2e-server + cr-e2e-client).
# Zero mocks, zero unit tests, zero smoke tests, zero Incus (LXD only).
set -euo pipefail

E2E_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$E2E_DIR/.." && pwd)
SERVER_CT="${E2E_SERVER_CT:-cr-e2e-server}"
CLIENT_CT="${E2E_CLIENT_CT:-cr-e2e-client}"
BOOTSTRAP_TOKEN="${E2E_BOOTSTRAP_TOKEN:-e2e-bootstrap-token-9988776655443322}"

command -v lxc >/dev/null || { echo "lxc (LXD) CLI is required" >&2; exit 1; }

SERVER_IP=$(lxc exec "$SERVER_CT" -- ip -4 -o addr show dev eth0 | awk '{split($4,a,"/"); print a[1]}')
[ -n "$SERVER_IP" ] || { echo "Could not resolve eth0 IPv4 for $SERVER_CT" >&2; exit 1; }

lxc file push "$E2E_DIR/blackbox-e2e.py" "${CLIENT_CT}/opt/cloudroom/blackbox-e2e.py" --mode 0755
lxc file push "$REPO_ROOT/ops/action-graph.sh" "${CLIENT_CT}/opt/cloudroom/action-graph.sh" --mode 0755
lxc file push "$REPO_ROOT/ops/consolidate-to-stdb.sh" "${CLIENT_CT}/opt/cloudroom/consolidate-to-stdb.sh" --mode 0755

echo "=== Running pure blackbox E2E: ${CLIENT_CT} -> http://${SERVER_IP}:9860 (${SERVER_CT}) ==="
lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  python3 /opt/cloudroom/blackbox-e2e.py

echo ""
echo "==> [7] In-place WASM republish + restarting SpacetimeDB + cloudroom-bridge inside ${SERVER_CT} and verifying durability..."
lxc exec "$SERVER_CT" -- bash -lc '
  set -euo pipefail
  /root/.local/bin/spacetime publish --server http://127.0.0.1:3000 -y -b /opt/cloudroom/cloudroom_stdb_module.wasm cloudroom
  systemctl restart spacetimedb.service
  for _ in $(seq 1 30); do
    curl -fsS http://127.0.0.1:3000/v1/ping >/dev/null 2>&1 && break
    sleep 0.5
  done
  systemctl restart cloudroom-bridge.service
  for _ in $(seq 1 20); do
    curl -fsS http://127.0.0.1:9860/health >/dev/null 2>&1 && break
    sleep 0.25
  done
  /snap/bin/lxc exec room-thr-e2e-parent -- systemctl is-active cloudroom.service
'

lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  python3 /opt/cloudroom/blackbox-e2e.py --verify-persistence
