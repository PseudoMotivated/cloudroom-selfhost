#!/usr/bin/env bash
# Configure a fresh Ubuntu 24.04 host (self-hosted Linux) to run self-hosted Cloudroom:
#   - Zero Docker
#   - Zero Node.js required for the control plane (SpacetimeDB + pure-Rust cloudroom-stdb-bridge)
#   - Unix-socket-only Incus/LXD (explicitly disables core.https_address / :8443)
#   - spacetimedb.service (strictly loopback 127.0.0.1:3000)
#   - cloudroom-control-plane.service (/usr/local/bin/cloudroom-stdb-bridge, 9860)
#   - cloudroom-gui.service (127.0.0.1:39886) exposed only inside tailnet via tailscale serve
set -euo pipefail

BACKEND="lxd"
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVICE_USER="cloudroom-ctrl"
CTRL_HOST="0.0.0.0"
CTRL_PORT="9860"
BRIDGE_GW="10.244.0.1"
GUI_PORT="39886"
TAILNET_PROXY_PORT="39887"
STDB_URL="http://127.0.0.1:3000"
STDB_DB="cloudroom"
SPACETIMEDB_BIN=""
TAILNET_URL=""
BUILD_BRIDGE=0
PUBLISH_STDB=0
DRY_RUN=0

ENV_DIR="/etc/cloudroom-selfhost"
DATA_DIR="/var/lib/cloudroom-selfhost"
STDB_DATA_DIR="/var/lib/cloudroom-stdb"
GUI_DATA_DIR="/var/lib/cloudroom-gui"
BRIDGE_INSTALL_PATH="/usr/local/bin/cloudroom-stdb-bridge"

usage() {
  cat <<'EOF'
Usage: setup-host.sh [options]

Options:
  --backend lxd                Container runtime CLI (default: lxd)
  --repo-root PATH             Path to cloudroom repo checkout (default: auto-detected)
  --service-user USER          Dedicated host user for SpacetimeDB, control-plane & GUI (default: cloudroom-ctrl)
  --ctrl-port PORT             Control-plane listen port (default: 9860)
  --bridge-gw IP               Isolated bridge gateway IP for Core callbacks (default: 10.244.0.1)
  --gui-port PORT              GUI server loopback port (default: 39886)
  --stdb-url URL               SpacetimeDB server URL (default: http://127.0.0.1:3000)
  --stdb-db NAME               SpacetimeDB database name (default: cloudroom)
  --spacetimedb-bin PATH       Path to spacetime CLI binary (default: auto-detect)
  --build                      Build target/release/cloudroom-stdb-bridge via cargo
  --publish-stdb               Publish crates/stdb-module after starting spacetimedb.service
  --tailnet-url https://...    Override detected Tailscale HTTPS URL for ROOM_APP_URL
  --dry-run                    Print actions without mutating the host
  -h, --help                   Show this help
EOF
}

fail() { echo "setup-host failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --backend) BACKEND=${2:-}; shift 2 ;;
    --repo-root) REPO_ROOT=${2:-}; shift 2 ;;
    --service-user) SERVICE_USER=${2:-}; shift 2 ;;
    --ctrl-port) CTRL_PORT=${2:-}; shift 2 ;;
    --bridge-gw) BRIDGE_GW=${2:-}; shift 2 ;;
    --gui-port) GUI_PORT=${2:-}; shift 2 ;;
    --stdb-url) STDB_URL=${2:-}; shift 2 ;;
    --stdb-db) STDB_DB=${2:-}; shift 2 ;;
    --spacetimedb-bin) SPACETIMEDB_BIN=${2:-}; shift 2 ;;
    --build) BUILD_BRIDGE=1; shift ;;
    --publish-stdb) PUBLISH_STDB=1; shift ;;
    --tailnet-url) TAILNET_URL=${2:-}; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '[dry-run]'
    printf ' %q' "$@"
    printf '\n'
    return 0
  fi
  "$@"
}

