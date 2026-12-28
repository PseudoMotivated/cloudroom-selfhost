#!/usr/bin/env bash
# Root-side atomic updater invoked by cloudroom-selfupdate.service when
# /var/lib/cloudroom-selfupdate/inbox/spec.json changes.
#
# All request validation, template pointer transitions, and result writes are
# delegated to the closed Rust state machines in `cloudroom-stdb-bridge state`.
#
# Supported operations (allowlisted in crates/protocol/src/update.rs):
#   - ci / release:       swaps cloudroom-stdb-bridge + SpacetimeDB WASM, verifies /health, rolls back on failure.
#   - gui:                builds patched room-runtime on-server, swaps /opt/cloudroom-gui, verifies HTTP, rolls back.
#   - template:           stages immutable LXD template generation, verifies ephemeral canary (systemd + Core /v1/health
#                         + agent sudo), atomically flips template-state.json pointer, prunes N-2 generation.
#   - template_rollback:  atomically swaps template-state.json pointer back to previous generation.
#   - infra_plan:         runs `ansible-playbook -c local --check --diff infra/server.yml` for drift preview.
#   - infra_apply:        converges durable server state via `ansible-playbook -c local infra/server.yml`.
set -euo pipefail

export HOME="${HOME:-/root}"
export GH_CONFIG_DIR="${GH_CONFIG_DIR:-/root/.config/gh}"
export PATH="/snap/bin:/usr/local/bin:/usr/bin:/bin:${PATH:-}"

REQ_DIR="${CLOUDROOM_UPDATE_REQ_DIR:-/var/lib/cloudroom-selfupdate}"
SPEC_FILE="${CLOUDROOM_TRUSTED_SPEC:-${REQ_DIR}/inbox/spec.json}"
RESULT_FILE="${REQ_DIR}/result.json"
TEMPLATE_STATE_FILE="${CLOUDROOM_TEMPLATE_STATE_FILE:-${REQ_DIR}/template-state.json}"
LOG_FILE="${REQ_DIR}/status.log"
LOCK_FILE="${CLOUDROOM_UPDATE_LOCK_FILE:-/run/cloudroom-selfupdate.lock}"
CONF_FILE="${CLOUDROOM_SELFUPDATE_CONF:-/etc/cloudroom-selfhost/self-update.conf}"
OPT_DIR="/opt/cloudroom"
GUI_DIR="${CLOUDROOM_GUI_DIR:-/opt/cloudroom-gui}"
GUI_CACHE_DIR="${CLOUDROOM_GUI_CACHE_DIR:-/var/cache/cloudroom-gui-build}"
UPSTREAM_GUI_REPO="${CLOUDROOM_UPSTREAM_REPO:-https://github.com/davidondrej/cloudroom.git}"
GUI_PORT="${CLOUDROOM_GUI_PORT:-39886}"
BRIDGE_PORT="${CLOUDROOM_BRIDGE_PORT:-9860}"
STDB_DB="${SPACETIMEDB_DB:-cloudroom}"
SANDBOX_PROFILE="${CLOUDROOM_SANDBOX_PROFILE:-cloudroom-sandbox}"
LEGACY_TEMPLATE_NAME="${CLOUDROOM_SANDBOX_TEMPLATE:-cloudroom-sandbox}"
ALLOWED_REPOS="PseudoMotivated/cloudroom-selfhost"
LOCAL_SELFHOST_REPO=""
LOCAL_RELEASE_DIR=""
TEMPLATE_BASE_IMAGE=""
CORE_VERSION_DEFAULT=""
TEMPLATE_CORE_BIN=""
TEMPLATE_CORE_INSTALL_DIR=""

if [ -r "$CONF_FILE" ]; then
  # shellcheck disable=SC1090
  source "$CONF_FILE"
fi

[ -f "$SPEC_FILE" ] || exit 0

mkdir -p "$(dirname "$LOCK_FILE")" "$REQ_DIR"
exec 9>"$LOCK_FILE"
flock -x 9

find_bridge_bin() {
  local cand
  for cand in "${OPT_DIR}/cloudroom-stdb-bridge" /usr/local/bin/cloudroom-stdb-bridge; do
    if [ -x "$cand" ]; then
      echo "$cand"
      return 0
    fi
  done
  return 1
}

BRIDGE_BIN=$(find_bridge_bin || true)
[ -n "$BRIDGE_BIN" ] || { echo "ERROR: cloudroom-stdb-bridge binary not found" >&2; exit 1; }

REQ_ID=""
SOURCE=""
REF=""
REPO=""
CORE_VERSION=""
TEMPLATE_GPU="0"
RESOLVED_SHA=""

