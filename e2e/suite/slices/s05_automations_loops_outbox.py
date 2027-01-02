from __future__ import annotations

import hashlib
import time
from collections.abc import Callable
from datetime import datetime, timedelta, timezone
from typing import Any

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, PreconditionSkip, ScenarioSpec, SliceManifest, expect

SLICE_ID = "S05"
OWNER_FILE = "e2e/suite/slices/s05_automations_loops_outbox.py"
BRIDGE = ("bridge_http",)


def _store_id(thread_id: str) -> str:
    digest = hashlib.sha256(thread_id.encode("utf-8")).hexdigest()
    return "st_" + digest[:16]


def _desk(ctx: SuiteContext, body: dict[str, Any], timeout: float = 60.0) -> tuple[int, Any, str]:
    return ctx.desktop_post("automations", body, timeout=timeout)


def _sandbox(ctx: SuiteContext, body: dict[str, Any], timeout: float = 60.0) -> tuple[int, Any, str]:
    return ctx.desktop_post("sandboxes", body, timeout=timeout)


def _core(
    ctx: SuiteContext,
    token: str,
    store: str,
    body: Any,
    timeout: float = 60.0,
) -> tuple[int, Any, str]:
    return ctx.core_req("POST", "automation", token=token, store_id=store, body=body, timeout=timeout)


def _wake(ctx: SuiteContext, prefix: str) -> tuple[str, str, str]:
    thread = ctx.unique_id(prefix)
    session = ctx.unique_id("cr")
    wake = ctx.ensure_sandbox(thread, session=session)
    token = wake.get("token")
    expect(isinstance(token, str) and len(token) > 0, f"wake {thread} returned no core token: {wake}")
    return thread, session, token


def _track_loop(ctx: SuiteContext, loop_id: str) -> None:
    ctx.register_cleanup(lambda lid=loop_id: _desk(ctx, {"action": "delete", "id": lid}))


def _desk_list(ctx: SuiteContext, extra: dict[str, Any] | None = None) -> list[Any]:
    body: dict[str, Any] = {"action": "list"}
    if extra:
        body.update(extra)
    code, data, raw = _desk(ctx, body)
    expect(
        code == 200 and isinstance(data, dict) and isinstance(data.get("automations"), list),
        f"desktop automations list failed ({code}): {raw}",
    )
    return data["automations"]


def _desk_row(ctx: SuiteContext, loop_id: str) -> dict[str, Any] | None:
    for row in _desk_list(ctx):
        if isinstance(row, dict) and row.get("id") == loop_id:
            return row
    return None


def _desk_ids(ctx: SuiteContext) -> set[str]:
    return {r.get("id") for r in _desk_list(ctx) if isinstance(r, dict)}


def _desk_runs(ctx: SuiteContext, loop_id: str) -> list[Any]:
    code, data, raw = _desk(ctx, {"action": "runs", "id": loop_id})
    expect(
        code == 200 and isinstance(data, dict) and isinstance(data.get("runs"), list),
        f"desktop runs for {loop_id} failed ({code}): {raw}",
    )
    return data["runs"]


def _core_runs(ctx: SuiteContext, token: str, store: str, loop_id: str) -> list[Any]:
    code, data, raw = _core(ctx, token, store, {"action": "runs", "id": loop_id})
    expect(
        code == 200 and isinstance(data, dict) and isinstance(data.get("runs"), list),
        f"core runs for {loop_id} failed ({code}): {raw}",
    )
    return data["runs"]


def _core_list(ctx: SuiteContext, token: str, store: str) -> list[Any]:
    code, data, raw = _core(ctx, token, store, {"action": "list"})
    expect(
        code == 200 and isinstance(data, dict) and isinstance(data.get("automations"), list),
        f"core automation list failed ({code}): {raw}",
    )
    return data["automations"]


def _wait_for(
    timeout_s: float,
    interval_s: float,
    probe: Callable[[], Any],
    done: Callable[[Any], bool],
) -> Any:
    deadline = time.monotonic() + timeout_s
    value = probe()
    while not done(value) and time.monotonic() < deadline:
        time.sleep(interval_s)
        value = probe()
    return value


def _future_iso(offset_secs: int) -> str:
    moment = datetime.now(timezone.utc) + timedelta(seconds=offset_secs)
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def _past_iso(offset_secs: int) -> str:
    moment = datetime.now(timezone.utc) - timedelta(seconds=offset_secs)
    return moment.strftime("%Y-%m-%dT%H:%M:%SZ")


def _threads_set(ctx: SuiteContext) -> set[str]:
    code, data, raw = _sandbox(ctx, {"action": "threads"})
    expect(
        code == 200 and isinstance(data, dict) and isinstance(data.get("threads"), list),
        f"sandbox threads list failed ({code}): {raw}",
    )
    out: set[str] = set()
    for item in data["threads"]:
        if isinstance(item, dict) and isinstance(item.get("thread"), str):
            out.add(item["thread"])
    return out


def _lookup_state(ctx: SuiteContext, thread: str) -> str:
    code, data, raw = _sandbox(ctx, {"action": "lookup", "thread": thread})
    expect(code == 200 and isinstance(data, dict), f"lookup {thread} failed ({code}): {raw}")
    state = data.get("state")
    expect(isinstance(state, str), f"lookup {thread} returned no state: {data}")
    return state


def _n01_desktop_crud(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n01")
    project = ctx.unique_id("proj_s05_n01")
    name = ctx.unique_id("S05 N01 loop")
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": name,
            "thread": thread,
            "project": project,
            "prompt": "s05 n01 tick",
            "schedule": {"delay": "90s"},
        },
    )
    expect(
        code == 200 and isinstance(created, dict) and isinstance(created.get("automation"), dict),
        f"desktop create failed ({code}): {raw}",
    )
    auto = created["automation"]
    loop_id = auto.get("id")
    expect(isinstance(loop_id, str) and loop_id, f"desktop create returned no id: {created}")
    _track_loop(ctx, loop_id)
    expect(auto.get("thread_id") == thread, f"thread echo mismatch: {auto}")
    expect(auto.get("project_id") == project, f"project echo mismatch: {auto}")
    expect(auto.get("enabled") is True, f"new loop not enabled: {auto}")
    expect(auto.get("kind") == "loop", f"new loop kind mismatch: {auto}")
    rows = _desk_list(ctx, {"thread": thread})
    expect(any(r.get("id") == loop_id for r in rows), "thread filter missed the created loop")
    rows = _desk_list(ctx, {"project": project})
    expect(any(r.get("id") == loop_id for r in rows), "project filter missed the created loop")
    rows = _desk_list(ctx, {"thread": "thr_s05_n01_absent"})
    expect(all(r.get("id") != loop_id for r in rows), "thread filter leaked another thread loop")
    code, updated, raw = _desk(
        ctx, {"action": "update", "id": loop_id, "name": name + " v2", "enabled": False}
    )
    expect(
        code == 200 and updated["automation"]["enabled"] is False,
        f"desktop update disable failed ({code}): {raw}",
    )
    expect(updated["automation"]["name"] == name + " v2", f"desktop rename lost: {updated}")
    code, updated, raw = _desk(ctx, {"action": "update", "id": loop_id, "enabled": True})
    expect(
        code == 200 and updated["automation"]["enabled"] is True,
        f"desktop update enable failed ({code}): {raw}",
    )
    code, run_out, raw = _desk(ctx, {"action": "run", "id": loop_id})
    expect(code == 200 and run_out.get("queued") is True, f"desktop run failed ({code}): {raw}")
    runs = _desk_runs(ctx, loop_id)
    expect(len(runs) >= 1, f"desktop run produced no run rows: {runs}")
    code, deleted, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200 and deleted.get("deleted") is True, f"desktop delete failed ({code}): {raw}")
    expect(_desk_row(ctx, loop_id) is None, "deleted loop still listed")


