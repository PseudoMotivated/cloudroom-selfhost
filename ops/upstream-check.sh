#!/usr/bin/env bash
# Standalone read-only upstream drift & patch compatibility checker against davidondrej/cloudroom.
# Works locally or in GitHub Actions with zero monorepo coupling.
#
# Checks:
#   1. Dry-run apply check of patches/gui-selfhost-bootstrap.patch on upstream davidondrej/cloudroom
#   2. Dry-run apply check of any optional UI patches under patches/ui/*.patch
#   3. SQLite -> SpacetimeDB consolidation ledger (gui/packages/db/src/schema.ts vs crates/stdb-module/src/tables.rs)
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
UPSTREAM_URL="${CLOUDROOM_UPSTREAM_URL:-https://github.com/davidondrej/cloudroom.git}"
UPSTREAM_BRANCH="${CLOUDROOM_UPSTREAM_BRANCH:-main}"
UPSTREAM_REF="HEAD"
UPSTREAM_DIR=""
AS_JSON=0

usage() {
  cat <<'EOF'
Usage: upstream-check.sh [options]

Options:
  --upstream-dir PATH   Use an existing checkout of davidondrej/cloudroom (skips clone)
  --ref REF             Git ref inside --upstream-dir to test against (default: HEAD)
  --upstream-url URL    Upstream git URL (default: https://github.com/davidondrej/cloudroom.git)
  --branch NAME         Upstream branch when cloning (default: main)
  --json                Emit structured JSON report
  -h, --help            Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --upstream-dir) UPSTREAM_DIR=${2:-}; shift 2 ;;
    --ref) UPSTREAM_REF=${2:-}; shift 2 ;;
    --upstream-url) UPSTREAM_URL=${2:-}; shift 2 ;;
    --branch) UPSTREAM_BRANCH=${2:-}; shift 2 ;;
    --json) AS_JSON=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "upstream-check error: unknown option: $1" >&2; exit 1 ;;
  esac
done

TMP_DIR=""
WORK_TMP=""
cleanup() {
  local rc=$?
  [ -n "$WORK_TMP" ] && rm -rf "$WORK_TMP" || true
  [ -n "$TMP_DIR" ] && rm -rf "$TMP_DIR" || true
  exit "$rc"
}
trap cleanup EXIT

if [ -z "$UPSTREAM_DIR" ]; then
  TMP_DIR=$(mktemp -d)
  git clone --depth 1 --branch "$UPSTREAM_BRANCH" --filter=blob:none --quiet "$UPSTREAM_URL" "$TMP_DIR/upstream"
  UPSTREAM_DIR="$TMP_DIR/upstream"
fi

UPSTREAM_SHA=$(git -C "$UPSTREAM_DIR" rev-parse "$UPSTREAM_REF")
BOOTSTRAP_PATCH="$REPO_ROOT/patches/gui-selfhost-bootstrap.patch"
[ -s "$BOOTSTRAP_PATCH" ] || { echo "missing patch: $BOOTSTRAP_PATCH" >&2; exit 1; }

WORK_TMP=$(mktemp -d)

# Archive only tracked gui/ sources (fast, zero node_modules, never mutates UPSTREAM_DIR)
git -C "$UPSTREAM_DIR" archive "$UPSTREAM_REF" -- gui/ | tar -x -C "$WORK_TMP"
git -C "$WORK_TMP" init --quiet

BOOTSTRAP_OK=1
BOOTSTRAP_ERR=""
if ! BOOTSTRAP_ERR=$(git -C "$WORK_TMP" apply --check "$BOOTSTRAP_PATCH" 2>&1); then
  BOOTSTRAP_OK=0
fi

