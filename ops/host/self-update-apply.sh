#!/bin/sh
set -eu

if [ -z "${BRIDGE_BIN:-}" ]; then
  BRIDGE_BIN=/opt/cloudroom/cloudroom-stdb-bridge
  recovery="${BRIDGE_BIN}.prev"
  journal="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}/.apply-artifacts.json"
  if [ -f "$journal" ] && [ -x "$recovery" ]; then
    BRIDGE_BIN="$recovery"
  fi
fi

exec "$BRIDGE_BIN" self-update-apply "$@"