def _n02_settings_templates(ctx: SuiteContext) -> None:
    code, data, raw = ctx.req("GET", "/loops/templates.json")
    expect(code == 200 and isinstance(data, list), f"templates.json failed ({code}): {raw}")
    code, settings, raw = _desk(ctx, {"action": "settings"})
    expect(code == 200 and isinstance(settings, dict), f"settings get failed ({code}): {raw}")
    key = "e2e_probe_" + ctx.run_id
    code, patched, raw = _desk(ctx, {"action": "settings", key: "on"})
    expect(code == 200 and patched.get(key) == "on", f"settings patch failed ({code}): {raw}")
    code, again, raw = _desk(ctx, {"action": "settings"})
    expect(code == 200 and again.get(key) == "on", f"settings patch did not persist: {again}")


def _n03_valid_delays(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n03")
    for delay in ("30s", "5m", "2h"):
        code, created, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 N03 delay"),
                "thread": thread,
                "prompt": "delay probe",
                "schedule": {"delay": delay},
            },
        )
        expect(code == 200, f"delay {delay!r} rejected ({code}): {raw}")
        loop_id = created["automation"]["id"]
        _track_loop(ctx, loop_id)
        expect(created["automation"]["enabled"] is True, f"delay {delay!r} loop not enabled")
        code, deleted, raw = _desk(ctx, {"action": "delete", "id": loop_id})
        expect(code == 200 and deleted.get("deleted") is True, f"delay {delay!r} cleanup failed ({code}): {raw}")


def _n04_at_cron_interval(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n04")
    schedules = [
        {"at": _future_iso(600)},
        {"run_at": _future_iso(900)},
        {"at": int(time.time()) + 1200},
        {"cron": "*/15 * * * *", "timezone": "UTC"},
        {"cron": "0 9 * * 1", "timezone": "America/New_York"},
        {"interval_secs": 3600},
    ]
    for sched in schedules:
        code, created, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 N04 sched"),
                "thread": thread,
                "prompt": "schedule probe",
                "schedule": sched,
            },
        )
        expect(code == 200, f"schedule {sched} rejected ({code}): {raw}")
        loop_id = created["automation"]["id"]
        _track_loop(ctx, loop_id)
        row = _desk_row(ctx, loop_id)
        expect(row is not None and row.get("enabled") is True, f"schedule {sched} loop not active")
        code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
        expect(code == 200, f"schedule {sched} cleanup failed ({code}): {raw}")


def _n05_core_crud(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n05")
    store = _store_id(thread)
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N05 core"),
            "cron": "*/15 * * * *",
            "prompt": "core tick",
        },
    )
    expect(
        code == 200 and created.get("ok") is True and created.get("id"),
        f"core create failed ({code}): {raw}",
    )
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    row = next((r for r in _core_list(ctx, token, store) if r.get("id") == loop_id), None)
    expect(
        row is not None and row.get("enabled") is True and row.get("kind") == "loop",
        f"core list missed enabled loop: {row}",
    )
    code, _, raw = _core(
        ctx, token, store, {"action": "update", "id": loop_id, "name": "renamed", "paused": True}
    )
    expect(code == 200, f"core update failed ({code}): {raw}")
    row = next((r for r in _core_list(ctx, token, store) if r.get("id") == loop_id), None)
    expect(
        row is not None and row.get("enabled") is False and row.get("name") == "renamed",
        f"core update not reflected: {row}",
    )
    code, _, raw = _core(ctx, token, store, {"action": "resume", "id": loop_id})
    expect(code == 200, f"core resume failed ({code}): {raw}")
    row = next((r for r in _core_list(ctx, token, store) if r.get("id") == loop_id), None)
    expect(row is not None and row.get("enabled") is True, "core resume did not re-enable loop")
    code, _, raw = _core(ctx, token, store, {"action": "pause", "id": loop_id})
    expect(code == 200, f"core pause failed ({code}): {raw}")
    row = next((r for r in _core_list(ctx, token, store) if r.get("id") == loop_id), None)
    expect(row is not None and row.get("enabled") is False, "core pause did not disable loop")
    code, _, raw = _core(ctx, token, store, {"action": "resume", "id": loop_id})
    expect(code == 200, f"core second resume failed ({code}): {raw}")
    code, run_out, raw = _core(ctx, token, store, {"action": "run", "id": loop_id})
    expect(code == 200 and run_out.get("queued") is True, f"core run failed ({code}): {raw}")
    runs = _core_runs(ctx, token, store, loop_id)
    expect(len(runs) >= 1, f"core run produced no run rows: {runs}")
    code, reported, raw = _core(
        ctx, token, store, {"action": "report", "loop_id": loop_id, "status": "ok"}
    )
    expect(code == 200 and reported.get("saved") is True, f"core report failed ({code}): {raw}")
    code, deleted, raw = _core(ctx, token, store, {"action": "delete", "id": loop_id})
    expect(code == 200 and deleted.get("ok") is True, f"core delete failed ({code}): {raw}")
    expect(
        all(r.get("id") != loop_id for r in _core_list(ctx, token, store)),
        "deleted automation still listed",
    )


def _n06_native_scheduleat_wake(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n06")
    code, _, raw = _sandbox(ctx, {"action": "stop", "thread": thread})
    expect(code == 200, f"stop sandbox failed ({code}): {raw}")
    stopped = _wait_for(30.0, 1.0, lambda: _lookup_state(ctx, thread), lambda s: s == "asleep")
    expect(stopped == "asleep", f"sandbox never reached asleep after stop: {stopped}")
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N06 native"),
            "thread": thread,
            "prompt": "autonomous tick",
            "enabled": True,
            "schedule": {"interval_secs": 2},
        },
    )
    expect(code == 200, f"native loop create failed ({code}): {raw}")
    loop_id = created["automation"]["id"]
    _track_loop(ctx, loop_id)

    def fired_and_awake() -> tuple[bool, bool]:
        row = _desk_row(ctx, loop_id)
        return (row is not None and row.get("last_run_at") is not None, _lookup_state(ctx, thread) == "awake")

    seen = _wait_for(60.0, 1.0, fired_and_awake, lambda pair: pair[0] and pair[1])
    expect(seen[0], "native ScheduleAt never fired within 60s")
    expect(seen[1], "outbox worker never woke the stopped sandbox within 60s")
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"native loop cleanup failed ({code}): {raw}")


