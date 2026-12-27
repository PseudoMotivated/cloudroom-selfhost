#!/usr/bin/env bash
# Root-side atomic updater invoked by cloudroom-selfupdate.service when
# /var/lib/cloudroom-selfhost/update-request/spec.json changes.
# Downloads verified CI or Release artifacts from an allowlisted GitHub repo,
# swaps cloudroom-stdb-bridge + SpacetimeDB WASM, verifies /health, and rolls back on failure.
set -euo pipefail

export HOME="${HOME:-/root}"
export GH_CONFIG_DIR="${GH_CONFIG_DIR:-/root/.config/gh}"

REQ_DIR="/var/lib/cloudroom-selfhost/update-request"
SPEC_FILE="${REQ_DIR}/spec.json"
RESULT_FILE="${REQ_DIR}/result.json"
LOG_FILE="${REQ_DIR}/status.log"
CONF_FILE="/etc/cloudroom-selfhost/self-update.conf"
OPT_DIR="/opt/cloudroom"
STDB_DB="${SPACETIMEDB_DB:-cloudroom}"
ALLOWED_REPOS="PseudoMotivated/cloudroom-selfhost"

if [ -r "$CONF_FILE" ]; then
  # shellcheck disable=SC1090
  source "$CONF_FILE"
fi

[ -f "$SPEC_FILE" ] || exit 0

exec > >(tee "$LOG_FILE") 2>&1
chmod 644 "$LOG_FILE" 2>/dev/null || true

REQ_ID=""
SOURCE=""
REF=""
REPO=""
RESOLVED_SHA=""

WROTE_RESULT=0
write_result() {
  local status=$1 msg=$2
  WROTE_RESULT=1
  python3 - "$RESULT_FILE" "$REQ_ID" "$status" "$SOURCE" "$REF" "$REPO" "$RESOLVED_SHA" "$msg" <<'PY'
import datetime, json, os, sys
out, rid, st, src, ref, repo, sha, msg = sys.argv[1:9]
tmp = out + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump({
        "id": rid,
        "status": st,
        "source": src,
        "ref": ref,
        "repo": repo,
        "sha": sha,
        "message": msg,
        "finishedAt": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }, f, indent=2)
    f.write("\n")
os.chmod(tmp, 0o644)
os.replace(tmp, out)
PY
}

fail_update() {
  echo "ERROR: $*" >&2
  write_result "error" "$*"
  exit 1
}

# Parse and strictly validate spec.json
eval "$(python3 - "$SPEC_FILE" <<'PY'
import json, re, shlex, sys
try:
    d = json.load(open(sys.argv[1], encoding="utf-8"))
except Exception as e:
    print(f"PARSE_ERR={shlex.quote(str(e))}")
    sys.exit(0)
rid = str(d.get("id") or "").strip()
src = str(d.get("source") or "").strip()
ref = str(d.get("ref") or "").strip()
repo = str(d.get("repo") or "").strip()
if not re.fullmatch(r"[A-Za-z0-9._-]{1,64}", rid):
    print("PARSE_ERR='invalid request id'")
elif src not in ("ci", "release"):
    print("PARSE_ERR='source must be ci or release'")
elif not re.fullmatch(r"[A-Za-z0-9._/-]{1,80}", ref) or ".." in ref:
    print("PARSE_ERR='invalid ref'")
elif not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+", repo):
    print("PARSE_ERR='invalid repo'")
else:
    print(f"PARSE_ERR=''")
    print(f"REQ_ID={shlex.quote(rid)}")
    print(f"SOURCE={shlex.quote(src)}")
    print(f"REF={shlex.quote(ref)}")
    print(f"REPO={shlex.quote(repo)}")
PY
)"

[ -z "${PARSE_ERR:-}" ] || fail_update "$PARSE_ERR"

# Skip duplicate triggers for an already-completed request id
if [ -r "$RESULT_FILE" ]; then
  PREV_ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("id",""))' "$RESULT_FILE" 2>/dev/null || true)
  [ "$PREV_ID" = "$REQ_ID" ] && exit 0
fi

