from __future__ import annotations

import json
import os
import pathlib
import sqlite3
import subprocess
import tempfile
import time
import urllib.parse

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, PreconditionSkip, ScenarioSpec, SliceManifest, expect


def _label(value):
    if isinstance(value, str):
        return value.strip().lower()
    if isinstance(value, dict) and value:
        return str(next(iter(value))).strip().lower()
    return ""


def _single_value(value):
    if isinstance(value, dict) and value:
        return next(iter(value.values()))
    return None


def _sync(ctx, route, body):
    return ctx.stdb_req("POST", "/api/stdb/sync/" + route, body)


def _sync_ok(ctx, route, body):
    code, data, raw = _sync(ctx, route, body)
    expect(code == 200, "sync " + route + " failed (" + str(code) + "): " + raw)
    return data


def _snapshot(ctx):
    code, data, raw = ctx.stdb_req("GET", "/api/stdb/snapshot")
    expect(code == 200 and isinstance(data, dict), "snapshot failed (" + str(code) + "): " + raw)
    return data


def _thread_events(ctx, thread_id):
    code, data, raw = ctx.stdb_req("GET", "/api/stdb/threads/" + thread_id + "/events")
    expect(code == 200 and isinstance(data, dict), "thread events failed (" + str(code) + "): " + raw)
    events = data.get("events")
    expect(isinstance(events, list), "thread events shape bad: " + raw)
    return events


def _row_by_id(rows, rid):
    for row in rows:
        if isinstance(row, dict) and row.get("id") == rid:
            return row
    return None


def _desktop_token(ctx):
    return ctx.bootstrap_handoff()["desktop_token"]


def _consolidate_script(ctx):
    repo = pathlib.Path(__file__).resolve().parents[2]
    candidates = [
        repo / "ops" / "migrate" / "consolidate-to-stdb.sh",
        pathlib.Path(ctx.consolidate_sh_path),
        pathlib.Path("/opt/cloudroom/consolidate-to-stdb.sh"),
    ]
    for cand in candidates:
        if cand.is_file():
            return str(cand)
    raise PreconditionSkip("consolidate-to-stdb.sh not found on worker")


def _run_consolidate(script, db_path, ctx):
    out = subprocess.check_output(
        [script, "--db", db_path, "--bridge-url", ctx.server_url, "--token", _desktop_token(ctx)],
        text=True,
        timeout=120,
    )
    return json.loads(out)


def _seed_sqlite(path, seed):
    conn = sqlite3.connect(path)
    try:
        conn.executescript(
            "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL,"
            " git_remote_url TEXT, default_branch TEXT);"
            " CREATE TABLE environments (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,"
            " host_id TEXT NOT NULL, name TEXT, path TEXT, branch_name TEXT,"
            " is_worktree INTEGER, owner_thread_id TEXT, status TEXT, status_message TEXT,"
            " teardown_status TEXT, teardown_message TEXT, parked_at INTEGER);"
            " CREATE TABLE threads (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT,"
            " status TEXT NOT NULL, parent_thread_id TEXT, archived_at INTEGER, deleted_at INTEGER);"
            " CREATE TABLE events (id INTEGER PRIMARY KEY, thread_id TEXT NOT NULL,"
            " seq INTEGER NOT NULL, type TEXT NOT NULL, payload TEXT, created_at INTEGER);"
            " CREATE TABLE queued_thread_messages (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,"
            " content TEXT NOT NULL, sender_thread_id TEXT, model TEXT, sort_key TEXT NOT NULL,"
            " send_at INTEGER, waiting_on TEXT, claim_token TEXT, claimed_at INTEGER,"
            " failure_reason TEXT);"
            " CREATE TABLE pending_interactions (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,"
            " origin_kind TEXT, provider_id TEXT, plugin_id TEXT, payload TEXT, status TEXT,"
            " resolution TEXT, status_reason TEXT, expires_at INTEGER);"
            " CREATE TABLE cloudroom_commands (id TEXT PRIMARY KEY, thread_id TEXT NOT NULL,"
            " command TEXT NOT NULL, input TEXT, state TEXT);"
        )
        conn.execute(
            "INSERT INTO projects VALUES (?,?,?,?)",
            (seed["project"], "S06 Repo", "https://example.com/s06/repo", "main"),
        )
        conn.execute(
            "INSERT INTO environments VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (seed["env_live"], seed["project"], "host_s06", "main", "/work/s06", "main",
             0, None, "ready", None, None, None, None),
        )
        conn.execute(
            "INSERT INTO environments VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (seed["env_removed"], seed["project"], "host_s06", "old", None, None,
             1, None, "removed", None, "removed", None, None),
        )
        conn.execute(
            "INSERT INTO threads VALUES (?,?,?,?,?,?,?)",
            (seed["thread_live"], seed["project"], "S06 Live", "active", None, None, None),
        )
        conn.execute(
            "INSERT INTO threads VALUES (?,?,?,?,?,?,?)",
            (seed["thread_dead"], seed["project"], "S06 Dead", "idle", None, None, 1700000000000),
        )
        conn.execute(
            "INSERT INTO events VALUES (?,?,?,?,?,?)",
            (1, seed["thread_live"], 1, "user_message", '{"text":"first"}', 1000),
        )
        conn.execute(
            "INSERT INTO events VALUES (?,?,?,?,?,?)",
            (2, seed["thread_live"], 2, "assistant_message", '{"text":"second"}', 2000),
        )
        conn.execute(
            "INSERT INTO queued_thread_messages VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            (seed["queued"], seed["thread_live"], "queued hello", None, "test-model",
             "0001", None, None, None, None, None),
        )
        conn.execute(
            "INSERT INTO pending_interactions VALUES (?,?,?,?,?,?,?,?,?,?)",
            (seed["interaction"], seed["thread_live"], "provider", "acp", None,
             '{"q":"ok?"}', "pending", None, None, None),
        )
        conn.execute(
            "INSERT INTO cloudroom_commands VALUES (?,?,?,?,?)",
            (seed["command"], seed["thread_live"], "prompt", '{"text":"run"}', "sending"),
        )
        conn.commit()
    finally:
        conn.close()


def _new_seed(ctx, tag):
    return {
        "project": ctx.unique_id("proj_s06_" + tag),
        "env_live": ctx.unique_id("env_s06_live_" + tag),
        "env_removed": ctx.unique_id("env_s06_removed_" + tag),
        "thread_live": ctx.unique_id("thr_s06_live_" + tag),
        "thread_dead": ctx.unique_id("thr_s06_dead_" + tag),
        "queued": ctx.unique_id("qm_s06_" + tag),
        "interaction": ctx.unique_id("int_s06_" + tag),
        "command": ctx.unique_id("cmd_s06_" + tag),
    }


def _core_creds(ctx):
    try:
        parent = ctx.unique_id("thr_s06_parent")
        child = ctx.unique_id("thr_s06_child")
        ctx.ensure_sandbox(parent, timeout=180.0)
        wake_child = ctx.ensure_sandbox(
            child, session=ctx.unique_id("sess_s06"), parent=parent, timeout=180.0
        )
        code, children, raw = ctx.desktop_post(
            "sandboxes", {"action": "children", "thread": parent}, use_basic=True
        )
        expect(code == 200 and isinstance(children, dict), "children lookup failed: " + raw)
        store_id = ""
        kids = children.get("children") or []
        for kid in kids:
            if isinstance(kid, dict) and kid.get("storeId"):
                store_id = kid["storeId"]
                break
        expect(bool(store_id), "no storeId for sandbox child: " + raw)
        return wake_child["token"], store_id
    except PreconditionSkip:
        raise
    except Exception as err:
        raise PreconditionSkip("sandbox wake unavailable: " + str(err))


def _unsupported_core(code, raw):
    return code == 404 and "not supported" in raw.lower()


def s06_n01_consolidate_script(ctx):
    script = _consolidate_script(ctx)
    seed = _new_seed(ctx, "n01")
    with tempfile.TemporaryDirectory() as tmp:
        db_path = os.path.join(tmp, "cloudroom.db")
        _seed_sqlite(db_path, seed)
        first = _run_consolidate(script, db_path, ctx)
    expect(first.get("warningCount") == 0, "consolidation warnings: " + json.dumps(first))
    synced = first.get("synced", {})
    expect(synced.get("projects") == 1, "bad projects synced: " + json.dumps(first))
    expect(synced.get("environments") == 2, "bad environments synced: " + json.dumps(first))
    expect(synced.get("threads") == 2, "bad threads synced: " + json.dumps(first))
    expect(synced.get("events") == 2, "bad events synced: " + json.dumps(first))
    expect(synced.get("queuedMessages") == 1, "bad queued synced: " + json.dumps(first))
    expect(synced.get("interactions") == 1, "bad interactions synced: " + json.dumps(first))
    expect(synced.get("commands") == 1, "bad commands synced: " + json.dumps(first))
    counts_before = _snapshot(ctx)["counts"]
    with tempfile.TemporaryDirectory() as tmp:
        db_path = os.path.join(tmp, "cloudroom.db")
        _seed_sqlite(db_path, seed)
        second = _run_consolidate(script, db_path, ctx)
    expect(second.get("warningCount") == 0, "re-run warnings: " + json.dumps(second))
    expect(second.get("synced") == synced, "re-run synced drift: " + json.dumps(second))
    counts_after = _snapshot(ctx)["counts"]
    for key in ("projects", "environments", "threads", "queuedMessages",
                "pendingInteractions", "cloudCommands"):
        expect(counts_after.get(key) == counts_before.get(key),
               "count " + key + " changed on re-run")
    snap = _snapshot(ctx)
    expect(_row_by_id(snap["projects"], seed["project"]) is not None, "project missing")
    expect(_row_by_id(snap["threads"], seed["thread_live"]) is not None, "thread missing")
    expect(_row_by_id(snap["environments"], seed["env_live"]) is not None, "env missing")
    events = _thread_events(ctx, seed["thread_live"])
    expect(len(events) == 2, "expected 2 events, got " + str(len(events)))