if [ "$DRY_RUN" = 0 ] && [ "$(id -u)" != 0 ]; then
  fail "run as root (e.g. sudo bash ops/setup-host.sh)"
fi

detect_cli() {
  case "$BACKEND" in
    incus) command -v incus >/dev/null || fail "incus CLI not found"; echo incus ;;
    lxd)   command -v lxc >/dev/null || fail "lxc (LXD) CLI not found"; echo lxc ;;
    auto)
      if command -v incus >/dev/null; then echo incus
      elif command -v lxc >/dev/null; then echo lxc
      elif [ "$DRY_RUN" = 1 ]; then echo incus
      else fail "neither incus nor lxc (LXD) CLI found"
      fi
      ;;
    *) fail "invalid --backend: $BACKEND (expected auto, incus, or lxd)" ;;
  esac
}

detect_spacetimedb_bin() {
  if [ -n "$SPACETIMEDB_BIN" ]; then
    [ "$DRY_RUN" = 1 ] || [ -x "$SPACETIMEDB_BIN" ] || fail "spacetime binary not executable: $SPACETIMEDB_BIN"
    echo "$SPACETIMEDB_BIN"
    return 0
  fi
  local candidate
  for candidate in \
    "$(command -v spacetime || true)" \
    /usr/local/bin/spacetime \
    /opt/spacetimedb/spacetime; do
    if [ -n "$candidate" ] && [ -x "$candidate" ]; then
      echo "$candidate"
      return 0
    fi
  done
  if [ "$DRY_RUN" = 1 ]; then
    echo "/usr/local/bin/spacetime"
    return 0
  fi
  fail "spacetime CLI not found; install SpacetimeDB (e.g. curl -sSf https://install.spacetimedb.com | sh) or pass --spacetimedb-bin"
}

CLI=$(detect_cli)
SOCKET_GROUP=$([ "$CLI" = incus ] && echo incus-admin || echo lxd)
STDB_BIN=$(detect_spacetimedb_bin)
BRIDGE_BUILD_PATH="${REPO_ROOT}/target/release/cloudroom-stdb-bridge"
STDB_MODULE_PATH="${REPO_ROOT}/crates/stdb-module"

# 1. Build/install the pure-Rust control-plane bridge binary (no Node.js required).
if [ "$BUILD_BRIDGE" = 1 ]; then
  if [ "$DRY_RUN" = 1 ]; then
    echo "[dry-run] (cd $REPO_ROOT && cargo build --locked --release -p cloudroom-stdb-bridge --bin cloudroom-stdb-bridge)"
  else
    command -v cargo >/dev/null || fail "cargo is required for --build"
    echo "Building cloudroom-stdb-bridge (release)..."
    (cd "$REPO_ROOT" && cargo build --locked --release -p cloudroom-stdb-bridge --bin cloudroom-stdb-bridge)
  fi
fi

if [ -x "$BRIDGE_BUILD_PATH" ]; then
  echo "Installing $BRIDGE_BUILD_PATH -> $BRIDGE_INSTALL_PATH..."
  run install -m 755 -o root -g root "$BRIDGE_BUILD_PATH" "$BRIDGE_INSTALL_PATH"
elif [ "$DRY_RUN" = 1 ]; then
  echo "[dry-run] verify or install $BRIDGE_INSTALL_PATH (from $BRIDGE_BUILD_PATH or preinstalled binary)"
elif [ ! -x "$BRIDGE_INSTALL_PATH" ]; then
  fail "missing $BRIDGE_INSTALL_PATH; build with --build or install $BRIDGE_BUILD_PATH to $BRIDGE_INSTALL_PATH"
fi

