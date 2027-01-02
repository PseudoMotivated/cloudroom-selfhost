#!/usr/bin/env bash
set -euo pipefail
umask 077

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
artifacts=$(realpath "${1:?Usage: run-appliance-blackbox-e2e.sh ARTIFACTS OUTER_POOL [HOST_OPTIONS...]}")
pool=${2:?An outer LXD storage pool is required}
shift 2
fixture="cr-e2e-appliance-$(date +%s)-$$"
restored="$fixture-restore"
volume="$fixture-data"
restored_volume="$restored-data"
backup=$(mktemp -d)
cleanup() {
  local rc=$?
  if [ "${E2E_KEEP_APPLIANCES:-0}" = 1 ]; then
    echo "Preserved LXD fixtures $fixture and $restored and backup $backup"
    return
  fi
  for instance in "$fixture" "$restored"; do
    if lxc info "$instance" >/dev/null 2>&1; then lxc delete --force "$instance"; fi
  done
  for data in "$volume" "$restored_volume"; do
    if lxc storage volume show "$pool" "$data" >/dev/null 2>&1; then
      lxc storage volume delete "$pool" "$data"
    fi
  done
  rm -rf "$backup"
  exit "$rc"
}
trap cleanup EXIT

bootstrap() {
  bash "$root/ops/host/bootstrap-host.sh" --artifacts "$artifacts" --container "$1" \
    -e "host_storage_pool=$pool" -e "data_volume_name=$2" "${host_options[@]}"
}
host_options=("$@")