# Enforce allowlisted repositories
ALLOWED=0
for r in $ALLOWED_REPOS; do
  if [ "$r" = "$REPO" ]; then
    ALLOWED=1
    break
  fi
done
[ "$ALLOWED" = 1 ] || fail_update "repository '$REPO' is not in ALLOWED_REPOS"

echo "=== cloudroom-selfupdate: id=$REQ_ID source=$SOURCE repo=$REPO ref=$REF ==="

GH_BIN=$(command -v gh || echo /usr/local/bin/gh)
SPACETIME_BIN=$(command -v spacetime || echo /root/.local/bin/spacetime)
[ -x "$GH_BIN" ] || fail_update "gh CLI not found"
[ -x "$SPACETIME_BIN" ] || fail_update "spacetime CLI not found"

STAGE=$(mktemp -d)
cleanup() {
  local rc=$?
  rm -rf "$STAGE"
  if [ "$rc" != 0 ] && [ "$WROTE_RESULT" = 0 ] && [ -n "$REQ_ID" ]; then
    write_result "error" "self-update failed (exit $rc)" || true
  fi
  exit "$rc"
}
trap cleanup EXIT

if [ "$SOURCE" = "ci" ]; then
  RUN_JSON=$("$GH_BIN" run list --repo "$REPO" --workflow ci.yml --branch "$REF" --status success --limit 1 --json databaseId,headSha)
  RUN_ID=$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(d[0]["databaseId"] if d else "")' "$RUN_JSON")
  RESOLVED_SHA=$(python3 -c 'import json,sys; d=json.loads(sys.argv[1]); print(d[0]["headSha"] if d else "")' "$RUN_JSON")
  [ -n "$RUN_ID" ] || fail_update "no passing CI run found for ${REPO}@${REF}"
  echo "Downloading CI artifact from run $RUN_ID (${RESOLVED_SHA:0:12})..."
  "$GH_BIN" run download "$RUN_ID" --repo "$REPO" --name cloudroom-selfhost-linux-x86_64 --dir "$STAGE/art"
  BRIDGE_NEW="$STAGE/art/target/release/cloudroom-stdb-bridge"
  WASM_NEW="$STAGE/art/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm"
  [ -f "$BRIDGE_NEW" ] || BRIDGE_NEW=$(find "$STAGE/art" -name cloudroom-stdb-bridge -type f | head -n 1 || true)
  [ -f "$WASM_NEW" ] || WASM_NEW=$(find "$STAGE/art" -name cloudroom_stdb_module.wasm -type f | head -n 1 || true)

  mkdir -p "$STAGE/ops"
  for f in tailnet-gui-proxy.mjs action-graph.sh consolidate-to-stdb.sh; do
    "$GH_BIN" api "repos/${REPO}/contents/ops/${f}?ref=${RESOLVED_SHA}" -H "Accept: application/vnd.github.raw+json" > "$STAGE/ops/$f" || true
  done
else
  echo "Downloading GitHub Release ${REF} from ${REPO}..."
  if [ "$REF" = "latest" ]; then
    "$GH_BIN" release download --repo "$REPO" --dir "$STAGE/rel"
    RESOLVED_SHA=$("$GH_BIN" release view --repo "$REPO" --json tagName -q .tagName)
  else
    "$GH_BIN" release download "$REF" --repo "$REPO" --dir "$STAGE/rel"
    RESOLVED_SHA="$REF"
  fi
  if [ -f "$STAGE/rel/SHA256SUMS.txt" ]; then
    echo "Verifying SHA256SUMS.txt..."
    (cd "$STAGE/rel" && sha256sum --check --ignore-missing SHA256SUMS.txt) || fail_update "SHA256 verification failed"
  fi
  BRIDGE_NEW="$STAGE/rel/cloudroom-stdb-bridge-linux-x86_64"
  WASM_NEW="$STAGE/rel/cloudroom_stdb_module.wasm"
  if [ -f "$STAGE/rel/cloudroom-selfhost-ops.tar.gz" ]; then
    tar -xzf "$STAGE/rel/cloudroom-selfhost-ops.tar.gz" -C "$STAGE"
  fi
fi