# Node.js is NOT required for the control plane; it is only used by optional cloudroom-gui.service.
NODE_BIN=$(command -v node || true)
INSTALL_GUI=0
if [ -n "$NODE_BIN" ]; then
  if [ "$DRY_RUN" = 0 ]; then
    if "$NODE_BIN" -e '
      const [maj, min] = process.versions.node.split(".").map(Number);
      process.exit(maj < 22 || (maj === 22 && min < 18) ? 1 : 0);
    '; then
      INSTALL_GUI=1
    else
      echo "Warning: Node.js at $NODE_BIN is older than 22.18.0; skipping cloudroom-gui.service (control plane needs no Node.js)." >&2
    fi
  else
    INSTALL_GUI=1
  fi
else
  echo "Note: Node.js not found; skipping cloudroom-gui.service (SpacetimeDB + Rust control plane do not require Node.js)."
fi

# 2. Enforce Unix-socket-only Incus/LXD (never expose :8443 on TCP).
echo "Enforcing Unix-socket-only $CLI (disabling core.https_address)..."
run "$CLI" config unset core.https_address || true
if [ "$DRY_RUN" = 0 ]; then
  https_addr=$($CLI config get core.https_address 2>/dev/null || true)
  [ -z "$https_addr" ] || fail "$CLI core.https_address is still set to '$https_addr'; refusing to continue"
fi

# 3. Dedicated service user (member of incus-admin/lxd for Unix-socket access only).
echo "Ensuring service user '$SERVICE_USER' exists with group '$SOCKET_GROUP'..."
if [ "$DRY_RUN" = 0 ]; then
  if ! id "$SERVICE_USER" >/dev/null 2>&1; then
    useradd --system --user-group --create-home --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$SERVICE_USER"
  fi
  usermod -aG "$SOCKET_GROUP" "$SERVICE_USER"
  install -d -m 750 -o root -g "$SERVICE_USER" "$ENV_DIR"
  install -d -m 700 -o "$SERVICE_USER" -g "$SERVICE_USER" \
    "$DATA_DIR" "$STDB_DATA_DIR" "$STDB_DATA_DIR/data" "$GUI_DATA_DIR"
else
  run useradd --system --user-group --create-home --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$SERVICE_USER"
  run usermod -aG "$SOCKET_GROUP" "$SERVICE_USER"
  run install -d -m 750 -o root -g "$SERVICE_USER" "$ENV_DIR"
  run install -d -m 700 -o "$SERVICE_USER" -g "$SERVICE_USER" \
    "$DATA_DIR" "$STDB_DATA_DIR" "$STDB_DATA_DIR/data" "$GUI_DATA_DIR"
fi

# 4. Resolve Tailscale HTTPS origin (if available) for ROOM_APP_URL.
if [ -z "$TAILNET_URL" ] && command -v tailscale >/dev/null; then
  if [ "$DRY_RUN" = 0 ]; then
    dns_name=$(tailscale status --json 2>/dev/null | python3 -c 'import json,sys; print((json.load(sys.stdin).get("Self",{}).get("DNSName") or "").rstrip("."))' 2>/dev/null || true)
    [ -z "$dns_name" ] || TAILNET_URL="https://$dns_name"
  else
    TAILNET_URL="https://cloudroom.tailnet.ts.net"
  fi
fi
APP_URL=${TAILNET_URL:-"http://127.0.0.1:${GUI_PORT}"}
WEBSITE_URL="http://127.0.0.1:${CTRL_PORT}"
CALLBACK_URL="http://127.0.0.1:${CTRL_PORT}/api/core"

# 5. Write protected env files idempotently (never rotate existing tokens on re-run).
if [ "$DRY_RUN" = 1 ]; then
  echo "[dry-run] write $ENV_DIR/control-plane.env (with SPACETIMEDB_URL=$STDB_URL SPACETIMEDB_DB=$STDB_DB SPACETIMEDB_TOKEN=)"
  [ "$INSTALL_GUI" = 1 ] && echo "[dry-run] write $ENV_DIR/gui.env"