def _n07_oneshot_wake(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n07")
    store = _store_id(thread)
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N07 wake"),
            "delay": "3s",
            "prompt": "wake ping",
        },
    )
    expect(code == 200 and created.get("ok") is True, f"core wake create failed ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    row = _desk_row(ctx, loop_id)
    expect(row is not None and row.get("kind") == "wake", f"delay-only loop kind is not wake: {row}")
    first = _wait_for(
        30.0, 1.0, lambda: _core_runs(ctx, token, store, loop_id), lambda runs: len(runs) >= 1
    )
    expect(len(first) >= 1, "one-shot wake never produced a run")
    time.sleep(8.0)
    again = _core_runs(ctx, token, store, loop_id)
    expect(
        len(again) == 1 and len(first) == 1,
        f"one-shot wake rescheduled: {len(first)} runs then {len(again)}",
    )
    row = _desk_row(ctx, loop_id)
    expect(row is not None and row.get("last_run_at") is not None, "fired wake has no last_run_at")
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"wake cleanup failed ({code}): {raw}")


def _n08_pause_archive(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n08")
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N08 paused"),
            "thread": thread,
            "prompt": "suppressed tick",
            "schedule": {"interval_secs": 3600},
        },
    )
    expect(code == 200, f"pause-probe create failed ({code}): {raw}")
    loop_id = created["automation"]["id"]
    _track_loop(ctx, loop_id)
    code, updated, raw = _desk(ctx, {"action": "update", "id": loop_id, "enabled": False})
    expect(
        code == 200 and updated["automation"]["enabled"] is False,
        f"pause failed ({code}): {raw}",
    )
    code, run_out, raw = _desk(ctx, {"action": "run", "id": loop_id})
    expect(code == 200 and run_out.get("queued") is True, f"run on paused loop failed ({code}): {raw}")
    settled = _wait_for(
        25.0,
        1.0,
        lambda: [r for r in _desk_runs(ctx, loop_id) if r.get("state") != "pending"],
        lambda runs: len(runs) >= 1,
    )
    expect(len(settled) >= 1, "manual run on paused loop never settled")
    expect(
        settled[0].get("state") == "skipped" and settled[0].get("detail") == "loop_paused",
        f"paused loop run not suppressed as loop_paused: {settled[0]}",
    )
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"paused loop cleanup failed ({code}): {raw}")
    thread2 = ctx.unique_id("thr_s05_n08b")
    code, created2, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N08 arch"),
            "thread": thread2,
            "prompt": "archive probe",
            "schedule": {"interval_secs": 3600},
        },
    )
    expect(code == 200, f"archive-probe create failed ({code}): {raw}")
    loop2 = created2["automation"]["id"]
    _track_loop(ctx, loop2)
    code, archived, raw = _desk(ctx, {"action": "archived", "thread": thread2})
    expect(code == 200 and archived.get("ok") is True, f"archived action failed ({code}): {raw}")
    row = _desk_row(ctx, loop2)
    expect(row is not None and row.get("enabled") is False, "archived thread loop still active")
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop2})
    expect(code == 200, f"archived loop cleanup failed ({code}): {raw}")


def _n09_new_thread_spawn(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n09")
    before = _threads_set(ctx)
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N09 new thread"),
            "thread": thread,
            "prompt": "spawn fresh thread per firing",
            "new_thread": True,
            "schedule": {"interval_secs": 2},
        },
    )
    expect(code == 200, f"new_thread loop create failed ({code}): {raw}")
    loop_id = created["automation"]["id"]
    _track_loop(ctx, loop_id)

    def spawned() -> set[str]:
        return _threads_set(ctx) - before - {thread}

    new_threads = _wait_for(45.0, 2.0, spawned, lambda found: len(found) >= 1)
    for tid in sorted(spawned()):
        ctx.register_cleanup(lambda doomed=tid: _sandbox(ctx, {"action": "delete", "thread": doomed}))
    if len(new_threads) == 0:
        raise PlannedGap("M4.5 new_thread: no fresh thread spawned within 45s of recurring firing")
    row = _desk_row(ctx, loop_id)
    expect(row is not None and row.get("last_run_at") is not None, "loop never fired; spawn unattributable")


def _n10_if_changed(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n10")
    store = _store_id(thread)
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N10 if changed"),
            "prompt": "changed probe tick",
            "schedule": {"interval_secs": 2, "if_changed": {"probe": "echo steady"}},
        },
    )
    expect(code == 200 and created.get("ok") is True, f"if_changed loop rejected ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    first = _wait_for(
        30.0, 1.0, lambda: _core_runs(ctx, token, store, loop_id), lambda runs: len(runs) >= 2
    )
    if len(first) < 2:
        raise PlannedGap("M4.5 if_changed: fewer than 2 firings observed; suppression unjudgeable")
    steady = [
        r
        for r in first
        if r.get("state") == "skipped" and "unchanged" in str(r.get("detail", "")).lower()
    ]
    if not steady:
        raise PlannedGap("M4.5 if_changed: unchanged probe output did not suppress a repeat turn")
    code, _, raw = _core(
        ctx,
        token,
        store,
        {"action": "update", "id": loop_id, "schedule": {"if_changed": {"probe": "echo rotated"}}},
    )
    expect(code == 200, f"if_changed probe rotation failed ({code}): {raw}")
    grown = _wait_for(
        30.0,
        1.0,
        lambda: _core_runs(ctx, token, store, loop_id),
        lambda runs: len(runs) > len(first),
    )
    if len(grown) <= len(first):
        raise PlannedGap("M4.5 if_changed: no firing after probe output changed")


def _n11_backoff(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_n11")
    store = _store_id(thread)
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 N11 backoff"),
            "prompt": "backoff tick",
            "schedule": {"interval_secs": 2, "backoff": {"factor": 2}, "max_interval": 30},
        },
    )
    expect(code == 200 and created.get("ok") is True, f"backoff loop rejected ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    row = next((r for r in _core_list(ctx, token, store) if r.get("id") == loop_id), None)
    expect(
        row is not None and row.get("schedule", {}).get("max_interval") == 30,
        f"backoff schedule not persisted: {row}",
    )

    def failures() -> list[Any]:
        return [r for r in _core_runs(ctx, token, store, loop_id) if r.get("state") == "failed"]

    bad = _wait_for(40.0, 2.0, failures, lambda runs: len(runs) >= 2)
    if len(bad) < 2:
        raise PreconditionSkip("fewer than 2 failed runs observed; backoff growth unmeasurable here")
    stamps = sorted(r.get("fired_at_ms", 0) for r in _core_runs(ctx, token, store, loop_id))
    gaps = [b - a for a, b in zip(stamps, stamps[1:]) if b > a]
    if len(gaps) < 2 or not gaps[-1] > gaps[0]:
        raise PlannedGap("M4.5 backoff: consecutive failures did not stretch the firing interval")


def _n12_run_at_update_archive(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n12")
    loop_id = ctx.unique_id("loop_s05_n12")
    _track_loop(ctx, loop_id)
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "id": loop_id,
            "name": ctx.unique_id("S05 N12 once"),
            "thread": thread,
            "run_at": "2031-05-06T07:08:09Z",
            "prompt": "s05 n12 once",
        },
    )
    expect(code == 200, f"create run_at loop failed ({code}): {raw}")
    expect(
        created.get("automation", {}).get("run_at") == "2031-05-06T07:08:09Z",
        f"run_at not echoed: {created}",
    )
    code, _, raw = _desk(ctx, {"action": "update", "id": loop_id, "run_at": "2032-06-07T08:09:10Z"})
    expect(code == 200, f"update run_at failed ({code}): {raw}")
    code, archived, raw = _desk(ctx, {"action": "archived", "thread": thread})
    expect(code == 200 and archived.get("ok") is True, f"archived failed ({code}): {raw}")
    row = _desk_row(ctx, loop_id)
    expect(
        row is not None and row.get("enabled") is False,
        f"archived must pause thread loops: {row}",
    )
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"run_at loop cleanup failed ({code}): {raw}")