fixture_data() {
  lxc exec "$1" -- python3 - "$2" <<'PYTHON'
import json
import pathlib
import sys
import urllib.request

mode = sys.argv[1]
env = dict(line.split("=", 1) for line in pathlib.Path("/etc/cloudroom-selfhost/control-plane.env").read_text().splitlines() if "=" in line)
desktop_token = env["CLOUDROOM_CONTROL_PLANE_DESKTOP_TOKEN"]

def request(path, body=None):
    request = urllib.request.Request(
        "http://127.0.0.1:9860" + path,
        headers={"Authorization": f"Bearer {desktop_token}", "Content-Type": "application/json"},
        data=json.dumps(body).encode() if body else None,
    )
    with urllib.request.urlopen(request, timeout=120) as response:
        return json.load(response)

health = request("/health")
assert health["stdbOk"] and health["lxc"]["ok"] and not health.get("degraded")
assert health["activeTemplate"].startswith("cloudroom-sandbox-")
if mode == "seed":
    request("/api/stdb/sync/project", {"id": "proj_appliance_e2e", "name": "Appliance E2E"})
    request("/api/stdb/sync/thread", {"id": "thr_appliance_e2e", "projectId": "proj_appliance_e2e", "status": "active"})
    request("/api/stdb/sync/event", {"threadId": "thr_appliance_e2e", "sequence": 1,
                                    "kind": "user_message", "payload": {"text": "Restorable history"}})
    wake = request("/api/desktop/sandboxes", {"action": "wake", "thread": "thr_appliance_e2e"})
    assert wake["state"] == "awake", wake
elif mode in {"verify", "restored"}:
    snapshot = request("/api/stdb/snapshot")
    assert snapshot["counts"]["projects"] >= 1 and snapshot["counts"]["threads"] >= 1, snapshot
    events = request("/api/stdb/threads/thr_appliance_e2e/events")["events"]
    assert len(events) == 1 and events[0]["sequence"] == 1, events
    if mode == "restored":
        wake = request("/api/desktop/sandboxes", {"action": "wake", "thread": "thr_appliance_e2e"})
        assert wake["state"] == "awake" and wake["startup"]["source"] == "template", wake
    elif mode == "verify":
        key = "appliance-e2e-acp-machine"
        lock_key = json.dumps(["selfhost-stdb", key])
        host_id = "host_appliance_e2e_1"
        request("/api/desktop/machines", {"action": "reconcileCleanup", "key": key})
        try:
            alloc = request("/api/desktop/machines", {"action": "allocate", "key": key})
            assert alloc["lifecycle"] == "running" and alloc["gatePort"] == 39889, alloc
            grant = request("/api/desktop/machines", {"action": "mintGrant", "key": lock_key, "hostId": host_id})
            tok = grant["headers"]["x-room-connect-machine"]
            probe = """
import json, sys, urllib.error, urllib.request
base, tok = sys.argv[1], sys.argv[2]
def hit(method, path, body=None):
    headers = {"x-room-connect-machine": tok}
    data = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode()
    req = urllib.request.Request(base + path, method=method, headers=headers, data=data)
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")
s1, b1 = hit("GET", "/install.sh")
s2, b2 = hit("GET", "/api/v1/system/config")
s3, b3 = hit("POST", "/internal/hosts/enroll", {})
s4, _ = hit("POST", "/internal/hosts/enroll-key", {})
assert s1 == 200 and b1.strip().endswith("# end of install.sh"), (s1, b1[-120:])
assert s2 == 403 and "machine_host_scope_forbidden" in b2, (s2, b2[:200])
assert s3 in (400, 401), (s3, b3[:200])
assert s4 == 403, s4
print("REAL_GUI_GATE_OK")
"""
            res = request("/api/desktop/machines", {"action": "exec", "key": key, "command": ["python3", "-c", probe, grant["serverUrl"], tok]})
            assert res["exitCode"] == 0 and "REAL_GUI_GATE_OK" in res["stdout"], res
            rev = request("/api/desktop/machines", {"action": "revokeGrant", "key": lock_key, "hostId": host_id})
            assert rev["ok"] is True, rev
        finally:
            request("/api/desktop/machines", {"action": "remove", "key": key})
PYTHON

  if lxc exec "$1" -- systemctl is-active --quiet cloudroom-gui.service; then
    lxc exec "$1" -- runuser -u cloudroom-ctrl -- /opt/cloudroom-gui/node/bin/node --input-type=module - "$2" <<'NODE'
import { createGuiClient, requireOk } from "/usr/local/lib/cloudroom-selfhost/gui-caller-proof.mjs";
const req = await createGuiClient();
const pluginsRes = await req("/api/v1/plugins");
requireOk(pluginsRes, "list plugins");
const { plugins } = await pluginsRes.json();
const stdb = plugins.find((item) => item.id === "selfhost-stdb");
if (!stdb || !stdb.enabled || stdb.status !== "running") {
  throw new Error(`expected selfhost-stdb plugin running, got: ${JSON.stringify(stdb)}`);
}
const contribRes = await req("/api/v1/plugins/contributions");
requireOk(contribRes, "list contributions");
const contrib = await contribRes.json();
const hasCli = Array.isArray(contrib.cliCommands) && contrib.cliCommands.some((c) => c.name === "stdb" || c.pluginId === "selfhost-stdb");
if (!hasCli) throw new Error(`missing stdb CLI contribution: ${JSON.stringify(contrib)}`);
const cfgRes = await req("/api/v1/system/config");
requireOk(cfgRes, "read system config");
const cfgText = await cfgRes.text();
if (!cfgText.includes("lxd-sandbox")) {
  throw new Error(`lxd-sandbox provider missing from /api/v1/system/config: ${cfgText.slice(0, 300)}`);
}
if (process.argv[2] === "verify") {
  const createRes = await req("/api/v1/hosts", {
    method: "POST",
    body: { machineProviderId: "lxd-sandbox", inputs: null },
    timeoutMs: 30_000,
  });
  requireOk(createRes, "create lxd-sandbox machine");
  const { id: hostId } = await createRes.json();
  const waitFor = async (label, pred, timeoutMs = 180_000) => {
    const deadline = Date.now() + timeoutMs;
    let last = null;
    while (Date.now() < deadline) {
      const r = await req(`/api/v1/hosts/${hostId}`);
      if (r.ok) {
        last = await r.json();
        if (pred(last)) return last;
        if (last.lifecycle?.phase === "failed") {
          throw new Error(`${label} failed: ${last.lifecycle?.message}`);
        }
      }
      await new Promise((res) => setTimeout(res, 2000));
    }
    throw new Error(`Timed out waiting for ${label}: ${JSON.stringify(last)}`);
  };
  try {
    const connected = await waitFor("connected", (h) => h.status === "connected" && h.lifecycle?.phase === "active");
    if (connected.connectMachineId !== hostId) {
      throw new Error(`unexpected connectMachineId: ${JSON.stringify(connected)}`);
    }
    requireOk(await req(`/api/v1/hosts/${hostId}/suspend`, { method: "POST", body: {} }), "suspend host");
    await waitFor("suspended", (h) => h.lifecycle?.phase === "suspended", 60_000);
    requireOk(await req(`/api/v1/hosts/${hostId}/resume`, { method: "POST", body: {} }), "resume host");
    await waitFor("resumed", (h) => h.status === "connected" && h.lifecycle?.phase === "active", 90_000);
  } finally {
    requireOk(await req(`/api/v1/hosts/${hostId}`, { method: "DELETE" }), "delete host");
  }
}
console.log("Verified real Cloudroom GUI loaded selfhost-stdb plugin (running) with lxd-sandbox provider, stdb CLI, and live machine lifecycle.");
NODE
  fi
}

bootstrap "$fixture" "$volume"
fixture_data "$fixture" seed
lxc exec "$fixture" -- /snap/bin/lxc exec room-thr-appliance-e2e -- sh -c 'echo retained > /code/appliance-e2e'

