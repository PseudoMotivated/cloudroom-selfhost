#!/usr/bin/env bash
set -euo pipefail

REQ_DIR="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}"
SPEC_FILE="${REQ_DIR}/inbox/spec.json"
RESULT_FILE="${REQ_DIR}/result.json"
TEMPLATE_STATE_FILE="${CLOUDROOM_TEMPLATE_STATE_FILE:-${REQ_DIR}/template-state.json}"
LOG_FILE="${REQ_DIR}/status.log"
REPO="${CLOUDROOM_SELFHOST_REPO:-PseudoMotivated/cloudroom-selfhost}"

if [ "$(id -u)" -eq 0 ] && [ -z "${CLOUDROOM_SELF_UPDATE_NO_DROP:-}" ] &&
  [ "$REQ_DIR" = /var/lib/cloudroom-selfupdate ] && id cloudroom-ctrl >/dev/null 2>&1; then
  update_env=(CLOUDROOM_SELF_UPDATE_NO_DROP=1 "CLOUDROOM_SELFHOST_REPO=$REPO")
  if [ "${CLOUDROOM_TEMPLATE_STATE_FILE+x}" = x ]; then
    update_env+=("CLOUDROOM_TEMPLATE_STATE_FILE=$CLOUDROOM_TEMPLATE_STATE_FILE")
  fi
  exec runuser -u cloudroom-ctrl -- env "${update_env[@]}" "$0" "$@"
fi

SOURCE=""
REF=""
CORE_VERSION=""
TEMPLATE_GPU=0
SHOW_STATUS=0
TIMEOUT_SECS=""

usage() {
  cat <<'EOF'
Usage: cloudroom-self-update [options]

Options:
  --ci [BRANCH]            Deploy latest passing CI build (bridge + WASM) from BRANCH (default: main)
  --release [TAG]          Deploy GitHub Release TAG or latest (default: latest)
  --gui [BRANCH]           Build & deploy patched GUI (/opt/cloudroom-gui) on-server from BRANCH (default: ui-custom)
  --template [REF]         Stage, canary-verify, and atomically promote a new LXD sandbox template from REF (default: main)
  --core-version X.Y.Z     Pin Cloudroom Core release version (only valid with --template)
  --gpu                    Include CUDA userspace in template build (only valid with --template)
  --template-rollback      Atomically roll back active sandbox template pointer to the previous generation
  --plan [TAG]             Preview declarative Ansible server drift (--check --diff) for TAG (default: latest)
  --apply [TAG]            Converge durable server infrastructure via Ansible for TAG (default: latest)
  --repo OWNER/REPO        Repository (must be allowlisted in /etc/cloudroom-selfhost/self-update.conf)
  --status                 Print active template state, last update result, and log
  --timeout SECS           Max seconds to wait for completion
  -h, --help               Show this help
EOF
}

fail() { echo "cloudroom-self-update error: $*" >&2; exit 1; }

find_bridge_bin() {
  local cand
  for cand in /opt/cloudroom/cloudroom-stdb-bridge /usr/local/bin/cloudroom-stdb-bridge "$(command -v cloudroom-stdb-bridge 2>/dev/null || true)"; do
    if [ -n "$cand" ] && [ -x "$cand" ]; then
      echo "$cand"
      return 0
    fi
  done
  return 1
}

while [ $# -gt 0 ]; do
  case "$1" in
    --ci)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="ci"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="main"; shift; fi
      ;;
    --release)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="release"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="latest"; shift; fi
      ;;
    --gui)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="gui"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="ui-custom"; shift; fi
      ;;
    --template)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="template"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="main"; shift; fi
      ;;
    --core-version) CORE_VERSION=${2:?Missing Core version}; shift 2 ;;
    --gpu) TEMPLATE_GPU=1; shift ;;
    --template-rollback)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="template_rollback"
      shift
      ;;
    --plan)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="infra_plan"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="latest"; shift; fi
      ;;
    --apply)
      [ -z "$SOURCE" ] || fail "specify only one operation"
      SOURCE="infra_apply"
      if [ $# -ge 2 ] && [[ "$2" != --* ]]; then REF="$2"; shift 2; else REF="latest"; shift; fi
      ;;
    --repo) REPO=${2:?Missing repository}; shift 2 ;;
    --status) SHOW_STATUS=1; shift ;;
    --timeout) TIMEOUT_SECS=${2:?Missing timeout}; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

