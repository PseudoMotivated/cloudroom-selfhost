#!/usr/bin/env bash
set -euo pipefail

E2E_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
REPO_ROOT=$(cd "$E2E_DIR/.." && pwd)
SERVER_CT="${E2E_SERVER_CT:-cr-e2e-server}"
CLIENT_CT="${E2E_CLIENT_CT:-cr-e2e-client}"
BOOTSTRAP_TOKEN="${E2E_BOOTSTRAP_TOKEN:-e2e-bootstrap-token-9988776655443322}"

command -v lxc >/dev/null || { echo "lxc (LXD) CLI is required" >&2; exit 1; }

SERVER_IP=$(lxc exec "$SERVER_CT" -- ip -4 -o addr show dev eth0 | awk '{split($4,a,"/"); print a[1]}')
[ -n "$SERVER_IP" ] || { echo "Could not resolve eth0 IPv4 for $SERVER_CT" >&2; exit 1; }

E2E_SSH_DIR="/run/e2e-core-ssh"
cleanup_e2e_ssh() {
  lxc exec "$SERVER_CT" -- bash -c "
    if [ -f '$E2E_SSH_DIR/sshd.pid' ]; then
      kill \"\$(cat '$E2E_SSH_DIR/sshd.pid')\" 2>/dev/null || true
    fi
    rm -rf '$E2E_SSH_DIR'
  " >/dev/null 2>&1 || true
  lxc exec "$CLIENT_CT" -- rm -rf "$E2E_SSH_DIR" /root/.ssh/config >/dev/null 2>&1 || true
}
trap cleanup_e2e_ssh EXIT

if [ -x "$REPO_ROOT/target/release/cloudroom-stdb-bridge" ]; then
  lxc file push "$REPO_ROOT/target/release/cloudroom-stdb-bridge" "${SERVER_CT}/opt/cloudroom/cloudroom-stdb-bridge.new" --mode 0755 --uid 0 --gid 0
  lxc exec "$SERVER_CT" -- mv -f /opt/cloudroom/cloudroom-stdb-bridge.new /opt/cloudroom/cloudroom-stdb-bridge
fi
if [ -x "$REPO_ROOT/target/release/cloudroom-self-update-apply" ]; then
  lxc file push "$REPO_ROOT/target/release/cloudroom-self-update-apply" "${SERVER_CT}/opt/cloudroom/cloudroom-self-update-apply.new" --mode 0755 --uid 0 --gid 0
  lxc exec "$SERVER_CT" -- mv -f /opt/cloudroom/cloudroom-self-update-apply.new /opt/cloudroom/cloudroom-self-update-apply
fi
if [ -f "$REPO_ROOT/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm" ]; then
  lxc file push "$REPO_ROOT/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm" "${SERVER_CT}/opt/cloudroom/cloudroom_stdb_module.wasm" --mode 0644 --uid 0 --gid 0
fi

echo "==> Preparing declarative infra & template-update fixture repository inside ${SERVER_CT}..."
lxc exec "$SERVER_CT" -- rm -rf /var/tmp/e2e-selfhost-repo
lxc exec "$SERVER_CT" -- mkdir -p /var/tmp/e2e-selfhost-repo
tar -C "$REPO_ROOT" -cf - ops infra plugin | lxc exec "$SERVER_CT" -- tar -C /var/tmp/e2e-selfhost-repo -xf -

