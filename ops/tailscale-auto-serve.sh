#!/usr/bin/env bash
# Wait for Tailscale authentication, then bind `tailscale serve` to the local
# tailnet-gui-proxy and record ROOM_APP_URL for Cloudroom GUI.
set -euo pipefail

PROXY_PORT="${TAILNET_PROXY_LISTEN_PORT:-39887}"
GUI_ENV="${CLOUDROOM_GUI_ENV:-/etc/cloudroom-selfhost/gui.env}"
STATE_DIR="${CLOUDROOM_CONTROL_PLANE_DATA_DIR:-/var/lib/cloudroom-selfhost}"

STATE=$(tailscale status --json 2>/dev/null | python3 -c 'import sys,json; print(json.load(sys.stdin).get("BackendState",""))' || true)
if [ "$STATE" != "Running" ]; then
  echo "Sign in with tailscale up before enabling Cloudroom Tailnet Serve."
  exit 1
fi

DNS=$(tailscale status --json | python3 -c 'import sys,json; print((json.load(sys.stdin).get("Self",{}).get("DNSName") or "").rstrip("."))')
if [ -z "$DNS" ]; then
  echo "Tailscale running but MagicDNS DNSName is empty; enable MagicDNS + HTTPS in Tailscale admin console." >&2
  exit 1
fi

URL="https://${DNS}"
echo "Configuring tailscale serve for ${URL} -> http://127.0.0.1:${PROXY_PORT}"
tailscale serve --bg "http://127.0.0.1:${PROXY_PORT}"
mkdir -p "$STATE_DIR"
printf '%s\n' "$URL" > "${STATE_DIR}/tailnet-url.txt"

if [ -f "$GUI_ENV" ] && ! grep -qx "ROOM_APP_URL=${URL}" "$GUI_ENV" 2>/dev/null; then
  sed -i '/^ROOM_APP_URL=/d' "$GUI_ENV"
  printf 'ROOM_APP_URL=%s\n' "$URL" >> "$GUI_ENV"
  systemctl restart cloudroom-gui.service cloudroom-tailnet-proxy.service
fi

tailscale serve status
