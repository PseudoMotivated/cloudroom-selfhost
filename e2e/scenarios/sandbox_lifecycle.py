from __future__ import annotations

import json
import subprocess
from typing import Any

from e2e_client import ACTION_GRAPH, SERVER_URL, expect, req


def step_real_lxd_lifecycle(state: dict[str, Any]) -> None:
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