lxc exec "$SERVER_CT" -- bash -euo pipefail -c '
  export PATH="/snap/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$PATH"
  if ! lxc storage show cloudroom-btrfs >/dev/null 2>&1 && [ "$(stat -f -c %T /var/snap/lxd/common)" != "btrfs" ]; then
    echo "E2E requires the cloudroom-btrfs storage pool or a btrfs filesystem at /var/snap/lxd/common" >&2
    exit 1
  fi

  if ! command -v ansible-playbook >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq && apt-get install -y -qq ansible-core >/dev/null
  fi

  cd /var/tmp/e2e-selfhost-repo
  git init -q -b main
  git config user.name "PseudoMotivated"
  git config user.email "122965701+PseudoMotivated@users.noreply.github.com"
  git add ops infra plugin
  git commit -q -m "e2e: good builder and ansible infra"

  git checkout -q -b broken-core-test
  sed -i "s/^NoNewPrivileges=no$/ExecStart=\\nExecStart=\/bin\/false\\nNoNewPrivileges=no/" ops/sandbox/build-sandbox-template.sh
  git commit -q -am "e2e: inject Core systemd startup failure"
  git checkout -q main
  git checkout -q -b missing-harness-test
  printf "\nrm /usr/local/bin/dsh\n" >> ops/sandbox/install-sandbox-harnesses.sh
  git commit -q -am "e2e: remove DeepSeek Harness from the candidate"
  git checkout -q main

  template_state=/var/lib/cloudroom-selfupdate/template-state.json
  fixture_meta=$(lxc file pull cloudroom-sandbox/etc/cloudroom/template-meta.json -)
  fixture_state=$(mktemp "${template_state}.XXXXXX")
  trap "rm -f -- \"$fixture_state\"" EXIT
  python3 - "$fixture_meta" > "$fixture_state" <<PY
import json, sys

meta = json.loads(sys.argv[1])
active = {key: meta[key] for key in ("name", "builderSha", "coreVersion", "coreSha256", "gpu")}
active["promotedAt"] = meta["builtAt"]
print(json.dumps({"schemaVersion": 1, "pointer": {"active": active}}))
PY
  fixture_name=$(/opt/cloudroom/cloudroom-self-update-apply state active-template --state "$fixture_state")
  if [ "$fixture_name" != "cloudroom-sandbox" ]; then
    echo "Expected fixture template metadata to name cloudroom-sandbox, got: $fixture_name" >&2
    exit 1
  fi
  systemctl stop cloudroom-selfupdate.path
  chmod 644 "$fixture_state"
  mv -f "$fixture_state" "$template_state"
  rm -f /var/lib/cloudroom-selfupdate/spec.json /var/lib/cloudroom-selfupdate/inbox/spec.json /var/lib/cloudroom-selfupdate/result.json
  for inst in $(lxc list --format=csv -c n | grep -E "^(cloudroom-sandbox-|room-canary-|room-thr-e2e-)" || true); do
    lxc delete --force "$inst" || true
  done

  ANSIBLE_CONFIG=/var/tmp/e2e-selfhost-repo/infra/ansible.cfg \
    ansible-playbook -i localhost, -c local /var/tmp/e2e-selfhost-repo/infra/server.yml \
    -e cloudroom_repo_root=/var/tmp/e2e-selfhost-repo \
    -e lxd_cow_pool=cloudroom-btrfs

  cat > /etc/cloudroom-selfhost/self-update.conf <<EOF
ALLOWED_REPOS="PseudoMotivated/cloudroom-selfhost"
LOCAL_SELFHOST_REPO="/var/tmp/e2e-selfhost-repo"
SANDBOX_PROFILE="cloudroom-sandbox"
TEMPLATE_BASE_IMAGE="ubuntu2404"
TEMPLATE_CORE_BIN="/opt/cloudroom/cloudroom"
TEMPLATE_CORE_INSTALL_DIR="/opt/cloudroom/install"
STDB_DB="cloudroom"
EOF
  printf "%s\n" "lxd_cow_pool: cloudroom-btrfs" > /etc/cloudroom-selfhost/local.yml
  chmod 600 /etc/cloudroom-selfhost/self-update.conf

  /root/.local/bin/spacetime publish --server http://127.0.0.1:3000 -y -b /opt/cloudroom/cloudroom_stdb_module.wasm cloudroom
  systemctl restart cloudroom-bridge.service
  for _ in $(seq 1 20); do
    curl -fsS http://127.0.0.1:9860/health >/dev/null 2>&1 && break
    sleep 0.5
  done
'

lxc exec "$CLIENT_CT" -- rm -rf /opt/cloudroom/scenarios
lxc file push "$E2E_DIR/blackbox-e2e.py" "${CLIENT_CT}/opt/cloudroom/blackbox-e2e.py" --mode 0755
lxc file push "$E2E_DIR/e2e_client.py" "${CLIENT_CT}/opt/cloudroom/e2e_client.py" --mode 0644
tar -C "$E2E_DIR" -cf - scenarios | lxc exec "$CLIENT_CT" -- tar -C /opt/cloudroom -xf -
lxc file push "$REPO_ROOT/ops/host/action-graph.sh" "${CLIENT_CT}/opt/cloudroom/action-graph.sh" --mode 0755
lxc file push "$REPO_ROOT/ops/migrate/consolidate-to-stdb.sh" "${CLIENT_CT}/opt/cloudroom/consolidate-to-stdb.sh" --mode 0755