else
  if [ ! -f "$ENV_DIR/control-plane.env" ]; then
    bootstrap_token=$(openssl rand -hex 32)
    desktop_token=$(openssl rand -hex 32)
    account_id=$(python3 -c 'import uuid; print(uuid.uuid4())')
    (
      umask 077
      set -C
      cat > "$ENV_DIR/control-plane.env" <<EOF
RUST_LOG=info
SPACETIMEDB_URL=${STDB_URL}
SPACETIMEDB_DB=${STDB_DB}
SPACETIMEDB_TOKEN=
CLOUDROOM_CONTROL_PLANE_HOST=${CTRL_HOST}
CLOUDROOM_CONTROL_PLANE_PORT=${CTRL_PORT}
CLOUDROOM_CONTROL_PLANE_CORE_URL=${CALLBACK_URL}
CLOUDROOM_WEBSITE_URL=${WEBSITE_URL}
CLOUDROOM_CONTROL_PLANE_DATA_DIR=${DATA_DIR}
CLOUDROOM_CONTROL_PLANE_ACCOUNT_ID=${account_id}
CLOUDROOM_CONTROL_PLANE_ACCOUNT_EMAIL=selfhost@local.invalid
CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN=${desktop_token}
CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN=${bootstrap_token}
CLOUDROOM_SANDBOX_TEMPLATE=cloudroom-sandbox
CLOUDROOM_SANDBOX_PROFILES=cloudroom-sandbox
CLOUDROOM_SANDBOX_MEMORY_LIMIT=8GiB
CLOUDROOM_SANDBOX_CPU_LIMIT=4
CLOUDROOM_SANDBOX_PIDS_LIMIT=8192
CLOUDROOM_SANDBOX_ATTACH_GPU=false
CLOUDROOM_TELEMETRY=false
EOF
    )
    chown root:"$SERVICE_USER" "$ENV_DIR/control-plane.env"
    chmod 640 "$ENV_DIR/control-plane.env"
  else
    echo "$ENV_DIR/control-plane.env already exists; keeping existing tokens."
    if ! grep -q '^SPACETIMEDB_URL=' "$ENV_DIR/control-plane.env"; then
      echo "Warning: $ENV_DIR/control-plane.env lacks SPACETIMEDB_URL; add SPACETIMEDB_URL=${STDB_URL}, SPACETIMEDB_DB=${STDB_DB}, and optional SPACETIMEDB_TOKEN=." >&2
    fi
  fi

  if [ "$INSTALL_GUI" = 1 ]; then
    if [ ! -f "$ENV_DIR/gui.env" ]; then
      bootstrap_token=$(awk -F= '/^CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN=/{print $2}' "$ENV_DIR/control-plane.env" || true)
      (
        umask 077
        set -C
        cat > "$ENV_DIR/gui.env" <<EOF
NODE_ENV=production
ROOM_SERVER_BIND_HOST=127.0.0.1
ROOM_SERVER_PORT=${GUI_PORT}
ROOM_APP_URL=${APP_URL}
ROOM_DATA_DIR=${GUI_DATA_DIR}
CLOUDROOM_WEBSITE_URL=${WEBSITE_URL}
CLOUDROOM_SELFHOST_BOOTSTRAP=1
CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN=${bootstrap_token}
CLOUDROOM_TELEMETRY=false
ROOM_TELEMETRY=false
DO_NOT_TRACK=1
EOF
      )
      chown root:"$SERVICE_USER" "$ENV_DIR/gui.env"
      chmod 640 "$ENV_DIR/gui.env"
    else
      echo "$ENV_DIR/gui.env already exists; keeping existing configuration."
    fi

    if [ ! -f "$ENV_DIR/tailnet-proxy.env" ]; then
      (
        umask 077
        set -C
        cat > "$ENV_DIR/tailnet-proxy.env" <<EOF
TAILNET_PROXY_LISTEN_HOST=127.0.0.1
TAILNET_PROXY_LISTEN_PORT=${TAILNET_PROXY_PORT}
TAILNET_PROXY_UPSTREAM=http://127.0.0.1:${GUI_PORT}
TAILNET_PROXY_REQUIRE_TS_USER=1
EOF
      )
      chown root:"$SERVICE_USER" "$ENV_DIR/tailnet-proxy.env"
      chmod 640 "$ENV_DIR/tailnet-proxy.env"
    fi
  fi
