#!/usr/bin/env bash
# Consolidate Cloudroom's local SQLite state into SpacetimeDB via cloudroom-stdb-bridge
# (/api/stdb/consolidate/batch). Strictly opens SQLite in read-only mode — never mutates
# or locks a live Cloudroom GUI database.
#
# Phase 2A tables consolidated:
#   projects, environments, threads, events, queued_thread_messages,
#   pending_interactions, cloudroom_commands
set -euo pipefail

BRIDGE_URL="${CLOUDROOM_WEBSITE_URL:-http://127.0.0.1:9860}"
BRIDGE_URL="${BRIDGE_URL%/}"
DESKTOP_TOKEN="${CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN:-}"
DB_PATH=""
DRY_RUN=0
LIMIT_EVENTS=500
BATCH_SIZE=200

usage() {
  cat <<'EOF'
Usage: consolidate-to-stdb.sh [options]

Options:
  --db PATH            Path to Cloudroom SQLite DB (auto-detects room.sqlite / db.sqlite)
  --bridge-url URL     SpacetimeDB bridge URL (default: http://127.0.0.1:9860)
  --token TOKEN        Desktop Bearer token (auto-reads control-plane.json when omitted)
  --limit-events N     Max newest thread events to consolidate per run (default: 500)
  --batch-size N       Rows per HTTP batch (default: 200)
  --dry-run            Inspect SQLite & print exact Phase-2A consolidation counts without POSTing
  -h, --help           Show this help
EOF
}

fail() { echo "consolidate-to-stdb failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --db) DB_PATH=${2:-}; shift 2 ;;
    --bridge-url) BRIDGE_URL="${2%/}"; shift 2 ;;
    --token) DESKTOP_TOKEN=${2:-}; shift 2 ;;
    --limit-events) LIMIT_EVENTS=${2:-500}; shift 2 ;;
    --batch-size) BATCH_SIZE=${2:-200}; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

if [ -z "$DB_PATH" ]; then
  for candidate in \
    "${ROOM_DATA_DIR:+$ROOM_DATA_DIR/cloudroom.db}" \
    "${ROOM_DATA_DIR:+$ROOM_DATA_DIR/room.sqlite}" \
    "${ROOM_DATA_DIR:+$ROOM_DATA_DIR/db.sqlite}" \
    "$HOME/.gui-cloudroom/cloudroom.db" \
    "$HOME/.gui-cloudroom/room.sqlite" \
    "$HOME/.gui-cloudroom/db.sqlite" \
    "/var/lib/cloudroom-gui/cloudroom.db" \
    "/var/lib/cloudroom-gui/room.sqlite" \
    "/var/lib/cloudroom-gui/db.sqlite"; do
    if [ -n "$candidate" ] && [ -r "$candidate" ]; then
      DB_PATH="$candidate"
      break
    fi
  done
fi

[ -n "$DB_PATH" ] || fail "no readable Cloudroom SQLite DB found (pass --db PATH)"
[ -r "$DB_PATH" ] || fail "SQLite DB not readable: $DB_PATH"

if [ "$DRY_RUN" = 0 ] && [ -z "$DESKTOP_TOKEN" ]; then
  for cand in \
    "${CLOUDROOM_CONTROL_PLANE_DATA_DIR:+$CLOUDROOM_CONTROL_PLANE_DATA_DIR/control-plane.json}" \
    "/var/lib/cloudroom-selfhost/control-plane.json" \
    "$HOME/.local/share/cloudroom-selfhost/control-plane.json"; do
    [ -n "$cand" ] && [ -r "$cand" ] || continue
    tok=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("desktopToken",""))' "$cand" 2>/dev/null || true)
    if [ "${#tok}" -ge 32 ]; then
      DESKTOP_TOKEN="$tok"
      break
    fi
  done
  [ -n "$DESKTOP_TOKEN" ] || fail "desktop token missing (pass --token or set CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN)"
fi

python3 - "$DB_PATH" "$BRIDGE_URL" "$DESKTOP_TOKEN" "$DRY_RUN" "$LIMIT_EVENTS" "$BATCH_SIZE" <<'PY'
import json
import os
import sqlite3
import sys
import urllib.error
import urllib.request

db_path, bridge_url, token, dry_run_s, limit_events_s, batch_size_s = sys.argv[1:7]
dry_run = dry_run_s == "1"
limit_events = max(0, int(limit_events_s))
batch_size = max(1, int(batch_size_s))

uri = f"file:{db_path}?mode=ro"
conn = sqlite3.connect(uri, uri=True, timeout=5.0)
conn.row_factory = sqlite3.Row

existing_tables = {
    row[0] for row in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")
}

def table_cols(name: str) -> set[str]:
    if name not in existing_tables:
        return set()
    return {row[1] for row in conn.execute(f"PRAGMA table_info({name})")}

