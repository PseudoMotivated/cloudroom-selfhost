#!/bin/sh
set -eu

if [ -z "${BRIDGE_BIN:-}" ]; then
  recovery=/opt/cloudroom/cloudroom-stdb-bridge.prev
  journal="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}/.apply-artifacts.json"
  for candidate in /usr/local/bin/cloudroom-stdb-bridge "$recovery" /opt/cloudroom/cloudroom-stdb-bridge; do
    if [ "$candidate" = "$recovery" ] && [ ! -f "$journal" ]; then
      continue
    fi
    if [ -x "$candidate" ]; then
      BRIDGE_BIN="$candidate"
      break
    fi
  done
fi

if [ -z "${BRIDGE_BIN:-}" ]; then
  echo "ERROR: cloudroom-stdb-bridge binary not found" >&2
  exit 1
fi

exec "$BRIDGE_BIN" self-update-apply "$@"
