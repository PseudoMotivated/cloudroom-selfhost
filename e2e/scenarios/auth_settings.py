from __future__ import annotations

import base64
from typing import Any

from e2e_client import BOOTSTRAP_TOKEN, expect, req


def step_health_and_auth(state: dict[str, Any]) -> None:
    code, data, raw = req("GET", "/health")
    expect(code == 200, f"/health returned {code}: {raw}")
    expect(data["ok"] is True, f"/health ok != true: {data}")
    expect(data["stdbOk"] is True, f"SpacetimeDB unhealthy: {data}")
    expect(data.get("degraded") is None, f"Server degraded: {data}")
    expect(data["lxc"]["ok"] is True, f"LXD unhealthy: {data}")
    expect(data["lxc"]["backend"] == "lxd", f"Expected LXD backend, got: {data['lxc']}")

    code, _, _ = req("GET", "/api/desktop/handoff")
    expect(code == 401, f"Expected 401 unauth handoff, got {code}")

    code, _, _ = req("GET", "/api/desktop/handoff", headers={"Authorization": "Bearer wrong"})
    expect(code == 401, f"Expected 401 bad bootstrap token, got {code}")

    code, handoff, raw = req(
        "GET",
        "/api/desktop/handoff",
        headers={"Authorization": f"Bearer {BOOTSTRAP_TOKEN}"},
    )
    expect(code == 200, f"handoff failed ({code}): {raw}")
    acct_id = handoff["account"]["id"]
    dtok = handoff["sandboxes"]["token"]
    expect(len(dtok) == 64, f"Expected 64-hex desktop token, got len {len(dtok)}")
    state["account_id"] = acct_id
    state["desktop_token"] = dtok
    state["basic_auth"] = "Basic " + base64.b64encode(f"{acct_id}:{dtok}".encode()).decode()
    state["bearer_auth"] = f"Bearer {dtok}"

    code, _, _ = req("POST", "/api/desktop/sandboxes", body={"action": "mode"})
    expect(code == 401, f"Expected 401 unauth sandboxes, got {code}")
    code, _, _ = req("GET", "/api/stdb/snapshot")
    expect(code == 401, f"Expected 401 unauth snapshot, got {code}")

    code, mode, raw = req(
        "POST",
        "/api/desktop/sandboxes",
        headers={"Authorization": state["basic_auth"]},
        body={"action": "mode"},
    )
    expect(code == 200 and mode["plan"] == "self-hosted", f"Bad mode ({code}): {raw}")
    code, usage, raw = req(
        "POST",
        "/api/desktop/usage",
        headers={"Authorization": state["bearer_auth"]},
        body={},
    )
    expect(
        code == 200 and usage["credits_limit"] == 999_999 and usage["plan"] == "self-hosted",
        f"Bad usage ({code}): {raw}",
    )


def step_settings_and_policies(state: dict[str, Any]) -> None:
    auth = {"Authorization": state["bearer_auth"]}

    code, env_res, raw = req(
        "POST",
        "/api/desktop/environment",
        headers=auth,
        body={"action": "set", "variables": {"E2E_API_KEY": "secret-val-987654321"}},
    )
    expect(code == 200, f"environment set failed ({code}): {raw}")
    vars_map = {v["name"]: v["hint"] for v in env_res["variables"]}
    expect("E2E_API_KEY" in vars_map, f"Missing E2E_API_KEY in {vars_map}")
    expect("secret-val" not in vars_map["E2E_API_KEY"], f"Raw secret leaked: {vars_map}")

    code, r1, _ = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "set", "level": "read"})
    expect(code == 200 and r1["level"] == "read", f"set read failed: {r1}")
    code, r2, _ = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "lower", "level": "full"})
    expect(code == 200 and r2["level"] == "read", f"lower should not raise level: {r2}")
    code, _, _ = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "set", "level": "godmode"})
    expect(code == 400, f"Expected 400 for invalid access level, got {code}")

    code, _, _ = req("POST", "/api/desktop/auto-delete", headers=auth, body={"action": "set", "days": 42})
    expect(code == 400, f"Expected 400 for invalid auto-delete days=42, got {code}")
    code, ad, _ = req("POST", "/api/desktop/auto-delete", headers=auth, body={"action": "set", "days": 90})
    expect(code == 200 and ad["days"] == 90, f"auto-delete 90 failed: {ad}")