def norm_thread_status(row) -> str:
    keys = row.keys()
    if "deleted_at" in keys and row["deleted_at"] is not None:
        return "deleted"
    if "archived_at" in keys and row["archived_at"] is not None:
        return "archived"
    raw = str(row["status"] or "idle").strip().lower()
    mapping = {
        "pending": "pending",
        "starting": "starting",
        "active": "active",
        "running": "active",
        "idle": "idle",
        "waiting": "idle",
        "open": "idle",
        "stopping": "stopping",
        "error": "error",
        "failed": "error",
        "archived": "archived",
        "deleted": "deleted",
    }
    return mapping.get(raw, "idle")

def norm_env_status(row) -> tuple[str, str | None, str | None]:
    keys = row.keys()
    path = (row["path"] or "").strip() if "path" in keys else ""
    raw = str(row["status"] or "provisioning").strip().lower() if "status" in keys else "provisioning"
    teardown = str(row["teardown_status"] or "").strip().lower() if "teardown_status" in keys else ""
    reason = (row["status_message"] or row["teardown_message"] or "").strip() if ("status_message" in keys and "teardown_message" in keys) else None
    if teardown == "removed" or raw in ("removed", "deleted"):
        return ("removed", None, None)
    if teardown == "running" or raw in ("tearing_down", "teardown", "removing"):
        return ("tearing_down", None, None)
    if teardown == "failed" or raw in ("failed", "error"):
        return ("failed", None, reason or "environment_failed")
    if ("parked_at" in keys and row["parked_at"] is not None) or raw in ("parked", "sleeping"):
        return ("parked", path, None) if path else ("provisioning", None, None)
    if raw in ("ready", "active"):
        return ("ready", path, None) if path else ("provisioning", None, None)
    return ("provisioning", None, None)

projects = []
if "projects" in existing_tables:
    cols = table_cols("projects")
    for r in conn.execute("SELECT * FROM projects"):
        pid = (r["id"] or "").strip()
        name = (r["name"] or "").strip()
        if not pid or not name:
            continue
        repo_url = r["git_remote_url"] if "git_remote_url" in cols else (r["repo_url"] if "repo_url" in cols else None)
        default_branch = r["default_branch"] if "default_branch" in cols else None
        projects.append({
            "id": pid,
            "name": name,
            "repoUrl": repo_url,
            "defaultBranch": default_branch,
        })

environments = []
if "environments" in existing_tables:
    cols = table_cols("environments")
    for r in conn.execute("SELECT * FROM environments"):
        eid = (r["id"] or "").strip()
        pid = (r["project_id"] or "").strip() if "project_id" in cols else ""
        if not eid or not pid:
            continue
        status, path, reason = norm_env_status(r)
        environments.append({
            "id": eid,
            "projectId": pid,
            "hostId": r["host_id"] if "host_id" in cols else "host_local",
            "name": r["name"] if "name" in cols else None,
            "path": path,
            "branchName": r["branch_name"] if "branch_name" in cols else None,
            "isWorktree": bool(r["is_worktree"]) if "is_worktree" in cols else False,
            "ownerThreadId": r["owner_thread_id"] if "owner_thread_id" in cols else None,
            "status": status,
            "reason": reason,
        })

threads = []
if "threads" in existing_tables:
    cols = table_cols("threads")
    for r in conn.execute("SELECT * FROM threads"):
        tid = (r["id"] or "").strip()
        pid = (r["project_id"] or "").strip() if "project_id" in cols else "proj_personal"
        if not tid:
            continue
        threads.append({
            "id": tid,
            "projectId": pid or "proj_personal",
            "title": r["title"] if "title" in cols else None,
            "status": norm_thread_status(r),
            "parentThreadId": r["parent_thread_id"] if "parent_thread_id" in cols else None,
            "sandboxThreadId": None,
        })

events = []
if "events" in existing_tables and limit_events > 0:
    cols = table_cols("events")
    seq_col = "seq" if "seq" in cols else ("sequence" if "sequence" in cols else None)
    kind_col = "type" if "type" in cols else ("kind" if "kind" in cols else None)
    payload_col = "payload" if "payload" in cols else ("data" if "data" in cols else None)
    if seq_col and kind_col and "thread_id" in cols:
        order_col = "created_at" if "created_at" in cols else seq_col
        q = f"SELECT * FROM events ORDER BY {order_col} DESC LIMIT ?"
        for r in reversed(conn.execute(q, (limit_events,)).fetchall()):
            tid = (r["thread_id"] or "").strip()
            kind = (r[kind_col] or "").strip()
            seq = r[seq_col]
            if not tid or not kind or seq is None or int(seq) < 0:
                continue
            raw_payload = r[payload_col] if payload_col else "{}"
            payload_json = raw_payload if isinstance(raw_payload, str) and raw_payload.strip() else "{}"
            events.append({
                "threadId": tid,
                "sequence": int(seq),
                "kind": kind,
                "payloadJson": payload_json,
            })

