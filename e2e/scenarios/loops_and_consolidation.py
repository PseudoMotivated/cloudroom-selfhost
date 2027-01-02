from __future__ import annotations

import json
import os
import sqlite3
import subprocess
import tempfile
import time
from typing import Any

from e2e_client import CONSOLIDATE_SH, SERVER_URL, expect, req


def step_native_stdb_scheduled_loop(state: dict[str, Any]) -> None:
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


def step_phase2a_consolidation_and_state_machines(state: dict[str, Any]) -> None:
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

    code, _, raw = req("POST", "/api/stdb/sync/interaction", headers=auth, body={"id": int_id, "threadId": state["live_thread_id"], "status": "resolved", "resolution": '{"approved":true}'})
    expect(code == 200, f"Pending->Resolved failed ({code}): {raw}")
    code, _, raw = req("POST", "/api/stdb/sync/interaction", headers=auth, body={"id": int_id, "threadId": state["live_thread_id"], "status": "expired"})
    expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Resolved->Expired, got ({code}): {raw}")

    code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "accepted"})
    expect(code == 200, f"Sending->Accepted failed ({code}): {raw}")
    code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "applied"})
    expect(code == 200, f"Accepted->Applied failed ({code}): {raw}")
    code, _, raw = req("POST", "/api/stdb/sync/command", headers=auth, body={"id": cmd_id, "threadId": state["live_thread_id"], "command": "prompt", "state": "cancelled"})
    expect(code == 409 and "illegal transition" in raw.lower(), f"Expected 409 Applied->Cancelled, got ({code}): {raw}")