UI_PATCHES_OK=1
UI_PATCH_RESULTS="[]"
if [ -d "$REPO_ROOT/patches/ui" ]; then
  if [ "$BOOTSTRAP_OK" = 1 ]; then
    git -C "$WORK_TMP" apply "$BOOTSTRAP_PATCH"
  fi
  shopt -s nullglob
  ui_files=("$REPO_ROOT/patches/ui/"*.patch)
  shopt -u nullglob
  if [ "${#ui_files[@]}" -gt 0 ]; then
    UI_PATCH_RESULTS=$(python3 - "$WORK_TMP" "${ui_files[@]}" <<'PY'
import json, pathlib, subprocess, sys
work = sys.argv[1]
results = []
for p in sorted(sys.argv[2:]):
    name = pathlib.Path(p).name
    r = subprocess.run(["git", "-C", work, "apply", "--check", p], capture_output=True, text=True)
    ok = r.returncode == 0
    if ok:
        subprocess.run(["git", "-C", work, "apply", p], check=True)
    results.append({"patch": name, "clean": ok, "error": r.stderr.strip()})
print(json.dumps(results))
PY
)
    if python3 -c 'import json,sys; sys.exit(0 if all(x["clean"] for x in json.loads(sys.argv[1])) else 1)' "$UI_PATCH_RESULTS"; then
      UI_PATCHES_OK=1
    else
      UI_PATCHES_OK=0
    fi
  fi
fi

LEDGER_JSON=$(python3 - "$WORK_TMP" "$REPO_ROOT" <<'PY'
import json, pathlib, re, sys

up = pathlib.Path(sys.argv[1])
repo = pathlib.Path(sys.argv[2])
schema_path = up / "gui/packages/db/src/schema.ts"
stdb_path = repo / "crates/stdb-module/src/tables.rs"

sqlite_tables = sorted(set(re.findall(r'sqliteTable\(\s*"([^"]+)"', schema_path.read_text(encoding="utf-8")))) if schema_path.exists() else []
stdb_tables = sorted(set(re.findall(r'accessor\s*=\s*([a-z0-9_]+)', stdb_path.read_text(encoding="utf-8")))) if stdb_path.exists() else []

consolidated_map = {
    "projects": "project",
    "environments": "environment_row",
    "threads": "thread_row",
    "events": "thread_event",
    "queued_thread_messages": "queued_message",
    "pending_interactions": "pending_interaction",
    "cloudroom_commands": "cloud_command",
    "cloudroom_threads": "sandbox",
    "app_settings": "config_entry",
    "app_settings_values": "config_entry",
}
consolidated = sorted(t for t in sqlite_tables if t in consolidated_map and consolidated_map[t] in stdb_tables)
remaining = sorted(t for t in sqlite_tables if t not in consolidated)

print(json.dumps({
    "stdbTableCount": len(stdb_tables),
    "stdbTables": stdb_tables,
    "sqliteTableCount": len(sqlite_tables),
    "consolidatedCount": len(consolidated),
    "consolidatedSqliteTables": consolidated,
    "remainingCount": len(remaining),
}))
PY
)

if [ "$AS_JSON" = 1 ]; then
  python3 - "$UPSTREAM_SHA" "$UPSTREAM_BRANCH" "$BOOTSTRAP_OK" "$BOOTSTRAP_ERR" "$UI_PATCHES_OK" "$UI_PATCH_RESULTS" "$LEDGER_JSON" <<'PY'
import json, sys
sha, branch, b_ok, b_err, ui_ok, ui_res, ledger = sys.argv[1:8]
print(json.dumps({
    "upstreamBranch": branch,
    "upstreamSha": sha,
    "bootstrapPatchClean": b_ok == "1",
    "bootstrapPatchError": b_err.strip(),
    "uiPatchesClean": ui_ok == "1",
    "uiPatches": json.loads(ui_res),
    "consolidation": json.loads(ledger),
}, indent=2))
PY
else
  echo "Upstream:       ${UPSTREAM_URL} (${UPSTREAM_BRANCH} @ ${UPSTREAM_SHA:0:12})"
  echo "Bootstrap patch: $([ "$BOOTSTRAP_OK" = 1 ] && echo "CLEAN" || echo "CONFLICT")"
  [ "$BOOTSTRAP_OK" = 1 ] || echo "$BOOTSTRAP_ERR"
  echo "UI patches:     $([ "$UI_PATCHES_OK" = 1 ] && echo "CLEAN" || echo "CONFLICT")"
  python3 - "$LEDGER_JSON" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
print(f"SpacetimeDB:    {d['stdbTableCount']} tables")
print(f"Consolidated:   {d['consolidatedCount']}/{d['sqliteTableCount']} SQLite tables ({d['remainingCount']} remaining)")
PY
fi

[ "$BOOTSTRAP_OK" = 1 ] && [ "$UI_PATCHES_OK" = 1 ]