queued_messages = []
if "queued_thread_messages" in existing_tables:
    cols = table_cols("queued_thread_messages")
    for r in conn.execute("SELECT * FROM queued_thread_messages"):
        qid = (r["id"] or "").strip()
        tid = (r["thread_id"] or "").strip()
        sort_key = (r["sort_key"] or "0").strip() if "sort_key" in cols else "0"
        if not qid or not tid:
            continue
        claim_token = (r["claim_token"] or "").strip() if "claim_token" in cols else ""
        failure_reason = (r["failure_reason"] or "").strip() if "failure_reason" in cols else ""
        if claim_token:
            state = "claimed"
        elif failure_reason:
            state = "failed"
        else:
            state = "waiting"
        queued_messages.append({
            "id": qid,
            "threadId": tid,
            "content": r["content"] or "",
            "senderThreadId": r["sender_thread_id"] if "sender_thread_id" in cols else None,
            "model": r["model"] if "model" in cols else "",
            "sortKey": sort_key or "0",
            "sendAtMs": r["send_at"] if "send_at" in cols else None,
            "state": state,
            "waitingOn": r["waiting_on"] if "waiting_on" in cols else None,
            "claimToken": claim_token or None,
            "claimedAtMs": r["claimed_at"] if "claimed_at" in cols else None,
            "reason": failure_reason or None,
        })

interactions = []
if "pending_interactions" in existing_tables:
    cols = table_cols("pending_interactions")
    for r in conn.execute("SELECT * FROM pending_interactions"):
        iid = (r["id"] or "").strip()
        tid = (r["thread_id"] or "").strip()
        if not iid or not tid:
            continue
        interactions.append({
            "id": iid,
            "threadId": tid,
            "originKind": r["origin_kind"] if "origin_kind" in cols else "provider",
            "providerId": r["provider_id"] if "provider_id" in cols else None,
            "pluginId": r["plugin_id"] if "plugin_id" in cols else None,
            "payloadJson": r["payload"] if "payload" in cols and r["payload"] else "{}",
            "status": r["status"] if "status" in cols and r["status"] else "pending",
            "resolution": r["resolution"] if "resolution" in cols else None,
            "reason": r["status_reason"] if "status_reason" in cols else None,
            "expiresAtMs": r["expires_at"] if "expires_at" in cols else None,
        })

commands = []
if "cloudroom_commands" in existing_tables:
    cols = table_cols("cloudroom_commands")
    for r in conn.execute("SELECT * FROM cloudroom_commands"):
        cid = (r["id"] or "").strip()
        tid = (r["thread_id"] or "").strip()
        cmd = (r["command"] or "").strip()
        if not cid or not tid or not cmd:
            continue
        commands.append({
            "id": cid,
            "threadId": tid,
            "command": cmd,
            "inputJson": r["input"] if "input" in cols and r["input"] else "{}",
            "state": r["state"] if "state" in cols and r["state"] else "sending",
        })

conn.close()

summary = {
    "dbPath": db_path,
    "consolidationPhase": "2A",
    "dryRun": dry_run,
    "extracted": {
        "projects": len(projects),
        "environments": len(environments),
        "threads": len(threads),
        "events": len(events),
        "queuedMessages": len(queued_messages),
        "interactions": len(interactions),
        "commands": len(commands),
    },
}

if dry_run:
    print(json.dumps(summary, indent=2))
    sys.exit(0)

def post_batch(payload: dict) -> dict:
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        f"{bridge_url}/api/stdb/consolidate/batch",
        data=data,
        method="POST",
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        body = e.read().decode("utf-8", errors="replace")
        raise SystemExit(f"consolidate batch HTTP {e.code}: {body}")

totals = {k: 0 for k in summary["extracted"]}
all_warnings = []

def send_chunked(key: str, items: list):
    for i in range(0, len(items), batch_size):
        chunk = items[i : i + batch_size]
        res = post_batch({key: chunk})
        synced = res.get("synced", {})
        for k, v in synced.items():
            totals[k] = totals.get(k, 0) + int(v)
        all_warnings.extend(res.get("warnings", []))

for key, items in [
    ("projects", projects),
    ("environments", environments),
    ("threads", threads),
    ("events", events),
    ("queuedMessages", queued_messages),
    ("interactions", interactions),
    ("commands", commands),
]:
    if items:
        send_chunked(key, items)

summary["synced"] = totals
summary["warnings"] = all_warnings[:25]
summary["warningCount"] = len(all_warnings)
print(json.dumps(summary, indent=2))
PY
