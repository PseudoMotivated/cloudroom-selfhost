#!/usr/bin/env bash
# Deploy or upgrade cloudroom-stdb-bridge, SpacetimeDB WASM module, and helper scripts
# on a running LXD `cloudroom-server` container (zero downtime to existing sandboxes).
#
# Supports deploying either from a local build (target/release/) or directly from a
# GitHub Release tag (--from-release v0.1.0, requiring zero local Rust builds).
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_CT="${CLOUDROOM_SERVER_CT:-cloudroom-server}"
FROM_RELEASE=""
GITHUB_REPO="${CLOUDROOM_SELFHOST_REPO:-PseudoMotivated/cloudroom-selfhost}"
STDB_DB="${SPACETIMEDB_DB:-cloudroom}"
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: deploy-server.sh [options]

Options:
  --container NAME          Target LXD container name (default: cloudroom-server)
  --from-release TAG        Download prebuilt bridge + WASM from GitHub Release TAG (e.g. v0.1.0 or latest)
  --repo OWNER/REPO         GitHub repo for --from-release (default: PseudoMotivated/cloudroom-selfhost)
  --stdb-db NAME            SpacetimeDB database name (default: cloudroom)
  --dry-run                 Print actions without modifying the container
  -h, --help                Show this help
EOF
}

fail() { echo "deploy-server failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --container) SERVER_CT=${2:-}; shift 2 ;;
    --from-release) FROM_RELEASE=${2:-}; shift 2 ;;
    --repo) GITHUB_REPO=${2:-}; shift 2 ;;
    --stdb-db) STDB_DB=${2:-}; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

command -v lxc >/dev/null || fail "lxc (LXD) CLI is required"

TMP_STAGE=""
cleanup() {
  local rc=$?
  [ -n "$TMP_STAGE" ] && rm -rf "$TMP_STAGE" || true
  exit "$rc"
}
trap cleanup EXIT

if [ -n "$FROM_RELEASE" ]; then
  TMP_STAGE=$(mktemp -d)
  if [ "$FROM_RELEASE" = "latest" ]; then
    API_URL="https://api.github.com/repos/${GITHUB_REPO}/releases/latest"
  else
    API_URL="https://api.github.com/repos/${GITHUB_REPO}/releases/tags/${FROM_RELEASE}"
  fi
  echo "Fetching release metadata from ${API_URL}..."
  if [ "$DRY_RUN" = 1 ]; then
    echo "[dry-run] download cloudroom-stdb-bridge-linux-x86_64 and cloudroom_stdb_module.wasm"
    BRIDGE_BIN="$TMP_STAGE/cloudroom-stdb-bridge"
    WASM_BIN="$TMP_STAGE/cloudroom_stdb_module.wasm"
  else
    python3 - "$API_URL" "$TMP_STAGE" <<'PY'
import json, pathlib, sys, urllib.request
api_url, stage = sys.argv[1], pathlib.Path(sys.argv[2])
req = urllib.request.Request(api_url, headers={"Accept": "application/vnd.github+json", "User-Agent": "cloudroom-selfhost"})
with urllib.request.urlopen(req, timeout=30) as r:
    rel = json.load(r)
want = {
    "cloudroom-stdb-bridge-linux-x86_64": stage / "cloudroom-stdb-bridge",
    "cloudroom_stdb_module.wasm": stage / "cloudroom_stdb_module.wasm",
}
found = {}
for asset in rel.get("assets", []):
    if asset["name"] in want:
        urllib.request.urlretrieve(asset["browser_download_url"], want[asset["name"]])
        found[asset["name"]] = True
missing = [k for k in want if k not in found]
if missing:
    raise SystemExit(f"Release missing expected assets: {missing}")
PY
    chmod 755 "$TMP_STAGE/cloudroom-stdb-bridge"
    BRIDGE_BIN="$TMP_STAGE/cloudroom-stdb-bridge"
    WASM_BIN="$TMP_STAGE/cloudroom_stdb_module.wasm"
  fi
else
  BRIDGE_BIN="$REPO_ROOT/target/release/cloudroom-stdb-bridge"
  WASM_BIN="$REPO_ROOT/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm"
  if [ "$DRY_RUN" = 0 ]; then
    [ -x "$BRIDGE_BIN" ] || fail "missing $BRIDGE_BIN (run bash ops/build-all.sh or pass --from-release)"
    [ -f "$WASM_BIN" ] || fail "missing $WASM_BIN (run bash ops/build-all.sh or pass --from-release)"
  fi
fi

run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

echo "Deploying to LXD container '${SERVER_CT}'..."
run lxc file push "$BRIDGE_BIN" "${SERVER_CT}/opt/cloudroom/cloudroom-stdb-bridge.new" --mode 0755 --uid 0 --gid 0
run lxc file push "$WASM_BIN" "${SERVER_CT}/opt/cloudroom/cloudroom_stdb_module.wasm" --mode 0644 --uid 0 --gid 0
run lxc file push "$REPO_ROOT/ops/tailnet-gui-proxy.mjs" "${SERVER_CT}/usr/local/lib/cloudroom-selfhost/tailnet-gui-proxy.mjs" --mode 0755 --uid 0 --gid 0
run lxc file push "$REPO_ROOT/ops/action-graph.sh" "${SERVER_CT}/usr/local/bin/cloudroom-action-graph" --mode 0755 --uid 0 --gid 0
run lxc file push "$REPO_ROOT/ops/consolidate-to-stdb.sh" "${SERVER_CT}/usr/local/bin/cloudroom-consolidate" --mode 0755 --uid 0 --gid 0

run lxc exec "$SERVER_CT" -- env STDB_DB="$STDB_DB" bash -euo pipefail -c '
  mv -f /opt/cloudroom/cloudroom-stdb-bridge.new /opt/cloudroom/cloudroom-stdb-bridge
  SPACETIME_BIN=$(command -v spacetime || echo /root/.local/bin/spacetime)
  "$SPACETIME_BIN" publish --server http://127.0.0.1:3000 -y -b /opt/cloudroom/cloudroom_stdb_module.wasm "$STDB_DB"
  systemctl restart cloudroom-bridge.service cloudroom-tailnet-proxy.service
  for i in $(seq 1 20); do
    if curl -fsS http://127.0.0.1:9860/health >/dev/null 2>&1 && curl -fsS http://127.0.0.1:39887/__tailnet_proxy_health >/dev/null 2>&1; then
      echo "Deployed and healthy after ${i}s"
      exit 0
    fi
    sleep 1
  done
  echo "Health check timed out after deploy" >&2
  exit 1
'