lxc exec "$SERVER_CT" -- bash -euo pipefail -c "
  rm -rf '$E2E_SSH_DIR'
  mkdir -p '$E2E_SSH_DIR' /run/sshd
  chmod 700 '$E2E_SSH_DIR'
  ssh-keygen -q -t ed25519 -N '' -f '$E2E_SSH_DIR/host_key'
  ssh-keygen -q -t ed25519 -N '' -f '$E2E_SSH_DIR/client_key'
  cp '$E2E_SSH_DIR/client_key.pub' '$E2E_SSH_DIR/authorized_keys'
  chmod 600 '$E2E_SSH_DIR/authorized_keys'
  /usr/sbin/sshd -f /dev/null -p 2222 \
    -h '$E2E_SSH_DIR/host_key' \
    -o PidFile='$E2E_SSH_DIR/sshd.pid' \
    -o AuthorizedKeysFile='$E2E_SSH_DIR/authorized_keys' \
    -o PermitRootLogin=prohibit-password \
    -o PasswordAuthentication=no \
    -o KbdInteractiveAuthentication=no \
    -o UsePAM=no
"
CLIENT_KEY_PRIV=$(lxc exec "$SERVER_CT" -- cat "$E2E_SSH_DIR/client_key")
SERVER_HOST_PUB=$(lxc exec "$SERVER_CT" -- cat "$E2E_SSH_DIR/host_key.pub")
lxc exec "$CLIENT_CT" -- env \
  SERVER_IP="$SERVER_IP" \
  CLIENT_KEY_PRIV="$CLIENT_KEY_PRIV" \
  SERVER_HOST_PUB="$SERVER_HOST_PUB" \
  bash -euo pipefail -c "
  rm -rf '$E2E_SSH_DIR'
  mkdir -p '$E2E_SSH_DIR' /root/.ssh
  chmod 700 '$E2E_SSH_DIR' /root/.ssh
  printf '%s\n' \"\$CLIENT_KEY_PRIV\" > '$E2E_SSH_DIR/id_ed25519'
  chmod 600 '$E2E_SSH_DIR/id_ed25519'
  printf '[%s]:2222 %s\n' \"\$SERVER_IP\" \"\$SERVER_HOST_PUB\" > '$E2E_SSH_DIR/known_hosts'
  cat > /root/.ssh/config <<EOF
Host cr-e2e-core
  HostName \${SERVER_IP}
  Port 2222
  User root
  IdentityFile $E2E_SSH_DIR/id_ed25519
  UserKnownHostsFile $E2E_SSH_DIR/known_hosts
  IdentitiesOnly yes
EOF
  chmod 600 /root/.ssh/config
"

echo "=== Running E2E: ${CLIENT_CT} -> http://${SERVER_IP}:9860 (${SERVER_CT}) ==="
lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  E2E_CORE_SSH_TARGET="cr-e2e-core" \
  python3 /opt/cloudroom/blackbox-e2e.py

sandbox_ct_for_thread() {
  local tid=$1
  lxc exec "$SERVER_CT" -- python3 - "$tid" <<'PY'
import json, sys, urllib.request
tid = sys.argv[1]
req = urllib.request.Request(
    "http://127.0.0.1:3000/v1/database/cloudroom/sql",
    data=f"SELECT sandbox_name FROM sandbox WHERE thread_id = '{tid}'".encode(),
    headers={"Content-Type": "text/plain"},
)
with urllib.request.urlopen(req, timeout=10) as resp:
    data = json.loads(resp.read().decode())
rows = data[0]["rows"]
if not rows:
    raise SystemExit(f"no sandbox row for {tid}")
print(rows[0][0])
PY
}

echo ""
echo "==> [7] Testing declarative drift plan (cloudroom-self-update --plan) + atomic template promotion + failing candidate + rollback..."

