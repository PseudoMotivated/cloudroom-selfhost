#!/usr/bin/env bash
# Request an atomic self-update of cloudroom-server without sudo.
# Writes a validated request into /var/lib/cloudroom-selfupdate/spec.json,
# which triggers cloudroom-selfupdate.path -> cloudroom-selfupdate.service.
set -euo pipefail

REQ_DIR="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}"
SPEC_FILE="${REQ_DIR}/spec.json"
RESULT_FILE="${REQ_DIR}/result.json"
LOG_FILE="${REQ_DIR}/status.log"
REPO="${CLOUDROOM_SELFHOST_REPO:-PseudoMotivated/cloudroom-selfhost}"
SOURCE=""
REF=""
SHOW_STATUS=0
TIMEOUT_SECS=120

usage() {
  cat <<'EOF'
Usage: cloudroom-self-update [options]

Options:
  --ci [BRANCH]        Deploy latest passing CI build (bridge + WASM) from BRANCH (default: main)
  --release [TAG]      Deploy GitHub Release TAG or latest (default: latest)
  --gui [BRANCH]       Build & deploy patched GUI (/opt/cloudroom-gui) on-server from BRANCH (default: ui-custom)
  --repo OWNER/REPO    Repository (must be allowlisted in /etc/cloudroom-selfhost/self-update.conf)
  --status             Print last update result and log
  --timeout SECS       Max seconds to wait for completion (default: 120, or 360 for --gui)
  -h, --help           Show this help
EOF
}

fail() { echo "cloudroom-self-update error: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --ci)
      SOURCE="ci"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        REF="$2"; shift 2
      else
        REF="main"; shift
      fi
      ;;
    --release)
      SOURCE="release"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        REF="$2"; shift 2
      else
        REF="latest"; shift
      fi
      ;;
    --gui)
      SOURCE="gui"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then
        REF="$2"; shift 2
      else
        REF="ui-custom"; shift
      fi
      [ "$TIMEOUT_SECS" = 120 ] && TIMEOUT_SECS=360
      ;;
    --repo) REPO=${2:-}; shift 2 ;;
    --status) SHOW_STATUS=1; shift ;;
    --timeout) TIMEOUT_SECS=${2:-120}; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

if [ "$SHOW_STATUS" = 1 ]; then
  [ -r "$RESULT_FILE" ] && cat "$RESULT_FILE" || echo "No update result recorded yet."
  [ -r "$LOG_FILE" ] && { echo "--- status.log ---"; cat "$LOG_FILE"; }
  exit 0
fi

[ -n "$SOURCE" ] || { usage; exit 1; }
[ -w "$REQ_DIR" ] || fail "cannot write to $REQ_DIR (is cloudroom-selfupdate configured on this server?)"

REQ_ID="upd-$(date +%s)-$$"
TMP_SPEC="${REQ_DIR}/.spec.${REQ_ID}.tmp"
python3 - "$TMP_SPEC" "$REQ_ID" "$SOURCE" "$REF" "$REPO" <<'PY'
import json, sys
out, rid, src, ref, repo = sys.argv[1:6]
with open(out, "w", encoding="utf-8") as f:
    json.dump({"id": rid, "source": src, "ref": ref, "repo": repo}, f, indent=2)
    f.write("\n")
PY
mv -f "$TMP_SPEC" "$SPEC_FILE"

echo "Queued update $REQ_ID ($SOURCE:$REF from $REPO); waiting for completion..."
DEADLINE=$(( $(date +%s) + TIMEOUT_SECS ))
while [ "$(date +%s)" -lt "$DEADLINE" ]; do
  if [ -r "$RESULT_FILE" ]; then
    GOT_ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("id",""))' "$RESULT_FILE" 2>/dev/null || true)
    if [ "$GOT_ID" = "$REQ_ID" ]; then
      cat "$RESULT_FILE"
      STATUS=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("status",""))' "$RESULT_FILE" 2>/dev/null || true)
      if [ "$STATUS" = "ok" ]; then
        exit 0
      fi
      [ -r "$LOG_FILE" ] && { echo "--- status.log ---"; tail -n 30 "$LOG_FILE"; }
      exit 1
    fi
  fi
  sleep 1
done

fail "timed out waiting for update $REQ_ID (check cloudroom-self-update --status)"