fi

# 6. Install hardened systemd units.
STDB_UNIT_SRC="$REPO_ROOT/ops/systemd/spacetimedb.service"
CTRL_UNIT_SRC="$REPO_ROOT/ops/systemd/cloudroom-control-plane.service"
[ -f "$STDB_UNIT_SRC" ] || fail "missing unit template: $STDB_UNIT_SRC"
[ -f "$CTRL_UNIT_SRC" ] || fail "missing unit template: $CTRL_UNIT_SRC"

if [ "$DRY_RUN" = 1 ]; then
  echo "[dry-run] install /etc/systemd/system/spacetimedb.service (127.0.0.1:3000, data=$STDB_DATA_DIR, bin=$STDB_BIN, User=$SERVICE_USER)"
  echo "[dry-run] install /etc/systemd/system/cloudroom-control-plane.service (ExecStart=$BRIDGE_INSTALL_PATH, User=$SERVICE_USER, SupplementaryGroups=$SOCKET_GROUP)"
  [ "$INSTALL_GUI" = 1 ] && echo "[dry-run] install /etc/systemd/system/cloudroom-gui.service (127.0.0.1:$GUI_PORT)"
else
  sed \
    -e "s|@SERVICE_USER@|${SERVICE_USER}|g" \
    -e "s|@SPACETIMEDB_BIN@|${STDB_BIN}|g" \
    "$STDB_UNIT_SRC" > /etc/systemd/system/spacetimedb.service
  chmod 644 /etc/systemd/system/spacetimedb.service

  sed \
    -e "s|@SERVICE_USER@|${SERVICE_USER}|g" \
    -e "s|@SOCKET_GROUP@|${SOCKET_GROUP}|g" \
    "$CTRL_UNIT_SRC" > /etc/systemd/system/cloudroom-control-plane.service
  chmod 644 /etc/systemd/system/cloudroom-control-plane.service

  if [ "$INSTALL_GUI" = 1 ]; then
    cat > /etc/systemd/system/cloudroom-gui.service <<EOF
[Unit]
Description=Cloudroom GUI Server (self-hosted)
After=network-online.target cloudroom-control-plane.service
Wants=network-online.target cloudroom-control-plane.service

[Service]
Type=simple
User=${SERVICE_USER}
Group=${SERVICE_USER}
WorkingDirectory=${REPO_ROOT}/gui/apps/server
EnvironmentFile=${ENV_DIR}/gui.env
ExecStart=${NODE_BIN} dist/index.js
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectHome=yes
ReadWritePaths=${GUI_DATA_DIR}
UMask=0077
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF
    chmod 644 /etc/systemd/system/cloudroom-gui.service

    install -d -m 755 /usr/local/lib/cloudroom-selfhost
    install -m 755 "$REPO_ROOT/ops/tailnet-gui-proxy.mjs" /usr/local/lib/cloudroom-selfhost/tailnet-gui-proxy.mjs
    sed \
      -e "s|@SERVICE_USER@|${SERVICE_USER}|g" \
      -e "s|@ENV_DIR@|${ENV_DIR}|g" \
      -e "s|@NODE_BIN@|${NODE_BIN}|g" \
      -e "s|@GUI_DATA_DIR@|${GUI_DATA_DIR}|g" \
      "$REPO_ROOT/ops/systemd/cloudroom-tailnet-proxy.service" > /etc/systemd/system/cloudroom-tailnet-proxy.service
    chmod 644 /etc/systemd/system/cloudroom-tailnet-proxy.service
  fi