PARENT_CT=$(sandbox_ct_for_thread thr_e2e_parent)
lxc exec "$SERVER_CT" -- /snap/bin/lxc exec "$PARENT_CT" -- bash -lc 'echo "uncommitted-work-survives" > /code/uncommitted-e2e.txt'

lxc exec "$SERVER_CT" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --plan main

lxc exec "$SERVER_CT" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --template main --core-version 0.1.99

PROMOTED_TPL=$(lxc exec "$SERVER_CT" -- /opt/cloudroom/cloudroom-self-update-apply state active-template --state /var/lib/cloudroom-selfupdate/template-state.json)
echo "Promoted active template: ${PROMOTED_TPL}"
[[ "$PROMOTED_TPL" == cloudroom-sandbox-* ]] || { echo "Expected promoted generation name, got: $PROMOTED_TPL" >&2; exit 1; }

lxc exec "$SERVER_CT" -- env PARENT_CT="$PARENT_CT" bash -euo pipefail -c '
  export PATH="/snap/bin:$PATH"
  if lxc list --format=csv -c n | grep -q "^room-canary-"; then
    echo "ERROR: leaked canary container after promotion" >&2
    exit 1
  fi
  test "$(lxc exec "$PARENT_CT" -- cat /code/uncommitted-e2e.txt)" = "uncommitted-work-survives"
  lxc exec "$PARENT_CT" -- systemctl is-active cloudroom.service >/dev/null
'

lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  python3 /opt/cloudroom/blackbox-e2e.py --verify-template-wake "$PROMOTED_TPL" thr_e2e_post_promo

POST_PROMO_CT=$(sandbox_ct_for_thread thr_e2e_post_promo)
lxc exec "$SERVER_CT" -- env EXPECTED_TPL="$PROMOTED_TPL" POST_PROMO_CT="$POST_PROMO_CT" bash -euo pipefail -c '
  export PATH="/snap/bin:$PATH"
  GOT_NAME=$(lxc exec "$POST_PROMO_CT" -- python3 -c "import json; print(json.load(open(\"/etc/cloudroom/template-meta.json\"))[\"name\"])")
  GOT_VER=$(lxc exec "$POST_PROMO_CT" -- python3 -c "import json; print(json.load(open(\"/etc/cloudroom/template-meta.json\"))[\"coreVersion\"])")
  test "$GOT_NAME" = "$EXPECTED_TPL"
  test "$GOT_VER" = "0.1.99"
  lxc exec "$POST_PROMO_CT" -- su -s /bin/bash cloudroom-agent -c "sudo -n true"
  lxc exec "$POST_PROMO_CT" -- test -x /usr/local/bin/room-cli
  lxc exec "$POST_PROMO_CT" -- test -S /run/cloudroom/mac.sock
  lxc exec "$POST_PROMO_CT" -- test -S /run/cloudroom/preview.sock
  lxc exec "$POST_PROMO_CT" -- test -f /home/cloudroom-agent/.agents/skills/room-cli/SKILL.md
  PROVIDERS_JSON=$(lxc exec "$POST_PROMO_CT" -- runuser -u cloudroom-agent -- /usr/local/bin/room-cli provider list --json)
  printf "%s" "$PROVIDERS_JSON" | python3 -c "import json,sys; d=json.load(sys.stdin); assert isinstance(d,list) and any(isinstance(p,dict) and p.get(\"id\")==\"codex\" for p in d), d"
  echo "Verified new sandbox ${POST_PROMO_CT} cloned from ${GOT_NAME} (core=${GOT_VER}) with working agent sudo."
'