def _n13_project_move_stubs(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n13")
    proj_a = ctx.unique_id("proj_s05_n13a")
    proj_b = ctx.unique_id("proj_s05_n13b")
    loop_id = ctx.unique_id("loop_s05_n13")
    _track_loop(ctx, loop_id)
    code, _, raw = _desk(
        ctx,
        {
            "action": "create",
            "id": loop_id,
            "name": ctx.unique_id("S05 N13"),
            "project": proj_a,
            "thread": thread,
            "interval_secs": 120,
            "prompt": "s05 n13",
        },
    )
    expect(code == 200, f"create failed ({code}): {raw}")
    code, moved, raw = _desk(ctx, {"action": "update", "id": loop_id, "project": proj_b})
    expect(code == 200, f"move project failed ({code}): {raw}")
    expect(
        moved.get("automation", {}).get("project_id") == proj_b,
        f"project move not applied: {moved}",
    )
    expect(
        all(r.get("id") != loop_id for r in _desk_list(ctx, {"project": proj_a})),
        "loop leaked in old project",
    )
    expect(
        any(r.get("id") == loop_id for r in _desk_list(ctx, {"project": proj_b})),
        "loop missing from new project",
    )
    code, tokens, raw = _desk(ctx, {"action": "tokens"})
    expect(code == 200 and tokens.get("runs") == [], f"tokens stub shape changed ({code}): {raw}")
    code, history, raw = _desk(ctx, {"action": "history"})
    expect(code == 200 and history.get("history") == [], f"history stub shape changed ({code}): {raw}")
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"project loop cleanup failed ({code}): {raw}")


def _n14_run_queue_lifecycle(ctx: SuiteContext) -> None:
    loop_id = ctx.unique_id("loop_s05_n14")
    _track_loop(ctx, loop_id)
    code, _, raw = _desk(
        ctx,
        {
            "action": "create",
            "id": loop_id,
            "name": ctx.unique_id("S05 N14"),
            "thread": ctx.unique_id("thr_s05_n14"),
            "interval_secs": 120,
            "prompt": "s05 n14",
        },
    )
    expect(code == 200, f"create failed ({code}): {raw}")
    expect(_desk_runs(ctx, loop_id) == [], "fresh loop must have no runs")
    code, run_out, raw = _desk(ctx, {"action": "run", "id": loop_id})
    expect(code == 200, f"run failed ({code}): {raw}")
    expect(run_out.get("queued") is True, f"run must report queued: {run_out}")
    expect(
        run_out.get("automation", {}).get("id") == loop_id,
        f"run must echo automation: {run_out}",
    )
    runs = _desk_runs(ctx, loop_id)
    expect(len(runs) >= 1, f"triggered run missing from runs: {runs}")
    labels = {r.get("state") for r in runs}
    expect(
        labels <= {"pending", "dispatched", "done", "skipped", "failed"},
        f"unknown run state: {labels}",
    )
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"run queue cleanup failed ({code}): {raw}")


def _n15_global_delete_by_id(ctx: SuiteContext) -> None:
    proj = ctx.unique_id("proj_s05_n15")
    lid_a = ctx.unique_id("loop_s05_n15a")
    lid_b = ctx.unique_id("loop_s05_n15b")
    created = [lid_a, lid_b]
    try:
        for lid, tid in ((lid_a, ctx.unique_id("thr_s05_n15a")), (lid_b, ctx.unique_id("thr_s05_n15b"))):
            code, _, raw = _desk(
                ctx,
                {
                    "action": "create",
                    "id": lid,
                    "name": lid,
                    "project": proj,
                    "thread": tid,
                    "interval_secs": 90,
                    "prompt": "s05 n15",
                },
            )
            expect(code == 200, f"create {lid} failed ({code}): {raw}")
        ids = {a.get("id") for a in _desk_list(ctx)}
        expect(lid_a in ids and lid_b in ids, f"loops missing from unfiltered list: {ids}")
        pids = {a.get("id") for a in _desk_list(ctx, {"project": proj})}
        expect(lid_a in pids and lid_b in pids, f"loops missing from project list: {pids}")
        for lid in created:
            code, deleted, raw = _desk(ctx, {"action": "delete", "id": lid})
            expect(
                code == 200 and deleted.get("deleted") is True,
                f"bare-id delete of {lid} failed ({code}): {raw}",
            )
        created.clear()
    finally:
        for lid in created:
            _desk(ctx, {"action": "delete", "id": lid})


def _n16_cross_sandbox_ownership(ctx: SuiteContext) -> None:
    parent = ctx.unique_id("thr_s05_parent_n16")
    owner = ctx.unique_id("thr_s05_owner_n16")
    stranger = ctx.unique_id("thr_s05_stranger_n16")
    ctx.ensure_sandbox(parent, session=ctx.unique_id("cr"))
    owner_wake = ctx.ensure_sandbox(owner, session=ctx.unique_id("cr"), parent=parent)
    stranger_wake = ctx.ensure_sandbox(stranger, session=ctx.unique_id("cr"), parent=parent)
    ctx.register_cleanup(lambda: _sandbox(ctx, {"action": "delete", "thread": stranger}))
    ctx.register_cleanup(lambda: _sandbox(ctx, {"action": "delete", "thread": owner}))
    ctx.register_cleanup(lambda: _sandbox(ctx, {"action": "delete", "thread": parent}))
    owner_token = owner_wake.get("token")
    stranger_token = stranger_wake.get("token")
    expect(isinstance(owner_token, str) and owner_token, f"owner wake has no token: {owner_wake}")
    expect(isinstance(stranger_token, str) and stranger_token, f"stranger wake has no token: {stranger_wake}")
    owner_store = _store_id(owner)
    stranger_store = _store_id(stranger)
    code, owned, raw = _core(
        ctx,
        owner_token,
        owner_store,
        {"action": "create", "name": "Victim N16", "delay": "10m", "prompt": "private wake"},
    )
    expect(code == 200 and owned.get("id"), f"owner create failed ({code}): {raw}")
    victim = owned["id"]
    _track_loop(ctx, victim)
    seen = [a.get("id") for a in _core_list(ctx, stranger_token, stranger_store)]
    expect(victim not in seen, f"stranger list exposes owner automation {victim}: isolation hole")
    code, _, raw = _core(ctx, stranger_token, stranger_store, {"action": "delete", "id": victim})
    expect(code == 403, f"stranger delete of foreign automation must yield 403, got ({code}): {raw}")
    code, _, raw = _core(ctx, owner_token, owner_store, {"action": "delete", "id": victim})
    expect(code == 200, f"owner delete failed ({code}): {raw}")


