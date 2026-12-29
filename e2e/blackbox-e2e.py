#!/usr/bin/env python3
"""
End-to-end test suite for cloudroom-selfhost.

Runs inside the client LXD container (cr-e2e-client) against the server LXD container
(cr-e2e-server:9860), exercising SpacetimeDB, cloudroom-stdb-bridge, LXD sandboxes,
and cloudroom-core.
"""

from __future__ import annotations

import base64
import gzip
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from typing import Any

SERVER_URL = os.environ["E2E_SERVER_URL"].rstrip("/")
BOOTSTRAP_TOKEN = os.environ["E2E_BOOTSTRAP_TOKEN"]
ACTION_GRAPH = os.environ.get("E2E_ACTION_GRAPH", "/opt/cloudroom/action-graph.sh")
CONSOLIDATE_SH = os.environ.get("E2E_CONSOLIDATE_SH", "/opt/cloudroom/consolidate-to-stdb.sh")
PARENT_ON_COMPUTER = (
    "Not delivered: your parent runs on the user's computer, which this message can't reach. "
    "It still gets your reply when this turn ends."
)

passed: list[str] = []

def req(
    method: str,
    path_or_url: str,
    *,
    headers: dict[str, str] | None = None,
    body: Any = None,
    raw_bytes: bytes | None = None,
    timeout: float = 60.0,
) -> tuple[int, Any, str]:
    url = path_or_url if path_or_url.startswith("http") else f"{SERVER_URL}{path_or_url}"
    hdrs = {"Accept": "application/json", **(headers or {})}
    data: bytes | None = raw_bytes
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    r = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    try:
        with urllib.request.urlopen(r, timeout=timeout) as resp:
            text = resp.read().decode("utf-8", errors="replace")
            try:
                return resp.status, json.loads(text) if text.strip() else None, text
            except json.JSONDecodeError:
                return resp.status, None, text
    except urllib.error.HTTPError as err:
        text = err.read().decode("utf-8", errors="replace")
        try:
            return err.code, json.loads(text) if text.strip() else None, text
        except json.JSONDecodeError:
            return err.code, None, text

def expect(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)

def run_step(name: str, fn) -> Any:
    t0 = time.monotonic()
    print(f"\n==> [{len(passed) + 1}] {name}", flush=True)
    res = fn()
    dt = time.monotonic() - t0
    passed.append(name)
    print(f"    PASS ({dt:.2f}s)", flush=True)
    return res

def gzip_jsonl(records: list[dict[str, Any]]) -> bytes:
    raw = "".join(json.dumps(r) + "\n" for r in records).encode("utf-8")
    return gzip.compress(raw)

def core_fixture_req(
    method: str, sandbox: dict[str, Any], path: str, *, body: Any = None
) -> tuple[int, Any, str]:
    url = f"{sandbox['origin']}{path}"
    bearer = f"Bearer {sandbox['token']}"
    ssh_target = os.environ.get("E2E_CORE_SSH_TARGET")
    if not ssh_target:
        try:
            return req(method, url, headers={"Authorization": bearer}, body=body)
        except urllib.error.URLError as error:
            raise RuntimeError(
                "Parent Core is on the E2E server's loopback. Set E2E_CORE_SSH_TARGET "
                "to the server's authenticated SSH destination when running from a separate client."
            ) from error

    config = [
        f"url = {json.dumps(url)}",
        f"request = {method}",
        f"header = {json.dumps(f'Authorization: {bearer}')}",
    ]
    if body is not None:
        config.append('header = "Content-Type: application/json"')
        config.append(f"data-binary = {json.dumps(json.dumps(body))}")
    result = subprocess.run(
        [
            "ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "--", ssh_target,
            "curl --disable --noproxy '*' --silent --show-error --max-time 20 --write-out '\\n%{http_code}' --config -",
        ],
        input="\n".join(config) + "\n",
        stdout=subprocess.PIPE,
        text=True,
        check=True,
        timeout=30,
    )
    raw, _, status = result.stdout.rpartition("\n")
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        data = None
    return int(status), data, raw