check_failed_template() {
  local ref=$1 expected_stages=$2
  if lxc exec "$SERVER_CT" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --template "$ref" --core-version 0.1.98; then
    echo "ERROR: $ref template update unexpectedly succeeded" >&2
    exit 1
  fi

lxc exec "$SERVER_CT" -- env EXPECTED_TPL="$PROMOTED_TPL" EXPECTED_STAGES="$expected_stages" PARENT_CT="$PARENT_CT" bash -euo pipefail -c '
  export PATH="/snap/bin:$PATH"
  STATUS_JSON=$(/opt/cloudroom/cloudroom-self-update-apply state show-status \
    --state /var/lib/cloudroom-selfupdate/template-state.json \
    --result /var/lib/cloudroom-selfupdate/result.json)
  echo "$STATUS_JSON"
  python3 - "$STATUS_JSON" "$EXPECTED_TPL" "$EXPECTED_STAGES" <<PY
import json, sys
d = json.loads(sys.argv[1])
expected = sys.argv[2]
ts = d["templateState"]
assert ts["pointer"]["active"]["name"] == expected, f"active pointer mutated on failure: {ts}"
lc = ts["lastCandidate"]
assert lc["status"] == "failed", f"expected failed lastCandidate: {lc}"
stage = lc["stage"]
assert stage in sys.argv[3].split(), f"unexpected failure stage: {lc}"
assert lc["reason"], f"empty failure reason: {lc}"
lr = d["lastResult"]
assert lr["status"] == "error", f"expected error result: {lr}"
print(f"Verified failing candidate rejected at stage={stage}; active template preserved ({expected}).")
PY
  LEAKS=$(lxc list --format=csv -c n | grep -E "^(room-canary-|cloudroom-sandbox-)" | grep -vx "$EXPECTED_TPL" || true)
  if [ -n "$LEAKS" ]; then
    echo "ERROR: leaked containers after failed candidate: $LEAKS" >&2
    exit 1
  fi
  test "$(lxc exec "$PARENT_CT" -- cat /code/uncommitted-e2e.txt)" = "uncommitted-work-survives"
'
}
check_failed_template broken-core-test "canary_systemd canary_core_health"
check_failed_template missing-harness-test canary_harness

lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  python3 /opt/cloudroom/blackbox-e2e.py --verify-template-wake "$PROMOTED_TPL" thr_e2e_post_fail

lxc exec "$SERVER_CT" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --template-rollback
ROLLED_BACK=$(lxc exec "$SERVER_CT" -- /opt/cloudroom/cloudroom-self-update-apply state active-template --state /var/lib/cloudroom-selfupdate/template-state.json)
test "$ROLLED_BACK" = "cloudroom-sandbox" || { echo "Expected rollback to cloudroom-sandbox, got: $ROLLED_BACK" >&2; exit 1; }
lxc exec "$SERVER_CT" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --template-rollback
RESTORED=$(lxc exec "$SERVER_CT" -- /opt/cloudroom/cloudroom-self-update-apply state active-template --state /var/lib/cloudroom-selfupdate/template-state.json)
test "$RESTORED" = "$PROMOTED_TPL" || { echo "Expected roll-forward to $PROMOTED_TPL, got: $RESTORED" >&2; exit 1; }

for tid in thr_e2e_post_promo thr_e2e_post_fail; do
  lxc exec "$CLIENT_CT" -- env \
    E2E_SERVER_URL="http://${SERVER_IP}:9860" \
    E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
    python3 /opt/cloudroom/blackbox-e2e.py --delete-thread "$tid"
done

echo ""
echo "==> [8] In-place WASM republish + restarting SpacetimeDB + cloudroom-bridge inside ${SERVER_CT} and verifying durability..."
lxc exec "$SERVER_CT" -- env PARENT_CT="$PARENT_CT" bash -lc '
  set -euo pipefail
  /root/.local/bin/spacetime publish --server http://127.0.0.1:3000 -y -b /opt/cloudroom/cloudroom_stdb_module.wasm cloudroom
  systemctl restart spacetimedb.service
  for _ in $(seq 1 30); do
    curl -fsS http://127.0.0.1:3000/v1/ping >/dev/null 2>&1 && break
    sleep 0.5
  done
  systemctl restart cloudroom-bridge.service
  for _ in $(seq 1 20); do
    curl -fsS http://127.0.0.1:9860/health >/dev/null 2>&1 && break
    sleep 0.25
  done
  /snap/bin/lxc exec "$PARENT_CT" -- systemctl is-active cloudroom.service
  test "$(/snap/bin/lxc exec "$PARENT_CT" -- cat /code/uncommitted-e2e.txt)" = "uncommitted-work-survives"
'

lxc exec "$CLIENT_CT" -- env \
  E2E_SERVER_URL="http://${SERVER_IP}:9860" \
  E2E_BOOTSTRAP_TOKEN="$BOOTSTRAP_TOKEN" \
  python3 /opt/cloudroom/blackbox-e2e.py --verify-persistence