[ -s "${BRIDGE_NEW:-}" ] || fail_update "bridge binary missing in downloaded artifacts"
[ -s "${WASM_NEW:-}" ] || fail_update "WASM module missing in downloaded artifacts"
chmod 755 "$BRIDGE_NEW"

# Backup previous artifacts for automatic rollback
cp -a "${OPT_DIR}/cloudroom-stdb-bridge" "${OPT_DIR}/cloudroom-stdb-bridge.prev" 2>/dev/null || true
cp -a "${OPT_DIR}/cloudroom_stdb_module.wasm" "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" 2>/dev/null || true

rollback() {
  echo "Rolling back to previous bridge + WASM..."
  [ -f "${OPT_DIR}/cloudroom-stdb-bridge.prev" ] && mv -f "${OPT_DIR}/cloudroom-stdb-bridge.prev" "${OPT_DIR}/cloudroom-stdb-bridge"
  if [ -f "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" ]; then
    mv -f "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" "${OPT_DIR}/cloudroom_stdb_module.wasm"
    "$SPACETIME_BIN" publish --server http://127.0.0.1:3000 -y -b "${OPT_DIR}/cloudroom_stdb_module.wasm" "$STDB_DB" || true
  fi
  systemctl restart cloudroom-bridge.service || true
}

# Atomic install of bridge + WASM
install -m 755 -o root -g root "$BRIDGE_NEW" "${OPT_DIR}/cloudroom-stdb-bridge.new"
mv -f "${OPT_DIR}/cloudroom-stdb-bridge.new" "${OPT_DIR}/cloudroom-stdb-bridge"
install -m 644 -o root -g root "$WASM_NEW" "${OPT_DIR}/cloudroom_stdb_module.wasm.new"
mv -f "${OPT_DIR}/cloudroom_stdb_module.wasm.new" "${OPT_DIR}/cloudroom_stdb_module.wasm"

echo "Publishing SpacetimeDB module '${STDB_DB}'..."
if ! "$SPACETIME_BIN" publish --server http://127.0.0.1:3000 -y -b "${OPT_DIR}/cloudroom_stdb_module.wasm" "$STDB_DB"; then
  rollback
  fail_update "spacetime publish failed; rolled back"
fi

echo "Restarting cloudroom-bridge.service..."
systemctl restart cloudroom-bridge.service

HEALTHY=0
for _ in $(seq 1 15); do
  if curl -fsS http://127.0.0.1:9860/health >/dev/null 2>&1; then
    HEALTHY=1
    break
  fi
  sleep 1
done

if [ "$HEALTHY" != 1 ]; then
  rollback
  fail_update "bridge health check failed after update; rolled back"
fi

# Update helper scripts; only restart tailnet proxy if its script actually changed
[ -s "$STAGE/ops/action-graph.sh" ] && install -m 755 -o root -g root "$STAGE/ops/action-graph.sh" /usr/local/bin/cloudroom-action-graph
[ -s "$STAGE/ops/consolidate-to-stdb.sh" ] && install -m 755 -o root -g root "$STAGE/ops/consolidate-to-stdb.sh" /usr/local/bin/cloudroom-consolidate
if [ -s "$STAGE/ops/tailnet-gui-proxy.mjs" ]; then
  OLD_HASH=$(sha256sum /usr/local/lib/cloudroom-selfhost/tailnet-gui-proxy.mjs 2>/dev/null | awk '{print $1}' || true)
  NEW_HASH=$(sha256sum "$STAGE/ops/tailnet-gui-proxy.mjs" | awk '{print $1}')
  if [ "$OLD_HASH" != "$NEW_HASH" ]; then
    install -m 755 -o root -g root "$STAGE/ops/tailnet-gui-proxy.mjs" /usr/local/lib/cloudroom-selfhost/tailnet-gui-proxy.mjs
    systemctl restart cloudroom-tailnet-proxy.service
    echo "Updated tailnet-gui-proxy.mjs and restarted cloudroom-tailnet-proxy.service"
  fi
fi

echo "Update complete (${SOURCE}:${REF} @ ${RESOLVED_SHA})"
write_result "ok" "Updated bridge and SpacetimeDB module (${SOURCE}:${REF} @ ${RESOLVED_SHA})"
