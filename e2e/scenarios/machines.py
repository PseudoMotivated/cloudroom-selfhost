from __future__ import annotations

import json
from typing import Any

from e2e_client import expect, req


def step_general_acp_sandbox_machine_and_gate(state: dict[str, Any]) -> None:
    auth = {"Authorization": state["basic_auth"]}
    key = "e2e-acp-machine-1"
    host_id = "host_e2e_acp_1"

    code, res, raw = req("POST", "/api/desktop/machines", headers=auth, body={"action": "reconcileCleanup", "key": key})
    expect(code == 200 and res.get("ok") is True, f"reconcileCleanup failed ({code}): {raw}")

    code, alloc, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={"action": "allocate", "key": key},
        timeout=120.0,
    )
    expect(code == 200, f"machine allocate failed ({code}): {raw}")
    expect(alloc["sandboxName"].startswith("room-mach-"), f"bad machine sandboxName: {alloc}")
    expect(alloc["lifecycle"] == "running", f"expected running machine: {alloc}")
    gate_port = alloc["gatePort"]
    expect(isinstance(gate_port, int) and gate_port > 0, f"bad gatePort: {alloc}")

    secret_stdin = "acp-bootstrap-stdin-secret-9988"
    code, ex, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={
            "action": "exec",
            "key": key,
            "command": ["sh", "-c", "printf '%s|%s|%s' \"$(id -un)\" \"$HOME\" \"$(cat)\""],
            "stdin": secret_stdin,
        },
    )
    expect(code == 200 and ex["exitCode"] == 0 and not ex["timedOut"], f"machine exec failed ({code}): {raw}")
    expect(
        ex["stdout"] == f"cloudroom-agent|/home/cloudroom-agent|{secret_stdin}",
        f"unexpected private stdin exec output: {ex}",
    )

    code, ls_stdin, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={
            "action": "exec",
            "key": key,
            "command": ["sh", "-c", "ls -A /home/cloudroom-agent | grep -E '^\\.room-stdin-' || true"],
        },
    )
    expect(code == 200 and ls_stdin["stdout"].strip() == "", f"leaked stdin file: {ls_stdin}")

    lock_key = json.dumps(["stdb-sync", key])
    code, grant, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={"action": "mintGrant", "key": lock_key, "hostId": host_id},
    )
    expect(code == 200 and grant["id"] == host_id, f"mintGrant failed ({code}): {raw}")
    expect(grant["serverUrl"] == f"http://127.0.0.1:{gate_port}", f"bad grant serverUrl: {grant}")
    gate_token = grant["headers"]["x-room-connect-machine"]
    expect(len(gate_token) == 64, f"bad gate token: {grant}")

    probe_script = """
import sys, urllib.error, urllib.request
base, tok = sys.argv[1], sys.argv[2]
def hit(method, path, headers=None):
    req = urllib.request.Request(base + path, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code
print(hit("GET", "/install.sh"))
print(hit("GET", "/install.sh", {"x-room-connect-machine": "0" * 64}))
print(hit("POST", "/internal/hosts/enroll-key", {"x-room-connect-machine": tok}))
print(hit("GET", "/api/v1/system/config", {"x-room-connect-machine": tok}))
print(hit("GET", "/not-allowed", {"x-room-connect-machine": tok}))
print(hit("GET", "/internal/../internal/hosts/enroll-key", {"x-room-connect-machine": tok}))
"""
    code, probe, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={
            "action": "exec",
            "key": key,
            "command": ["python3", "-c", probe_script, grant["serverUrl"], gate_token],
        },
    )
    expect(code == 200 and probe["exitCode"] == 0, f"gate probe exec failed ({code}): {raw}")
    statuses = [int(line.strip()) for line in probe["stdout"].strip().splitlines()]
    expect(statuses[0] == 403, f"expected 403 without gate token, got {statuses}")
    expect(statuses[1] == 403, f"expected 403 with wrong gate token, got {statuses}")
    expect(statuses[2] == 403, f"expected 403 on /internal/hosts/enroll-key, got {statuses}")
    expect(statuses[3] != 403, f"expected /api/v1/system/config to pass gate auth, got {statuses}")
    expect(statuses[4] == 403, f"expected 403 on disallowed route, got {statuses}")
    expect(statuses[5] == 403, f"expected 403 on traversal to enroll-key, got {statuses}")

    code, listed, raw = req("POST", "/api/desktop/machines", headers=auth, body={"action": "list"})
    expect(code == 200, f"machine list failed ({code}): {raw}")
    matched = [m for m in listed["machines"] if m["launchKey"] == key]
    expect(len(matched) == 1 and matched[0]["hasGrant"] is True, f"machine missing from list: {listed}")
    expect("gateTokenHash" not in matched[0], f"gateTokenHash leaked in list: {matched[0]}")

    code, susp, raw = req("POST", "/api/desktop/machines", headers=auth, body={"action": "suspend", "key": key})
    expect(code == 200 and susp["ok"] is True and susp["lifecycle"] == "suspended", f"suspend failed ({code}): {raw}")

    code, resm, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={"action": "resume", "key": key},
        timeout=90.0,
    )
    expect(code == 200 and resm["ok"] is True and resm["lifecycle"] == "running", f"resume failed ({code}): {raw}")

    code, rev, raw = req("POST", "/api/desktop/machines", headers=auth, body={"action": "revokeGrant", "key": lock_key, "hostId": host_id})
    expect(code == 200 and rev["ok"] is True, f"revokeGrant failed ({code}): {raw}")

    code, after_rev, raw = req(
        "POST",
        "/api/desktop/machines",
        headers=auth,
        body={
            "action": "exec",
            "key": key,
            "command": ["python3", "-c", probe_script, grant["serverUrl"], gate_token],
        },
    )
    expect(code == 200 and after_rev["exitCode"] == 0, f"post-revoke probe failed ({code}): {raw}")
    rev_statuses = [int(line.strip()) for line in after_rev["stdout"].strip().splitlines()]
    expect(rev_statuses[3] == 403, f"expected 403 after grant revocation, got {rev_statuses}")

    code, rem, raw = req("POST", "/api/desktop/machines", headers=auth, body={"action": "remove", "key": key})
    expect(code == 200 and rem["ok"] is True, f"remove failed ({code}): {raw}")
    code, listed2, _ = req("POST", "/api/desktop/machines", headers=auth, body={"action": "list"})
    expect(not any(m["launchKey"] == key for m in listed2["machines"]), f"machine remained after remove: {listed2}")
