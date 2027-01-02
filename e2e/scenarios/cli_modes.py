from __future__ import annotations

import json

from e2e_client import expect, req


def verify_persistence() -> None:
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


def verify_template_wake(expected_tpl: str, thread_id: str) -> None:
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


def delete_thread(thread_id: str) -> None:
    with open("/tmp/e2e_state.json", encoding="utf-8") as f:
        state = json.load(f)
    auth = {"Authorization": state["basic_auth"]}
    code, _, raw = req("POST", "/api/desktop/sandboxes", headers=auth, body={"action": "delete", "thread": thread_id})
    expect(code == 200, f"delete {thread_id} failed ({code}): {raw}")