BRIDGE_BIN=$(find_bridge_bin || true)

if [ "$SHOW_STATUS" = 1 ]; then
  if [ -n "$BRIDGE_BIN" ]; then
    "$BRIDGE_BIN" state show-status --state "$TEMPLATE_STATE_FILE" --result "$RESULT_FILE"
  else
    [ -r "$TEMPLATE_STATE_FILE" ] && { echo "--- template-state.json ---"; cat "$TEMPLATE_STATE_FILE"; }
    [ -r "$RESULT_FILE" ] && { echo "--- result.json ---"; cat "$RESULT_FILE"; } || echo "No update result recorded yet."
  fi
  [ -r "$LOG_FILE" ] && { echo "--- status.log ---"; cat "$LOG_FILE"; }
  exit 0
fi

[ -n "$SOURCE" ] || { usage; exit 1; }
if [ "$SOURCE" != "template" ] && { [ -n "$CORE_VERSION" ] || [ "$TEMPLATE_GPU" = 1 ]; }; then
  fail "--core-version and --gpu are only valid with --template"
fi
[ -w "$REQ_DIR/inbox" ] || fail "cannot submit to $REQ_DIR/inbox"
exec 9<>"$REQ_DIR/inbox/submit.lock"
flock -n 9 || fail "another update is in progress"
if [ -r "$SPEC_FILE" ]; then
  python3 - "$SPEC_FILE" "$RESULT_FILE" <<'PYTHON' || fail "another update is pending; check --status"
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as spec, open(sys.argv[2], encoding="utf-8") as result:
        sys.exit(json.load(spec)["id"] != json.load(result)["id"])
except (ValueError, KeyError, OSError):
    sys.exit(1)
PYTHON
fi

if [ -z "$TIMEOUT_SECS" ]; then
  case "$SOURCE" in
    template|infra_apply) TIMEOUT_SECS=900 ;;
    gui|infra_plan) TIMEOUT_SECS=360 ;;
    *) TIMEOUT_SECS=120 ;;
  esac
fi

[[ "$TIMEOUT_SECS" =~ ^[1-9][0-9]{0,5}$ ]] || fail "--timeout must be a positive number of seconds"
REQ_ID="upd-$(date +%s)-$$"
if [ -n "$BRIDGE_BIN" ]; then
  SPEC_ARGS=(
    state write-spec
    --file "$SPEC_FILE"
    --id "$REQ_ID"
    --source "$SOURCE"
    --repo "$REPO"
  )
  [ -n "$REF" ] && SPEC_ARGS+=(--ref "$REF")
  [ -n "$CORE_VERSION" ] && SPEC_ARGS+=(--core-version "$CORE_VERSION")
  [ "$TEMPLATE_GPU" = 1 ] && SPEC_ARGS+=(--gpu)
  "$BRIDGE_BIN" "${SPEC_ARGS[@]}"
else
  TMP_SPEC="${REQ_DIR}/inbox/.spec.${REQ_ID}.tmp"
  python3 - "$TMP_SPEC" "$REQ_ID" "$SOURCE" "$REF" "$REPO" "$CORE_VERSION" "$TEMPLATE_GPU" <<'PY'
import json, sys
out, rid, src, ref, repo, cver, gpu = sys.argv[1:8]
doc = {"id": rid, "source": src, "repo": repo}
if ref:
    doc["ref"] = ref
if src == "template":
    if cver:
        doc["coreVersion"] = cver
    doc["gpu"] = gpu == "1"
with open(out, "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
PY
  mv -f "$TMP_SPEC" "$SPEC_FILE"
fi

echo "Queued update $REQ_ID ($SOURCE:${REF:-local} from $REPO); waiting for completion..."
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
      [ -r "$LOG_FILE" ] && { echo "--- status.log ---"; tail -n 40 "$LOG_FILE"; }
      exit 1
    fi
  fi
  sleep 1
done

fail "timed out waiting for update $REQ_ID (check cloudroom-self-update --status)"