def s06_n02_cli_dry_run(ctx):
    script = _consolidate_script(ctx)
    proj = ctx.unique_id("proj_s06_n02")
    env_live = ctx.unique_id("env_s06_n02_live")
    tid = ctx.unique_id("thr_s06_n02")
    qm = ctx.unique_id("qm_s06_n02")
    iid = ctx.unique_id("int_s06_n02")
    cid = ctx.unique_id("cmd_s06_n02")
    with tempfile.TemporaryDirectory() as td:
        db_path = os.path.join(td, "cloudroom.db")
        conn = sqlite3.connect(db_path)
        try:
            conn.executescript(
                "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL,"
                " git_remote_url TEXT, default_branch TEXT);"
                " CREATE TABLE environments (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,"
                " host_id TEXT NOT NULL, name TEXT, path TEXT, branch_name TEXT,"
                " is_worktree INTEGER, owner_thread_id TEXT, status TEXT,"
                " status_message TEXT, teardown_status TEXT, teardown_message TEXT,"
                " parked_at INTEGER);"
                " CREATE TABLE threads (id TEXT PRIMARY KEY, project_id TEXT NOT NULL,"
                " title TEXT, status TEXT NOT NULL, parent_thread_id TEXT,"
                " archived_at INTEGER, deleted_at INTEGER);"
                " CREATE TABLE events (id INTEGER PRIMARY KEY, thread_id TEXT NOT NULL,"
                " seq INTEGER NOT NULL, type TEXT NOT NULL, payload TEXT, created_at INTEGER);"
                " CREATE TABLE queued_thread_messages (id TEXT PRIMARY KEY,"
                " thread_id TEXT NOT NULL, content TEXT NOT NULL, sender_thread_id TEXT,"
                " model TEXT, sort_key TEXT NOT NULL, send_at INTEGER, waiting_on TEXT,"
                " claim_token TEXT, claimed_at INTEGER, failure_reason TEXT);"
                " CREATE TABLE pending_interactions (id TEXT PRIMARY KEY,"
                " thread_id TEXT NOT NULL, origin_kind TEXT, provider_id TEXT,"
                " plugin_id TEXT, payload TEXT, status TEXT, resolution TEXT,"
                " status_reason TEXT, expires_at INTEGER);"
                " CREATE TABLE cloudroom_commands (id TEXT PRIMARY KEY,"
                " thread_id TEXT NOT NULL, command TEXT NOT NULL, input TEXT, state TEXT);"
                " INSERT INTO projects VALUES ('" + proj + "', 'S06 Repo',"
                " 'https://example.com/s06.git', 'main');"
                " INSERT INTO environments VALUES ('" + env_live + "', '" + proj + "',"
                " 'host_e2e', 'main', '/work/repo', 'main', 0, NULL, 'ready',"
                " NULL, NULL, NULL, NULL);"
                " INSERT INTO threads VALUES ('" + tid + "', '" + proj + "',"
                " 'Live', 'active', NULL, NULL, NULL);"
                " INSERT INTO events VALUES (1, '" + tid + "', 1, 'user_message',"
                " '{\"text\":\"hi\"}', 1000);"
                " INSERT INTO queued_thread_messages VALUES ('" + qm + "', '" + tid + "',"
                " 'queued msg', NULL, 'gemini', '0001', NULL, NULL, NULL, NULL, NULL);"
                " INSERT INTO pending_interactions VALUES ('" + iid + "', '" + tid + "',"
                " 'provider', 'acp', NULL, '{\"q\":\"deploy\"}', 'pending', NULL, NULL, NULL);"
                " INSERT INTO cloudroom_commands VALUES ('" + cid + "', '" + tid + "',"
                " 'prompt', '{\"text\":\"run\"}', 'sending');"
            )
            conn.commit()
        finally:
            conn.close()
        proc = subprocess.run(
            [script, "--db", db_path, "--dry-run"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=60.0,
        )
        expect(proc.returncode == 0, "dry-run exit " + str(proc.returncode) + ": " + proc.stderr[:800])
        summary = json.loads(proc.stdout)
        extracted = summary.get("extracted", {})
        for key, want in (
            ("projects", 1), ("environments", 1), ("threads", 1), ("events", 1),
            ("queuedMessages", 1), ("interactions", 1), ("commands", 1),
        ):
            expect(extracted.get(key) == want,
                   "dry-run extracted " + key + " must be " + str(want) + ": " + str(extracted))
        helper = subprocess.run(
            [script, "--help"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=30.0,
        )
        expect(helper.returncode == 0, "help exit " + str(helper.returncode) + ": " + helper.stderr[:400])


def s06_n03_consolidate_batch(ctx):
    pid = ctx.unique_id("proj_s06_n03")
    env = ctx.unique_id("env_s06_n03")
    tid = ctx.unique_id("thr_s06_n03")
    qid = ctx.unique_id("qm_s06_n03")
    iid = ctx.unique_id("int_s06_n03")
    cid = ctx.unique_id("cmd_s06_n03")
    batch = {
        "projects": [{"id": pid, "name": "Batch Repo"}],
        "environments": [{"id": env, "projectId": pid, "status": "ready", "path": "/work/repo"}],
        "threads": [{"id": tid, "projectId": pid, "title": "Batch", "status": "active"}],
        "events": [
            {"threadId": tid, "sequence": 1, "kind": "user_message",
             "payloadJson": '{"text":"one"}'},
        ],
        "queuedMessages": [{"id": qid, "threadId": tid, "content": "ping", "sortKey": "0001"}],
        "interactions": [{"id": iid, "threadId": tid, "status": "pending",
                          "payloadJson": '{"q":"go"}'}],
        "commands": [{"id": cid, "threadId": tid, "command": "prompt",
                      "inputJson": '{"text":"run"}'}],
    }
    code, first, raw = ctx.stdb_req("POST", "/api/stdb/consolidate/batch", batch)
    expect(code == 200, "batch failed (" + str(code) + "): " + raw)
    expect(first.get("consolidationPhase") == "2A", "bad phase: " + raw)
    synced = first.get("synced", {})
    for key, want in (
        ("projects", 1), ("environments", 1), ("threads", 1), ("events", 1),
        ("queuedMessages", 1), ("interactions", 1), ("commands", 1),
    ):
        expect(synced.get(key) == want,
               "synced " + key + " must be " + str(want) + ": " + str(synced))
    expect(first.get("warnings") == [], "happy batch must warn nothing: " + raw)
    snap = _snapshot(ctx)
    expect(_row_by_id(snap["projects"], pid) is not None, "project missing")
    expect(_row_by_id(snap["threads"], tid) is not None, "thread missing")
    code, second, raw = ctx.stdb_req("POST", "/api/stdb/consolidate/batch", batch)
    expect(code == 200, "re-post failed (" + str(code) + "): " + raw)
    expect(second.get("synced") == first.get("synced"), "re-post synced drift: " + raw)
    expect(second.get("warnings") == [], "re-post warnings: " + raw)
    events = _thread_events(ctx, tid)
    expect(len(events) == 1, "duplicate events on re-post: " + str(len(events)))


def s06_n04_snapshot(ctx):
    pid = ctx.unique_id("proj_s06_n04")
    env = ctx.unique_id("env_s06_n04")
    tid = ctx.unique_id("thr_s06_n04")
    _sync_ok(ctx, "project", {"id": pid, "name": "Snap Repo"})
    _sync_ok(ctx, "environment", {"id": env, "projectId": pid, "status": "provisioning"})
    _sync_ok(ctx, "environment", {"id": env, "projectId": pid, "status": "ready",
                                  "path": "/work/repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "title": "Snap", "status": "idle"})
    snap = _snapshot(ctx)
    expect(snap.get("consolidationPhase") == "2A", "bad phase: " + json.dumps(snap)[:400])
    counts = snap.get("counts", {})
    for key in ("projects", "environments", "threads", "sandboxes", "loops",
                "pendingLoopRuns", "queuedMessages", "pendingInteractions", "cloudCommands"):
        expect(isinstance(counts.get(key), int) and counts[key] >= 0,
               "bad count key " + key)
    for key in ("projects", "environments", "threads", "sandboxes", "loops",
                "queuedMessages", "pendingInteractions", "cloudCommands"):
        expect(isinstance(snap.get(key), list), "snapshot missing list " + key)
    expect(_row_by_id(snap["projects"], pid) is not None, "project missing from snapshot")
    row = _row_by_id(snap["threads"], tid)
    expect(row is not None and _label(row.get("status")) == "idle", "thread row wrong")
    erow = _row_by_id(snap["environments"], env)
    expect(erow is not None and _label(erow.get("lifecycle")) == "ready", "env row wrong")
    expect(counts.get("projects", 0) >= 1, "snapshot missing projects")
    expect(counts.get("environments", 0) >= 1, "snapshot missing environments")


def s06_n05_event_sync(ctx):
    pid = ctx.unique_id("proj_s06_n05")
    tid = ctx.unique_id("thr_s06_n05")
    _sync_ok(ctx, "project", {"id": pid, "name": "Evt Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    code, single, raw = _sync(ctx, "event", {"threadId": tid, "sequence": 2,
                                             "kind": "assistant_message",
                                             "payloadJson": '{"text":"mid"}'})
    expect(code == 200 and single.get("synced") == 1, "single sync bad: " + raw)
    code, batch, raw = _sync(ctx, "event", {"events": [
        {"threadId": tid, "sequence": 3, "kind": "tool_result", "payload": {"ok": True}},
        {"threadId": tid, "sequence": 1, "kind": "user_message",
         "payloadJson": '{"text":"first"}'},
    ]})
    expect(code == 200 and batch.get("synced") == 2, "batch sync bad: " + raw)
    events = _thread_events(ctx, tid)
    seqs = [e.get("sequence") for e in events]
    expect(seqs == [1, 2, 3], "events not sequence-ordered: " + json.dumps(seqs))
    by_seq = {e.get("sequence"): e for e in events}
    expect(json.loads(by_seq[1]["payload_json"]).get("text") == "first", "seq1 payload bad")
    expect(json.loads(by_seq[3]["payload_json"]).get("ok") is True, "seq3 payload bad")
    ghost = ctx.unique_id("thr_s06_n05_missing")
    code, data, raw = ctx.stdb_req("GET", "/api/stdb/threads/" + ghost + "/events")
    expect(code == 200 and data.get("events") == [], "unknown thread must be empty: " + raw)


def s06_n06_thread_lifecycle(ctx):
    pid = ctx.unique_id("proj_s06_n06")
    _sync_ok(ctx, "project", {"id": pid, "name": "Thr Repo"})
    t1 = ctx.unique_id("thr_s06_n06a")
    for status in ("active", "idle", "archived", "deleted"):
        _sync_ok(ctx, "thread", {"id": t1, "projectId": pid, "status": status})
    t2 = ctx.unique_id("thr_s06_n06b")
    for status in ("pending", "starting", "active", "stopping", "error", "idle"):
        _sync_ok(ctx, "thread", {"id": t2, "projectId": pid, "status": status})
    snap = _snapshot(ctx)
    expect(_label(_row_by_id(snap["threads"], t1)["status"]) == "deleted", "t1 not deleted")
    expect(_label(_row_by_id(snap["threads"], t2)["status"]) == "idle", "t2 not idle")


def s06_n07_environment_lifecycle(ctx):
    pid = ctx.unique_id("proj_s06_n07")
    _sync_ok(ctx, "project", {"id": pid, "name": "Env Repo"})
    e1 = ctx.unique_id("env_s06_n07a")
    _sync_ok(ctx, "environment", {"id": e1, "projectId": pid, "status": "provisioning"})
    _sync_ok(ctx, "environment", {"id": e1, "projectId": pid, "status": "ready",
                                  "path": "/work/a"})
    _sync_ok(ctx, "environment", {"id": e1, "projectId": pid, "status": "parked",
                                  "path": "/work/a"})
    _sync_ok(ctx, "environment", {"id": e1, "projectId": pid, "status": "tearing_down"})
    _sync_ok(ctx, "environment", {"id": e1, "projectId": pid, "status": "removed"})
    e2 = ctx.unique_id("env_s06_n07b")
    _sync_ok(ctx, "environment", {"id": e2, "projectId": pid, "status": "ready",
                                  "path": "/work/b"})
    _sync_ok(ctx, "environment", {"id": e2, "projectId": pid, "status": "failed",
                                  "reason": "disk_gone"})
    _sync_ok(ctx, "environment", {"id": e2, "projectId": pid, "status": "tearing_down"})
    _sync_ok(ctx, "environment", {"id": e2, "projectId": pid, "status": "removed"})
    e3 = ctx.unique_id("env_s06_n07c")
    _sync_ok(ctx, "environment", {"id": e3, "projectId": pid, "status": "ready",
                                  "path": "/work/c"})
    snap = _snapshot(ctx)
    expect(_label(_row_by_id(snap["environments"], e1)["lifecycle"]) == "removed",
           "e1 not removed")
    expect(_label(_row_by_id(snap["environments"], e2)["lifecycle"]) == "removed",
           "e2 not removed")
    row3 = _row_by_id(snap["environments"], e3)
    expect(_label(row3["lifecycle"]) == "ready", "e3 not ready")
    expect(_single_value(row3["lifecycle"]) == "/work/c", "e3 path wrong")


def s06_n08_queued_lifecycle(ctx):
    pid = ctx.unique_id("proj_s06_n08")
    tid = ctx.unique_id("thr_s06_n08")
    _sync_ok(ctx, "project", {"id": pid, "name": "Qm Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    m1 = ctx.unique_id("qm_s06_n08a")
    _sync_ok(ctx, "queued-message", {"id": m1, "threadId": tid, "content": "m1",
                                     "sortKey": "0001", "state": "waiting"})
    _sync_ok(ctx, "queued-message", {"id": m1, "threadId": tid, "content": "m1",
                                     "sortKey": "0001", "state": "claimed",
                                     "claimToken": "tok_n08_m1"})
    _sync_ok(ctx, "queued-message", {"id": m1, "threadId": tid, "content": "m1",
                                     "sortKey": "0001", "state": "dispatched"})
    m2 = ctx.unique_id("qm_s06_n08b")
    _sync_ok(ctx, "queued-message", {"id": m2, "threadId": tid, "content": "m2",
                                     "sortKey": "0002", "state": "waiting"})
    _sync_ok(ctx, "queued-message", {"id": m2, "threadId": tid, "content": "m2",
                                     "sortKey": "0002", "state": "failed", "reason": "boom"})
    _sync_ok(ctx, "queued-message", {"id": m2, "threadId": tid, "content": "m2",
                                     "sortKey": "0002", "state": "waiting"})
    _sync_ok(ctx, "queued-message", {"id": m2, "threadId": tid, "content": "m2",
                                     "sortKey": "0002", "state": "cancelled",
                                     "reason": "nope"})
    m3 = ctx.unique_id("qm_s06_n08c")
    _sync_ok(ctx, "queued-message", {"id": m3, "threadId": tid, "content": "m3",
                                     "sortKey": "0003", "state": "waiting"})
    _sync_ok(ctx, "queued-message", {"id": m3, "threadId": tid, "content": "m3",
                                     "sortKey": "0003", "state": "claimed",
                                     "claimToken": "tok_n08_m3"})
    _sync_ok(ctx, "queued-message", {"id": m3, "threadId": tid, "content": "m3",
                                     "sortKey": "0003", "state": "waiting"})
    _sync_ok(ctx, "queued-message", {"id": m3, "threadId": tid, "content": "m3",
                                     "sortKey": "0003", "state": "claimed",
                                     "claimToken": "tok_n08_m3b"})
    _sync_ok(ctx, "queued-message", {"id": m3, "threadId": tid, "content": "m3",
                                     "sortKey": "0003", "state": "dispatched"})
    snap = _snapshot(ctx)
    expect(_label(_row_by_id(snap["queuedMessages"], m1)["state"]) == "dispatched",
           "m1 not dispatched")
    expect(_label(_row_by_id(snap["queuedMessages"], m2)["state"]) == "cancelled",
           "m2 not cancelled")
    expect(_label(_row_by_id(snap["queuedMessages"], m3)["state"]) == "dispatched",
           "m3 not dispatched")


def s06_n09_interaction_command_lifecycle(ctx):
    pid = ctx.unique_id("proj_s06_n09")
    tid = ctx.unique_id("thr_s06_n09")
    _sync_ok(ctx, "project", {"id": pid, "name": "Ic Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    i1 = ctx.unique_id("int_s06_n09a")
    _sync_ok(ctx, "interaction", {"id": i1, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": i1, "threadId": tid, "status": "resolved",
                                  "resolution": '{"approved":true}'})
    i2 = ctx.unique_id("int_s06_n09b")
    _sync_ok(ctx, "interaction", {"id": i2, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": i2, "threadId": tid, "status": "expired"})
    i3 = ctx.unique_id("int_s06_n09c")
    _sync_ok(ctx, "interaction", {"id": i3, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": i3, "threadId": tid, "status": "cancelled",
                                  "reason": "dismissed"})
    c1 = ctx.unique_id("cmd_s06_n09a")
    _sync_ok(ctx, "command", {"id": c1, "threadId": tid, "command": "prompt",
                              "state": "sending"})
    _sync_ok(ctx, "command", {"id": c1, "threadId": tid, "command": "prompt",
                              "state": "accepted"})
    _sync_ok(ctx, "command", {"id": c1, "threadId": tid, "command": "prompt",
                              "state": "applied"})
    c2 = ctx.unique_id("cmd_s06_n09b")
    _sync_ok(ctx, "command", {"id": c2, "threadId": tid, "command": "stop",
                              "state": "sending"})
    _sync_ok(ctx, "command", {"id": c2, "threadId": tid, "command": "stop",
                              "state": "applied"})
    c3 = ctx.unique_id("cmd_s06_n09c")
    _sync_ok(ctx, "command", {"id": c3, "threadId": tid, "command": "sleep",
                              "state": "sending"})
    _sync_ok(ctx, "command", {"id": c3, "threadId": tid, "command": "sleep",
                              "state": "accepted"})
    _sync_ok(ctx, "command", {"id": c3, "threadId": tid, "command": "sleep",
                              "state": "cancelled"})
    snap = _snapshot(ctx)
    expect(_label(_row_by_id(snap["pendingInteractions"], i1)["state"]) == "resolved",
           "i1 not resolved")
    expect(_label(_row_by_id(snap["pendingInteractions"], i2)["state"]) == "expired",
           "i2 not expired")
    expect(_label(_row_by_id(snap["pendingInteractions"], i3)["state"]) == "cancelled",
           "i3 not cancelled")
    expect(_label(_row_by_id(snap["cloudCommands"], c1)["state"]) == "applied",
           "c1 not applied")
    expect(_label(_row_by_id(snap["cloudCommands"], c2)["state"]) == "applied",
           "c2 not applied")
    expect(_label(_row_by_id(snap["cloudCommands"], c3)["state"]) == "cancelled",
           "c3 not cancelled")


def s06_n10_durability(ctx):
    pid = ctx.unique_id("proj_s06_n10")
    tid = ctx.unique_id("thr_s06_n10")
    qid = ctx.unique_id("qm_s06_n10")
    iid = ctx.unique_id("int_s06_n10")
    cid = ctx.unique_id("cmd_s06_n10")
    _sync_ok(ctx, "project", {"id": pid, "name": "Durable Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "title": "Durable",
                             "status": "active"})
    payloads = ['{"n":1}', '{"n":2,"deep":{"x":[1,2]}}', '{"n":3}']
    for idx, payload in enumerate(payloads, 1):
        _sync_ok(ctx, "event", {"threadId": tid, "sequence": idx,
                                "kind": "user_message", "payloadJson": payload})
    _sync_ok(ctx, "queued-message", {"id": qid, "threadId": tid, "content": "persist me",
                                     "sortKey": "0001", "state": "waiting"})
    _sync_ok(ctx, "interaction", {"id": iid, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "command", {"id": cid, "threadId": tid, "command": "prompt",
                              "state": "sending"})
    before_counts = _snapshot(ctx)["counts"]
    before_events = _thread_events(ctx, tid)
    cli = ""
    for cand in ("/root/.local/bin/spacetime",
                 "/opt/cloudroom/spacetimedb/spacetimedb-cli"):
        probed = ctx.server_exec(["test", "-x", cand], timeout=15.0)
        if probed.returncode == 0:
            cli = cand
            break
    if not cli:
        probed = ctx.server_exec(["spacetime", "--version"], timeout=15.0)
        if probed.returncode == 0:
            cli = "spacetime"
    wasm = "/opt/cloudroom/cloudroom_stdb_module.wasm"
    probed = ctx.server_exec(["test", "-f", wasm], timeout=15.0)
    if not cli or probed.returncode != 0:
        raise PreconditionSkip("spacetime CLI or module wasm missing on server")
    pub = ctx.server_exec([cli, "publish", "--server", "http://127.0.0.1:3000",
                           "-y", "-b", wasm, "cloudroom"], timeout=180.0)
    expect(pub.returncode == 0, "wasm republish failed: " + pub.stderr[-800:])
    restarted = ctx.server_exec(["systemctl", "restart", "spacetimedb.service"],
                                timeout=120.0)
    expect(restarted.returncode == 0, "spacetimedb restart failed: " + restarted.stderr[-400:])
    time.sleep(5)
    restarted = ctx.server_exec(["systemctl", "restart", "cloudroom-bridge.service"],
                                timeout=120.0)
    expect(restarted.returncode == 0, "bridge restart failed: " + restarted.stderr[-400:])
    deadline = time.monotonic() + 150.0
    healthy = False
    while time.monotonic() < deadline:
        code, _, _ = ctx.req("GET", "/health", timeout=10.0)
        if code == 200:
            healthy = True
            break
        time.sleep(2)
    expect(healthy, "bridge never became healthy after restarts")
    snap = _snapshot(ctx)
    after_counts = snap["counts"]
    for key in ("projects", "threads", "queuedMessages", "pendingInteractions",
                "cloudCommands"):
        expect(after_counts.get(key, 0) >= before_counts.get(key, 0),
               "data loss in " + key)
    expect(_row_by_id(snap["projects"], pid)["name"] == "Durable Repo", "project lost")
    row = _row_by_id(snap["threads"], tid)
    expect(row is not None and row.get("title") == "Durable", "thread lost")
    after_events = _thread_events(ctx, tid)
    expect([e.get("sequence") for e in after_events] == [1, 2, 3], "event seqs lost")
    expect([e.get("payload_json") for e in after_events] == payloads, "payloads changed")
    expect([e.get("payload_json") for e in before_events] == payloads, "pre-check drift")
    expect(_row_by_id(snap["queuedMessages"], qid) is not None, "queued lost")
    expect(_row_by_id(snap["pendingInteractions"], iid) is not None, "interaction lost")
    expect(_row_by_id(snap["cloudCommands"], cid) is not None, "command lost")


def s06_n11_stdb_loopback(ctx):
    probe = ctx.server_exec(["ss", "-ltn"], timeout=30.0)
    if probe.returncode == 0 and probe.stdout.strip():
        lines = probe.stdout.splitlines()
        bound = [line for line in lines if ":3000" in line]
        expect(bool(bound), "nothing listening on port 3000: " + probe.stdout[-400:])
        expect(all("127.0.0.1:3000" in line for line in bound),
               "spacetimedb not loopback-only: " + json.dumps(bound))
        expect(not any(("0.0.0.0:3000" in line or "[::]:3000" in line or ":::3000" in line)
                       for line in lines),
               "port 3000 wildcard-bound: " + probe.stdout[-400:])
        return
    tcp = ctx.server_exec(["cat", "/proc/net/tcp"], timeout=30.0)
    expect(tcp.returncode == 0, "no ss output and no /proc/net/tcp on server")
    rows = [line.split() for line in tcp.stdout.splitlines()[1:] if line.split()]
    listening = [row for row in rows if row[3] == "0A" and row[1].endswith(":0BB8")]
    expect(bool(listening), "nothing listening on 3000 in /proc/net/tcp")
    expect(all(row[1].startswith("0100007F:") for row in listening),
           "non-loopback bind on 3000: " + json.dumps(listening))


def s06_n12_hydration(ctx):
    pid = ctx.unique_id("proj_s06_n12")
    tid = ctx.unique_id("thr_s06_n12")
    _sync_ok(ctx, "project", {"id": pid, "name": "Hydrate Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "title": "Hydrate Me",
                             "status": "active"})
    _sync_ok(ctx, "event", {"events": [
        {"threadId": tid, "sequence": 3, "kind": "assistant_message",
         "payloadJson": '{"text":"three"}'},
        {"threadId": tid, "sequence": 1, "kind": "user_message",
         "payloadJson": '{"text":"one"}'},
        {"threadId": tid, "sequence": 2, "kind": "assistant_message",
         "payloadJson": '{"text":"two"}'},
    ]})
    snap = _snapshot(ctx)
    expect(snap.get("consolidationPhase") == "2A", "fresh client needs phase 2A")
    proj = _row_by_id(snap["projects"], pid)
    expect(proj is not None and proj.get("name") == "Hydrate Repo", "project not hydrated")
    row = _row_by_id(snap["threads"], tid)
    expect(row is not None and row.get("project_id") == pid, "thread not hydrated")
    expect(row.get("title") == "Hydrate Me", "title not hydrated")
    events = _thread_events(ctx, tid)
    expect([e.get("sequence") for e in events] == [1, 2, 3], "stream order wrong")
    texts = [json.loads(e["payload_json"]).get("text") for e in events]
    expect(texts == ["one", "two", "three"], "stream payloads wrong")


def s06_n13_snippets_desktop(ctx):
    title = ctx.unique_id("snippet_s06_n13")
    content = "deploy with OrbStack or LXD, then verify health"
    code, created, raw = ctx.desktop_req("POST", "snippets",
                                         {"action": "create", "title": title,
                                          "content": content})
    if code == 200 and created == {}:
        raise PlannedGap("desktop snippets still SAAS stub")
    expect(code == 200 and isinstance(created, dict), "snippet create failed: " + raw)
    sid = ""
    for key in ("id", "snippetId", "key", "name"):
        val = created.get(key)
        if isinstance(val, str) and val:
            sid = val
            break
    expect(bool(sid), "snippet create returned no id: " + raw)
    code, listed, raw = ctx.desktop_req("GET", "snippets")
    expect(code == 200 and listed != {}, "snippet list is stub: " + raw)
    blob = json.dumps(listed)
    expect(sid in blob or title in blob, "snippet missing from list: " + raw)
    code, one, raw = ctx.desktop_req("POST", "snippets", {"action": "get", "id": sid})
    if code == 200 and isinstance(one, dict) and one:
        expect(content in json.dumps(one), "snippet content mismatch: " + raw)
    code, deleted, raw = ctx.desktop_req("POST", "snippets",
                                         {"action": "delete", "id": sid})
    expect(code == 200 and deleted != {}, "snippet delete failed: " + raw)
    code, relisted, raw = ctx.desktop_req("GET", "snippets")
    expect(sid not in json.dumps(relisted), "snippet still listed after delete")


def s06_n14_shares_desktop(ctx):
    pid = ctx.unique_id("proj_s06_n14")
    tid = ctx.unique_id("thr_s06_n14")
    _sync_ok(ctx, "project", {"id": pid, "name": "Share Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "title": "Share Me",
                             "status": "active"})
    code, created, raw = ctx.desktop_req("POST", "shares",
                                         {"action": "create", "threadId": tid,
                                          "readOnly": True})
    if code == 200 and created == {}:
        raise PlannedGap("desktop shares still SAAS stub")
    expect(code == 200 and isinstance(created, dict), "share create failed: " + raw)
    token = ""
    for key in ("token", "shareToken", "id", "shareId", "url"):
        val = created.get(key)
        if isinstance(val, str) and val:
            token = val
            break
    expect(bool(token), "share create returned no token: " + raw)
    blob = json.dumps(created).lower()
    expect("read" in blob or "readonly" in blob or "permission" in blob,
           "share not flagged read-only: " + raw)
    code, listed, raw = ctx.desktop_req("GET", "shares")
    expect(code == 200 and listed != {}, "share list is stub: " + raw)
    expect(token in json.dumps(listed) or tid in json.dumps(listed),
           "share missing from list: " + raw)
    code, revoked, raw = ctx.desktop_req("POST", "shares",
                                         {"action": "delete", "id": token})
    expect(code == 200 and revoked != {}, "share revoke failed: " + raw)


def s06_n15_core_conveniences(ctx):
    token, store_id = _core_creds(ctx)
    title = ctx.unique_id("snippet_s06_n15")
    code, created, raw = ctx.core_req("POST", "snippets", token=token, store_id=store_id,
                                      body={"action": "create", "title": title,
                                            "content": "core hello"})
    if _unsupported_core(code, raw):
        raise PlannedGap("M4.5 core snippets unshipped")
    expect(code == 200 and isinstance(created, dict) and created != {},
           "core snippet create failed: " + raw)
    dep_thread = ctx.unique_id("thr_s06_dep15")
    code, deployed, raw = ctx.core_req("POST", "hosting", token=token, store_id=store_id,
                                       body={"action": "deploy", "threadId": dep_thread,
                                             "files": {"index.html": "<h1>hi</h1>"}})
    if _unsupported_core(code, raw):
        raise PlannedGap("M4.5 core hosting unshipped")
    expect(code == 200 and isinstance(deployed, dict), "deploy failed: " + raw)
    expect(bool(deployed.get("url")), "deploy returned no url: " + raw)
    expect(deployed.get("public") is not True, "deploy public by default: " + raw)
    expect("publicUrl" not in deployed, "deploy exposed publicUrl: " + raw)
    key = ctx.unique_id("obj_s06_n15") + ".txt"
    code, stored, raw = ctx.core_req("POST", "storage", token=token, store_id=store_id,
                                     body={"action": "put", "key": key,
                                           "content": "storage hello"})
    if _unsupported_core(code, raw):
        raise PlannedGap("M4.5 core storage unshipped")
    expect(code == 200, "storage put failed: " + raw)
    code, fetched, raw = ctx.core_req("POST", "storage", token=token, store_id=store_id,
                                      body={"action": "get", "key": key})
    expect(code == 200 and "storage hello" in json.dumps(fetched),
           "storage round-trip failed: " + raw)


def s06_a01_thread_illegal(ctx):
    pid = ctx.unique_id("proj_s06_a01")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Thr"})
    dead = ctx.unique_id("thr_s06_a01dead")
    _sync_ok(ctx, "thread", {"id": dead, "projectId": pid, "status": "deleted"})
    for status in ("active", "idle", "archived"):
        code, _, raw = _sync(ctx, "thread", {"id": dead, "projectId": pid,
                                             "status": status})
        expect(code == 409 and "illegal transition" in raw.lower(),
               "deleted to " + status + " must be 409: " + raw)
    code, _, raw = _sync(ctx, "thread", {"id": ctx.unique_id("thr_s06_a01x"),
                                         "projectId": pid, "status": "banana"})
    expect(code == 400, "unknown status must be 400, got " + str(code))
    code, _, _ = _sync(ctx, "thread", {"id": "", "projectId": pid, "status": "active"})
    expect(code == 400, "empty id must be 400")
    code, _, _ = _sync(ctx, "thread", {"id": ctx.unique_id("thr_s06_a01y"),
                                       "projectId": "", "status": "active"})
    expect(code == 400, "empty projectId must be 400")
    code, _, raw = _sync(ctx, "thread", {"projectId": pid, "status": "active"})
    expect(code == 400, "missing id must be 400: " + raw)
    code, _, raw = _sync(ctx, "thread", {"id": ctx.unique_id("thr_s06_a01z"),
                                         "status": "active"})
    expect(code == 400, "missing projectId must be 400: " + raw)
    live = ctx.unique_id("thr_s06_a01live")
    code, _, raw = _sync(ctx, "thread", {"id": live, "projectId": pid, "status": "active"})
    expect(code == 200, "sync live thread failed: " + raw)
    code, _, raw = _sync(ctx, "thread", {"id": live, "projectId": pid, "status": "archived"})
    expect(code == 200, "active to archived must stay legal 200: " + raw)


def s06_a02_environment_illegal(ctx):
    pid = ctx.unique_id("proj_s06_a02")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Env"})
    code, _, raw = _sync(ctx, "environment", {"id": ctx.unique_id("env_s06_a02a"),
                                              "projectId": pid, "status": "ready",
                                              "path": ""})
    expect(code == 400, "ready with empty path must be 400: " + raw)
    code, _, raw = _sync(ctx, "environment", {"id": ctx.unique_id("env_s06_a02b"),
                                              "projectId": pid, "status": "parked"})
    expect(code == 400, "parked without path must be 400: " + raw)
    code, _, raw = _sync(ctx, "environment", {"id": ctx.unique_id("env_s06_a02c"),
                                              "projectId": pid, "status": "banana",
                                              "path": "/x"})
    expect(code == 400, "unknown env status must be 400: " + raw)
    rem = ctx.unique_id("env_s06_a02rem")
    _sync_ok(ctx, "environment", {"id": rem, "projectId": pid, "status": "removed"})
    for status in ("ready", "parked"):
        code, _, raw = _sync(ctx, "environment", {"id": rem, "projectId": pid,
                                                  "status": status, "path": "/revived"})
        expect(code == 409 and "illegal transition" in raw.lower(),
               "removed to " + status + " must be 409: " + raw)
    moving = ctx.unique_id("env_s06_a02moving")
    code, _, raw = _sync(ctx, "environment", {"id": moving, "projectId": pid,
                                              "status": "provisioning"})
    expect(code == 200, "sync provisioning env failed: " + raw)
    code, _, raw = _sync(ctx, "environment", {"id": moving, "projectId": pid,
                                              "status": "ready", "path": "/work/repo"})
    expect(code == 200, "provisioning to ready must stay legal 200: " + raw)


def s06_a03_queued_illegal(ctx):
    pid = ctx.unique_id("proj_s06_a03")
    tid = ctx.unique_id("thr_s06_a03")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Qm"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    base = {"threadId": tid, "content": "x", "sortKey": "0009"}
    w1 = ctx.unique_id("qm_s06_a03a")
    _sync_ok(ctx, "queued-message", dict(base, id=w1, state="waiting"))
    code, _, raw = _sync(ctx, "queued-message", dict(base, id=w1, state="dispatched"))
    expect(code == 409 and "illegal transition" in raw.lower(),
           "waiting to dispatched must be 409: " + raw)
    d1 = ctx.unique_id("qm_s06_a03b")
    _sync_ok(ctx, "queued-message", dict(base, id=d1, state="waiting"))
    _sync_ok(ctx, "queued-message", dict(base, id=d1, state="claimed",
                                         claimToken="tok_a03"))
    _sync_ok(ctx, "queued-message", dict(base, id=d1, state="dispatched"))
    code, _, raw = _sync(ctx, "queued-message", dict(base, id=d1, state="waiting"))
    expect(code == 409 and "illegal transition" in raw.lower(),
           "dispatched to waiting must be 409: " + raw)
    c1 = ctx.unique_id("qm_s06_a03c")
    _sync_ok(ctx, "queued-message", dict(base, id=c1, state="waiting"))
    _sync_ok(ctx, "queued-message", dict(base, id=c1, state="claimed",
                                         claimToken="tok_a03_c1"))
    code, _, raw = _sync(ctx, "queued-message", dict(base, id=c1, state="claimed",
                                                     claimToken="tok_a03_c2"))
    expect(code == 409 and "illegal transition" in raw.lower(),
           "claimed to claimed must be 409: " + raw)
    code, _, raw = _sync(ctx, "queued-message",
                         dict(base, id=ctx.unique_id("qm_s06_a03d"), state="claimed"))
    expect(code == 400, "claimed without token must be 400: " + raw)
    code, _, raw = _sync(ctx, "queued-message",
                         dict(base, id=ctx.unique_id("qm_s06_a03e"), state="banana"))
    expect(code == 400, "unknown queued state must be 400: " + raw)


def s06_a04_interaction_illegal(ctx):
    pid = ctx.unique_id("proj_s06_a04")
    tid = ctx.unique_id("thr_s06_a04")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Int"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    r1 = ctx.unique_id("int_s06_a04a")
    _sync_ok(ctx, "interaction", {"id": r1, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": r1, "threadId": tid, "status": "resolved",
                                  "resolution": '{"ok":true}'})
    for status in ("expired", "pending"):
        code, _, raw = _sync(ctx, "interaction", {"id": r1, "threadId": tid,
                                                  "status": status})
        expect(code == 409 and "illegal transition" in raw.lower(),
               "resolved to " + status + " must be 409: " + raw)
    e1 = ctx.unique_id("int_s06_a04b")
    _sync_ok(ctx, "interaction", {"id": e1, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": e1, "threadId": tid, "status": "expired"})
    code, _, raw = _sync(ctx, "interaction", {"id": e1, "threadId": tid,
                                              "status": "resolved",
                                              "resolution": '{"ok":true}'})
    expect(code == 409 and "illegal transition" in raw.lower(),
           "expired to resolved must be 409: " + raw)
    x1 = ctx.unique_id("int_s06_a04c")
    _sync_ok(ctx, "interaction", {"id": x1, "threadId": tid, "status": "pending"})
    _sync_ok(ctx, "interaction", {"id": x1, "threadId": tid, "status": "cancelled",
                                  "reason": "no"})
    code, _, raw = _sync(ctx, "interaction", {"id": x1, "threadId": tid,
                                              "status": "pending"})
    expect(code == 409 and "illegal transition" in raw.lower(),
           "cancelled to pending must be 409: " + raw)
    code, _, raw = _sync(ctx, "interaction", {"id": ctx.unique_id("int_s06_a04d"),
                                              "threadId": tid, "status": "banana"})
    expect(code == 400, "unknown interaction status must be 400: " + raw)
    code, _, raw = _sync(ctx, "interaction", {"threadId": tid, "status": "pending"})
    expect(code == 400, "missing interaction id must be 400: " + raw)


def s06_a05_command_illegal(ctx):
    pid = ctx.unique_id("proj_s06_a05")
    tid = ctx.unique_id("thr_s06_a05")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Cmd"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    a1 = ctx.unique_id("cmd_s06_a05a")
    _sync_ok(ctx, "command", {"id": a1, "threadId": tid, "command": "prompt",
                              "state": "sending"})
    _sync_ok(ctx, "command", {"id": a1, "threadId": tid, "command": "prompt",
                              "state": "accepted"})
    _sync_ok(ctx, "command", {"id": a1, "threadId": tid, "command": "prompt",
                              "state": "applied"})
    for status in ("cancelled", "sending"):
        code, _, raw = _sync(ctx, "command", {"id": a1, "threadId": tid,
                                              "command": "prompt", "state": status})
        expect(code == 409 and "illegal transition" in raw.lower(),
               "applied to " + status + " must be 409: " + raw)
    x1 = ctx.unique_id("cmd_s06_a05b")
    _sync_ok(ctx, "command", {"id": x1, "threadId": tid, "command": "stop",
                              "state": "sending"})
    _sync_ok(ctx, "command", {"id": x1, "threadId": tid, "command": "stop",
                              "state": "cancelled"})
    code, _, raw = _sync(ctx, "command", {"id": x1, "threadId": tid, "command": "stop",
                                          "state": "applied"})
    expect(code == 409 and "illegal transition" in raw.lower(),
           "cancelled to applied must be 409: " + raw)
    code, _, raw = _sync(ctx, "command", {"id": ctx.unique_id("cmd_s06_a05c"),
                                          "threadId": tid, "command": "frobnicate",
                                          "state": "sending"})
    expect(code == 400, "unknown command kind must be 400: " + raw)
    code, _, raw = _sync(ctx, "command", {"id": ctx.unique_id("cmd_s06_a05d"),
                                          "threadId": tid, "command": "prompt",
                                          "state": "banana"})
    expect(code == 400, "unknown command state must be 400: " + raw)
    code, _, raw = _sync(ctx, "command", {"id": ctx.unique_id("cmd_s06_a05e"),
                                          "command": "prompt"})
    expect(code == 400, "missing threadId must be 400: " + raw)


def s06_a06_event_validation(ctx):
    pid = ctx.unique_id("proj_s06_a06")
    tid = ctx.unique_id("thr_s06_a06")
    _sync_ok(ctx, "project", {"id": pid, "name": "Adv Evt"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    code, _, raw = _sync(ctx, "event", {"threadId": "", "sequence": 1,
                                        "kind": "user_message",
                                        "payloadJson": '{"t":"x"}'})
    expect(code == 400, "empty threadId must be 400: " + raw)
    code, _, raw = _sync(ctx, "event", {"threadId": tid, "sequence": 1, "kind": "",
                                        "payloadJson": '{"t":"x"}'})
    expect(code == 400, "empty kind must be 400: " + raw)
    _sync_ok(ctx, "event", {"threadId": tid, "sequence": 7, "kind": "user_message",
                             "payloadJson": '{"v":"first"}'})
    code, dup, raw = _sync(ctx, "event", {"threadId": tid, "sequence": 7,
                                          "kind": "user_message",
                                          "payloadJson": '{"v":"second"}'})
    expect(code == 200, "duplicate sequence must stay 200: " + raw)
    events = _thread_events(ctx, tid)
    seq7 = [e for e in events if e.get("sequence") == 7]
    expect(len(seq7) == 1, "duplicate sequence stored twice")
    expect(seq7[0].get("payload_json") == '{"v":"first"}', "first payload did not win")


def s06_a07_injection(ctx):
    pid = ctx.unique_id("proj_s06_a07")
    evil_name = "a'b\"; DROP TABLE project; -- \u202e rtl"
    _sync_ok(ctx, "project", {"id": pid, "name": evil_name})
    tid = ctx.unique_id("thr_s06_a07") + "_x"
    evil_title = "h\u00e9llo \U0001f600 ' OR '1'='1'; {\"ready\": 1}"
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "title": evil_title,
                             "status": "active"})
    evil_kind = "we'ird-kind; SELECT 1"
    evil_payload = "{\"a\":{\"b\":[1,2,{\"c\":\"x\\\"y'; DROP\"}],\"u\":\"\u2603\"}}"
    _sync_ok(ctx, "event", {"threadId": tid, "sequence": 1, "kind": evil_kind,
                             "payloadJson": evil_payload})
    quote_tid = ctx.unique_id("thr_s06_a07q") + "' OR '1'='1"
    _sync_ok(ctx, "thread", {"id": quote_tid, "projectId": pid, "status": "active"})
    _sync_ok(ctx, "event", {"threadId": quote_tid, "sequence": 1,
                             "kind": "user_message", "payloadJson": '{"t":"q"}'})
    snap = _snapshot(ctx)
    expect(snap.get("consolidationPhase") == "2A", "snapshot broke after injection")
    expect(_row_by_id(snap["projects"], pid)["name"] == evil_name, "project name mangled")
    expect(_row_by_id(snap["threads"], tid)["title"] == evil_title, "title mangled")
    events = _thread_events(ctx, tid)
    expect(len(events) == 1, "injected events count wrong")
    expect(events[0].get("kind") == evil_kind, "kind mangled")
    expect(events[0].get("payload_json") == evil_payload, "payload mangled")
    quoted_path = "/api/stdb/threads/" + urllib.parse.quote(quote_tid, safe="") + "/events"
    code, quoted, raw = ctx.stdb_req("GET", quoted_path)
    expect(code == 200 and isinstance(quoted, dict), "quoted-id read failed: " + raw)
    expect(len(quoted.get("events", [])) == 1, "quoted-id events wrong")
    snap2 = _snapshot(ctx)
    expect(snap2["counts"]["projects"] >= 1, "counts corrupt after injection")


def s06_a08_stdb_auth(ctx):
    code, _, _ = ctx.req("GET", "/api/stdb/snapshot", timeout=30.0)
    expect(code == 401, "anonymous snapshot must be 401, got " + str(code))
    code, _, raw = ctx.req("POST", "/api/stdb/sync/project",
                           body={"id": "ghost", "name": "ghost"}, timeout=30.0)
    expect(code == 401, "anonymous sync must be 401: " + raw)
    bad = {"Authorization": "Bearer " + "0" * 64}
    code, _, raw = ctx.req("GET", "/api/stdb/snapshot", headers=bad, timeout=30.0)
    expect(code == 401, "bad token snapshot must be 401: " + raw)
    code, _, raw = ctx.req("POST", "/api/stdb/sync/thread", headers=bad,
                           body={"id": "ghost", "projectId": "ghost",
                                 "status": "active"},
                           timeout=30.0)
    expect(code == 401, "bad token sync must be 401: " + raw)


def s06_a09_batch_hostile(ctx):
    pid = ctx.unique_id("proj_s06_a09")
    tid = ctx.unique_id("thr_s06_a09")
    code, data, raw = ctx.stdb_req("POST", "/api/stdb/consolidate/batch", {
        "projects": [{"id": "", "name": ""}],
        "environments": [{"id": ctx.unique_id("env_s06_a09"), "projectId": pid,
                          "status": "ready"}],
        "threads": [{"id": ctx.unique_id("thr_s06_a09_bad"), "projectId": pid,
                     "status": "banana"}],
        "events": [{"threadId": tid, "sequence": 1}],
        "queuedMessages": [{"id": ctx.unique_id("qm_s06_a09"), "threadId": tid,
                             "content": "x"}],
        "interactions": [{"id": ctx.unique_id("int_s06_a09"), "threadId": tid,
                          "status": "maybe"}],
        "commands": [{"id": ctx.unique_id("cmd_s06_a09"), "threadId": tid,
                      "command": "hypnotize"}],
    })
    expect(code == 200, "hostile batch must still yield 200, got (" + str(code) + "): " + raw)
    synced = data.get("synced", {})
    for key in ("projects", "environments", "threads", "events", "queuedMessages",
                "interactions", "commands"):
        expect(synced.get(key, 0) == 0, "hostile synced " + key + " must be 0: " + str(synced))
    expect(len(data.get("warnings", [])) >= 7, "hostile batch must warn per item: " + str(data))
    code, data, raw = ctx.stdb_req("POST", "/api/stdb/consolidate/batch", {})
    expect(code == 200, "empty batch must yield 200, got (" + str(code) + "): " + raw)
    synced = data.get("synced", {})
    expect(all(v == 0 for v in synced.values()), "empty batch must sync zeros: " + str(synced))
    expect(data.get("warnings", []) == [], "empty batch must warn nothing: " + str(data))


def s06_a10_cli_hostile(ctx):
    script = _consolidate_script(ctx)
    with tempfile.TemporaryDirectory() as td:
        empty_db = os.path.join(td, "empty.db")
        conn = sqlite3.connect(empty_db)
        try:
            conn.executescript("CREATE TABLE untouched (id INTEGER PRIMARY KEY);")
            conn.commit()
        finally:
            conn.close()
        proc = subprocess.run(
            [script, "--db", empty_db, "--dry-run"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=60.0,
        )
        expect(proc.returncode == 0, "empty-schema dry-run exit " + str(proc.returncode))
        summary = json.loads(proc.stdout)
        extracted = summary.get("extracted", {})
        expect(all(v == 0 for v in extracted.values()),
               "empty schema must extract zeros: " + str(extracted))
        missing = os.path.join(td, "no_such_dir", "missing.db")
        proc = subprocess.run(
            [script, "--db", missing, "--dry-run"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=60.0,
        )
        expect(proc.returncode != 0, "missing db must fail nonzero, got " + str(proc.returncode))
        text_path = os.path.join(td, "not_sqlite.txt")
        with open(text_path, "w", encoding="utf-8") as fh:
            fh.write("this is not a sqlite database")
        proc = subprocess.run(
            [script, "--db", text_path, "--dry-run"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=60.0,
        )
        expect(proc.returncode != 0, "non-sqlite file must fail nonzero")
        proc = subprocess.run(
            [script, "--bogus-flag"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=30.0,
        )
        expect(proc.returncode != 0, "unknown flag must fail nonzero")


def s06_a11_hydration_conflicts(ctx):
    pid = ctx.unique_id("proj_s06_a11")
    tid = ctx.unique_id("thr_s06_a11")
    _sync_ok(ctx, "project", {"id": pid, "name": "Conflict Repo"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    for seq in (1, 2, 3):
        _sync_ok(ctx, "event", {"threadId": tid, "sequence": seq, "kind": "user_message",
                                 "payloadJson": '{"v":' + str(seq) + '}'})
    _sync_ok(ctx, "event", {"threadId": tid, "sequence": 5, "kind": "user_message",
                             "payloadJson": '{"v":"fresh"}'})
    _sync_ok(ctx, "event", {"threadId": tid, "sequence": 5, "kind": "user_message",
                             "payloadJson": '{"v":"stale"}'})
    _sync_ok(ctx, "event", {"threadId": tid, "sequence": 1, "kind": "user_message",
                             "payloadJson": '{"v":"replay"}'})
    events = _thread_events(ctx, tid)
    expect([e.get("sequence") for e in events] == [1, 2, 3, 5], "conflict order wrong")
    by_seq = {e.get("sequence"): e.get("payload_json") for e in events}
    expect(by_seq[5] == '{"v":"fresh"}', "stale duplicate overwrote fresh")
    expect(by_seq[1] == '{"v":1}', "stale replay overwrote original")
    ghost = ctx.unique_id("thr_s06_ghost")
    code, data, raw = ctx.stdb_req("GET", "/api/stdb/threads/" + ghost + "/events")
    expect(code == 200 and data.get("events") == [], "unknown thread must be empty: " + raw)


def s06_a12_snippets_abuse(ctx):
    code, _, _ = ctx.req("GET", "/api/desktop/snippets", timeout=30.0)
    expect(code == 401, "anonymous snippets read must be 401, got " + str(code))
    big = "x" * (3 * 1024 * 1024)
    code, data, raw = ctx.desktop_req("POST", "snippets",
                                      {"action": "create", "title": "big",
                                       "content": big})
    if code == 200 and data == {}:
        raise PlannedGap("desktop snippets still SAAS stub")
    expect(code in (400, 413), "oversize snippet must be rejected: " + raw)
    evil = "a'b\"; DROP TABLE snippet; -- \U0001f600"
    code, created, raw = ctx.desktop_req("POST", "snippets",
                                         {"action": "create",
                                          "title": ctx.unique_id("snip_evil"),
                                          "content": evil})
    expect(code == 200 and isinstance(created, dict) and created != {},
           "evil snippet create failed: " + raw)
    code, listed, raw = ctx.desktop_req("GET", "snippets", timeout=60.0)
    expect(evil in json.dumps(listed), "evil content did not round-trip: " + raw[:300])


def s06_a13_shares_abuse(ctx):
    code, _, _ = ctx.req("POST", "/api/desktop/shares", body={"action": "create"},
                         timeout=30.0)
    expect(code == 401, "anonymous share management must be 401, got " + str(code))
    pid = ctx.unique_id("proj_s06_a13")
    tid = ctx.unique_id("thr_s06_a13")
    _sync_ok(ctx, "project", {"id": pid, "name": "Abuse Share"})
    _sync_ok(ctx, "thread", {"id": tid, "projectId": pid, "status": "active"})
    code, created, raw = ctx.desktop_req("POST", "shares",
                                         {"action": "create", "threadId": tid,
                                          "readOnly": True})
    if code == 200 and created == {}:
        raise PlannedGap("desktop shares still SAAS stub")
    expect(code == 200 and isinstance(created, dict), "share create failed: " + raw)
    token = ""
    for key in ("token", "shareToken", "id", "shareId"):
        val = created.get(key)
        if isinstance(val, str) and val:
            token = val
            break
    expect(bool(token), "share create returned no token: " + raw)
    code, _, raw = ctx.desktop_req("POST", "shares/" + token,
                                   {"action": "append", "text": "pwned"})
    expect(code in (403, 404, 405), "write via read-only share must fail closed: " + raw)
    code, revoked, raw = ctx.desktop_req("POST", "shares",
                                         {"action": "delete", "id": token})
    expect(code == 200 and revoked != {}, "share revoke failed: " + raw)
    code, _, raw = ctx.desktop_req("GET", "shares/" + token)
    expect(code in (403, 404), "revoked token must fail closed: " + raw)


def s06_a14_core_abuse(ctx):
    token, store_id = _core_creds(ctx)
    code, _, _ = ctx.core_req("GET", "hosting", token="bad-token", store_id=store_id,
                              timeout=30.0)
    expect(code == 401, "bad core token must be 401, got " + str(code))
    for evil_key in ("../../etc/escape", "/abs/path", "a/../../b",
                     "x\0y", "..\\win"):
        code, _, raw = ctx.core_req("POST", "storage", token=token, store_id=store_id,
                                    body={"action": "put", "key": evil_key,
                                          "content": "evil"})
        if _unsupported_core(code, raw):
            raise PlannedGap("M4.5 core storage unshipped")
        expect(code == 400, "traversal key must be 400 (" + evil_key + "): " + raw)
    huge = "y" * (17 * 1024 * 1024)
    code, _, raw = ctx.core_req("POST", "storage", token=token, store_id=store_id,
                                body={"action": "put",
                                      "key": ctx.unique_id("huge_s06") + ".bin",
                                      "content": huge})
    expect(code in (400, 413), "oversize object must be rejected: " + str(code))
    dep_thread = ctx.unique_id("thr_s06_dep14")
    code, deployed, raw = ctx.core_req("POST", "hosting", token=token, store_id=store_id,
                                       body={"action": "deploy", "threadId": dep_thread,
                                             "files": {"index.html": "<h1>hi</h1>"}})
    if _unsupported_core(code, raw):
        raise PlannedGap("M4.5 core hosting unshipped")
    expect(code == 200 and isinstance(deployed, dict), "deploy failed: " + raw)
    expect(deployed.get("public") is not True, "deploy went public unasked: " + raw)
    expect("publicUrl" not in deployed, "deploy leaked publicUrl: " + raw)


def get_manifest():
    bridge = ("bridge_http",)
    return SliceManifest(
        slice_id="S06",
        name="SpacetimeDB Consolidation, Sync and State Machines",
        owner_file="e2e/suite/slices/s06_stdb_sync_state_machines.py",
        domain="Phase-2A SQLite consolidation, SpacetimeDB sync endpoints, WASM state-machine enforcement, restart durability, loopback isolation, and M4.5 multi-device sync conveniences",
        scenarios=(
            ScenarioSpec(
                id="S06-N-01", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "consolidate-to-stdb.sh"),
                title="SQLite consolidation pipeline via consolidate-to-stdb.sh",
                oracle="script reports warningCount 0 with synced 1/2/2/2/1/1/1; idempotent re-run leaves snapshot counts unchanged and thread events at length 2",
                fn=s06_n01_consolidate_script, timeout_s=180.0,
            ),
            ScenarioSpec(
                id="S06-N-02", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "consolidate-to-stdb.sh", "dry-run"),
                title="Consolidate CLI dry run on clean fixture",
                oracle="dry run exits zero with extracted count one per table and help exits zero",
                fn=s06_n02_cli_dry_run,
            ),
            ScenarioSpec(
                id="S06-N-03", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "consolidate-batch"),
                title="Direct consolidate batch sync with idempotent re-run",
                oracle="batch returns consolidationPhase 2A with exact synced counts; second identical POST yields identical synced counts, empty warnings, and unchanged event length",
                fn=s06_n03_consolidate_batch,
            ),
            ScenarioSpec(
                id="S06-N-04", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "snapshot"),
                title="Snapshot Phase-2A contract with environment lifecycle",
                oracle="snapshot returns consolidationPhase 2A, nine integer count keys, and contains freshly synced project, thread, and ready environment rows",
                fn=s06_n04_snapshot,
            ),
            ScenarioSpec(
                id="S06-N-05", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "thread-events"),
                title="Event sync single plus batch with sequence ordering",
                oracle="single and batch posts return synced totals; thread events return sequences 1,2,3 sorted with exact payload round-trip; unknown thread returns empty events",
                fn=s06_n05_event_sync,
            ),
            ScenarioSpec(
                id="S06-N-06", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("ThreadLifecycleState", "WASM-reducers"),
                title="Thread lifecycle legal transitions",
                oracle="active to idle to archived to deleted and pending to error to idle all return 200 with final labels visible in snapshot",
                fn=s06_n06_thread_lifecycle,
            ),
            ScenarioSpec(
                id="S06-N-07", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("EnvironmentLifecycle", "WASM-reducers"),
                title="Environment lifecycle legal transitions",
                oracle="provisioning to ready to parked to tearing down to removed returns 200 with exact path round-trip; ready to failed to removed also returns 200",
                fn=s06_n07_environment_lifecycle,
            ),
            ScenarioSpec(
                id="S06-N-08", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("QueuedMessageState", "WASM-reducers"),
                title="Queued message legal transitions",
                oracle="waiting to claimed to dispatched, waiting to failed to waiting to cancelled, and claimed release back to waiting all return 200",
                fn=s06_n08_queued_lifecycle,
            ),
            ScenarioSpec(
                id="S06-N-09", slice_id="S06", kind="normal",
                feature_status="implemented", targets=bridge,
                inventory_refs=("InteractionState", "CloudCommandState", "WASM-reducers"),
                title="Interaction and cloud command legal transitions",
                oracle="pending fans out to resolved, expired, cancelled; sending reaches applied directly and via accepted; accepted reaches cancelled; all 200",
                fn=s06_n09_interaction_command_lifecycle,
            ),
            ScenarioSpec(
                id="S06-N-10", slice_id="S06", kind="normal",
                feature_status="implemented", targets=("bridge_http", "lxd_server"),
                inventory_refs=("durability", "wasm-republish", "service-restart"),
                title="Durability across WASM republish and service restarts",
                oracle="after in-place spacetime publish plus spacetimedb and bridge restarts, marker project, thread, events, queued message, interaction, and command are byte-identical",
                fn=s06_n10_durability, destructive=True, requires_server_exec=True,
                timeout_s=300.0,
            ),
            ScenarioSpec(
                id="S06-N-11", slice_id="S06", kind="normal",
                feature_status="implemented", targets=("lxd_server",),
                inventory_refs=("ADR-0001", "spacetimedb-loopback", "port-3000"),
                title="SpacetimeDB bound loopback-only on port 3000",
                oracle="the only listener on port 3000 is 127.0.0.1 with no wildcard bind, via ss or proc net tcp",
                fn=s06_n11_stdb_loopback, requires_server_exec=True,
            ),
            ScenarioSpec(
                id="S06-N-12", slice_id="S06", kind="normal",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "hydration"),
                title="M4.5 fresh-device hydration from snapshot plus events",
                oracle="a fresh client with no cache rebuilds project, thread, and payload-exact ordered event stream from snapshot plus thread events",
                fn=s06_n12_hydration,
            ),
            ScenarioSpec(
                id="S06-N-13", slice_id="S06", kind="normal",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "snippets"),
                title="M4.5 desktop snippets CRUD",
                oracle="create returns a stable id; list and get return exact title and content; delete removes the snippet",
                fn=s06_n13_snippets_desktop,
            ),
            ScenarioSpec(
                id="S06-N-14", slice_id="S06", kind="normal",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "shares"),
                title="M4.5 desktop read-only thread shares",
                oracle="create returns a share token flagged read-only; list shows the share; delete revokes it",
                fn=s06_n14_shares_desktop,
            ),
            ScenarioSpec(
                id="S06-N-15", slice_id="S06", kind="normal",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "core-snippets", "hosting", "storage"),
                title="M4.5 core snippets hosting storage private by default",
                oracle="core snippets CRUD round-trips; hosting deploy returns a private URL; storage put and get round-trip; nothing is public by default",
                fn=s06_n15_core_conveniences, timeout_s=240.0,
            ),
            ScenarioSpec(
                id="S06-A-01", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("ThreadLifecycleState", "WASM-reducers"),
                title="Thread illegal transitions and invalid status",
                oracle="deleted to active, idle, archived return 409; unknown status and missing or empty id or projectId return 400; active to archived stays 200",
                fn=s06_a01_thread_illegal,
            ),
            ScenarioSpec(
                id="S06-A-02", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("EnvironmentLifecycle", "WASM-reducers"),
                title="Environment illegal transitions and empty path",
                oracle="ready or parked with empty path and unknown status return 400; removed to ready or parked returns 409; provisioning to ready stays 200",
                fn=s06_a02_environment_illegal,
            ),
            ScenarioSpec(
                id="S06-A-03", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("QueuedMessageState", "WASM-reducers"),
                title="Queued message illegal skips and missing claim token",
                oracle="waiting to dispatched, dispatched to waiting, and claimed to claimed return 409; claimed without claimToken and unknown state return 400",
                fn=s06_a03_queued_illegal,
            ),
            ScenarioSpec(
                id="S06-A-04", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("InteractionState", "WASM-reducers"),
                title="Interaction terminal-state resurrection",
                oracle="resolved to expired or pending, expired to resolved, and cancelled to pending return 409; unknown status and missing id return 400",
                fn=s06_a04_interaction_illegal,
            ),
            ScenarioSpec(
                id="S06-A-05", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("CloudCommandState", "WASM-reducers"),
                title="Cloud command terminal-state resurrection",
                oracle="applied to cancelled or sending and cancelled to applied return 409; unknown kind or state and missing threadId return 400",
                fn=s06_a05_command_illegal,
            ),
            ScenarioSpec(
                id="S06-A-06", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "thread-events"),
                title="Event sync validation and duplicate sequence idempotency",
                oracle="empty threadId or kind returns 400; re-posting a sequence returns 200 without duplicating events and first payload wins",
                fn=s06_a06_event_validation,
            ),
            ScenarioSpec(
                id="S06-A-07", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "injection"),
                title="SQL and SATS injection strings persist safely",
                oracle="quote, semicolon, unicode, and nested-JSON payloads round-trip byte-exact through snapshot and events with no SQL corruption",
                fn=s06_a07_injection,
            ),
            ScenarioSpec(
                id="S06-A-08", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "stdb-auth"),
                title="STDB endpoints reject anonymous and forged credentials",
                oracle="snapshot and sync without credentials or with a forged token return 401",
                fn=s06_a08_stdb_auth,
            ),
            ScenarioSpec(
                id="S06-A-09", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "consolidate-batch"),
                title="Consolidate batch hostile items and empty batch",
                oracle="all-invalid batch yields 200 with zero synced counts and at least seven warnings; empty batch yields zeros with no warnings",
                fn=s06_a09_batch_hostile,
            ),
            ScenarioSpec(
                id="S06-A-10", slice_id="S06", kind="adversarial",
                feature_status="implemented", targets=bridge,
                inventory_refs=("Phase-2A", "consolidate-to-stdb.sh"),
                title="Consolidate CLI hostile fixtures",
                oracle="empty schema dry run exits zero with zeros while missing db, non-sqlite file, and bogus flag exit nonzero",
                fn=s06_a10_cli_hostile,
            ),
            ScenarioSpec(
                id="S06-A-11", slice_id="S06", kind="adversarial",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "hydration"),
                title="M4.5 hydration stale and duplicate sequence handling",
                oracle="duplicate sequences dedupe with first payload winning; stale re-posts never reorder; unknown thread returns empty events",
                fn=s06_a11_hydration_conflicts,
            ),
            ScenarioSpec(
                id="S06-A-12", slice_id="S06", kind="adversarial",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "snippets"),
                title="M4.5 snippets abuse cases",
                oracle="unauthenticated access returns 401; oversize body is rejected; injection content round-trips byte-exact",
                fn=s06_a12_snippets_abuse,
            ),
            ScenarioSpec(
                id="S06-A-13", slice_id="S06", kind="adversarial",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "shares"),
                title="M4.5 share write attempts and revoked tokens",
                oracle="write attempts through a read-only share fail closed; revoked tokens fail closed; anonymous share management returns 401",
                fn=s06_a13_shares_abuse,
            ),
            ScenarioSpec(
                id="S06-A-14", slice_id="S06", kind="adversarial",
                feature_status="planned", targets=bridge,
                inventory_refs=("M4.5", "Issue-27", "hosting", "storage"),
                title="M4.5 hosting storage abuse cases",
                oracle="path traversal returns 400; oversize objects are rejected; deploys stay private without an explicit public flag",
                fn=s06_a14_core_abuse, timeout_s=240.0,
            ),
        ),
    )