WROTE_RESULT=0
write_result() {
  local status=$1 msg=$2
  local args=(
    state write-result
    --file "$RESULT_FILE"
    --id "${REQ_ID:-invalid-spec}"
    --status "$status"
    --source "${SOURCE:-ci}"
    --repo "${REPO:-PseudoMotivated/cloudroom-selfhost}"
    --message "$msg"
  )
  [ -n "$REF" ] && args+=(--ref "$REF")
  [ -n "$RESOLVED_SHA" ] && args+=(--sha "$RESOLVED_SHA")
  "$BRIDGE_BIN" "${args[@]}" || return
  WROTE_RESULT=1
}

fail_update() {
  echo "ERROR: $*" >&2
  if declare -F cleanup_template >/dev/null; then cleanup_template; fi
  write_result "error" "$*" || true
  exit 1
}

# Strictly validate spec.json via the Rust closed state machine.
# The submission directory is writable by the service user. Open the request
# without following symlinks or blocking on special files, then use a private snapshot.
SPEC_SNAPSHOT=$(mktemp)
trap 'rm -f -- "$SPEC_SNAPSHOT"' EXIT
if ! python3 - "$SPEC_FILE" >"$SPEC_SNAPSHOT" <<'PYTHON'
import os, stat, sys
fd = os.open(sys.argv[1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
with os.fdopen(fd, "rb") as request:
    if not stat.S_ISREG(os.fstat(request.fileno()).st_mode):
        sys.exit("update spec must be a regular file")
    data = request.read(16385)
    if len(data) > 16384:
        sys.exit("update spec exceeds 16 KiB")
    sys.stdout.buffer.write(data)
PYTHON
then
  exit 1
fi
if ! SPEC_ENV=$("$BRIDGE_BIN" state validate-spec --file "$SPEC_SNAPSHOT" --allowed-repos "$ALLOWED_REPOS" --shell 2>&1); then
  # Extract a safe id if present so waiting callers receive the typed error.
  REQ_ID=$(python3 - "$SPEC_SNAPSHOT" <<'PY' 2>/dev/null || true
import json, re, sys
try:
    rid = str(json.load(open(sys.argv[1], encoding="utf-8")).get("id", "")).strip()
    if re.fullmatch(r"[A-Za-z0-9._-]{1,64}", rid):
        print(rid)
except Exception:
    pass
PY
)
  fail_update "$SPEC_ENV"
fi
eval "$SPEC_ENV"

# Skip duplicate triggers for an already-completed request id.
if [ -r "$RESULT_FILE" ]; then
  PREV_ID=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("id",""))' "$RESULT_FILE" 2>/dev/null || true)
  [ "$PREV_ID" = "$REQ_ID" ] && exit 0
fi

rm -f -- "$SPEC_SNAPSHOT"
trap - EXIT
exec > >(tee "$LOG_FILE") 2>&1
echo "=== cloudroom-selfupdate: id=$REQ_ID source=$SOURCE repo=$REPO ref=${REF:-<none>} ==="

GH_BIN=$(command -v gh || echo /usr/local/bin/gh)
GIT_BIN=$(command -v git || echo /usr/bin/git)
LXC_BIN=$(command -v lxc || echo /snap/bin/lxc)
SPACETIME=()
if [ -x /opt/cloudroom/spacetimedb/spacetimedb-cli ]; then
  SPACETIME=(/opt/cloudroom/spacetimedb/spacetimedb-cli --config-path /var/lib/cloudroom-release-owner/cli.toml)
else
  SPACETIME=("$(command -v spacetime || echo /root/.local/bin/spacetime)")
fi

STAGE=$(mktemp -d)
CANARY_NAME=""
CANDIDATE_NAME=""

cleanup_template() {
  if [ -n "$CANARY_NAME" ]; then
    "$LXC_BIN" delete --force "$CANARY_NAME" >/dev/null 2>&1 || true
    CANARY_NAME=""
  fi
  if [ -n "$CANDIDATE_NAME" ]; then
    # The pointer may have been renamed before an interrupted result write.
    local active
    active=$("$BRIDGE_BIN" state active-template --state "$TEMPLATE_STATE_FILE") || return 0
    if [ "$active" != "$CANDIDATE_NAME" ]; then
      "$LXC_BIN" delete --force "$CANDIDATE_NAME" >/dev/null 2>&1 || true
    fi
    CANDIDATE_NAME=""
  fi
}

cleanup() {
  local rc=$?
  cleanup_template
  rm -rf "$STAGE"
  if [ "$rc" != 0 ] && [ "$WROTE_RESULT" = 0 ] && [ -n "$REQ_ID" ]; then
    write_result "error" "self-update failed (exit $rc)" || true
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 143' TERM
trap 'exit 130' INT

clone_pinned_repo() {
  local dest=$1
  [ -x "$GIT_BIN" ] || { echo "git not found" >&2; return 1; }
  if [ -n "${CLOUDROOM_TRUSTED_SOURCE:-}" ]; then
    [[ "$REF" =~ ^[0-9a-f]{40}$ ]] || return 1
    cp -a -- "$CLOUDROOM_TRUSTED_SOURCE" "$dest" || return 1
    RESOLVED_SHA=$REF
    return 0
  fi
  local origin="https://github.com/$REPO.git"
  if [ -n "$LOCAL_SELFHOST_REPO" ]; then
    [ -d "$LOCAL_SELFHOST_REPO/.git" ] || return 1
    origin=$LOCAL_SELFHOST_REPO
  fi
  echo "Fetching ${REPO}@${REF}..."
  "$GIT_BIN" init -q "$dest" || return 1
  "$GIT_BIN" -C "$dest" fetch --no-tags --depth=1 "$origin" "$REF" || return 1
  "$GIT_BIN" -C "$dest" checkout --detach FETCH_HEAD || return 1
  RESOLVED_SHA=$("$GIT_BIN" -C "$dest" rev-parse HEAD | tr '[:upper:]' '[:lower:]') || return 1
  [[ "$RESOLVED_SHA" =~ ^[0-9a-f]{40}$ ]] || { echo "could not resolve 40-char commit SHA for $REF" >&2; return 1; }
}

# ---------------------------------------------------------------------------
# Operation: template (staged immutable build + ephemeral canary + atomic flip)
# ---------------------------------------------------------------------------
prune_interrupted_templates() {
  local templates
  templates=$("$LXC_BIN" query '/1.0/instances?recursion=1') || return 1
  python3 -c '
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as file:
        pointer = json.load(file)["pointer"]
    keep = {slot["name"] for slot in pointer.values()}
except FileNotFoundError:
    keep = set()

for instance in json.load(sys.stdin):
    name, config = instance["name"], instance["config"]
    candidate = name.startswith("cloudroom-sandbox-") and config.get("user.cloudroom.template.request")
    canary = name.startswith("room-canary-") and config.get("user.cloudroom.canary") == "true"
    if (candidate or canary) and name not in keep:
        print(name)
' "$TEMPLATE_STATE_FILE" <<<"$templates"
}

run_template() {
  [ -x "$LXC_BIN" ] || fail_update "lxc (LXD) CLI not found"

  # Seed existing legacy template before touching anything so rollback & failure recording preserve it.
  if [ ! -f "$TEMPLATE_STATE_FILE" ] && "$LXC_BIN" info "$LEGACY_TEMPLATE_NAME" >/dev/null 2>&1; then
    "$BRIDGE_BIN" state seed-legacy --state "$TEMPLATE_STATE_FILE" --name "$LEGACY_TEMPLATE_NAME"
  fi

  fail_template() {
    local stage_name=$1 reason=$2 core_ver=${3:-}
    echo "TEMPLATE UPDATE FAILED [stage=${stage_name}]: ${reason}" >&2
    if [ -n "$CANDIDATE_NAME" ] && [ -n "$RESOLVED_SHA" ]; then
      local rec_args=(
        state record-failure
        --state "$TEMPLATE_STATE_FILE"
        --request-id "$REQ_ID"
        --candidate-name "$CANDIDATE_NAME"
        --builder-sha "$RESOLVED_SHA"
        --stage "$stage_name"
        --reason "$reason"
      )
      [ -n "$core_ver" ] && rec_args+=(--core-version "$core_ver")
      "$LXC_BIN" info "$LEGACY_TEMPLATE_NAME" >/dev/null 2>&1 && rec_args+=(--seed-legacy "$LEGACY_TEMPLATE_NAME")
      "$BRIDGE_BIN" "${rec_args[@]}" || true
    fi
    fail_update "template update failed at ${stage_name}: ${reason}"
  }

  local interrupted
  interrupted=$(prune_interrupted_templates) || fail_update "could not identify interrupted template builds"
  if [ -n "$interrupted" ]; then
    while IFS= read -r name; do
      "$LXC_BIN" delete --force "$name" || fail_update "could not remove interrupted template instance $name"
    done <<< "$interrupted"
  fi

  local core_archive_sha256=""
  if [ "$SOURCE" = "infra_apply" ] || [ -n "${CLOUDROOM_TRUSTED_SOURCE:-}" ]; then
    local template_settings
    template_settings=$(python3 - "$REQ_DIR/template-release.json" "$RESOLVED_SHA" <<'PYTHON'
import json, sys
with open(sys.argv[1], encoding="utf-8") as file:
    release = json.load(file)
if release["builder"] != sys.argv[2]:
    sys.exit("template inputs do not match the staged release")
print(release["coreVersion"], release["coreArchiveSha256"], int(release["gpu"]), release["image"], sep="|")
PYTHON
    ) || fail_update "could not read the pinned template inputs"
    IFS='|' read -r CORE_VERSION core_archive_sha256 TEMPLATE_GPU TEMPLATE_BASE_IMAGE <<<"$template_settings"
    if python3 - "$TEMPLATE_STATE_FILE" "$RESOLVED_SHA" "$CORE_VERSION" "$TEMPLATE_GPU" <<'PYTHON'
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as file:
        active = json.load(file)["pointer"]["active"]
    sys.exit(not (active.get("builderSha") == sys.argv[2] and
                  active.get("coreVersion") == sys.argv[3] and active.get("gpu") == (sys.argv[4] == "1")))
except FileNotFoundError:
    sys.exit(1)
PYTHON
    then
      echo "The active sandbox template already matches this release."
      return
    fi
  else
    CORE_VERSION="${CORE_VERSION:-$CORE_VERSION_DEFAULT}"
  fi
  BUILDER_SCRIPT="$SELFHOST_CLONE/ops/build-sandbox-template.sh"
  [ -f "$BUILDER_SCRIPT" ] || fail_template "fetch" "missing ops/build-sandbox-template.sh in ${RESOLVED_SHA:0:12}" "$CORE_VERSION"

  SHORT_SHA="${RESOLVED_SHA:0:8}"
  TS_STAMP=$(date -u +%Y%m%d%H%M%S)
  CANDIDATE_NAME="cloudroom-sandbox-${SHORT_SHA}-${TS_STAMP}-$$"
  META_FILE="$STAGE/template-meta.json"

  echo "Building staged candidate template '${CANDIDATE_NAME}' (builder=${RESOLVED_SHA:0:12}, core=${CORE_VERSION:-latest}, gpu=${TEMPLATE_GPU})..."
  BUILD_ARGS=(
    --backend lxd
    --name "$CANDIDATE_NAME"
    --profile "$SANDBOX_PROFILE"
    --builder-sha "$RESOLVED_SHA"
    --meta-out "$META_FILE"
    --request-id "$REQ_ID"
  )
  [ -n "$CORE_VERSION" ] && BUILD_ARGS+=(--core-version "$CORE_VERSION")
  [ -n "$core_archive_sha256" ] && BUILD_ARGS+=(--core-archive-sha256 "$core_archive_sha256")
  [ "$TEMPLATE_GPU" = "1" ] && BUILD_ARGS+=(--gpu)
  [ -n "$TEMPLATE_BASE_IMAGE" ] && BUILD_ARGS+=(--image "$TEMPLATE_BASE_IMAGE")
  [ -n "$TEMPLATE_CORE_BIN" ] && BUILD_ARGS+=(--core-bin "$TEMPLATE_CORE_BIN")
  [ -n "$TEMPLATE_CORE_INSTALL_DIR" ] && BUILD_ARGS+=(--core-install-dir "$TEMPLATE_CORE_INSTALL_DIR")

  if ! bash "$BUILDER_SCRIPT" "${BUILD_ARGS[@]}"; then
    fail_template "build" "build-sandbox-template.sh failed for ${CANDIDATE_NAME}" "$CORE_VERSION"
  fi
  [ -f "$META_FILE" ] || fail_template "build" "builder did not produce template provenance metadata" "$CORE_VERSION"

  IFS='|' read -r BUILT_CORE_VER BUILT_CORE_SHA < <(
    python3 - "$META_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
print(f"{d.get('coreVersion','')}|{d.get('coreSha256','')}")
PY
  )
  [ -n "$BUILT_CORE_VER" ] && [ -n "$BUILT_CORE_SHA" ] \
    || fail_template "build" "template metadata missing coreVersion/coreSha256" "$CORE_VERSION"

  # Boot a canary with the production sandbox profile and verify Core, Codex, callback, and agent sudo.
  CANARY_NAME="room-canary-${SHORT_SHA}-$$"
  echo "Launching ephemeral canary '${CANARY_NAME}' from '${CANDIDATE_NAME}'..."
  if ! "$LXC_BIN" copy "$CANDIDATE_NAME" "$CANARY_NAME" --instance-only --ephemeral --profile "$SANDBOX_PROFILE" -c user.cloudroom.canary=true; then
    fail_template "canary_launch" "failed to clone canary from ${CANDIDATE_NAME}" "$BUILT_CORE_VER"
  fi
  "$LXC_BIN" config set "$CANARY_NAME" \
    security.privileged=false \
    security.nesting=true \
    user.cloudroom.canary=true || fail_template "canary_launch" "failed to configure canary container" "$BUILT_CORE_VER"
  "$LXC_BIN" config device add "$CANARY_NAME" core-callback proxy \
    bind=instance \
    "listen=tcp:127.0.0.1:${BRIDGE_PORT}" \
    "connect=tcp:127.0.0.1:${BRIDGE_PORT}" >/dev/null \
    || fail_template "canary_launch" "failed to attach the Core callback proxy" "$BUILT_CORE_VER"

  CANARY_TOKEN=$(openssl rand -hex 32)
  cat > "$STAGE/canary-core.env" <<EOF
CLOUDROOM_TOKEN=${CANARY_TOKEN}
CLOUDROOM_LISTEN=127.0.0.1:9840
CLOUDROOM_STORE=canary_${SHORT_SHA}
CLOUDROOM_STATE_DIR=/var/lib/cloudroom/history
CLOUDROOM_ACCOUNT_HOME=/home/cloudroom-agent
CLOUDROOM_API_URL=http://127.0.0.1:${BRIDGE_PORT}/api/core
CLOUDROOM_LOCAL_HISTORY=1
EOF
  if ! "$LXC_BIN" file push "$STAGE/canary-core.env" "${CANARY_NAME}/etc/cloudroom/core.env" --mode 0640 --uid 0 --gid 0; then
    fail_template "canary_launch" "failed to push core.env into canary" "$BUILT_CORE_VER"
  fi
  if ! "$LXC_BIN" start "$CANARY_NAME"; then
    fail_template "canary_launch" "failed to start canary container" "$BUILT_CORE_VER"
  fi

  # The bridge CLI verifies the running canary before committing the typed transition.
  PROMOTE_ARGS=(
    state verify-promote
    --state "$TEMPLATE_STATE_FILE"
    --request-id "$REQ_ID"
    --name "$CANDIDATE_NAME"
    --builder-sha "$RESOLVED_SHA"
    --core-version "$BUILT_CORE_VER"
    --core-sha256 "$BUILT_CORE_SHA"
    --canary-name "$CANARY_NAME"
    --lxc "$LXC_BIN"
    --token-file "$STAGE/canary-core.env"
    --callback-port "$BRIDGE_PORT"
  )
  [ "$TEMPLATE_GPU" = "1" ] && PROMOTE_ARGS+=(--gpu)
  [ -n "$CORE_VERSION" ] && PROMOTE_ARGS+=(--requested-core-version "$CORE_VERSION")
  "$LXC_BIN" info "$LEGACY_TEMPLATE_NAME" >/dev/null 2>&1 && PROMOTE_ARGS+=(--seed-legacy "$LEGACY_TEMPLATE_NAME")

  if ! "$BRIDGE_BIN" "${PROMOTE_ARGS[@]}"; then
    fail_update "candidate ${CANDIDATE_NAME} failed verification or promotion; see status"
  fi
  echo "Template promotion complete: active=${CANDIDATE_NAME} (builder=${RESOLVED_SHA:0:12}, core=${BUILT_CORE_VER})"
  CANARY_NAME=""
  CANDIDATE_NAME=""
}

if [ "$SOURCE" = "template" ]; then
  # A restart can happen after the registry commit and before the result write.
  if python3 - "$TEMPLATE_STATE_FILE" "$REQ_ID" <<'PYTHON'
import json, sys
try:
    with open(sys.argv[1], encoding="utf-8") as file:
        last = json.load(file).get("lastCandidate", {})
except FileNotFoundError:
    sys.exit(1)
sys.exit(not (last.get("status") == "promoted" and last.get("requestId") == sys.argv[2]))
PYTHON
  then
    write_result "ok" "Sandbox template was already promoted by this request"
    exit 0
  fi
  SELFHOST_CLONE="$STAGE/selfhost"
  clone_pinned_repo "$SELFHOST_CLONE" || fail_update "failed to fetch builder repository ${REPO}@${REF}"
  run_template
  write_result "ok" "Sandbox template ready (builder=${RESOLVED_SHA:0:12}, Core=${CORE_VERSION:-resolved})"
  exit 0
fi

# ---------------------------------------------------------------------------
# Operation: template_rollback (O(1) pointer swap to previous generation)
# ---------------------------------------------------------------------------
if [ "$SOURCE" = "template_rollback" ]; then
  [ -x "$LXC_BIN" ] || fail_update "lxc (LXD) CLI not found"
  [ -f "$TEMPLATE_STATE_FILE" ] || fail_update "no template-state.json exists to roll back"

  PREV_NAME=$(python3 - "$TEMPLATE_STATE_FILE" <<'PY'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
prev = (d.get("pointer") or {}).get("previous") or {}
print(prev.get("name") or "")
PY
)
  [ -n "$PREV_NAME" ] || fail_update "no previous template generation recorded for rollback"
  "$LXC_BIN" info "$PREV_NAME" >/dev/null 2>&1 \
    || fail_update "previous template container '${PREV_NAME}' no longer exists in LXD"

  RB_OUT=$("$BRIDGE_BIN" state rollback --state "$TEMPLATE_STATE_FILE" --request-id "$REQ_ID") \
    || fail_update "template pointer rollback failed"
  echo "$RB_OUT"
  write_result "ok" "Rolled back active sandbox template to ${PREV_NAME}"
  exit 0
fi

# ---------------------------------------------------------------------------
# Operation: infra_plan / infra_apply (declarative Ansible server convergence)
# ---------------------------------------------------------------------------
if [ "$SOURCE" = "infra_plan" ] || [ "$SOURCE" = "infra_apply" ]; then
  ANSIBLE_BIN=$(command -v ansible-playbook || true)
  [ -x "${ANSIBLE_BIN:-}" ] || fail_update "ansible-playbook not found (install ansible-core)"

  SELFHOST_CLONE="$STAGE/selfhost"
  ARTIFACT_ARGS=()
  if [ -n "$LOCAL_SELFHOST_REPO" ]; then
    clone_pinned_repo "$SELFHOST_CLONE"
  else
    release_input=$REF
    if [ -n "$LOCAL_RELEASE_DIR" ]; then release_input="$LOCAL_RELEASE_DIR/$REF"; fi
    bash /usr/local/lib/cloudroom-selfhost/stage-release.sh "$REPO" "$release_input" "$STAGE/release"
    SELFHOST_CLONE="$STAGE/release/source"
    RESOLVED_SHA=$(cat "$STAGE/release/SOURCE_REVISION")
    ARTIFACT_ARGS=(-e "cloudroom_artifacts=$STAGE/release")
  fi
  PLAYBOOK="$SELFHOST_CLONE/infra/server.yml"
  [ -f "$PLAYBOOK" ] || fail_update "missing infra/server.yml in ${REPO}@${RESOLVED_SHA:0:12}"

  ANSIBLE_ARGS=(
    -i localhost,
    -c local
    "$PLAYBOOK"
    -e "cloudroom_repo_root=$SELFHOST_CLONE"
    -e "cloudroom_builder_sha=$RESOLVED_SHA"
    "${ARTIFACT_ARGS[@]}"
  )
  if [ "$SOURCE" = "infra_plan" ]; then
    echo "Running declarative drift plan (ansible-playbook --check --diff)..."
    ANSIBLE_ARGS+=(--check --diff)
  else
    echo "Converging durable server infrastructure (ansible-playbook)..."
    ANSIBLE_ARGS+=(--diff)
  fi

  if ! ANSIBLE_CONFIG="$SELFHOST_CLONE/infra/ansible.cfg" "$ANSIBLE_BIN" "${ANSIBLE_ARGS[@]}"; then
    fail_update "${SOURCE} failed for ${REPO}@${RESOLVED_SHA:0:12}"
  fi

  if [ "$SOURCE" = "infra_plan" ]; then
    write_result "ok" "Infra drift plan complete (${REF} @ ${RESOLVED_SHA:0:12}); see status.log for diff"
  else
    if [ -z "$LOCAL_SELFHOST_REPO" ]; then run_template; fi
    write_result "ok" "Converged server infrastructure (${REF} @ ${RESOLVED_SHA:0:12})"
  fi
  exit 0
fi

# ---------------------------------------------------------------------------
# Operation: gui (on-server patched room-runtime build + atomic swap)
# ---------------------------------------------------------------------------
if [ "$SOURCE" = "gui" ]; then
  if [ -x "$GUI_DIR/node/bin/node" ]; then export PATH="$GUI_DIR/node/bin:$PATH"; fi
  NODE_BIN=$(command -v node || echo /usr/local/bin/node)
  [ -x "$GIT_BIN" ] || fail_update "git not found"
  [ -x "$NODE_BIN" ] || fail_update "node not found"

  if command -v pnpm >/dev/null 2>&1; then
    PNPM_CMD=(pnpm)
  elif command -v corepack >/dev/null 2>&1; then
    PNPM_CMD=(corepack pnpm)
  else
    PNPM_CMD=(npx --yes pnpm@10)
  fi

  mkdir -p "$GUI_CACHE_DIR"
  SELFHOST_CLONE="$STAGE/selfhost"
  UPSTREAM_CLONE="$GUI_CACHE_DIR/upstream"

  clone_pinned_repo "$SELFHOST_CLONE"

  if [ -d "$UPSTREAM_CLONE/.git" ]; then
    echo "Updating cached upstream checkout in $UPSTREAM_CLONE..."
    "$GIT_BIN" -C "$UPSTREAM_CLONE" fetch --depth=1 origin main
    "$GIT_BIN" -C "$UPSTREAM_CLONE" reset --hard FETCH_HEAD
    "$GIT_BIN" -C "$UPSTREAM_CLONE" clean -fdx -e gui/node_modules -e gui/.turbo
  else
    echo "Cloning upstream Cloudroom into $UPSTREAM_CLONE..."
    "$GIT_BIN" clone --depth=1 --branch main "$UPSTREAM_GUI_REPO" "$UPSTREAM_CLONE"
  fi

  if [ -x "$SELFHOST_CLONE/ops/ui-patches.sh" ]; then
    echo "Applying bootstrap + UI patches via ops/ui-patches.sh..."
    bash "$SELFHOST_CLONE/ops/ui-patches.sh" apply "$UPSTREAM_CLONE"
  else
    echo "Applying patches/gui-selfhost-bootstrap.patch..."
    "$GIT_BIN" -C "$UPSTREAM_CLONE" apply --3way "$SELFHOST_CLONE/patches/gui-selfhost-bootstrap.patch"
    shopt -s nullglob
    ui_patches=("$SELFHOST_CLONE"/patches/ui/*.patch)
    shopt -u nullglob
    for p in "${ui_patches[@]}"; do
      echo "Applying UI patch $(basename "$p")..."
      "$GIT_BIN" -C "$UPSTREAM_CLONE" apply --3way "$p"
    done
  fi

  echo "Building headless GUI + room-runtime..."
  (
    cd "$UPSTREAM_CLONE/gui"
    "${PNPM_CMD[@]}" install --frozen-lockfile
    "${PNPM_CMD[@]}" exec turbo run build \
      --filter=@cloudroom/bundled-plugins \
      --filter=@cloudroom/plugin-sdk \
      --filter=@cloudroom/app \
      --filter=@cloudroom/server \
      --filter=@cloudroom/host-daemon \
      --concurrency=2
    "${PNPM_CMD[@]}" --filter room-runtime run build
  )

  GUI_NEW="${GUI_DIR}.new"
  GUI_PREV="${GUI_DIR}.prev"
  rm -rf "$GUI_NEW"
  (cd "$UPSTREAM_CLONE/gui" && "${PNPM_CMD[@]}" --filter room-runtime deploy --legacy --prod "$GUI_NEW")
  if [ -d "$GUI_DIR/node" ]; then
    cp -a "$GUI_DIR/node" "$GUI_NEW/node"
  fi
  if [ -d "$GUI_DIR/stdb-plugin" ]; then
    cp -a "$GUI_DIR/stdb-plugin" "$GUI_NEW/stdb-plugin"
  fi

  chmod -R a+rX "$GUI_NEW"

  GUI_RELEASE="${GUI_DIR}.build-${RESOLVED_SHA:0:12}-$$"
  GUI_LINK="${GUI_DIR}.link-$$"
  rollback_gui() {
    echo "Restoring previous GUI..."
    rm -f "$GUI_DIR"
    if [ -e "$GUI_PREV" ] || [ -L "$GUI_PREV" ]; then
      mv -T "$GUI_PREV" "$GUI_DIR"
    fi
    rm -rf "$GUI_RELEASE"
    systemctl restart cloudroom-gui.service || true
  }

  rm -rf "$GUI_PREV"
  mv -T "$GUI_NEW" "$GUI_RELEASE"
  ln -s "$GUI_RELEASE" "$GUI_LINK"
  if [ -L "$GUI_DIR" ]; then
    cp -a "$GUI_DIR" "$GUI_PREV"
  elif [ -d "$GUI_DIR" ]; then
    mv -T "$GUI_DIR" "$GUI_PREV"
  fi
  if ! mv -Tf "$GUI_LINK" "$GUI_DIR"; then
    rollback_gui
    fail_update "could not switch GUI release; rolled back"
  fi

  echo "Restarting cloudroom-gui.service..."
  if ! systemctl restart cloudroom-gui.service; then
    rollback_gui
    fail_update "GUI service failed to restart; rolled back"
  fi

  GUI_HEALTHY=0
  for _ in $(seq 1 20); do
    if curl -fsS "http://127.0.0.1:${GUI_PORT}/" >/dev/null 2>&1; then
      GUI_HEALTHY=1
      break
    fi
    sleep 1
  done

  if [ "$GUI_HEALTHY" != 1 ]; then
    rollback_gui
    fail_update "cloudroom-gui health check failed after update; rolled back"
  fi

  rm -rf "$GUI_PREV"
  echo "GUI update complete (gui:${REF} @ ${RESOLVED_SHA})"
  write_result "ok" "Updated /opt/cloudroom-gui (gui:${REF} @ ${RESOLVED_SHA})"
  exit 0
fi

# ---------------------------------------------------------------------------
# Operation: ci / release (bridge + SpacetimeDB WASM swap + health rollback)
# ---------------------------------------------------------------------------
[ -x "$GH_BIN" ] || fail_update "gh CLI not found"
[ -x "${SPACETIME[0]}" ] || fail_update "spacetime CLI not found"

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
  checksums="$STAGE/rel/SHA256SUMS.txt"
  [ -s "$checksums" ] || fail_update "release does not include SHA256SUMS.txt"
  BRIDGE_NEW="$STAGE/rel/cloudroom-stdb-bridge-linux-x86_64"
  WASM_NEW="$STAGE/rel/cloudroom_stdb_module.wasm"
  files_to_verify=("${BRIDGE_NEW##*/}" "${WASM_NEW##*/}")
  if [ -f "$STAGE/rel/cloudroom-selfhost-ops.tar.gz" ]; then
    files_to_verify+=(cloudroom-selfhost-ops.tar.gz)
  fi
  for asset in "${files_to_verify[@]}"; do
    digest=$(awk -v file="$asset" '$2 == file && NF == 2 { print $1 }' "$checksums")
    [[ "$digest" =~ ^[a-fA-F0-9]{64}$ ]] || fail_update "missing or ambiguous checksum for $asset"
    (cd "$STAGE/rel" && printf '%s  %s\n' "$digest" "$asset" | sha256sum --check) || fail_update "checksum verification failed for $asset"
  done
  if [ -f "$STAGE/rel/cloudroom-selfhost-ops.tar.gz" ]; then
    tar -xzf "$STAGE/rel/cloudroom-selfhost-ops.tar.gz" -C "$STAGE" --no-same-owner
  fi
fi

[ -s "${BRIDGE_NEW:-}" ] || fail_update "bridge binary missing in downloaded artifacts"
[ -s "${WASM_NEW:-}" ] || fail_update "WASM module missing in downloaded artifacts"
chmod 755 "$BRIDGE_NEW"

cp -a "${OPT_DIR}/cloudroom-stdb-bridge" "${OPT_DIR}/cloudroom-stdb-bridge.prev" 2>/dev/null || true
cp -a "${OPT_DIR}/cloudroom_stdb_module.wasm" "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" 2>/dev/null || true

rollback() {
  echo "Rolling back to previous bridge + WASM..."
  [ -f "${OPT_DIR}/cloudroom-stdb-bridge.prev" ] && mv -f "${OPT_DIR}/cloudroom-stdb-bridge.prev" "${OPT_DIR}/cloudroom-stdb-bridge"
  if [ -f "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" ]; then
    mv -f "${OPT_DIR}/cloudroom_stdb_module.wasm.prev" "${OPT_DIR}/cloudroom_stdb_module.wasm"
    "${SPACETIME[@]}" publish --server http://127.0.0.1:3000 -y -b "${OPT_DIR}/cloudroom_stdb_module.wasm" "$STDB_DB" || true
  fi
  systemctl restart cloudroom-bridge.service || true
}

install -m 755 -o root -g root "$BRIDGE_NEW" "${OPT_DIR}/cloudroom-stdb-bridge.new"
mv -f "${OPT_DIR}/cloudroom-stdb-bridge.new" "${OPT_DIR}/cloudroom-stdb-bridge"
install -m 644 -o root -g root "$WASM_NEW" "${OPT_DIR}/cloudroom_stdb_module.wasm.new"
mv -f "${OPT_DIR}/cloudroom_stdb_module.wasm.new" "${OPT_DIR}/cloudroom_stdb_module.wasm"

echo "Publishing SpacetimeDB module '${STDB_DB}'..."
if ! "${SPACETIME[@]}" publish --server http://127.0.0.1:3000 -y -b "${OPT_DIR}/cloudroom_stdb_module.wasm" "$STDB_DB"; then
  rollback
  fail_update "spacetime publish failed; rolled back"
fi

echo "Restarting cloudroom-bridge.service..."
if ! systemctl restart cloudroom-bridge.service; then
  rollback
  fail_update "bridge failed to restart; rolled back"
fi

HEALTHY=0
for _ in $(seq 1 15); do
  if ! curl -fsS --max-time 5 "http://127.0.0.1:${BRIDGE_PORT}/health" >/dev/null; then
    fail_template "canary_callback" "bridge did not respond on port ${BRIDGE_PORT}" "$BUILT_CORE_VER"
  else
    HEALTHY=1
    break
  fi
  sleep 1
done

if [ "$HEALTHY" != 1 ]; then
  rollback
  fail_update "bridge health check failed after update; rolled back"
fi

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