lxc exec "$fixture" -- install -d -m 0700 /var/tmp/e2e-releases/local
tar -C "$artifacts" -cf - . | lxc exec "$fixture" -- tar --no-same-owner -xf - -C /var/tmp/e2e-releases/local
lxc exec "$fixture" -- sh -c 'printf "%s\n" "LOCAL_RELEASE_DIR=/var/tmp/e2e-releases" >> /etc/cloudroom-selfhost/self-update.conf'
lxc exec "$fixture" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --plan local
lxc exec "$fixture" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --apply local
test "$(lxc exec "$fixture" -- /snap/bin/lxc exec room-thr-appliance-e2e -- cat /code/appliance-e2e)" = retained
lxc exec "$fixture" -- sh -c 'printf "%s\n" "local" > /var/tmp/e2e-releases/LATEST'
lxc exec "$fixture" -- systemctl start cloudroom-auto-update.service
lxc exec "$fixture" -- python3 - <<'PYTHON'
import hashlib, json, pathlib, shutil, subprocess, time, urllib.request

state_file = pathlib.Path("/var/lib/cloudroom-selfupdate/auto-update-state.json")
result_file = pathlib.Path("/var/lib/cloudroom-selfupdate/result.json")
journal_file = pathlib.Path("/var/lib/cloudroom-selfupdate/.apply-infra.json")
bridge_bin = pathlib.Path("/opt/cloudroom/cloudroom-stdb-bridge")
verified_file = pathlib.Path("/opt/cloudroom/verified-release")

def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def wait_for(predicate, timeout=300):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if state_file.is_file() and result_file.is_file():
            state = json.loads(state_file.read_text())
            result = json.loads(result_file.read_text())
            if predicate(state, result):
                return state, result
        time.sleep(1)
    raise AssertionError("timed out waiting for auto-update state")

state, result = wait_for(lambda s, r: s.get("pending") is None and s.get("appliedTag") == "local" and r.get("status") == "ok")
first_id = result["id"]
pre_bridge_sha = sha256(bridge_bin)
pre_verified = verified_file.read_text().strip()

subprocess.run(["systemctl", "start", "cloudroom-auto-update.service"], check=True)
time.sleep(2)
assert json.loads(result_file.read_text())["id"] == first_id

botched_dir = pathlib.Path("/var/tmp/e2e-releases/botched")
shutil.copytree("/var/tmp/e2e-releases/local", botched_dir)
(botched_dir / "SOURCE_REVISION").write_text("000000000000000000000000000000000000dead\n")
bad_bridge = botched_dir / "cloudroom-stdb-bridge-linux-x86_64"
bad_bridge.write_text("#!/bin/sh\nexit 1\n")
bad_bridge.chmod(0o755)
assets = [
    "SOURCE_REVISION",
    "cloudroom-selfhost-ops.tar.gz",
    "cloudroom-stdb-bridge-linux-x86_64",
    "cloudroom-self-update-apply-linux-x86_64",
    "cloudroom_stdb_module.wasm",
    "spacetime-x86_64-unknown-linux-gnu.tar.gz",
    "cloudroom-gui-linux-x86_64.tar.gz",
]
(botched_dir / "SHA256SUMS.txt").write_text(
    "".join(f"{sha256(botched_dir / name)}  {name}\n" for name in assets)
)

pathlib.Path("/var/tmp/e2e-releases/LATEST").write_text("botched\n")
subprocess.run(["systemctl", "start", "cloudroom-auto-update.service"], check=True)
state, result = wait_for(lambda s, r: s.get("pending") is None and s.get("failedTag") == "botched" and r.get("status") == "error")
failed_id = result["id"]
assert state.get("appliedTag") == "local", state
assert not journal_file.exists(), "rollback journal was not cleaned up"
assert sha256(bridge_bin) == pre_bridge_sha, "bridge binary was not rolled back"
assert verified_file.read_text().strip() == pre_verified, "verified-release was not rolled back"

with urllib.request.urlopen("http://127.0.0.1:9860/health", timeout=15) as resp:
    health = json.load(resp)
assert health["stdbOk"] and health["lxc"]["ok"] and not health.get("degraded"), health

subprocess.run(["systemctl", "start", "cloudroom-auto-update.service"], check=True)
time.sleep(2)
assert json.loads(result_file.read_text())["id"] == failed_id
print("BOTCHED_UPDATE_ROLLBACK_OK")
PYTHON
fixture_data "$fixture" verify

lxc stop "$fixture" --timeout 120
lxc storage volume export "$pool" "$volume" "$backup/data.tar.gz" --volume-only
lxc storage volume import "$pool" "$backup/data.tar.gz" "$restored_volume"
bootstrap "$restored" "$restored_volume"
fixture_data "$restored" restored
echo "Verified bootstrap, release convergence with a live workspace, and durable restore into a replacement appliance."