def main() -> None:
    run_id = str(int(time.time()))
    state: dict[str, Any] = {
        "run_id": run_id,
        "parent_session": f"cr_e2e_parent_{run_id}",
        "child_session_1": f"cr_e2e_child1_{run_id}",
        "child_session_2": f"cr_e2e_child2_{run_id}",
    }

    def step_health_and_auth() -> None:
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

    run_step("Health, LXD backend, BootstrapAuthPolicy & DesktopPrincipal", step_health_and_auth)

    def step_settings_and_policies() -> None:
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

    run_step("Secrets, ThreadAccessLevel lattice & AutoDeletePolicy", step_settings_and_policies)

    def step_real_lxd_lifecycle() -> None:
        auth = {"Authorization": state["basic_auth"]}

        for tid in ("thr_e2e_parent", "thr_e2e_child", "thr_e2e_ephem"):
            code, _, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "delete", "thread": tid})
            expect(code == 200, f"pre-clean delete {tid} failed ({code}): {raw}")

        code, wake1, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "wake", "thread": "thr_e2e_parent", "session": state["parent_session"]},
            timeout=120.0,
        )
        expect(code == 200, f"wake parent failed ({code}): {raw}")
        expect(wake1["state"] == "awake", f"Expected awake: {wake1}")
        expect(wake1["startup"]["source"] in ("template", "spare"), f"Expected template or spare source: {wake1}")
        expect(wake1["origin"].startswith("http://127.0.0.1:2"), f"Bad origin: {wake1}")
        expect(len(wake1["token"]) == 64, f"Bad core token: {wake1}")
        state["parent_token"] = wake1["token"]
        state["parent_origin"] = wake1["origin"]

        code, wake2, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "wake", "thread": "thr_e2e_parent"},
        )
        expect(code == 200 and wake2["startup"]["source"] == "reuse", f"Expected reuse ({code}): {raw}")

        code, awake, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "awake"})
        expect(code == 200, f"awake failed ({code}): {raw}")
        awake_ids = [s["thread"] for s in awake["sandboxes"]]
        expect("thr_e2e_parent" in awake_ids, f"parent missing from awake: {awake_ids}")

        code, stopped, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "stop", "thread": "thr_e2e_parent"},
        )
        expect(code == 200 and stopped["state"] == "asleep", f"stop failed ({code}): {raw}")
        code, lk, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "lookup", "thread": "thr_e2e_parent"},
        )
        expect(code == 200 and lk["state"] == "asleep", f"lookup after stop failed ({code}): {raw}")

        code, resumed, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "wake", "thread": "thr_e2e_parent"},
            timeout=90.0,
        )
        expect(code == 200 and resumed["startup"]["source"] == "resume", f"Expected resume ({code}): {raw}")

        code, eph, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "wake", "thread": "thr_e2e_ephem", "session": "cr_e2e_ephem"},
            timeout=120.0,
        )
        expect(code == 200 and eph["state"] == "awake", f"ephem wake failed ({code}): {raw}")
        code, arch, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "archive", "thread": "thr_e2e_ephem"},
        )
        expect(code == 200 and arch["state"] == "archived", f"archive failed ({code}): {raw}")
        code, deleted, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "delete", "thread": "thr_e2e_ephem"},
        )
        expect(code == 200 and deleted["state"] == "deleted", f"delete failed ({code}): {raw}")
        code, lk2, _ = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "lookup", "thread": "thr_e2e_ephem"},
        )
        expect(code == 200 and lk2["state"] == "new", f"lookup after delete expected new: {lk2}")

        cli_out = subprocess.check_output(
            [ACTION_GRAPH, "--bridge-url", SERVER_URL, "--token", state["desktop_token"], "lookup", "thr_e2e_parent"],
            text=True,
        )
        cli_json = json.loads(cli_out)
        expect(cli_json["state"] == "awake", f"action-graph.sh lookup failed: {cli_json}")

        code, child, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={
                "action": "wake",
                "thread": "thr_e2e_child",
                "session": state["child_session_1"],
                "parent": "thr_e2e_parent",
            },
            timeout=120.0,
        )
        expect(code == 200 and child["state"] == "awake", f"wake child failed ({code}): {raw}")
        state["child_token"] = child["token"]

        code, children, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "children", "thread": "thr_e2e_parent"},
        )
        expect(code == 200 and len(children["children"]) == 1, f"children mismatch ({code}): {raw}")
        state["child_store_id"] = children["children"][0]["storeId"]

        code, threads_page, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "threads"},
        )
        expect(code == 200, f"threads failed ({code}): {raw}")
        expect(len(threads_page["threads"]) >= 2, f"Expected >=2 threads: {threads_page}")

    run_step("Real LXD Sandbox Lifecycle (Template/Reuse/Stop/Resume/Archive/Delete + action-graph.sh)", step_real_lxd_lifecycle)

    def step_core_protocol_and_relay() -> None:
        core_hdrs = {
            "Authorization": f"Bearer {state['child_token']}",
            "X-Cloudroom-Store": state["child_store_id"],
        }

        code, _, _ = req(
            "GET",
            "/api/core/children",
            headers={"Authorization": "Bearer wrong", "X-Cloudroom-Store": state["child_store_id"]},
        )
        expect(code == 401, f"Expected 401 bad core token, got {code}")

        code, up, raw = req(
            "POST",
            "/api/core/uploads",
            headers=core_hdrs,
            body={"chunks": [{"session": state["child_session_1"], "first": 1, "last": 2}]},
        )
        expect(code == 200 and len(up["uploads"]) == 1, f"uploads failed ({code}): {raw}")
        put_url = up["uploads"][0]["url"]

        chunk1 = gzip_jsonl([
            {"sequence": 1, "kind": "user_message", "text": "alpha"},
            {"sequence": 2, "kind": "assistant_message", "text": "beta"},
        ])
        code, _, raw = req(
            "PUT",
            put_url,
            headers={"If-None-Match": "*", "Content-Type": "application/gzip"},
            raw_bytes=chunk1,
        )
        expect(code == 200, f"PUT chunk1 failed ({code}): {raw}")

        code, _, raw = req(
            "PUT",
            put_url,
            headers={"If-None-Match": "*", "Content-Type": "application/gzip"},
            raw_bytes=chunk1,
        )
        expect(code == 412, f"Expected 412 on duplicate history chunk, got {code}: {raw}")

        code, up2, raw = req(
            "POST",
            "/api/core/uploads",
            headers=core_hdrs,
            body={"chunks": [{"session": state["child_session_1"], "first": 2, "last": 3}]},
        )
        expect(code == 200, f"uploads2 failed ({code}): {raw}")
        chunk2 = gzip_jsonl([
            {"sequence": 2, "kind": "assistant_message", "text": "beta-duplicate-should-lose"},
            {"sequence": 3, "kind": "assistant_message", "text": "gamma"},
        ])
        code, _, raw = req(
            "PUT",
            up2["uploads"][0]["url"],
            headers={"If-None-Match": "*", "Content-Type": "application/gzip"},
            raw_bytes=chunk2,
        )
        expect(code == 200, f"PUT chunk2 failed ({code}): {raw}")

        code, recs, raw = req(
            "GET",
            f"/api/core/records?session={state['child_session_1']}&after=0&limit=10",
            headers=core_hdrs,
        )
        expect(code == 200 and recs["more"] is False, f"records failed ({code}): {raw}")
        seqs = [r["sequence"] for r in recs["records"]]
        expect(seqs == [1, 2, 3], f"Expected sequences [1,2,3], got {seqs}")
        expect(recs["records"][1]["text"] == "beta", f"Dedup first-wins broken: {recs['records'][1]}")

        code, _, _ = req(
            "POST",
            "/api/core/thread",
            headers=core_hdrs,
            body={"session": "cr_wrong_session"},
        )
        expect(code == 409, f"Expected 409 session mismatch, got {code}")
        code, cont, raw = req(
            "POST",
            "/api/core/thread",
            headers=core_hdrs,
            body={"session": state["child_session_1"], "continue": {"session": state["child_session_2"]}},
        )
        expect(code == 200 and cont["applied"] is True, f"thread continue failed ({code}): {raw}")

        auth = {"Authorization": state["basic_auth"]}
        code, _, _ = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "stop", "thread": "thr_e2e_parent"})
        expect(code == 200, "stop parent failed")

        code, pin_res, raw = req(
            "POST",
            "/api/core/relay",
            headers=core_hdrs,
            body={"action": "pin", "thread": "thr_e2e_parent", "request_id": "e2e_pin_1"},
        )
        expect(code == 200 and pin_res["pinned"] is True, f"pin relay failed ({code}): {raw}")
        code, lk, _ = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "lookup", "thread": "thr_e2e_parent"})
        expect(lk["state"] == "asleep", f"pin relay woke stopped parent! state={lk}")

        tell = {
            "action": "tell",
            "thread": "thr_e2e_parent",
            "parent": True,
            "text": "hello from child LXC",
        }
        code, missing, raw = req(
            "POST",
            "/api/core/relay",
            headers=core_hdrs,
            body={**tell, "request_id": f"e2e_missing_{state['run_id']}"},
            timeout=90.0,
        )
        expect(code == 404 and missing == {"error": "Unknown session"}, f"Expected Core's unknown session ({code}): {raw}")
        code, parent, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "lookup", "thread": "thr_e2e_parent"})
        expect(code == 200 and parent["state"] == "awake", f"Missing-session relay did not wake parent ({code}): {raw}")

        parent_session = state["parent_session"]
        start_id = parent_session.removeprefix("cr_")
        code, started, raw = core_fixture_req(
            "POST", parent, "/v1/sessions", body={"request_id": start_id, "harness": "opencode"}
        )
        expect(code == 202 and started["session_id"] == parent_session, f"Core session start failed ({code}): {raw}")
        deadline = time.monotonic() + 60
        while True:
            code, receipt, raw = core_fixture_req("GET", parent, f"/v1/sessions/{parent_session}/requests/{start_id}")
            expect(code == 200, f"Core session start receipt failed ({code}): {raw}")
            if receipt["state"] != "accepted" or time.monotonic() >= deadline:
                break
            time.sleep(0.5)
        expect(receipt["state"] == "completed", f"Core session did not start: {raw}")

        code, pause, raw = req(
            "POST",
            "/api/core/relay",
            headers=core_hdrs,
            body={"action": "stop", "parent": True, "request_id": f"e2e_pause_{state['run_id']}"},
        )
        expect(
            code == 200 and pause == {"id": parent_session, "state": "accepted"},
            f"Core queue pause failed ({code}): {raw}",
        )
        code, stopped, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "stop", "thread": "thr_e2e_parent"})
        expect(code == 200 and stopped["state"] == "asleep", f"Stop of seeded parent failed ({code}): {raw}")

        code, delivered, raw = req(
            "POST",
            "/api/core/relay",
            headers=core_hdrs,
            body={**tell, "request_id": f"e2e_tell_{state['run_id']}"},
            timeout=90.0,
        )
        expect(
            code == 200 and isinstance(delivered, dict) and delivered.get("id") == parent_session
            and delivered.get("state") == "accepted" and delivered.get("paused") is True,
            f"Woken Core did not accept tell into its paused queue ({code}): {raw}",
        )
        code, parent, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "lookup", "thread": "thr_e2e_parent"})
        expect(code == 200 and parent["state"] == "awake", f"Accepted tell did not wake parent ({code}): {raw}")

        code, orph, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={
                "action": "wake",
                "thread": "thr_e2e_orphan",
                "session": "cr_e2e_orphan",
                "parent": "thr_local_laptop_not_in_stdb",
            },
            timeout=120.0,
        )
        expect(code == 200, f"wake orphan failed ({code}): {raw}")
        code, children_none, _ = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "children", "thread": "thr_local_laptop_not_in_stdb"})
        orphan_store = children_none["children"][0]["storeId"]
        code, gone, raw = req(
            "POST",
            "/api/core/relay",
            headers={"Authorization": f"Bearer {orph['token']}", "X-Cloudroom-Store": orphan_store},
            body={"action": "tell", "thread": "parent", "parent": True, "request_id": "e2e_gone_1", "text": "ping"},
        )
        expect(code == 410 and gone["error"] == PARENT_ON_COMPUTER, f"Expected 410 PARENT_ON_COMPUTER, got ({code}): {raw}")
        req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "delete", "thread": "thr_e2e_orphan"})

    run_step("Core API (History Gzip + 412 Dedup + Session Continue + Real Woken-Core Relay + 410)", step_core_protocol_and_relay)

    def step_native_stdb_scheduled_loop() -> None:
        auth = {"Authorization": state["bearer_auth"]}

        code, _, _ = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "stop", "thread": "thr_e2e_parent"})
        expect(code == 200, "stop parent before loop test failed")

        code, created, raw = req(
            "POST",
            "/api/desktop/automations",
            headers=auth,
            body={
                "action": "create",
                "name": "E2E Native ScheduleAt Loop",
                "project": "proj_e2e",
                "thread": "thr_e2e_parent",
                "interval_secs": 2,
                "prompt": "autonomous tick from spacetimedb",
                "enabled": True,
            },
        )
        expect(code == 200, f"create loop failed ({code}): {raw}")
        loop_id = created["automation"]["id"]
        state["loop_id"] = loop_id

        fired = False
        woken = False
        for _ in range(12):
            time.sleep(1.0)
            _, listed, _ = req("POST", "/api/desktop/automations", headers=auth, body={"action": "list"})
            row = next((a for a in listed["automations"] if a["id"] == loop_id), None)
            if row and row.get("last_run_at") is not None:
                fired = True
            _, lk, _ = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "lookup", "thread": "thr_e2e_parent"})
            if lk and lk.get("state") == "awake":
                woken = True
            if fired and woken:
                break

        expect(fired, "SpacetimeDB native ScheduleAt reducer never updated last_run_at within 12s!")
        expect(woken, "Outbox worker did not autonomously wake stopped LXC sandbox on loop tick!")

        code, paused, raw = req(
            "POST",
            "/api/desktop/automations",
            headers=auth,
            body={"action": "update", "id": loop_id, "enabled": False},
        )
        expect(code == 200 and paused["automation"]["enabled"] is False, f"pause loop failed ({code}): {raw}")
        code, deleted, raw = req(
            "POST",
            "/api/desktop/automations",
            headers=auth,
            body={"action": "delete", "id": loop_id},
        )
        expect(code == 200 and deleted["deleted"] is True, f"delete loop failed ({code}): {raw}")

    run_step("Real SpacetimeDB Native ScheduleAt Loop Autonomous Tick + Outbox Wake", step_native_stdb_scheduled_loop)

    def step_phase2a_consolidation_and_state_machines() -> None:
        auth = {"Authorization": state["bearer_auth"]}

        rid = state["run_id"]
        state["live_thread_id"] = f"thr_e2e_live_{rid}"
        dead_tid = f"thr_e2e_dead_{rid}"
        env_live_id = f"env_e2e_live_{rid}"
        env_rem_id = f"env_e2e_rem_{rid}"
        qm_id = f"qm_e2e_{rid}"
        int_id = f"int_e2e_{rid}"
        cmd_id = f"cmd_e2e_{rid}"

        with tempfile.TemporaryDirectory() as td:
            db_path = os.path.join(td, "cloudroom.db")
            c = sqlite3.connect(db_path)
            c.executescript(
                f"""
                CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, git_remote_url TEXT, default_branch TEXT);
                CREATE TABLE environments (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, host_id TEXT NOT NULL, name TEXT, path TEXT, branch_name TEXT, is_worktree INTEGER, owner_thread_id TEXT, status TEXT, status_message TEXT, teardown_status TEXT, teardown_message TEXT, parked_at INTEGER);
                CREATE TABLE threads (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT, status TEXT NOT NULL, parent_thread_id TEXT, archived_at INTEGER, deleted_at INTEGER);
                CREATE TABLE events (id INTEGER PRIMARY KEY, thread_id TEXT NOT NULL, seq INTEGER NOT NULL, type TEXT NOT NULL, payload TEXT, created_at INTEGER);
                CREATE TABLE queued_thread_messages (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, content TEXT NOT NULL, sender_thread_id TEXT, model TEXT, sort_key TEXT NOT NULL, send_at INTEGER, waiting_on TEXT, claim_token TEXT, claimed_at INTEGER, failure_reason TEXT);
                CREATE TABLE pending_interactions (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, origin_kind TEXT, provider_id TEXT, plugin_id TEXT, payload TEXT, status TEXT, resolution TEXT, status_reason TEXT, expires_at INTEGER);
                CREATE TABLE cloudroom_commands (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, command TEXT NOT NULL, input TEXT, state TEXT);

                INSERT INTO projects VALUES ('proj_e2e_1', 'E2E Repo', 'https://github.com/davidondrej/cloudroom', 'main');
                INSERT INTO environments VALUES ('{env_live_id}', 'proj_e2e_1', 'host_e2e', 'main', '/work/repo', 'main', 0, NULL, 'ready', NULL, NULL, NULL, NULL);
                INSERT INTO environments VALUES ('{env_rem_id}', 'proj_e2e_1', 'host_e2e', 'old', NULL, NULL, 1, NULL, 'removed', NULL, 'removed', NULL, NULL);
                INSERT INTO threads VALUES ('{state["live_thread_id"]}', 'proj_e2e_1', 'Live Thread', 'active', NULL, NULL, NULL);
                INSERT INTO threads VALUES ('{dead_tid}', 'proj_e2e_1', 'Dead Thread', 'idle', NULL, NULL, 1700000000000);
                INSERT INTO events VALUES (1, '{state["live_thread_id"]}', 1, 'user_message', '{{"text":"first"}}', 1000);
                INSERT INTO events VALUES (2, '{state["live_thread_id"]}', 2, 'assistant_message', '{{"text":"second"}}', 2000);
                INSERT INTO queued_thread_messages VALUES ('{qm_id}', '{state["live_thread_id"]}', 'queued msg', NULL, 'gemini', '0001', NULL, NULL, NULL, NULL, NULL);
                INSERT INTO pending_interactions VALUES ('{int_id}', '{state["live_thread_id"]}', 'provider', 'acp', NULL, '{{"q":"deploy?"}}', 'pending', NULL, NULL, NULL);
                INSERT INTO cloudroom_commands VALUES ('{cmd_id}', '{state["live_thread_id"]}', 'prompt', '{{"text":"run"}}', 'sending');
                """
            )
            c.commit()
            c.close()

            out = subprocess.check_output(
                [CONSOLIDATE_SH, "--db", db_path, "--bridge-url", SERVER_URL, "--token", state["desktop_token"]],
                text=True,
            )
            res = json.loads(out)
            expect(res["warningCount"] == 0, f"Consolidation warnings: {res}")
            expect(res["synced"]["projects"] == 1, f"Bad projects synced: {res}")
            expect(res["synced"]["environments"] == 2, f"Bad environments synced: {res}")
            expect(res["synced"]["threads"] == 2, f"Bad threads synced: {res}")
            expect(res["synced"]["events"] == 2, f"Bad events synced: {res}")
            expect(res["synced"]["queuedMessages"] == 1, f"Bad queuedMessages synced: {res}")
            expect(res["synced"]["interactions"] == 1, f"Bad interactions synced: {res}")
            expect(res["synced"]["commands"] == 1, f"Bad commands synced: {res}")

        code, snap, raw = req("GET", "/api/stdb/snapshot", headers=auth)
        expect(code == 200 and snap["consolidationPhase"] == "2A", f"snapshot failed ({code}): {raw}")
        expect(snap["counts"]["projects"] >= 1, f"snapshot missing projects: {snap['counts']}")
        expect(snap["counts"]["environments"] >= 2, f"snapshot missing environments: {snap['counts']}")
        expect(snap["counts"]["threads"] >= 2, f"snapshot missing threads: {snap['counts']}")
        expect(snap["counts"]["queuedMessages"] >= 1, f"snapshot missing queuedMessages: {snap['counts']}")
        expect(snap["counts"]["pendingInteractions"] >= 1, f"snapshot missing interactions: {snap['counts']}")
        expect(snap["counts"]["cloudCommands"] >= 1, f"snapshot missing commands: {snap['counts']}")

        code, evs, raw = req("GET", f"/api/stdb/threads/{state['live_thread_id']}/events", headers=auth)
        expect(code == 200 and len(evs["events"]) == 2, f"thread events failed ({code}): {raw}")

        code, _, _ = req("POST", "/api/stdb/sync/thread", headers=auth, body={"id": "thr_x", "projectId": "proj_e2e_1", "status": "banana"})
        expect(code == 400, f"Expected 400 invalid thread status, got {code}")

        code, _, raw = req("POST", "/api/stdb/sync/thread", headers=auth, body={"id": dead_tid, "projectId": "proj_e2e_1", "status": "active"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 resurrecting Deleted thread, got ({code}): {raw}")

        code, _, _ = req("POST", "/api/stdb/sync/environment", headers=auth, body={"id": "env_bad", "projectId": "proj_e2e_1", "status": "ready", "path": ""})
        expect(code == 400, f"Expected 400 Ready with empty path, got {code}")
        code, _, raw = req("POST", "/api/stdb/sync/environment", headers=auth, body={"id": env_rem_id, "projectId": "proj_e2e_1", "status": "ready", "path": "/revived"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 reviving Removed env, got ({code}): {raw}")

        code, _, raw = req("POST", "/api/stdb/sync/queued-message", headers=auth, body={"id": qm_id, "threadId": state["live_thread_id"], "content": "queued msg", "sortKey": "0001", "state": "dispatched"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Waiting->Dispatched, got ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/queued-message", headers=auth, body={"id": qm_id, "threadId": state["live_thread_id"], "content": "queued msg", "sortKey": "0001", "state": "claimed", "claimToken": "claim_tok_1"})
        expect(code == 200, f"Waiting->Claimed failed ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/queued-message", headers=auth, body={"id": qm_id, "threadId": state["live_thread_id"], "content": "queued msg", "sortKey": "0001", "state": "dispatched"})
        expect(code == 200, f"Claimed->Dispatched failed ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/queued-message", headers=auth, body={"id": qm_id, "threadId": state["live_thread_id"], "content": "queued msg", "sortKey": "0001", "state": "waiting"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Dispatched->Waiting, got ({code}): {raw}")

        code, _, raw = req("POST", "/api/stdb/sync/interaction", headers=auth, body={"id": int_id, "threadId": state["live_thread_id"], "status": "resolved", "resolution": "{\"approved\":true}"})
        expect(code == 200, f"Pending->Resolved failed ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/interaction", headers=auth, body={"id": int_id, "threadId": state["live_thread_id"], "status": "expired"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Resolved->Expired, got ({code}): {raw}")

        code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "accepted"})
        expect(code == 200, f"Sending->Accepted failed ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "applied"})
        expect(code == 200, f"Accepted->Applied failed ({code}): {raw}")
        code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "cancelled"})
        expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Applied->Cancelled, got ({code}): {raw}")

    run_step("Phase-2A SQLite Consolidation + Real SpacetimeDB WASM State-Machine Enforcement", step_phase2a_consolidation_and_state_machines)

    def step_general_acp_sandbox_machine_and_gate() -> None:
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

    run_step("General ACP Sandbox Machine Lifecycle & Fail-Closed Machine Gate", step_general_acp_sandbox_machine_and_gate)

    def step_p0_parity_callbacks_wakes_and_access() -> None:
        auth = {"Authorization": state["basic_auth"]}
        child_hdrs = {
            "Authorization": f"Bearer {state['child_token']}",
            "X-Cloudroom-Store": state["child_store_id"],
        }

        code, synced, raw = req(
            "POST",
            "/api/desktop/projects",
            headers=auth,
            body={
                "action": "sync",
                "projects": [
                    {
                        "project_id": "proj_e2e_catalog",
                        "name": "E2E Catalog Project",
                        "repository": "PseudoMotivated/cloudroom-selfhost",
                        "folder": "cloudroom-selfhost",
                        "workspace": "ws_e2e_catalog",
                        "default_harness": "codex",
                        "default_model": "gpt-6.2-sol",
                        "default_reasoning": "medium",
                    }
                ],
            },
        )
        expect(code == 200, f"desktop projects sync failed ({code}): {raw}")

        code, projs, raw = req("GET", "/api/core/projects?include_personal=1", headers=child_hdrs)
        expect(code == 200 and isinstance(projs.get("projects"), list), f"core projects failed ({code}): {raw}")
        matched_proj = [p for p in projs["projects"] if p.get("id") == "proj_e2e_catalog"]
        expect(
            len(matched_proj) == 1
            and matched_proj[0].get("default_harness") == "codex"
            and matched_proj[0].get("default_model") == "gpt-6.2-sol",
            f"synced project missing from /api/core/projects: {projs}",
        )

        code, found_threads, raw = req("GET", "/api/core/threads?search=e2e&archived=1", headers=child_hdrs)
        expect(code == 200 and isinstance(found_threads.get("threads"), list) and len(found_threads["threads"]) >= 1, f"core threads search failed ({code}): {raw}")

        code, usage, raw = req("GET", "/api/core/usage", headers=child_hdrs)
        expect(code == 200 and isinstance(usage, dict), f"core usage failed ({code}): {raw}")

        code, chat, raw = req("GET", "/api/core/chat?thread=thr_e2e_child&after=0&limit=10", headers=child_hdrs)
        expect(code == 200 and len(chat.get("records", [])) == 3, f"core chat self-read failed ({code}): {raw}")

        code, desk_recs, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={
                "action": "records",
                "thread": "thr_e2e_child",
                "session": state["child_session_1"],
                "after": 0,
                "limit": 10,
            },
        )
        expect(code == 200 and len(desk_recs.get("records", [])) == 3, f"desktop sandboxes records failed ({code}): {raw}")

        code, bad_cron, raw = req(
            "POST",
            "/api/core/automation",
            headers=child_hdrs,
            body={"action": "create", "name": "Bad Cron", "cron": "not-a-cron", "prompt": "nope"},
        )
        expect(code == 400, f"expected 400 for invalid cron, got ({code}): {raw}")

        code, wake_created, raw = req(
            "POST",
            "/api/core/automation",
            headers=child_hdrs,
            body={"action": "create", "name": "E2E One-Shot Wake", "delay": "5m", "prompt": "wake ping"},
        )
        expect(code == 200 and wake_created.get("ok") is True and wake_created.get("id"), f"core wake create failed ({code}): {raw}")
        wake_id = wake_created["id"]

        code, run_now, raw = req(
            "POST",
            "/api/core/automation",
            headers=child_hdrs,
            body={"action": "run", "id": wake_id},
        )
        expect(code == 200 and run_now.get("queued") is True, f"core automation run failed ({code}): {raw}")

        code, runs_resp, raw = req(
            "POST",
            "/api/core/automation",
            headers=child_hdrs,
            body={"action": "runs", "id": wake_id},
        )
        expect(code == 200 and len(runs_resp.get("runs", [])) >= 1, f"expected >= 1 real outbox run, got ({code}): {raw}")

        code, cron_created, raw = req(
            "POST",
            "/api/core/automation",
            headers=child_hdrs,
            body={"action": "create", "name": "E2E Cron Loop", "cron": "*/15 * * * *", "prompt": "cron tick"},
        )
        expect(code == 200 and cron_created.get("ok") is True and cron_created.get("id"), f"core cron create failed ({code}): {raw}")

        for aid in (wake_id, cron_created["id"]):
            code, _, raw = req("POST", "/api/core/automation", headers=child_hdrs, body={"action": "delete", "id": aid})
            expect(code == 200, f"delete automation {aid} failed ({code}): {raw}")

        code, off_set, raw = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "set", "level": "off"})
        expect(code == 200 and off_set.get("level") == "off", f"set thread-access off failed ({code}): {raw}")

        code, denied, raw = req(
            "POST",
            "/api/core/relay",
            headers=child_hdrs,
            body={"action": "tell", "parent": True, "request_id": f"e2e_denied_{state['run_id']}", "text": "blocked"},
        )
        expect(code == 403, f"expected 403 when threadAccessLevel=off, got ({code}): {raw}")

        code, full_set, raw = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "set", "level": "full"})
        expect(code == 200 and full_set.get("level") == "full", f"restore thread-access full failed ({code}): {raw}")

    run_step("P0 Parity (Core Projects/Threads/Chat/Usage, Desktop Records, Wake/Cron Runs & ThreadAccessLevel)", step_p0_parity_callbacks_wakes_and_access)

    with open("/tmp/e2e_state.json", "w", encoding="utf-8") as f:
        json.dump(state, f)

    print(f"\nALL {len(passed)} BLACKBOX E2E SCENARIOS PASSED.", flush=True)

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "--verify-persistence":
        with open("/tmp/e2e_state.json", encoding="utf-8") as f:
            state = json.load(f)
        auth = {"Authorization": state["bearer_auth"]}
        code, snap, raw = req("GET", "/api/stdb/snapshot", headers=auth)
        expect(code == 200 and snap["counts"]["projects"] >= 1, f"Post-restart snapshot failed ({code}): {raw}")
        expect(snap["counts"]["environments"] >= 2, f"Post-restart environments lost: {snap['counts']}")
        expect(snap["counts"]["threads"] >= 2, f"Post-restart threads lost: {snap['counts']}")
        expect(snap["counts"]["queuedMessages"] >= 1, f"Post-restart queuedMessages lost: {snap['counts']}")
        expect(snap["counts"]["pendingInteractions"] >= 1, f"Post-restart interactions lost: {snap['counts']}")
        expect(snap["counts"]["cloudCommands"] >= 1, f"Post-restart commands lost: {snap['counts']}")

        code, evs, raw = req("GET", f"/api/stdb/threads/{state['live_thread_id']}/events", headers=auth)
        expect(code == 200 and len(evs["events"]) == 2, f"Post-restart events lost ({code}): {raw}")

        code, recs, raw = req(
            "GET",
            f"/api/core/records?session={state['child_session_1']}&after=0&limit=10",
            headers={
                "Authorization": f"Bearer {state['child_token']}",
                "X-Cloudroom-Store": state["child_store_id"],
            },
        )
        expect(code == 200 and len(recs["records"]) == 3, f"Post-restart history chunks lost ({code}): {raw}")
        print("POST-RESTART DURABILITY VERIFIED (SpacetimeDB + bridge restart, 0 data loss).")
    elif len(sys.argv) > 1 and sys.argv[1] == "--verify-template-wake":
        expected_tpl = sys.argv[2]
        thread_id = sys.argv[3]
        with open("/tmp/e2e_state.json", encoding="utf-8") as f:
            state = json.load(f)
        auth = {"Authorization": state["basic_auth"]}
        code, health, raw = req("GET", "/health")
        expect(code == 200, f"/health failed ({code}): {raw}")
        expect(
            health.get("activeTemplate") == expected_tpl,
            f"Expected /health activeTemplate={expected_tpl!r}, got {health.get('activeTemplate')!r}",
        )
        req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "delete", "thread": thread_id})
        code, wake, raw = req(
            "POST",
            "/api/desktop/sandboxes",
            headers=auth,
            body={"action": "wake", "thread": thread_id, "session": f"cr_{thread_id}"},
            timeout=120.0,
        )
        expect(code == 200 and wake.get("state") == "awake", f"wake {thread_id} failed ({code}): {raw}")
        expect(wake["startup"]["source"] in ("template", "spare"), f"expected template or spare clone for {thread_id}: {wake}")
        print(f"VERIFIED /health activeTemplate={expected_tpl} and woke {thread_id} from template.")
    elif len(sys.argv) > 1 and sys.argv[1] == "--delete-thread":
        thread_id = sys.argv[2]
        with open("/tmp/e2e_state.json", encoding="utf-8") as f:
            state = json.load(f)
        auth = {"Authorization": state["basic_auth"]}
        code, _, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "delete", "thread": thread_id})
        expect(code == 200, f"delete {thread_id} failed ({code}): {raw}")
    else:
        main()
