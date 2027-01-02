from __future__ import annotations

import time
from typing import Any

from e2e_client import PARENT_ON_COMPUTER, core_fixture_req, expect, gzip_jsonl, req


def step_core_protocol_and_relay(state: dict[str, Any]) -> None:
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


def step_p0_parity_callbacks_wakes_and_access(state: dict[str, Any]) -> None:
    auth = {"Authorization": state["basic_auth"]}
    child_hdrs = {
        "Authorization": f"Bearer {state['child_token']}",
        "X-Cloudroom-Store": state["child_store_id"],
    }

    code, _, raw = req(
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

    code, _, raw = req(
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

    code, _, raw = req(
        "POST",
        "/api/core/relay",
        headers=child_hdrs,
        body={"action": "tell", "parent": True, "request_id": f"e2e_denied_{state['run_id']}", "text": "blocked"},
    )
    expect(code == 403, f"expected 403 when threadAccessLevel=off, got ({code}): {raw}")

    code, full_set, raw = req("POST", "/api/desktop/thread-access", headers=auth, body={"action": "set", "level": "full"})
    expect(code == 200 and full_set.get("level") == "full", f"restore thread-access full failed ({code}): {raw}")