def _n17_promptless_skip(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_n17")
    ctx.ensure_sandbox(thread, session=ctx.unique_id("cr"))
    code, _, raw = _sandbox(ctx, {"action": "stop", "thread": thread})
    expect(code == 200, f"stop before promptless loop failed ({code}): {raw}")
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": "S05 N17 Promptless",
            "thread": thread,
            "prompt": "",
            "enabled": True,
        },
    )
    expect(code == 200, f"create promptless loop failed ({code}): {raw}")
    loop_id = created["automation"]["id"]
    _track_loop(ctx, loop_id)
    code, _, raw = _desk(ctx, {"action": "run", "id": loop_id})
    expect(code == 200, f"trigger promptless loop failed ({code}): {raw}")
    skipped = _wait_for(
        10.0,
        1.0,
        lambda: _desk_runs(ctx, loop_id),
        lambda runs: any(
            r.get("state") == "skipped" and r.get("detail") == "missing_session_or_prompt"
            for r in runs
        ),
    )
    expect(
        any(
            r.get("state") == "skipped" and r.get("detail") == "missing_session_or_prompt"
            for r in skipped
        ),
        "promptless loop run was not marked skipped(missing_session_or_prompt)",
    )
    expect(
        _lookup_state(ctx, thread) == "asleep",
        "promptless loop woke stopped sandbox",
    )
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"promptless loop cleanup failed ({code}): {raw}")


def _a01_invalid_cron(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_a01")
    before = _desk_ids(ctx)
    bad_crons = (
        "*/15 * * *",
        "1 2 3 4 5 6",
        "61 * * * *",
        "* 25 * * *",
        "* * 32 * *",
        "* * * 13 *",
        "* * * * 8",
        "*/0 * * * *",
        "not-a-cron",
        "",
    )
    for expr in bad_crons:
        code, _, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A01 bad cron"),
                "thread": thread,
                "prompt": "must not persist",
                "schedule": {"cron": expr},
            },
        )
        expect(code == 400, f"cron {expr!r} not rejected ({code}): {raw}")
    expect(_desk_ids(ctx) == before, "invalid cron persisted orphan rows")
    thread2, session2, token2 = _wake(ctx, "thr_s05_a01b")
    store2 = _store_id(thread2)
    for expr in ("not-a-cron", "61 * * * *", "1 2 3"):
        code, _, raw = _core(
            ctx,
            token2,
            store2,
            {"action": "create", "name": ctx.unique_id("S05 A01 core"), "cron": expr, "prompt": "x"},
        )
        expect(code == 400, f"core cron {expr!r} not rejected ({code}): {raw}")


def _a02_invalid_delay(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_a02")
    before = _desk_ids(ctx)
    for delay in ("0s", "0", "-5s", "", "10x", "99999999999999999999999s"):
        code, _, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A02 bad delay"),
                "thread": thread,
                "prompt": "must not persist",
                "schedule": {"delay": delay},
            },
        )
        expect(code == 400, f"delay {delay!r} not rejected ({code}): {raw}")
    code, _, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A02 zero"),
            "thread": thread,
            "prompt": "must not persist",
            "schedule": {"delay": 0},
        },
    )
    expect(code == 400, f"numeric delay 0 not rejected ({code}): {raw}")
    expect(_desk_ids(ctx) == before, "invalid delay persisted orphan rows")
    thread2, session2, token2 = _wake(ctx, "thr_s05_a02b")
    store2 = _store_id(thread2)
    for delay in ("0s", ""):
        code, _, raw = _core(
            ctx,
            token2,
            store2,
            {"action": "create", "name": ctx.unique_id("S05 A02 core"), "delay": delay, "prompt": "x"},
        )
        expect(code == 400, f"core delay {delay!r} not rejected ({code}): {raw}")


def _a03_malformed_iso(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_a03")
    before = _desk_ids(ctx)
    for stamp in ("not-a-time", "2026-13-45T99:99:99Z", "2027-02-30T10:00:00Z", "", "2026-01-01"):
        code, _, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A03 bad at"),
                "thread": thread,
                "prompt": "must not persist",
                "schedule": {"at": stamp},
            },
        )
        expect(code == 400, f"at {stamp!r} not rejected ({code}): {raw}")
    code, _, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A03 bad run_at"),
            "thread": thread,
            "prompt": "must not persist",
            "schedule": {"run_at": "tomorrow-ish"},
        },
    )
    expect(code == 400, f"run_at tomorrow-ish not rejected ({code}): {raw}")
    expect(_desk_ids(ctx) == before, "malformed timestamp persisted orphan rows")
    thread2, session2, token2 = _wake(ctx, "thr_s05_a03b")
    store2 = _store_id(thread2)
    code, _, raw = _core(
        ctx,
        token2,
        store2,
        {"action": "create", "name": ctx.unique_id("S05 A03 core"), "at": "not-a-time", "prompt": "x"},
    )
    expect(code == 400, f"core at not-a-time not rejected ({code}): {raw}")


def _a04_past_at_clamps(ctx: SuiteContext) -> None:
    payloads = ({"at": _past_iso(3600)}, {"run_at": int(time.time()) - 7200})
    for sched in payloads:
        thread = ctx.unique_id("thr_s05_a04")
        code, created, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A04 past"),
                "thread": thread,
                "prompt": "past due tick",
                "schedule": sched,
            },
        )
        expect(code == 200, f"past schedule {sched} must clamp to immediate fire, got ({code}): {raw}")
        loop_id = created["automation"]["id"]
        _track_loop(ctx, loop_id)
        first = _wait_for(25.0, 1.0, lambda: _desk_runs(ctx, loop_id), lambda runs: len(runs) >= 1)
        expect(len(first) >= 1, f"past schedule {sched} never fired")
        time.sleep(8.0)
        again = _desk_runs(ctx, loop_id)
        expect(len(again) == 1, f"past schedule {sched} fired {len(again)} times, want exactly 1")
        code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
        expect(code == 200, f"past-at cleanup failed ({code}): {raw}")


def _a05_timezone_inert(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_a05")
    for zone in ("Mars/Olympus", "..", "UTC ", "x DROP TABLE automation_loop;--"):
        code, created, raw = _desk(
            ctx,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A05 tz"),
                "thread": thread,
                "prompt": "tz probe",
                "schedule": {"cron": "*/20 * * * *", "timezone": zone},
            },
        )
        expect(code in (200, 400), f"timezone {zone!r} broke validation ({code}): {raw}")
        if code != 200:
            continue
        loop_id = created["automation"]["id"]
        _track_loop(ctx, loop_id)
        row = _desk_row(ctx, loop_id)
        expect(
            row is not None and row.get("timezone") == zone,
            f"accepted timezone {zone!r} not round-tripped: {row}",
        )
        expect(row.get("enabled") is True, f"accepted timezone {zone!r} disabled scheduling")
        code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
        expect(code == 200, f"timezone loop cleanup failed ({code}): {raw}")
    rows = _desk_list(ctx)
    expect(isinstance(rows, list), "list broke after timezone fuzz")