fi

run systemctl daemon-reload
run systemctl enable --now spacetimedb.service
run systemctl enable --now cloudroom-control-plane.service
[ "$INSTALL_GUI" = 1 ] && run systemctl enable --now cloudroom-gui.service cloudroom-tailnet-proxy.service

# 7. Optionally publish the SpacetimeDB control-plane module using a persistent local identity
#    (never --anonymous, which mints a throwaway identity and causes 403 Forbidden on future updates).
PUBLISH_CMD=("$STDB_BIN" publish --server "$STDB_URL" -y --module-path "$STDB_MODULE_PATH" "$STDB_DB")
if [ "$PUBLISH_STDB" = 1 ]; then
  if [ "$DRY_RUN" = 1 ]; then
    run "${PUBLISH_CMD[@]}"
  else
    [ -d "$STDB_MODULE_PATH" ] || fail "missing SpacetimeDB module directory: $STDB_MODULE_PATH"
    echo "Waiting for SpacetimeDB at ${STDB_URL}..."
    for _ in $(seq 30); do
      if curl -fsS "${STDB_URL}/v1/ping" >/dev/null 2>&1; then
        break
      fi
      sleep 1
    done
    if ! "$STDB_BIN" login show >/dev/null 2>&1; then
      echo "Minting persistent local SpacetimeDB owner identity..."
      STDB_OWNER_TOKEN=$(curl -fsS -X POST "${STDB_URL}/v1/identity" | python3 -c "import sys,json; print(json.load(sys.stdin)['token'])")
      "$STDB_BIN" login --token "$STDB_OWNER_TOKEN"
    fi
    echo "Publishing SpacetimeDB module '${STDB_DB}'..."
    "${PUBLISH_CMD[@]}"
  fi
fi

# 8. Expose GUI only inside Tailnet via tailscale serve -> caller-proof proxy (never tailscale funnel).
if [ "$INSTALL_GUI" = 1 ]; then
  if command -v tailscale >/dev/null; then
    echo "Configuring Tailscale Serve for http://127.0.0.1:${TAILNET_PROXY_PORT} (caller-proof proxy -> ${GUI_PORT})..."
    run tailscale serve --bg "http://127.0.0.1:${TAILNET_PROXY_PORT}"
    [ "$DRY_RUN" = 1 ] || tailscale serve status || true
  else
    echo "Warning: tailscale CLI not found; install Tailscale and run: tailscale serve --bg http://127.0.0.1:${TAILNET_PROXY_PORT}" >&2
  fi
fi

cat <<EOF

Host setup complete.
  SpacetimeDB:   ${STDB_URL} (db=${STDB_DB}, data=${STDB_DATA_DIR}, loopback only)
  Control plane: ${WEBSITE_URL} (binary=${BRIDGE_INSTALL_PATH}, callback=${CALLBACK_URL})
  GUI server:    $([ "$INSTALL_GUI" = 1 ] && echo "http://127.0.0.1:${GUI_PORT} (ROOM_APP_URL=${APP_URL})" || echo "skipped (Node.js not installed)")
  Runtime:       ${CLI} (Unix socket only; core.https_address unset / :8443 closed)
  Telemetry:     CLOUDROOM_TELEMETRY=false

Publish or update the SpacetimeDB control-plane module (uses persistent local owner login):
  spacetime publish --server ${STDB_URL} -y --module-path ${STDB_MODULE_PATH} ${STDB_DB}

Install the zero-invasive SpacetimeDB sync plugin into Cloudroom GUI:
  room-cli plugin install ${REPO_ROOT}/plugin --yes

Ensure host firewall allows TCP ${CTRL_PORT} only from cloudroom-br0 (${BRIDGE_GW}/24) and loopback, never WAN or tailnet.
Never expose TCP 3000 (SpacetimeDB) or 39886 (GUI) outside loopback.
EOF
