#!/usr/bin/env bash
# Single executable bash CLI for the entire self-hosted Cloudroom action graph:
#   bootstrap -> wake/stop/archive/delete -> relay -> loops -> consolidate -> upstream-check -> up
set -euo pipefail

OPS_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$OPS_DIR/.." && pwd)

BRIDGE_URL="${CLOUDROOM_WEBSITE_URL:-http://127.0.0.1:9860}"
BRIDGE_URL="${BRIDGE_URL%/}"
BOOTSTRAP_TOKEN="${CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN:-}"
DESKTOP_TOKEN="${CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN:-}"
DATA_DIR="${CLOUDROOM_CONTROL_PLANE_DATA_DIR:-}"

usage() {
  cat <<'EOF'
Usage: action-graph.sh [--bridge-url URL] [--token TOKEN] <command> [args...]

Commands:
  health                                         GET /health on cloudroom-stdb-bridge
  bootstrap                                      GET /api/desktop/handoff (BootstrapAuthPolicy)
  snapshot                                       GET /api/stdb/snapshot (Phase-2A consolidated state)

  wake <thread_id> [session_id]                  Wake LXC sandbox (Reuse / Resume / Template)
  lookup <thread_id>                             Inspect sandbox state (New / Awake / Asleep)
  awake                                          List all currently awake sandboxes
  stop <thread_id>                               Stop running LXC sandbox
  archive <thread_id>                            Stop & mark sandbox Archived
  delete <thread_id>                             Force-stop, delete LXC, and remove STDB row

  relay <store_id> <core_token> <action> <target_thread> [text]
                                                 Send cross-sandbox relay via /api/core/relay

  loop list                                      List SpacetimeDB automation loops
  loop create <name> <thread_id> <interval_secs> <prompt>
                                                 Create scheduled loop (LoopMode::Active)
  loop pause <loop_id>                           Pause loop (LoopMode::Paused)
  loop resume <loop_id>                          Resume loop (LoopMode::Active)
  loop run <loop_id>                             Trigger immediate loop run
  loop delete <loop_id>                          Delete loop & clear ScheduleAt ticks

  consolidate [--db PATH] [--dry-run] [--limit-events N]
                                                 Consolidate Cloudroom SQLite DB into SpacetimeDB
  upstream-check [--fetch] [--json]              Audit upstream/main drift & consolidation backlog
  up [--dry-run]                                 Full deploy pipeline (build -> net -> template -> host -> consolidate)

Environment overrides:
  CLOUDROOM_WEBSITE_URL                          Bridge base URL (default: http://127.0.0.1:9860)
  CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN          Desktop Bearer token (auto-read from control-plane.json if unset)
  CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN             Optional bootstrap token for /api/desktop/handoff
EOF
}

fail() { echo "action-graph error: $*" >&2; exit 1; }

require_non_empty() {
  local name=$1 val=${2:-}
  if [ -z "${val// /}" ]; then
    fail "missing or empty required argument: <${name}>"
  fi
}

resolve_desktop_token() {
  if [ -n "$DESKTOP_TOKEN" ]; then
    return 0
  fi
  local candidates=(
    "${DATA_DIR:+$DATA_DIR/control-plane.json}"
    "/var/lib/cloudroom-selfhost/control-plane.json"
    "$HOME/.local/share/cloudroom-selfhost/control-plane.json"
  )
  local path
  for path in "${candidates[@]}"; do
    [ -n "$path" ] && [ -r "$path" ] || continue
    local tok
    tok=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get("desktopToken",""))' "$path" 2>/dev/null || true)
    if [ "${#tok}" -ge 32 ]; then
      DESKTOP_TOKEN="$tok"
      return 0
    fi
  done
  fail "desktop token not found; set CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN or pass --token"
}

desktop_post() {
  local endpoint=$1 payload=$2
  resolve_desktop_token
  curl -fsS -X POST "${BRIDGE_URL}/api/desktop/${endpoint}" \
    -H "Authorization: Bearer ${DESKTOP_TOKEN}" \
    -H "Content-Type: application/json" \
    -d "$payload"
  echo
}

desktop_get() {
  local path=$1
  resolve_desktop_token
  curl -fsS -X GET "${BRIDGE_URL}${path}" \
    -H "Authorization: Bearer ${DESKTOP_TOKEN}" \
    -H "Accept: application/json"
  echo
}

json_obj() {
  python3 - "$@" <<'PY'
import json, sys
out = {}
for arg in sys.argv[1:]:
    k, v = arg.split("=", 1)
    if v == "__NULL__":
        continue
    if v.startswith("int:"):
        out[k] = int(v[4:])
    elif v.startswith("bool:"):
        out[k] = v[5:].lower() == "true"
    else:
        out[k] = v
print(json.dumps(out))
PY
}

# Parse global options
while [ $# -gt 0 ]; do
  case "$1" in
    --bridge-url) BRIDGE_URL="${2%/}"; shift 2 ;;
    --token) DESKTOP_TOKEN="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) break ;;
  esac
done

CMD=${1:-}
[ -n "$CMD" ] || { usage; exit 1; }
shift

