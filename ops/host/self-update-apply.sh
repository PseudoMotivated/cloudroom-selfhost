#!/bin/sh
set -eu

if [ -z "${UPDATER_BIN:-}" ]; then
  UPDATER_BIN=/opt/cloudroom/cloudroom-self-update-apply
  recovery="${UPDATER_BIN}.prev"
  journal="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}/.apply-artifacts.json"
  if [ -f "$journal" ] && [ -x "$recovery" ]; then
    UPDATER_BIN="$recovery"
  fi
fi

exec "$UPDATER_BIN" self-update-apply "$@"
