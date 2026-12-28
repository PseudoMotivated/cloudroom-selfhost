#!/usr/bin/env bash
# Verify first boot, release convergence, and off-host volume restore in disposable LXD appliances.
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
  bash "$root/ops/bootstrap-host.sh" --artifacts "$artifacts" --container "$1" \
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
PYTHON
}

bootstrap "$fixture" "$volume"
fixture_data "$fixture" seed
lxc exec "$fixture" -- /snap/bin/lxc exec room-thr-appliance-e2e -- sh -c 'echo retained > /code/appliance-e2e'

# Feed the same bundle through the production root watcher without a GitHub dependency.
lxc exec "$fixture" -- install -d -m 0700 /var/tmp/e2e-releases/local
tar -C "$artifacts" -cf - . | lxc exec "$fixture" -- tar --no-same-owner -xf - -C /var/tmp/e2e-releases/local
lxc exec "$fixture" -- sh -c 'printf "%s\n" "LOCAL_RELEASE_DIR=/var/tmp/e2e-releases" >> /etc/cloudroom-selfhost/self-update.conf'
lxc exec "$fixture" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --plan local
lxc exec "$fixture" -- runuser -u cloudroom-ctrl -- cloudroom-self-update --apply local
test "$(lxc exec "$fixture" -- /snap/bin/lxc exec room-thr-appliance-e2e -- cat /code/appliance-e2e)" = retained
fixture_data "$fixture" verify

lxc stop "$fixture" --timeout 120
lxc storage volume export "$pool" "$volume" "$backup/data.tar.gz" --volume-only
lxc storage volume import "$pool" "$backup/data.tar.gz" "$restored_volume"
bootstrap "$restored" "$restored_volume"
fixture_data "$restored" restored
echo "Verified bootstrap, release convergence with a live workspace, and durable restore into a replacement appliance."