case "$CMD" in
  health)
    curl -fsS "${BRIDGE_URL}/health"
    echo
    ;;

  bootstrap)
    if [ -n "$BOOTSTRAP_TOKEN" ]; then
      curl -fsS -H "Authorization: Bearer ${BOOTSTRAP_TOKEN}" "${BRIDGE_URL}/api/desktop/handoff"
    else
      curl -fsS "${BRIDGE_URL}/api/desktop/handoff"
    fi
    echo
    ;;

  snapshot)
    desktop_get "/api/stdb/snapshot"
    ;;

  wake)
    thread_id=${1:-}
    session_id=${2:-__NULL__}
    require_non_empty "thread_id" "$thread_id"
    desktop_post "sandboxes" "$(json_obj "action=wake" "thread=$thread_id" "session=$session_id")"
    ;;

  lookup)
    thread_id=${1:-}
    require_non_empty "thread_id" "$thread_id"
    desktop_post "sandboxes" "$(json_obj "action=lookup" "thread=$thread_id")"
    ;;

  awake)
    desktop_post "sandboxes" '{"action":"awake"}'
    ;;

  stop|archive|delete)
    thread_id=${1:-}
    require_non_empty "thread_id" "$thread_id"
    desktop_post "sandboxes" "$(json_obj "action=$CMD" "thread=$thread_id")"
    ;;

  relay)
    store_id=${1:-}
    core_token=${2:-}
    action=${3:-}
    target_thread=${4:-}
    text=${5:-__NULL__}
    require_non_empty "store_id" "$store_id"
    require_non_empty "core_token" "$core_token"
    require_non_empty "action" "$action"
    require_non_empty "target_thread" "$target_thread"
    req_id="cli_$(date +%s)_$$"
    body=$(json_obj "action=$action" "thread=$target_thread" "request_id=$req_id" "text=$text")
    curl -fsS -X POST "${BRIDGE_URL}/api/core/relay" \
      -H "Authorization: Bearer ${core_token}" \
      -H "X-Cloudroom-Store: ${store_id}" \
      -H "Content-Type: application/json" \
      -d "$body"
    echo
    ;;

  loop)
    sub=${1:-}
    require_non_empty "loop_subcommand" "$sub"
    shift
    case "$sub" in
      list)
        desktop_post "automations" '{"action":"list"}'
        ;;
      create)
        name=${1:-}
        thread_id=${2:-}
        interval_secs=${3:-}
        prompt=${4:-}
        require_non_empty "name" "$name"
        require_non_empty "thread_id" "$thread_id"
        require_non_empty "interval_secs" "$interval_secs"
        require_non_empty "prompt" "$prompt"
        desktop_post "automations" "$(json_obj "action=create" "name=$name" "thread=$thread_id" "interval_secs=int:$interval_secs" "prompt=$prompt" "enabled=bool:true")"
        ;;
      pause)
        loop_id=${1:-}
        require_non_empty "loop_id" "$loop_id"
        desktop_post "automations" "$(json_obj "action=update" "id=$loop_id" "paused=bool:true")"
        ;;
      resume)
        loop_id=${1:-}
        require_non_empty "loop_id" "$loop_id"
        desktop_post "automations" "$(json_obj "action=update" "id=$loop_id" "paused=bool:false")"
        ;;
      run)
        loop_id=${1:-}
        require_non_empty "loop_id" "$loop_id"
        desktop_post "automations" "$(json_obj "action=run" "id=$loop_id")"
        ;;
      delete)
        loop_id=${1:-}
        require_non_empty "loop_id" "$loop_id"
        desktop_post "automations" "$(json_obj "action=delete" "id=$loop_id")"
        ;;
      *)
        fail "unknown loop subcommand: $sub (expected list|create|pause|resume|run|delete)"
        ;;
    esac
    ;;

  consolidate)
    exec bash "$OPS_DIR/consolidate-to-stdb.sh" --bridge-url "$BRIDGE_URL" ${DESKTOP_TOKEN:+--token "$DESKTOP_TOKEN"} "$@"
    ;;

  upstream-check)
    exec bash "$OPS_DIR/upstream-check.sh" "$@"
    ;;

  up)
    DRY_FLAG=()
    for arg in "$@"; do
      [ "$arg" = "--dry-run" ] && DRY_FLAG=(--dry-run)
    done
    echo "=== [1/6] Build Rust bridge + SpacetimeDB WASM module ==="
    if [ "${#DRY_FLAG[@]}" -gt 0 ]; then
      echo "[dry-run] bash $OPS_DIR/build-all.sh"
    else
      bash "$OPS_DIR/build-all.sh"
    fi
    echo "=== [2/6] Setup isolated LXC bridge & ACL (cloudroom-br0) ==="
    bash "$OPS_DIR/setup-lxc-network.sh" "${DRY_FLAG[@]}"
    echo "=== [3/6] Build golden Ubuntu 24.04 LXC template (cloudroom-sandbox) ==="
    if [ "${#DRY_FLAG[@]}" -gt 0 ]; then
      echo "[dry-run] bash $OPS_DIR/build-sandbox-template.sh"
    else
      bash "$OPS_DIR/build-sandbox-template.sh"
    fi
    echo "=== [4/6] Configure host systemd units (SpacetimeDB + Rust bridge + GUI) ==="
    bash "$OPS_DIR/setup-host.sh" --publish-stdb "${DRY_FLAG[@]}"
    echo "=== [5/6] Consolidate existing SQLite data into SpacetimeDB ==="
    bash "$OPS_DIR/consolidate-to-stdb.sh" --bridge-url "$BRIDGE_URL" "${DRY_FLAG[@]}" || true
    echo "=== [6/6] Verify control-plane health ==="
    if [ "${#DRY_FLAG[@]}" -gt 0 ]; then
      echo "[dry-run] curl -fsS $BRIDGE_URL/health"
    else
      curl -fsS "$BRIDGE_URL/health" && echo
    fi
    ;;

  *)
    fail "unknown command: $CMD (run --help)"
    ;;
esac