def _a06_error_taxonomy(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_a06")
    store = _store_id(thread)
    ghost = "automation_missing_" + ctx.run_id
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A06 loop"),
            "cron": "*/15 * * * *",
            "prompt": "taxonomy probe",
        },
    )
    expect(code == 200 and created.get("id"), f"taxonomy loop create failed ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    code, _, raw = _core(ctx, token, store, {"action": "teleport", "id": loop_id})
    expect(code == 400, f"core unknown action must be 400, got ({code}): {raw}")
    code, _, raw = _core(ctx, token, store, {"action": "teleport", "id": ghost})
    expect(code == 404, f"core unknown action on ghost must be 404, got ({code}): {raw}")
    for action in ("hook", "wait_ci"):
        code, _, raw = _core(ctx, token, store, {"action": action})
        expect(code == 501, f"core {action} must be 501, got ({code}): {raw}")
    code, _, raw = _core(ctx, token, store, {"action": "delete"})
    expect(code == 400, f"core delete without id must be 400, got ({code}): {raw}")
    code, _, raw = _core(ctx, token, store, {})
    expect(code == 400, f"core missing action must be 400, got ({code}): {raw}")
    code, _, raw = _core(ctx, token, store, ["not", "an", "object"])
    expect(code == 400, f"core array body must be 400, got ({code}): {raw}")
    for action in ("delete", "pause", "resume", "run", "runs", "update"):
        code, _, raw = _core(ctx, token, store, {"action": action, "id": ghost})
        expect(code == 404, f"core {action} on ghost must be 404, got ({code}): {raw}")
    code, _, raw = _desk(ctx, {"action": "teleport"})
    expect(code == 400, f"desktop unknown action must be 400, got ({code}): {raw}")
    for action in ("update", "delete", "run", "runs"):
        code, _, raw = _desk(ctx, {"action": action})
        expect(code == 400, f"desktop {action} without id must be 400, got ({code}): {raw}")
    for action in ("update", "run", "runs"):
        code, _, raw = _desk(ctx, {"action": action, "id": ghost})
        expect(code == 404, f"desktop {action} on ghost must be 404, got ({code}): {raw}")
    code, deleted, raw = _desk(ctx, {"action": "delete", "id": ghost})
    expect(
        code == 200 and deleted.get("deleted") is False,
        f"desktop delete ghost must be idempotent 200, got ({code}): {raw}",
    )
    code, _, raw = _core(ctx, token, store, {"action": "delete", "id": loop_id})
    expect(code == 200, f"taxonomy loop cleanup failed ({code}): {raw}")


def _a07_wake_delete_isolation(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_a07")
    store = _store_id(thread)
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A07 recurring"),
            "cron": "*/15 * * * *",
            "prompt": "recurring",
        },
    )
    expect(code == 200 and created.get("id"), f"recurring loop create failed ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    code, _, raw = _core(ctx, token, store, {"action": "delete", "id": loop_id, "kind": "wake"})
    expect(code == 404, f"wake-kind delete of recurring loop must be 404, got ({code}): {raw}")
    expect(_desk_row(ctx, loop_id) is not None, "wake-kind delete removed a recurring loop")
    code, _, raw = _core(ctx, token, store, {"action": "delete", "id": loop_id})
    expect(code == 200, f"plain delete after isolation probe failed ({code}): {raw}")
    expect(_desk_row(ctx, loop_id) is None, "recurring loop survived plain delete")
    core_headers = {"Authorization": "Bearer " + token, "X-Cloudroom-Store": store}
    code, _, raw = ctx.req("POST", "/api/core/automation", headers=core_headers, raw_bytes=b"{not json")
    expect(code != 200, f"core automation accepted invalid JSON with {code}: {raw}")
    desk_headers = ctx.desktop_headers()
    code, _, raw = ctx.req("POST", "/api/desktop/automations", headers=desk_headers, raw_bytes=b"{not json")
    expect(code != 200, f"desktop automations accepted invalid JSON with {code}: {raw}")


def _a08_invalid_cron_update(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("thr_s05_a08")
    loop_id = ctx.unique_id("loop_s05_a08")
    _track_loop(ctx, loop_id)
    code, _, raw = _desk(
        ctx,
        {
            "action": "create",
            "id": loop_id,
            "name": ctx.unique_id("S05 A08"),
            "thread": thread,
            "interval_secs": 60,
            "prompt": "s05 a08",
        },
    )
    expect(code == 200, f"setup loop failed ({code}): {raw}")
    code, _, raw = _desk(ctx, {"action": "update", "id": loop_id, "cron": "garbage cron !!"})
    expect(code == 400, f"update to invalid cron must yield 400, got ({code}): {raw}")
    code, _, raw = _desk(ctx, {"action": "delete", "id": loop_id})
    expect(code == 200, f"invalid-cron loop cleanup failed ({code}): {raw}")


def _a09_new_thread_runaway(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_a09")
    before = _threads_set(ctx)
    code, created, raw = _desk(
        ctx,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A09 runaway"),
            "thread": thread,
            "project": "proj_s05_missing_" + ctx.run_id,
            "prompt": "runaway probe",
            "new_thread": True,
            "schedule": {"interval_secs": 2},
        },
    )
    expect(code == 200, f"runaway-probe create failed ({code}): {raw}")
    loop_id = created["automation"]["id"]
    _track_loop(ctx, loop_id)
    deadline = time.monotonic() + 40.0
    signal = ""
    while time.monotonic() < deadline and not signal:
        for run in _desk_runs(ctx, loop_id):
            detail = str(run.get("detail", ""))
            lowered = detail.lower()
            if run.get("state") in ("failed", "skipped") and (
                "project" in lowered or "new_thread" in lowered
            ):
                signal = str(run.get("state")) + ":" + detail
        spawned_now = _threads_set(ctx) - before - {thread}
        if len(spawned_now) > 20:
            for tid in sorted(spawned_now):
                ctx.register_cleanup(
                    lambda doomed=tid: _sandbox(ctx, {"action": "delete", "thread": doomed})
                )
            raise PlannedGap(
                f"RUNAWAY: missing-project new_thread loop spawned {len(spawned_now)} threads"
            )
        if not signal:
            time.sleep(2.0)
    for tid in sorted(_threads_set(ctx) - before - {thread}):
        ctx.register_cleanup(lambda doomed=tid: _sandbox(ctx, {"action": "delete", "thread": doomed}))
    if not signal:
        raise PlannedGap(
            "M4.5 missing-project guard: no failed or skipped run referenced the missing project in 40s"
        )


def _a10_if_changed_edges(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_a10")
    store = _store_id(thread)
    specs = (
        ("empty", {"probe": "printf ''"}),
        ("huge", {"probe": "head -c 5000000 /dev/urandom | base64"}),
        ("failing", {"probe": "exit 3"}),
    )
    ids: list[tuple[str, str]] = []
    for label, probe in specs:
        code, created, raw = _core(
            ctx,
            token,
            store,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A10 " + label),
                "prompt": "edge probe tick",
                "schedule": {"interval_secs": 2, "if_changed": probe},
            },
        )
        expect(
            code == 200 and created.get("ok") is True and created.get("id"),
            f"if_changed {label} probe rejected at create ({code}): {raw}",
        )
        ids.append((label, created["id"]))
        _track_loop(ctx, created["id"])
    deadline = time.monotonic() + 40.0
    seen: dict[str, list[Any]] = {}
    while time.monotonic() < deadline:
        for label, lid in ids:
            seen[label] = _core_runs(ctx, token, store, lid)
        if all(len(seen[label]) >= 2 for label, _ in ids):
            break
        time.sleep(2.0)
    for label, _ in ids:
        if len(seen.get(label, [])) < 2:
            raise PlannedGap(f"M4.5 if_changed {label}: fewer than 2 firings; edge unjudgeable")
    loud = [
        r
        for r in seen["failing"]
        if r.get("state") in ("failed", "skipped")
        and ("probe" in str(r.get("detail", "")).lower() or "if_changed" in str(r.get("detail", "")).lower())
    ]
    if not loud:
        raise PlannedGap("M4.5 if_changed: nonzero-exit probe produced no probe-attributed failure")
    quiet = [
        r
        for r in seen["empty"]
        if r.get("state") == "skipped" and "unchanged" in str(r.get("detail", "")).lower()
    ]
    if not quiet:
        raise PlannedGap("M4.5 if_changed: empty probe output never produced an unchanged skip")
    for run in seen["huge"]:
        detail = str(run.get("detail", ""))
        if len(detail) > 100000:
            raise PlannedGap(
                f"M4.5 if_changed: huge probe output leaked {len(detail)} chars into run metadata"
            )


def _a11_backoff_rejection(ctx: SuiteContext) -> None:
    thread, session, token = _wake(ctx, "thr_s05_a11")
    store = _store_id(thread)
    bad_schedules = [
        {"interval_secs": 60, "max_interval": 5},
        {"interval_secs": 60, "backoff": {"factor": 0}},
        {"interval_secs": 60, "backoff": {"factor": -2}},
        {"interval_secs": 60, "max_interval": 0},
    ]
    gaps = 0
    for sched in bad_schedules:
        code, data, raw = _core(
            ctx,
            token,
            store,
            {
                "action": "create",
                "name": ctx.unique_id("S05 A11 bad backoff"),
                "prompt": "must not persist",
                "schedule": sched,
            },
        )
        if code == 200 and isinstance(data, dict) and data.get("id"):
            _track_loop(ctx, data["id"])
            _core(ctx, token, store, {"action": "delete", "id": data["id"]})
            gaps += 1
        elif code != 400:
            gaps += 1
    code, created, raw = _core(
        ctx,
        token,
        store,
        {
            "action": "create",
            "name": ctx.unique_id("S05 A11 valid"),
            "prompt": "backoff update probe",
            "schedule": {"interval_secs": 60},
        },
    )
    expect(code == 200 and created.get("id"), f"backoff update-probe create failed ({code}): {raw}")
    loop_id = created["id"]
    _track_loop(ctx, loop_id)
    code, _, raw = _core(
        ctx, token, store, {"action": "update", "id": loop_id, "schedule": {"max_interval": 1}}
    )
    if code != 400:
        gaps += 1
    code, _, raw = _core(ctx, token, store, {"action": "delete", "id": loop_id})
    expect(code == 200, f"backoff update-probe cleanup failed ({code}): {raw}")
    if gaps:
        raise PlannedGap(
            f"M4.5 backoff validation missing: {gaps} degenerate schedules accepted, want strict 400s"
        )


def get_manifest() -> SliceManifest:
    scenarios = (
        ScenarioSpec(
            id="S05-N-01",
            slice_id=SLICE_ID,
            title="Desktop automations full CRUD with filters, run, and runs",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("desktop-automations-crud",),
            oracle="Create echoes thread and project with kind loop; thread and project filters include the row and exclude others; update renames and toggles enabled; run queues; runs returns at least one row; delete removes the row.",
            fn=_n01_desktop_crud,
        ),
        ScenarioSpec(
            id="S05-N-02",
            slice_id=SLICE_ID,
            title="Desktop automation settings round-trip plus loop templates endpoint",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("desktop-automations-settings", "loops-templates",),
            oracle="GET loops templates returns a JSON list; settings get returns an object; a patched namespaced key reads back on the next get.",
            fn=_n02_settings_templates,
        ),
        ScenarioSpec(
            id="S05-N-03",
            slice_id=SLICE_ID,
            title="Valid delay schedules are accepted",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-delay",),
            oracle="Desktop create accepts 30s, 5m, and 2h delays with HTTP 200 and enabled rows; each row deletes cleanly.",
            fn=_n03_valid_delays,
        ),
        ScenarioSpec(
            id="S05-N-04",
            slice_id=SLICE_ID,
            title="Valid at, run_at, cron plus timezone, and interval schedules are accepted",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-at", "loops-schedule-cron", "loops-schedule-interval",),
            oracle="Desktop create accepts ISO at, ISO run_at, numeric epoch at, cron with UTC and named timezones, and interval_secs with HTTP 200 and enabled rows.",
            fn=_n04_at_cron_interval,
        ),
        ScenarioSpec(
            id="S05-N-05",
            slice_id=SLICE_ID,
            title="Core automation full CRUD with pause, resume, run, runs, and report",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("core-automation-crud",),
            oracle="Core create, list, update, pause, resume, run, runs, report, and delete all succeed; pause and resume flip enabled; delete removes the row from list.",
            fn=_n05_core_crud,
        ),
        ScenarioSpec(
            id="S05-N-06",
            slice_id=SLICE_ID,
            title="Native ScheduleAt firing advances last_run_at and wakes a stopped sandbox",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("stdb-scheduleat", "outbox-delivery", "sandbox-wake-on-fire",),
            oracle="After stop reports asleep, a 2s loop sets last_run_at and the sandbox lookup returns awake within 60s with no manual run.",
            fn=_n06_native_scheduleat_wake,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-N-07",
            slice_id=SLICE_ID,
            title="One-shot wake fires exactly once",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("core-wake-oneshot",),
            oracle="A 3s delay-only core loop has kind wake, produces exactly one run within 30s, still shows one run 8s later, and records last_run_at.",
            fn=_n07_oneshot_wake,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S05-N-08",
            slice_id=SLICE_ID,
            title="Paused loops do not fire and archiving a thread pauses its loops",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loop-pause-suppression", "thread-archive-pause",),
            oracle="A manual run on a paused loop settles skipped with detail loop_paused; the archived action flips an active loop on that thread to disabled.",
            fn=_n08_pause_archive,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S05-N-09",
            slice_id=SLICE_ID,
            title="M4.5 new_thread loop spawns a fresh thread per firing",
            kind="normal",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-new-thread",),
            oracle="A 2s loop with new_thread true yields a new thread id in the threads list within 45s while last_run_at advances; otherwise PlannedGap.",
            fn=_n09_new_thread_spawn,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-N-10",
            slice_id=SLICE_ID,
            title="M4.5 if_changed suppresses repeat turns on unchanged probe output",
            kind="normal",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-if-changed",),
            oracle="With a steady probe, at least one of the first runs is skipped with unchanged detail; after rotating the probe, a further run fires; otherwise PlannedGap.",
            fn=_n10_if_changed,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-N-11",
            slice_id=SLICE_ID,
            title="M4.5 backoff stretches the interval across consecutive failures",
            kind="normal",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-backoff",),
            oracle="Backoff schedule persists; given at least 2 failed runs, the last fired gap exceeds the first; fewer failures raise PreconditionSkip; no stretch raises PlannedGap.",
            fn=_n11_backoff,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-N-12",
            slice_id=SLICE_ID,
            title="run_at loop create, update, and archive-pause without sync errors",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-run-at-update", "thread-archive-pause",),
            oracle="Create echoes run_at; update moves run_at with HTTP 200; archived flips the loop to disabled with HTTP 200 on every step.",
            fn=_n12_run_at_update_archive,
        ),
        ScenarioSpec(
            id="S05-N-13",
            slice_id=SLICE_ID,
            title="Loop project move plus tokens and history stub shapes",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("desktop-automations-project-move", "desktop-automations-stubs",),
            oracle="Update moves the loop to the new project; old project list excludes it and new project list includes it; tokens returns empty runs and history returns empty history.",
            fn=_n13_project_move_stubs,
        ),
        ScenarioSpec(
            id="S05-N-14",
            slice_id=SLICE_ID,
            title="Manual run queue lifecycle on a fresh loop",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("desktop-automation-run-queue",),
            oracle="A fresh loop reports no runs; run reports queued true and echoes the automation; runs then holds at least one row with a known state.",
            fn=_n14_run_queue_lifecycle,
        ),
        ScenarioSpec(
            id="S05-N-15",
            slice_id=SLICE_ID,
            title="Unfiltered and project lists plus bare-id global delete",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("desktop-automations-global-delete",),
            oracle="Both loops appear in the unfiltered list and the project list; bare-id delete returns deleted true for each.",
            fn=_n15_global_delete_by_id,
        ),
        ScenarioSpec(
            id="S05-N-16",
            slice_id=SLICE_ID,
            title="Cross-sandbox automation ownership isolation",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("core-automation-ownership",),
            oracle="A foreign sandbox list never shows the owner automation; deleting it from the foreign sandbox yields 403; the owner delete succeeds.",
            fn=_n16_cross_sandbox_ownership,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-N-17",
            slice_id=SLICE_ID,
            title="Promptless loop run skips without waking a stopped sandbox",
            kind="normal",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loop-promptless-skip", "outbox-delivery",),
            oracle="A manual run on a promptless loop settles skipped with detail missing_session_or_prompt and the sandbox stays asleep.",
            fn=_n17_promptless_skip,
        ),
        ScenarioSpec(
            id="S05-A-01",
            slice_id=SLICE_ID,
            title="Invalid cron expressions are strictly rejected without orphans",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-cron-fuzz",),
            oracle="Wrong field counts, out-of-range fields, zero step, garbage, and empty cron all return 400 on desktop and core create; the loop id set is unchanged.",
            fn=_a01_invalid_cron,
        ),
        ScenarioSpec(
            id="S05-A-02",
            slice_id=SLICE_ID,
            title="Invalid delays are strictly rejected without orphans",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-delay-fuzz",),
            oracle="Zero, negative, empty, bad-unit, and overflowing delays plus numeric zero all return 400 on desktop and core create; the loop id set is unchanged.",
            fn=_a02_invalid_delay,
        ),
        ScenarioSpec(
            id="S05-A-03",
            slice_id=SLICE_ID,
            title="Malformed at and run_at timestamps are strictly rejected without orphans",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-at-fuzz",),
            oracle="Garbage, impossible calendar dates, empty, and truncated timestamps return 400 on desktop and core create; the loop id set is unchanged.",
            fn=_a03_malformed_iso,
        ),
        ScenarioSpec(
            id="S05-A-04",
            slice_id=SLICE_ID,
            title="Past at and run_at clamp to a single immediate fire",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-past-at",),
            oracle="Past ISO at and past epoch run_at are accepted, each produces exactly one run within 25s, and a second poll 8s later still shows one run.",
            fn=_a04_past_at_clamps,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-A-05",
            slice_id=SLICE_ID,
            title="Unknown and injected timezone strings stay inert",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-timezone",),
            oracle="Unknown, traversal, padded, and injection timezone values return 200 or 400, never 5xx; accepted rows round-trip the value, stay enabled, and list keeps working.",
            fn=_a05_timezone_inert,
        ),
        ScenarioSpec(
            id="S05-A-06",
            slice_id=SLICE_ID,
            title="Core and desktop automation error taxonomy",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("core-automation-errors", "desktop-automations-errors",),
            oracle="Unknown actions return 400; hook and wait_ci return 501; missing ids and bodies return 400; ghost ids return 404 except idempotent desktop delete which returns deleted false.",
            fn=_a06_error_taxonomy,
        ),
        ScenarioSpec(
            id="S05-A-07",
            slice_id=SLICE_ID,
            title="Wake-kind delete cannot remove a recurring loop; invalid JSON is rejected",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("core-wake-delete-isolation", "automation-invalid-json",),
            oracle="Delete with kind wake on a cron loop returns 404 and the row survives; plain delete then succeeds; raw invalid JSON bodies return non-200 on both APIs.",
            fn=_a07_wake_delete_isolation,
        ),
        ScenarioSpec(
            id="S05-A-08",
            slice_id=SLICE_ID,
            title="Update to an invalid cron is rejected without mutating the loop",
            kind="adversarial",
            feature_status="implemented",
            targets=BRIDGE,
            inventory_refs=("loops-schedule-cron-update",),
            oracle="Updating a live loop to a garbage cron returns 400 and the loop still deletes cleanly.",
            fn=_a08_invalid_cron_update,
        ),
        ScenarioSpec(
            id="S05-A-09",
            slice_id=SLICE_ID,
            title="M4.5 new_thread with a missing project fails loudly and never runs away",
            kind="adversarial",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-new-thread-guard",),
            oracle="Within 40s a run settles failed or skipped with project or new_thread detail; more than 20 spawned threads or no signal raises PlannedGap.",
            fn=_a09_new_thread_runaway,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-A-10",
            slice_id=SLICE_ID,
            title="M4.5 if_changed edge probes have defined behavior",
            kind="adversarial",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-if-changed-edges",),
            oracle="A nonzero-exit probe yields a probe-attributed failure, an empty-output probe yields an unchanged skip, and huge output never lands raw in run detail; otherwise PlannedGap.",
            fn=_a10_if_changed_edges,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S05-A-11",
            slice_id=SLICE_ID,
            title="M4.5 degenerate backoff schedules are strictly rejected",
            kind="adversarial",
            feature_status="planned",
            targets=BRIDGE,
            inventory_refs=("issue-27-m4.5-backoff-validation",),
            oracle="max_interval below the base interval, zero or negative backoff factors, and zero max_interval all return 400 on create and update; any acceptance raises PlannedGap.",
            fn=_a11_backoff_rejection,
            timeout_s=240.0,
        ),
    )
    return SliceManifest(
        slice_id=SLICE_ID,
        name="S05 desktop and core automations, loops, wakes, cron engine, and outbox delivery",
        owner_file=OWNER_FILE,
        domain="Desktop and Core automations CRUD, cron plus delay plus at plus run_at schedule evaluation, native ScheduleAt firing, one-shot wake semantics, loop_run_outbox delivery, pause and archive suppression, promptless loop skip, cross-sandbox automation ownership isolation, and planned M4.5 new_thread plus if_changed plus backoff",
        scenarios=scenarios,
    )
