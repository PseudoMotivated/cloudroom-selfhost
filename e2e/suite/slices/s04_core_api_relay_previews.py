from __future__ import annotations

import gzip
import hashlib
import threading
import time

from e2e.suite.client import NO_SESSION, PARENT_BUSY, PARENT_ON_COMPUTER, SuiteContext
from e2e.suite.icd import PreconditionSkip, ScenarioSpec, SliceManifest, expect

WRITE_RELAY_ACTIONS = ("tell", "stop", "compact", "queue_delete", "queue_clear", "archive")
GATE_DENIED = "Thread access is disabled in settings."
HEX_DIGITS = frozenset("0123456789abcdef")


def _store_id(thread_id: str) -> str:
    digest = hashlib.sha256(thread_id.encode("utf-8")).hexdigest()
    return "st_" + digest[:16]


def _is_launch_id(value: object) -> bool:
    return (
        isinstance(value, str)
        and value.startswith("thr_")
        and len(value) == 20
        and all(c in HEX_DIGITS for c in value[4:])
    )


def _tid(ctx: SuiteContext, tag: str) -> str:
    return "thr_" + ctx.unique_id("s04" + tag)


def _sess(ctx: SuiteContext, tag: str) -> str:
    return "cr_" + ctx.unique_id("s04" + tag)


def _wake(
    ctx: SuiteContext,
    thread: str,
    session: str | None = None,
    parent: str | None = None,
    secrets_list: list | None = None,
    allow_mac: bool | None = None,
    environment_id: str | None = None,
    timeout: float = 180.0,
) -> dict:
    payload: dict = {"action": "wake", "thread": thread}
    if session is not None:
        payload["session"] = session
    if parent is not None:
        payload["parent"] = parent
    if secrets_list is not None:
        payload["secrets"] = secrets_list
    if allow_mac is not None:
        payload["allow_mac"] = allow_mac
    if environment_id is not None:
        payload["environment_id"] = environment_id
    code, view, raw = ctx.desktop_post("sandboxes", payload, use_basic=True, timeout=timeout)
    expect(
        code == 200 and isinstance(view, dict) and view.get("state") == "awake",
        "wake " + thread + " failed (" + str(code) + "): " + raw,
    )
    ctx.register_cleanup(lambda: ctx.delete_sandbox(thread))
    return view


def _lookup(ctx: SuiteContext, thread: str) -> dict:
    code, view, raw = ctx.desktop_post(
        "sandboxes", {"action": "lookup", "thread": thread}, use_basic=True
    )
    expect(code == 200 and isinstance(view, dict), "lookup " + thread + " failed: " + raw)
    return view


def _stop(ctx: SuiteContext, thread: str) -> None:
    code, view, raw = ctx.desktop_post(
        "sandboxes", {"action": "stop", "thread": thread}, use_basic=True
    )
    expect(
        code == 200 and isinstance(view, dict) and view.get("state") == "asleep",
        "stop " + thread + " failed (" + str(code) + "): " + raw,
    )


def _core(
    ctx: SuiteContext,
    method: str,
    op: str,
    token: str,
    store: str,
    body=None,
    raw_bytes: bytes | None = None,
    extra_headers: dict | None = None,
    timeout: float = 60.0,
):
    return ctx.core_req(
        method,
        op,
        token=token,
        store_id=store,
        body=body,
        raw_bytes=raw_bytes,
        extra_headers=extra_headers,
        timeout=timeout,
    )


def _relay(ctx: SuiteContext, token: str, store: str, body: dict, timeout: float = 90.0):
    return _core(ctx, "POST", "relay", token, store, body=body, timeout=timeout)


def _chunk_url(
    ctx: SuiteContext, token: str, store: str, session: str, first: int, last: int
) -> str:
    code, up, raw = _core(
        ctx,
        "POST",
        "uploads",
        token,
        store,
        body={"chunks": [{"session": session, "first": first, "last": last}]},
    )
    expect(
        code == 200 and isinstance(up, dict) and len(up.get("uploads", [])) == 1,
        "uploads failed (" + str(code) + "): " + raw,
    )
    return up["uploads"][0]["url"]


def _put_chunk(ctx: SuiteContext, url: str, payload: bytes, star: bool = True):
    headers = {"Content-Type": "application/gzip"}
    if star:
        headers["If-None-Match"] = "*"
    return ctx.req("PUT", url, headers=headers, raw_bytes=payload)


def _upload_records(
    ctx: SuiteContext,
    token: str,
    store: str,
    session: str,
    first: int,
    last: int,
    records: list,
) -> str:
    url = _chunk_url(ctx, token, store, session, first, last)
    code, _, raw = _put_chunk(ctx, url, ctx.gzip_jsonl(records))
    expect(code == 200, "PUT chunk " + url + " failed (" + str(code) + "): " + raw)
    return url


def _records(
    ctx: SuiteContext, token: str, store: str, session: str, after: int = 0, limit: int = 10
):
    path = "/api/core/records?session=" + session + "&after=" + str(after) + "&limit=" + str(limit)
    return _core(ctx, "GET", path, token, store)


def _set_access(ctx: SuiteContext, level: str) -> None:
    code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": level})
    expect(
        code == 200 and isinstance(data, dict) and data.get("level") == level,
        "thread-access set " + level + " failed (" + str(code) + "): " + raw,
    )


def _seed_core_session(ctx: SuiteContext, sandbox_view: dict, session_id: str) -> None:
    start_id = session_id[3:] if session_id.startswith("cr_") else session_id
    code, started, raw = ctx.core_loopback_req(
        "POST", sandbox_view, "/v1/sessions", body={"request_id": start_id, "harness": "opencode"}
    )
    expect(
        code == 202 and isinstance(started, dict) and started.get("session_id") == session_id,
        "Core session start failed (" + str(code) + "): " + raw,
    )
    deadline = time.monotonic() + 90.0
    receipt: dict = {}
    while True:
        code, receipt, raw = ctx.core_loopback_req(
            "GET", sandbox_view, "/v1/sessions/" + session_id + "/requests/" + start_id
        )
        expect(code == 200, "Core session receipt failed (" + str(code) + "): " + raw)
        if receipt.get("state") != "accepted" or time.monotonic() >= deadline:
            break
        time.sleep(0.5)
    expect(receipt.get("state") == "completed", "Core session did not complete: " + str(receipt))


def _sync_project(ctx: SuiteContext, project_id: str, name: str, repository: str) -> None:
    body = {
        "action": "sync",
        "projects": [
            {
                "project_id": project_id,
                "name": name,
                "repository": repository,
                "folder": project_id,
                "workspace": "ws_" + project_id,
                "default_harness": "codex",
                "default_model": "gpt-6.2-sol",
                "default_reasoning": "medium",
            }
        ],
    }
    code, _, raw = ctx.desktop_post("projects", body, use_basic=True)
    expect(code == 200, "desktop projects sync failed (" + str(code) + "): " + raw)
    ctx.register_cleanup(
        lambda: ctx.desktop_post("projects", {"action": "delete", "project_id": project_id})
    )


def s04_n01_history_upload_decode_dedup_pagination(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "hist")
    session = _sess(ctx, "hist")
    view = _wake(ctx, thread, session=session)
    token = view["token"]
    store = _store_id(thread)
    _upload_records(
        ctx,
        token,
        store,
        session,
        1,
        2,
        [
            {"sequence": 1, "kind": "user_message", "text": "alpha"},
            {"sequence": 2, "kind": "assistant_message", "text": "beta"},
        ],
    )
    _upload_records(
        ctx,
        token,
        store,
        session,
        2,
        3,
        [
            {"sequence": 2, "kind": "assistant_message", "text": "beta-duplicate-should-lose"},
            {"sequence": 3, "kind": "assistant_message", "text": "gamma"},
        ],
    )
    code, recs, raw = _records(ctx, token, store, session, after=0, limit=10)
    expect(code == 200 and isinstance(recs, dict), "records failed (" + str(code) + "): " + raw)
    seqs = [r["sequence"] for r in recs["records"]]
    expect(seqs == [1, 2, 3], "expected sequences [1, 2, 3], got " + str(seqs))
    expect(recs["records"][1]["text"] == "beta", "dedup first-wins broken: " + str(recs))
    expect(recs["more"] is False, "expected more False, got " + str(recs))
    code, page, raw = _records(ctx, token, store, session, after=1, limit=1)
    expect(code == 200, "paged records failed (" + str(code) + "): " + raw)
    expect([r["sequence"] for r in page["records"]] == [2], "after=1 limit=1 wrong: " + str(page))
    expect(page["more"] is True, "expected more True on truncated page: " + str(page))
    code, tail, raw = _records(ctx, token, store, session, after=2, limit=10)
    expect(code == 200, "tail records failed (" + str(code) + "): " + raw)
    expect([r["sequence"] for r in tail["records"]] == [3], "after=2 wrong: " + str(tail))
    expect(tail["more"] is False, "expected more False on tail: " + str(tail))
    code, empty, raw = _records(ctx, token, store, session, after=99, limit=10)
    expect(code == 200, "empty page failed (" + str(code) + "): " + raw)
    expect(empty["records"] == [] and empty["more"] is False, "after=99 wrong: " + str(empty))


def s04_n02_session_continuation_preserves_history(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "cont")
    first = _sess(ctx, "conta")
    second = _sess(ctx, "contb")
    view = _wake(ctx, thread, session=first)
    token = view["token"]
    store = _store_id(thread)
    _upload_records(
        ctx,
        token,
        store,
        first,
        1,
        1,
        [{"sequence": 1, "kind": "user_message", "text": "before-continue"}],
    )
    code, cont, raw = _core(
        ctx, "POST", "thread", token, store, body={"session": first, "continue": {"session": second}}
    )
    expect(
        code == 200 and cont.get("applied") is True,
        "thread continue failed (" + str(code) + "): " + raw,
    )
    code, recs, raw = _records(ctx, token, store, first, after=0, limit=10)
    expect(
        code == 200 and len(recs.get("records", [])) == 1,
        "old session history lost after continue: " + raw,
    )
    code, again, raw = _core(ctx, "POST", "thread", token, store, body={"session": second})
    expect(
        code == 200 and again.get("applied") is True,
        "thread post-continue failed (" + str(code) + "): " + raw,
    )
    code, idem, raw = _core(
        ctx,
        "POST",
        "thread",
        token,
        store,
        body={"session": "cr_bogus_session", "continue": {"session": second}},
    )
    expect(
        code == 200 and idem.get("applied") is True,
        "idempotent re-continue failed (" + str(code) + "): " + raw,
    )


def s04_n03_desktop_records_replay_and_post_delete(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "replay")
    session_a = _sess(ctx, "repa")
    session_b = _sess(ctx, "repb")
    missing = _sess(ctx, "repmiss")
    view = _wake(ctx, thread, session=session_a)
    token = view["token"]
    store = _store_id(thread)
    _upload_records(
        ctx,
        token,
        store,
        session_a,
        1,
        2,
        [
            {"sequence": 1, "kind": "user_message", "text": "one"},
            {"sequence": 2, "kind": "assistant_message", "text": "two"},
        ],
    )
    _upload_records(
        ctx,
        token,
        store,
        session_b,
        1,
        1,
        [{"sequence": 1, "kind": "user_message", "text": "other-session"}],
    )
    code, got_a, raw = ctx.desktop_post(
        "sandboxes",
        {"action": "records", "thread": thread, "session": session_a, "after": 0, "limit": 10},
        use_basic=True,
    )
    expect(code == 200 and len(got_a.get("records", [])) == 2, "desktop replay A failed: " + raw)
    code, got_b, raw = ctx.desktop_post(
        "sandboxes",
        {"action": "records", "thread": thread, "session": session_b, "after": 0, "limit": 10},
        use_basic=True,
    )
    expect(
        code == 200
        and len(got_b.get("records", [])) == 1
        and got_b["records"][0]["text"] == "other-session",
        "desktop cross-session replay failed: " + raw,
    )
    code, got_miss, raw = ctx.desktop_post(
        "sandboxes",
        {"action": "records", "thread": thread, "session": missing, "after": 0, "limit": 10},
        use_basic=True,
    )
    expect(
        code == 200 and got_miss.get("records", []) == [],
        "explicit missing session should replay empty: " + raw,
    )
    code, got_default, raw = ctx.desktop_post(
        "sandboxes", {"action": "records", "thread": thread, "after": 0, "limit": 10}, use_basic=True
    )
    expect(
        code == 200 and len(got_default.get("records", [])) == 2,
        "default-session replay failed: " + raw,
    )
    ctx.delete_sandbox(thread)
    code, after_store, raw = ctx.desktop_post(
        "sandboxes",
        {"action": "records", "store": store, "session": session_a, "after": 0, "limit": 10},
        use_basic=True,
    )
    expect(
        code == 200 and len(after_store.get("records", [])) == 2,
        "post-deletion store replay lost history: " + raw,
    )
    code, after_thread, raw = ctx.desktop_post(
        "sandboxes",
        {"action": "records", "thread": thread, "session": session_a, "after": 0, "limit": 10},
        use_basic=True,
    )
    expect(
        code == 200 and len(after_thread.get("records", [])) == 2,
        "post-deletion thread replay lost history: " + raw,
    )


def s04_n04_desktop_threads_enriched(ctx: SuiteContext) -> None:
    project_id = "proj_" + ctx.unique_id("s04 enrich").replace(" ", "_")
    sender = _tid(ctx, "tenr")
    view = _wake(ctx, sender, session=_sess(ctx, "tenr"))
    token = view["token"]
    store = _store_id(sender)
    _sync_project(ctx, project_id, "S04 Threads Project", "PseudoMotivated/cloudroom-selfhost")
    title = "S04 launched " + ctx.run_id
    code, launched, raw = _core(
        ctx,
        "POST",
        "launch",
        token,
        store,
        body={"request_id": "s04n04", "project": project_id, "title": title, "prompt": "hello", "harness": "opencode"},
        timeout=240.0,
    )
    expect(
        code == 200 and _is_launch_id(launched.get("id")) and launched.get("started") is True,
        "launch for threads enrichment failed (" + str(code) + "): " + raw,
    )
    child = launched["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(child))
    code, page, raw = ctx.desktop_post("sandboxes", {"action": "threads"}, use_basic=True)
    expect(code == 200 and isinstance(page, dict), "desktop threads failed: " + raw)
    rows = {r["thread"]: r for r in page.get("threads", [])}
    expect(child in rows, "launched thread missing from threads: " + str(sorted(rows)))
    row = rows[child]
    expect(row.get("project") == project_id, "threads project wrong: " + str(row))
    expect(row.get("project_name") == "S04 Threads Project", "threads project_name wrong: " + str(row))
    expect(
        row.get("repository") == "PseudoMotivated/cloudroom-selfhost",
        "threads repository wrong: " + str(row),
    )
    expect(row.get("title") == title, "threads title wrong: " + str(row))
    expect(row.get("state") == "open", "threads state wrong: " + str(row))
    expect(sender in rows, "sender missing from threads: " + str(sorted(rows)))
    expect(rows[sender].get("project") == "personal", "plain sandbox threads row wrong: " + str(rows[sender]))


def s04_n05_core_projects_callback(ctx: SuiteContext) -> None:
    project_id = "proj_" + ctx.unique_id("s04 proj").replace(" ", "_")
    sender = _tid(ctx, "cproj")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    _sync_project(ctx, project_id, "S04 Catalog Project", "PseudoMotivated/cloudroom-selfhost")
    code, projs, raw = _core(ctx, "GET", "/api/core/projects?include_personal=1", token, store)
    expect(code == 200 and isinstance(projs, dict), "core projects failed: " + raw)
    matched = [p for p in projs["projects"] if p.get("id") == project_id]
    expect(len(matched) == 1, "synced project missing from core projects: " + str(projs))
    expect(matched[0].get("default_harness") == "codex", "default_harness lost: " + str(matched[0]))
    expect(matched[0].get("default_model") == "gpt-6.2-sol", "default_model lost: " + str(matched[0]))
    expect(
        matched[0].get("default_reasoning") == "medium", "default_reasoning lost: " + str(matched[0])
    )
    expect(
        any(p.get("id") == "personal" for p in projs["projects"]),
        "include_personal=1 must list personal: " + str(projs),
    )
    code, bare, raw = _core(ctx, "GET", "/api/core/projects", token, store)
    expect(code == 200, "core projects bare failed: " + raw)
    expect(
        all(p.get("id") != "personal" for p in bare["projects"]),
        "personal must be excluded without flag: " + str(bare),
    )
    expect(any(p.get("id") == project_id for p in bare["projects"]), "synced project missing: " + str(bare))
    code, off, raw = _core(ctx, "GET", "/api/core/projects?include_personal=0", token, store)
    expect(code == 200, "core projects flag 0 failed: " + raw)
    expect(
        all(p.get("id") != "personal" for p in off["projects"]),
        "include_personal=0 must exclude personal: " + str(off),
    )
    code, _, raw = ctx.desktop_post(
        "projects",
        {
            "action": "upsert",
            "project": {
                "project_id": project_id,
                "name": "S04 Single Project",
                "repository": "PseudoMotivated/cloudroom-selfhost",
                "folder": project_id,
                "workspace": "ws_s04_single",
                "default_harness": "opencode",
                "default_model": "m1",
                "default_reasoning": "low",
            },
        },
        use_basic=True,
    )
    expect(code == 200, "desktop upsert failed: " + raw)
    code, projs2, raw = _core(ctx, "GET", "/api/core/projects?include_personal=1", token, store)
    rematched = [p for p in projs2.get("projects", []) if p.get("id") == project_id]
    expect(
        len(rematched) == 1 and rematched[0].get("default_harness") == "opencode",
        "upserted project missing: " + raw,
    )


def s04_n06_core_threads_search_archived(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "cthr")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    code, found, raw = _core(ctx, "GET", "/api/core/threads?search=" + sender, token, store)
    expect(code == 200 and isinstance(found, dict), "core threads search failed: " + raw)
    expect(
        any(t.get("id") == sender for t in found["threads"]),
        "search by thread id missed sender: " + str(found),
    )
    expect(found.get("more") is False, "threads more flag wrong: " + str(found))
    code, none, raw = _core(
        ctx, "GET", "/api/core/threads?search=s04definitelynothere", token, store
    )
    expect(code == 200 and none.get("threads") == [], "absent search must be empty: " + raw)
    code, plain, raw = _core(ctx, "GET", "/api/core/threads", token, store)
    expect(code == 200, "core threads plain failed: " + raw)
    code, arch, raw = _core(ctx, "GET", "/api/core/threads?archived=1", token, store)
    expect(code == 200, "core threads archived failed: " + raw)
    plain_ids = {t.get("id") for t in plain["threads"]}
    arch_ids = {t.get("id") for t in arch["threads"]}
    expect(plain_ids <= arch_ids, "archived=1 must be a superset of the default listing")


def s04_n07_core_chat_and_children(ctx: SuiteContext) -> None:
    parent = _tid(ctx, "chatp")
    child = _tid(ctx, "chatc")
    session_p = _sess(ctx, "chatp")
    session_c = _sess(ctx, "chatc")
    pview = _wake(ctx, parent, session=session_p)
    cview = _wake(ctx, child, session=session_c, parent=parent)
    ptoken = pview["token"]
    pstore = _store_id(parent)
    ctoken = cview["token"]
    cstore = _store_id(child)
    _upload_records(
        ctx,
        ctoken,
        cstore,
        session_c,
        1,
        2,
        [
            {"sequence": 1, "kind": "user_message", "text": "one"},
            {"sequence": 2, "kind": "assistant_message", "text": "two"},
        ],
    )
    code, selfread, raw = _core(ctx, "GET", "/api/core/chat?after=0&limit=10", ctoken, cstore)
    expect(code == 200 and isinstance(selfread, dict), "core chat self-read failed: " + raw)
    expect(selfread.get("id") == child, "chat self id wrong: " + str(selfread))
    expect(len(selfread.get("records", [])) == 2, "chat self records wrong: " + str(selfread))
    expect(selfread.get("reply") == "two", "chat reply extraction wrong: " + str(selfread))
    expect(selfread.get("more") is False, "chat more flag wrong: " + str(selfread))
    code, pread, raw = _core(
        ctx, "GET", "/api/core/chat?thread=" + child + "&after=0&limit=10", ptoken, pstore
    )
    expect(code == 200, "parent reading child chat failed (" + str(code) + "): " + raw)
    expect(len(pread.get("records", [])) == 2, "parent child-chat records wrong: " + str(pread))
    code, kids, raw = _core(ctx, "GET", "/api/core/children", ptoken, pstore)
    expect(code == 200 and isinstance(kids, dict), "core children failed: " + raw)
    expect(kids.get("thread") == parent, "children thread echo wrong: " + str(kids))
    match = [c for c in kids["children"] if c.get("id") == child]
    expect(len(match) == 1, "child missing from core children: " + str(kids))
    expect(match[0].get("parent") == parent, "children parent link wrong: " + str(match[0]))
    expect(
        match[0].get("state") in ("running", "stopped"),
        "children state must be a real sandbox state: " + str(match[0]),
    )
    code, dkids, raw = ctx.desktop_post(
        "sandboxes", {"action": "children", "thread": parent}, use_basic=True
    )
    expect(code == 200, "desktop children failed: " + raw)
    dmatch = [c for c in dkids["children"] if c.get("thread") == child]
    expect(len(dmatch) == 1, "child missing from desktop children: " + str(dkids))
    expect(
        dmatch[0].get("storeId") == cstore,
        "observed storeId must equal derived store id: " + str(dmatch[0]),
    )
    expect(dmatch[0].get("session") == session_c, "desktop children session wrong: " + str(dmatch[0]))
    expect(dmatch[0].get("parent") == parent, "desktop children parent wrong: " + str(dmatch[0]))


def s04_n08_core_usage_unlimited(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "usage")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    code, usage, raw = _core(ctx, "GET", "/api/core/usage", token, store)
    expect(code == 200 and isinstance(usage, dict), "core usage failed: " + raw)
    expect(usage.get("plan") == "self-hosted", "usage plan wrong: " + str(usage))
    expect(usage.get("credits_limit") == 999999, "usage credits_limit wrong: " + str(usage))
    expect(usage.get("threads_left") == 999999, "usage threads_left wrong: " + str(usage))
    expect(usage.get("call_eligible") is True, "usage call_eligible wrong: " + str(usage))


def s04_n09_launch_idempotent_propagate(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "launch")
    view = _wake(ctx, sender, session=_sess(ctx, "launch"))
    token = view["token"]
    store = _store_id(sender)
    first_body = {
        "request_id": "s04n09a",
        "title": "S04 launch A",
        "prompt": "do work",
        "harness": "opencode",
        "secrets": ["GH_TOKEN"],
        "allow_mac": False,
    }
    code, first, raw = _core(ctx, "POST", "launch", token, store, body=first_body, timeout=240.0)
    expect(
        code == 200 and _is_launch_id(first.get("id")) and first.get("started") is True,
        "launch create failed (" + str(code) + "): " + raw,
    )
    one = first["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(one))
    code, repeat, raw = _core(
        ctx,
        "POST",
        "launch",
        token,
        store,
        body={"request_id": "s04n09a", "title": "S04 launch A renamed"},
        timeout=240.0,
    )
    expect(
        code == 200 and repeat.get("id") == one and repeat.get("started") is True,
        "launch request_id must be idempotent (" + str(code) + "): " + raw,
    )
    def_proj = "proj_" + ctx.unique_id("s04def").replace(" ", "_")
    ctx.desktop_post(
        "projects",
        {"action": "sync", "projects": [{"id": def_proj, "name": "S04 Default Harness", "default_harness": "opencode"}]},
        use_basic=True,
    )
    code, second, raw = _core(
        ctx, "POST", "launch", token, store, body={"request_id": "s04n09b", "project": def_proj}, timeout=240.0
    )
    expect(
        code == 200 and _is_launch_id(second.get("id")) and second.get("id") != one,
        "distinct request_id must spawn distinctly (" + str(code) + "): " + raw,
    )
    two = second["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(two))
    expect(two != one, "default-harness launch id collided with explicit launch")
    code, reach, raw = ctx.desktop_post(
        "sandboxes", {"action": "secrets", "thread": one}, use_basic=True
    )
    expect(code == 200 and isinstance(reach, dict), "launched secrets lookup failed: " + raw)
    expect(reach.get("found") is True, "launched sandbox must be found: " + str(reach))
    expect(reach.get("keys") == ["GH_TOKEN"], "launch secrets not propagated: " + str(reach))
    expect(reach.get("allow_mac") is False, "launch allow_mac not propagated: " + str(reach))
    expect(reach.get("mac_jobs") is False, "launch mac_jobs wrong: " + str(reach))


def s04_n10_child_linkage_project_inheritance(ctx: SuiteContext) -> None:
    project_id = "proj_" + ctx.unique_id("s04 inherit").replace(" ", "_")
    sender = _tid(ctx, "ancestor")
    view = _wake(ctx, sender, session=_sess(ctx, "ancestor"))
    token = view["token"]
    store = _store_id(sender)
    _sync_project(ctx, project_id, "S04 Inherit Project", "PseudoMotivated/cloudroom-selfhost")
    code, launched, raw = _core(
        ctx,
        "POST",
        "launch",
        token,
        store,
        body={"request_id": "s04n10p", "project": project_id, "title": "S04 heir parent", "harness": "opencode"},
        timeout=240.0,
    )
    expect(
        code == 200 and _is_launch_id(launched.get("id")),
        "heir parent launch failed (" + str(code) + "): " + raw,
    )
    heir = launched["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(heir))
    heir_view = _lookup(ctx, heir)
    expect(heir_view.get("state") == "awake", "heir parent not awake: " + str(heir_view))
    heir_token = heir_view["token"]
    heir_store = _store_id(heir)
    code, born, raw = _core(
        ctx,
        "POST",
        "child",
        heir_token,
        heir_store,
        body={"request_id": "s04n10c", "title": "S04 heir child", "prompt": "help", "harness": "opencode"},
        timeout=240.0,
    )
    expect(
        code == 200 and _is_launch_id(born.get("id")) and born.get("started") is True,
        "child create failed (" + str(code) + "): " + raw,
    )
    kid = born["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(kid))
    code, threads, raw = _core(ctx, "GET", "/api/core/threads?search=" + kid, token, store)
    expect(code == 200, "threads lookup for heir child failed: " + raw)
    rows = [t for t in threads["threads"] if t.get("id") == kid]
    expect(len(rows) == 1, "heir child thread row missing: " + str(threads))
    expect(rows[0].get("project") == project_id, "child must inherit parent project: " + str(rows[0]))
    expect(rows[0].get("parent") == heir, "child row parent link wrong: " + str(rows[0]))
    expect(rows[0].get("title") == "S04 heir child", "child row title wrong: " + str(rows[0]))
    code, kids, raw = _core(ctx, "GET", "/api/core/children", heir_token, heir_store)
    expect(code == 200, "heir children failed: " + raw)
    expect(
        any(c.get("id") == kid and c.get("title") == "S04 heir child" for c in kids["children"]),
        "heir child missing from enriched children: " + str(kids),
    )


def s04_n11_relay_pin_and_woken_core_verdicts(ctx: SuiteContext) -> None:
    parent = _tid(ctx, "relayp")
    child = _tid(ctx, "relayc")
    session_p = _sess(ctx, "relayp")
    session_c = _sess(ctx, "relayc")
    _wake(ctx, parent, session=session_p)
    cview = _wake(ctx, child, session=session_c, parent=parent)
    ctoken = cview["token"]
    cstore = _store_id(child)
    _stop(ctx, parent)
    code, pinned, raw = _relay(
        ctx, ctoken, cstore, {"action": "pin", "thread": parent, "request_id": "s04n11pin"}
    )
    expect(
        code == 200 and pinned.get("pinned") is True and pinned.get("id") == parent,
        "pin relay failed (" + str(code) + "): " + raw,
    )
    expect(_lookup(ctx, parent).get("state") == "asleep", "pin must not wake a stopped target")
    code, missing, raw = _relay(
        ctx,
        ctoken,
        cstore,
        {
            "action": "tell",
            "thread": parent,
            "parent": True,
            "text": "hello before Core session",
            "request_id": "s04n11miss",
        },
    )
    expect(
        code == 404 and missing == {"error": "Unknown session"},
        "tell must pass Core unknown session through verbatim (" + str(code) + "): " + raw,
    )
    pview = _lookup(ctx, parent)
    expect(pview.get("state") == "awake", "missing-session tell must wake the target")
    _seed_core_session(ctx, pview, session_p)
    code, paused, raw = _relay(
        ctx, ctoken, cstore, {"action": "stop", "parent": True, "request_id": "s04n11stop"}
    )
    expect(
        code == 200 and paused.get("id") == session_p and paused.get("state") == "accepted",
        "stop relay to live Core failed (" + str(code) + "): " + raw,
    )
    _stop(ctx, parent)
    code, delivered, raw = _relay(
        ctx,
        ctoken,
        cstore,
        {
            "action": "tell",
            "thread": parent,
            "parent": True,
            "text": "hello paused queue",
            "request_id": "s04n11tell",
        },
    )
    expect(
        code == 200
        and delivered.get("id") == session_p
        and delivered.get("state") == "accepted"
        and delivered.get("paused") is True,
        "woken Core must accept tell into paused queue (" + str(code) + "): " + raw,
    )
    expect(_lookup(ctx, parent).get("state") == "awake", "accepted tell must wake the target")


def s04_n12_relay_report_to_parent(ctx: SuiteContext) -> None:
    parent = _tid(ctx, "reportp")
    child = _tid(ctx, "reportc")
    _wake(ctx, parent, session=_sess(ctx, "reportp"))
    cview = _wake(ctx, child, session=_sess(ctx, "reportc"), parent=parent)
    ctoken = cview["token"]
    cstore = _store_id(child)
    _stop(ctx, parent)
    code, first, raw = _relay(
        ctx,
        ctoken,
        cstore,
        {
            "action": "report",
            "parent": True,
            "request_id": "s04n12a",
            "title": "done",
            "state": "completed",
            "reply": "all good",
        },
    )
    expect(
        code not in (401, 403, 409, 410),
        "report to own parent must be forwarded, not gated (" + str(code) + "): " + raw,
    )
    if code == 404:
        expect(first == {"error": "Unknown session"}, "report 404 must be Core verbatim: " + raw)
    expect(_lookup(ctx, parent).get("state") == "awake", "forwarded report must wake the target")
    code, second, raw = _relay(
        ctx,
        ctoken,
        cstore,
        {"action": "report", "thread": parent, "request_id": "s04n12b", "state": "completed"},
    )
    expect(
        code not in (401, 403, 409, 410),
        "explicit-thread report to parent must be forwarded (" + str(code) + "): " + raw,
    )
    if code == 404:
        expect(second == {"error": "Unknown session"}, "report 404 must be Core verbatim: " + raw)


def s04_n13_diagnostics_and_report_valid(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "diag")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    code, saved, raw = _core(
        ctx, "POST", "diagnostics", token, store, body=[{"k": "a"}, {"k": "b"}]
    )
    expect(code == 200 and saved.get("saved") == 2, "diagnostics save failed: " + raw)
    code, saved0, raw = _core(ctx, "POST", "diagnostics", token, store, body=[])
    expect(code == 200 and saved0.get("saved") == 0, "empty diagnostics failed: " + raw)
    code, sent, raw = _core(
        ctx, "POST", "report", token, store, body={"title": "t", "state": "ok"}
    )
    expect(code == 200 and sent.get("sent") is True, "report send failed: " + raw)


def s04_n14_previews_lifecycle(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "preview")
    _wake(ctx, thread, session=_sess(ctx, "preview"))
    code, reg, raw = ctx.desktop_post(
        "previews",
        {"action": "register", "thread": thread, "port": 8321, "name": "web"},
        use_basic=True,
    )
    expect(
        code == 200 and isinstance(reg.get("preview"), dict) and reg["preview"].get("id"),
        "M3.2 preview register must return a preview record (" + str(code) + "): " + raw,
    )
    preview_id = reg["preview"]["id"]
    expect(reg["preview"].get("thread") == thread, "preview thread echo wrong: " + str(reg))
    expect(reg["preview"].get("port") == 8321, "preview port echo wrong: " + str(reg))
    code, listed, raw = ctx.desktop_post(
        "previews", {"action": "list", "thread": thread}, use_basic=True
    )
    expect(
        code == 200 and any(p.get("id") == preview_id for p in listed.get("previews", [])),
        "M3.2 preview list must contain the registration (" + str(code) + "): " + raw,
    )
    code, torn, raw = ctx.desktop_post(
        "previews", {"action": "teardown", "thread": thread, "id": preview_id}, use_basic=True
    )
    expect(
        code == 200 and torn.get("removed") is True,
        "M3.2 preview teardown must remove (" + str(code) + "): " + raw,
    )
    code, relisted, raw = ctx.desktop_post(
        "previews", {"action": "list", "thread": thread}, use_basic=True
    )
    expect(
        code == 200 and all(p.get("id") != preview_id for p in relisted.get("previews", [])),
        "torn-down preview must be absent from list: " + raw,
    )


def s04_n15_mac_workstation_dispatch(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "macdispatch")
    view = _wake(ctx, thread, session=_sess(ctx, "macdispatch"), allow_mac=True)
    token = view["token"]
    store = _store_id(thread)
    code, reach, raw = ctx.desktop_post(
        "sandboxes", {"action": "secrets", "thread": thread}, use_basic=True
    )
    expect(code == 200 and reach.get("allow_mac") is True, "dispatch needs allow_mac: " + raw)
    code, dispatched, raw = _core(
        ctx,
        "POST",
        "mac",
        token,
        store,
        body={"request_id": "s04n15a", "task": "build", "command": "make all"},
    )
    expect(
        code == 200 and isinstance(dispatched, dict) and dispatched.get("id"),
        "M3.2 mac dispatch must queue workstation work (" + str(code) + "): " + raw,
    )


def s04_n16_restricted_child_delegation(ctx: SuiteContext) -> None:
    parent = _tid(ctx, "restp")
    pview = _wake(
        ctx,
        parent,
        session=_sess(ctx, "restp"),
        secrets_list=["E2E_KEY_A", "E2E_KEY_B"],
        allow_mac=False,
    )
    pstore = _store_id(parent)
    code, reach, raw = ctx.desktop_post(
        "sandboxes", {"action": "secrets", "thread": parent}, use_basic=True
    )
    expect(code == 200 and isinstance(reach, dict), "restricted reach lookup failed: " + raw)
    expect(
        reach.get("keys") == ["E2E_KEY_A", "E2E_KEY_B"] and reach.get("allow_mac") is False,
        "restricted parent reach mismatch: " + str(reach),
    )
    code, _, raw = _core(
        ctx,
        "POST",
        "child",
        pview["token"],
        pstore,
        body={"request_id": "s04n16esc", "environment_id": "env_other", "harness": "opencode"},
        timeout=120.0,
    )
    expect(code == 400, "restricted parent environment_id change must be 400, got (" + str(code) + "): " + raw)
    code, born, raw = _core(
        ctx,
        "POST",
        "child",
        pview["token"],
        pstore,
        body={
            "request_id": "s04n16kid",
            "secrets": ["E2E_KEY_B", "E2E_KEY_C"],
            "allow_mac": True,
            "harness": "opencode",
        },
        timeout=120.0,
    )
    expect(
        code == 200 and _is_launch_id(born.get("id")) and born.get("started") is True,
        "restricted child launch failed (" + str(code) + "): " + raw,
    )
    kid = born["id"]
    ctx.register_cleanup(lambda: ctx.delete_sandbox(kid))
    code, kreach, raw = ctx.desktop_post(
        "sandboxes", {"action": "secrets", "thread": kid}, use_basic=True
    )
    expect(code == 200 and isinstance(kreach, dict), "child reach lookup failed: " + raw)
    expect(
        kreach.get("keys") == ["E2E_KEY_B"] and kreach.get("allow_mac") is False,
        "child must intersect secrets and keep allow_mac false: " + str(kreach),
    )
    sandbox_name = ctx.sandbox_name_for_thread(kid)
    expect(
        ctx.sandbox_read_file(sandbox_name, "/home/cloudroom-agent/.pi/agent/auth.json") is None,
        "restricted child received pi credentials",
    )


def s04_n17_relay_routing_fields_stripped(ctx: SuiteContext) -> None:
    target = _tid(ctx, "stript")
    _wake(ctx, target, session=_sess(ctx, "stript"))
    sender = _tid(ctx, "strips")
    sview = _wake(ctx, sender, session=_sess(ctx, "strips"))
    stoken = sview["token"]
    sstore = _store_id(sender)
    code, data, raw = _relay(
        ctx,
        stoken,
        sstore,
        {
            "action": "tell",
            "thread": target,
            "label": "s04-strip",
            "background": False,
            "text": "strip probe",
            "request_id": "s04n17a",
        },
    )
    expect(
        code == 404 and data == {"error": "Unknown session"},
        "routing fields must be stripped so Core answers verbatim (" + str(code) + "): " + raw,
    )


def s04_a01_history_path_traversal(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "trav")
    session = _sess(ctx, "trav")
    view = _wake(ctx, thread, session=session)
    token = view["token"]
    store = _store_id(thread)
    blob = ctx.gzip_jsonl([{"sequence": 1, "kind": "user_message", "text": "x"}])
    base = ctx.server_url + "/files/" + store + "/" + session
    bad_names = [
        "nope.txt",
        "00000000000000000005-00000000000000000003.jsonl.gz",
        "1-2.jsonl",
        ".jsonl.gz",
    ]
    for name in bad_names:
        code, _, raw = _put_chunk(ctx, base + "/" + name, blob)
        expect(code == 400, "invalid chunk name " + name + " must be 400, got " + str(code) + ": " + raw)
    code, data, raw = _put_chunk(
        ctx, ctx.server_url + "/files/st_ffffffffffffffff/" + session + "/" + "0" * 20 + "-" + "1" * 20 + ".jsonl.gz", blob
    )
    expect(
        code == 404 and data.get("error") == "Unknown store.",
        "unknown store must be 404 Unknown store (" + str(code) + "): " + raw,
    )
    traversals = [
        base + "/../evil.jsonl.gz",
        base + "/..%2f..%2fevil.jsonl.gz",
        base + "/%2e%2e%2f" + session + "%2f" + "0" * 20 + "-" + "1" * 20 + ".jsonl.gz",
        ctx.server_url + "/files/../" + store + "/" + session + "/" + "0" * 20 + "-" + "1" * 20 + ".jsonl.gz",
        ctx.server_url + "/files/" + store + "/../" + session + "/" + "0" * 20 + "-" + "1" * 20 + ".jsonl.gz",
    ]
    for url in traversals:
        code, _, raw = _put_chunk(ctx, url, blob)
        expect(code in (400, 404), "traversal PUT must fail closed, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req("GET", base + "/" + "0" * 20 + "-" + "1" * 20 + ".jsonl.gz")
    expect(code == 405, "GET on chunk URL must be 405, got " + str(code) + ": " + raw)
    code, recs, raw = _records(ctx, token, store, session, after=0, limit=10)
    expect(code == 200 and recs.get("records") == [], "traversal must leave no records: " + raw)


def s04_a02_history_corrupt_gzip_dup_reject(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "corrupt")
    bad_gzip = _sess(ctx, "corrgz")
    bad_jsonl = _sess(ctx, "corrjl")
    dup = _sess(ctx, "corrdup")
    view = _wake(ctx, thread, session=bad_gzip)
    token = view["token"]
    store = _store_id(thread)
    gz_url = _chunk_url(ctx, token, store, bad_gzip, 1, 1)
    code, _, raw = _put_chunk(ctx, gz_url, b"this is not gzip at all")
    expect(code == 200, "raw PUT of corrupt bytes must store (" + str(code) + "): " + raw)
    code, decoded, raw = _records(ctx, token, store, bad_gzip, after=0, limit=10)
    expect(code == 500, "corrupt gzip must fail records with 500, got " + str(code) + ": " + raw)
    expect("gunzip" in decoded.get("error", ""), "corrupt gzip error must name gunzip: " + str(decoded))
    jl_url = _chunk_url(ctx, token, store, bad_jsonl, 1, 1)
    code, _, raw = _put_chunk(ctx, jl_url, gzip.compress(b"this is not json\n"))
    expect(code == 200, "raw PUT of bad JSONL must store (" + str(code) + "): " + raw)
    code, decoded, raw = _records(ctx, token, store, bad_jsonl, after=0, limit=10)
    expect(code == 500, "bad JSONL must fail records with 500, got " + str(code) + ": " + raw)
    expect("JSONL" in decoded.get("error", ""), "bad JSONL error must name JSONL: " + str(decoded))
    dup_url = _chunk_url(ctx, token, store, dup, 1, 1)
    blob = ctx.gzip_jsonl([{"sequence": 1, "kind": "user_message", "text": "v1"}])
    code, _, raw = _put_chunk(ctx, dup_url, blob)
    expect(code == 200, "first PUT must store (" + str(code) + "): " + raw)
    code, _, raw = _put_chunk(ctx, dup_url, blob)
    expect(code == 412, "duplicate PUT with If-None-Match star must be 412, got " + str(code) + ": " + raw)
    code, _, raw = _put_chunk(
        ctx, dup_url, ctx.gzip_jsonl([{"sequence": 1, "kind": "user_message", "text": "v2"}]), star=False
    )
    expect(code == 200, "overwrite without star must upsert (" + str(code) + "): " + raw)
    code, recs, raw = _records(ctx, token, store, dup, after=0, limit=10)
    expect(
        code == 200 and recs["records"][0]["text"] == "v2",
        "overwrite must replace the chunk: " + raw,
    )


def s04_a03_records_uploads_bad_shapes(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "badshape")
    session = _sess(ctx, "badshape")
    view = _wake(ctx, thread, session=session)
    token = view["token"]
    store = _store_id(thread)
    code, data, raw = _core(ctx, "GET", "/api/core/records?after=0&limit=10", token, store)
    expect(code == 400 and data.get("error") == "Invalid session.", "missing session must be 400: " + raw)
    code, data, raw = _core(
        ctx, "GET", "/api/core/records?session=" + session + "&after=abc&limit=10", token, store
    )
    expect(
        code == 400 and data.get("error") == "Invalid pagination parameters.",
        "bad after must be 400: " + raw,
    )
    code, data, raw = _core(
        ctx, "GET", "/api/core/records?session=" + session + "&after=0&limit=0", token, store
    )
    expect(
        code == 400 and data.get("error") == "Invalid pagination parameters.",
        "limit 0 must be 400: " + raw,
    )
    code, data, raw = _core(ctx, "POST", "uploads", token, store, body={})
    expect(
        code == 400 and data.get("error") == "Invalid chunks payload.",
        "uploads without chunks must be 400: " + raw,
    )
    code, _, raw = _core(ctx, "POST", "uploads", token, store, body={"chunks": "nope"})
    expect(code == 400, "uploads with non-array chunks must be 400: " + raw)
    code, data, raw = _core(
        ctx,
        "POST",
        "uploads",
        token,
        store,
        body={"chunks": [{"session": session, "first": 5, "last": 3}]},
    )
    expect(
        code == 400 and data.get("error") == "Invalid chunk descriptor.",
        "last below first must be 400: " + raw,
    )
    code, _, raw = _core(
        ctx,
        "POST",
        "uploads",
        token,
        store,
        body={"chunks": [{"session": "../evil", "first": 1, "last": 1}]},
    )
    expect(code == 400, "uploads with bad session must be 400: " + raw)
    code, _, raw = _core(
        ctx, "GET", "/api/core/records?session=" + session + "&after=0&limit=10", token, "st_ffffffffffffffff"
    )
    expect(code == 401, "valid token with wrong store must be 401, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req(
        "GET",
        "/api/core/records?session=" + session + "&after=0&limit=10",
        headers={"Authorization": "Bearer " + token},
    )
    expect(code == 401, "missing store header must be 401, got " + str(code) + ": " + raw)


def s04_a04_thread_continuation_mismatch(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "mismatch")
    session = _sess(ctx, "mismatch")
    view = _wake(ctx, thread, session=session)
    token = view["token"]
    store = _store_id(thread)
    code, data, raw = _core(ctx, "POST", "thread", token, store, body={"session": "cr_wrong_session"})
    expect(
        code == 409 and data.get("error") == "This session is not the thread's.",
        "wrong session must be 409 (" + str(code) + "): " + raw,
    )
    code, data, raw = _core(ctx, "POST", "thread", token, store, body={})
    expect(
        code == 400 and data.get("error") == "Invalid thread payload.",
        "missing session must be 400: " + raw,
    )
    code, _, raw = _core(ctx, "POST", "thread", token, store, body=[])
    expect(code == 400, "non-object thread payload must be 400: " + raw)


def s04_a05_core_auth_and_chat_enforcement(ctx: SuiteContext) -> None:
    parent = _tid(ctx, "authp")
    child = _tid(ctx, "authc")
    stranger = _tid(ctx, "auths")
    pview = _wake(ctx, parent, session=_sess(ctx, "authp"))
    cview = _wake(ctx, child, session=_sess(ctx, "authc"), parent=parent)
    sview = _wake(ctx, stranger, session=_sess(ctx, "auths"))
    ptoken = pview["token"]
    pstore = _store_id(parent)
    ctoken = cview["token"]
    cstore = _store_id(child)
    stoken = sview["token"]
    sstore = _store_id(stranger)
    code, _, raw = _core(ctx, "GET", "/api/core/children", "0" * 64, cstore)
    expect(code == 401, "bad core token must be 401, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req("GET", "/api/core/usage")
    expect(code == 401, "missing core auth must be 401, got " + str(code) + ": " + raw)
    code, data, raw = _core(ctx, "GET", "/api/core/chat?thread=" + parent, ctoken, cstore)
    expect(
        code == 403 and data.get("error") == "Forbidden.",
        "child reading parent chat must be 403 (" + str(code) + "): " + raw,
    )
    code, _, raw = _core(ctx, "GET", "/api/core/chat?thread=" + parent, stoken, sstore)
    expect(code == 403, "stranger reading parent chat must be 403: " + raw)
    code, _, raw = _core(ctx, "GET", "/api/core/chat?thread=" + child, stoken, sstore)
    expect(code == 403, "stranger reading child chat must be 403: " + raw)
    code, data, raw = _core(
        ctx, "GET", "/api/core/chat?thread=thr_s04_nonexistent_zzz", ptoken, pstore
    )
    expect(
        code == 404 and data.get("error") == "Unknown thread.",
        "unknown chat thread must be 404 (" + str(code) + "): " + raw,
    )


def s04_a06_unauthenticated_history_put_rejected(ctx: SuiteContext) -> None:
    thread = _tid(ctx, "noauth")
    session = _sess(ctx, "noauth")
    view = _wake(ctx, thread, session=session)
    token = view["token"]
    store = _store_id(thread)
    signed_url = _chunk_url(ctx, token, store, session, 1, 1)
    unsigned_url = signed_url.split("?", 1)[0]
    tampered_url = unsigned_url + "?sig=" + ("0" * 64)
    blob = ctx.gzip_jsonl([{"sequence": 1, "kind": "user_message", "text": "s04a06"}])
    naked = {"If-None-Match": "*", "Content-Type": "application/gzip"}
    code, _, raw = ctx.req("PUT", unsigned_url, headers=naked, raw_bytes=blob)
    expect(code in (401, 403), "unsigned history PUT must be 401 or 403, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req("PUT", tampered_url, headers=naked, raw_bytes=blob)
    expect(code in (401, 403), "tampered sig history PUT must be 401 or 403, got " + str(code) + ": " + raw)
    bad_bearer = {**naked, "Authorization": "Bearer wrong-core-token"}
    code, _, raw = ctx.req("PUT", unsigned_url, headers=bad_bearer, raw_bytes=blob)
    expect(code in (401, 403), "wrong bearer history PUT must be 401 or 403, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req("PUT", signed_url, headers=naked, raw_bytes=blob)
    expect(code == 200, "valid presigned history PUT must succeed, got " + str(code) + ": " + raw)


def s04_a07_launch_child_relay_bad_shapes(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "shapes")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    code, data, raw = _core(ctx, "POST", "launch", token, store, body={})
    expect(
        code == 400 and data.get("error") == "Missing request_id.",
        "launch without request_id must be 400: " + raw,
    )
    code, _, raw = _core(ctx, "POST", "launch", token, store, body=[])
    expect(code == 400, "non-object launch payload must be 400: " + raw)
    code, _, raw = _core(ctx, "POST", "child", token, store, body={})
    expect(code == 400, "child without request_id must be 400: " + raw)
    code, _, raw = _core(ctx, "POST", "child", token, store, body={"request_id": "   "})
    expect(code == 400, "blank child request_id must be 400: " + raw)
    code, data, raw = _relay(ctx, token, store, {"action": "teleport", "request_id": "s04a07a"})
    expect(
        code == 400 and data.get("error") == "Unknown relay action.",
        "unknown relay action must be 400: " + raw,
    )
    code, data, raw = _relay(ctx, token, store, {"action": "tell"})
    expect(
        code == 400 and data.get("error") == "Missing action or request_id.",
        "relay without request_id must be 400: " + raw,
    )
    code, data, raw = _core(ctx, "POST", "relay", token, store, body=[])
    expect(
        code == 400 and data.get("error") == "Invalid relay payload.",
        "non-object relay payload must be 400: " + raw,
    )
    code, data, raw = _relay(ctx, token, store, {"action": "tell", "request_id": "s04a07b"})
    expect(
        code == 410 and data.get("error") == "Not delivered: target thread has no sandbox.",
        "targetless tell must be 410 (" + str(code) + "): " + raw,
    )


def s04_a08_relay_gone_and_no_session(ctx: SuiteContext) -> None:
    ctx.bootstrap_handoff()
    orphan_parent = _tid(ctx, "ghostparent")
    orphan = _tid(ctx, "orphan")
    oview = _wake(ctx, orphan, session=_sess(ctx, "orphan"), parent=orphan_parent)
    otoken = oview["token"]
    ostore = _store_id(orphan)
    code, gone, raw = _relay(
        ctx,
        otoken,
        ostore,
        {"action": "tell", "thread": "parent", "parent": True, "request_id": "s04a08a", "text": "ping"},
    )
    expect(
        code == 410 and gone.get("error") == PARENT_ON_COMPUTER,
        "tell to parent on computer must be 410 (" + str(code) + "): " + raw,
    )
    sender = _tid(ctx, "nosess")
    sview = _wake(ctx, sender, session=_sess(ctx, "nosess"))
    stoken = sview["token"]
    sstore = _store_id(sender)
    target = _tid(ctx, "nosesst")
    target_session = _sess(ctx, "nosesst")
    ctx.register_cleanup(lambda: ctx.delete_sandbox(target))
    wake_outcome: dict = {}

    def do_wake() -> None:
        try:
            wcode, wview, wraw = ctx.desktop_post(
                "sandboxes",
                {"action": "wake", "thread": target, "session": target_session},
                use_basic=True,
                timeout=240.0,
            )
            wake_outcome["code"] = wcode
            wake_outcome["view"] = wview
            wake_outcome["raw"] = wraw
        except Exception as err:
            wake_outcome["error"] = str(err)

    worker = threading.Thread(target=do_wake, daemon=True)
    worker.start()
    observed: str | None = None
    attempt = 0
    deadline = time.monotonic() + 170.0
    while worker.is_alive() and time.monotonic() < deadline:
        attempt += 1
        code, data, raw = _relay(
            ctx,
            stoken,
            sstore,
            {"action": "tell", "thread": target, "request_id": "s04a08race" + str(attempt), "text": "probe"},
            timeout=30.0,
        )
        if code == 409 and isinstance(data, dict) and data.get("error") == NO_SESSION:
            observed = raw
            break
        time.sleep(0.05)
    worker.join(timeout=120.0)
    expect("error" not in wake_outcome, "background wake crashed: " + str(wake_outcome))
    if observed is None:
        raise PreconditionSkip(
            "provisioning window missed after " + str(attempt) + " relay probes; 409 needs a mid-provision target"
        )


def s04_a09_relay_busy_verbatim(ctx: SuiteContext) -> None:
    expect(
        PARENT_BUSY == "The other thread's Cloudroom is busy or updating. Try again shortly.",
        "PARENT_BUSY must stay verbatim with upstream relay.rs",
    )
    expect(
        PARENT_ON_COMPUTER.startswith("Not delivered: your parent runs on the user's computer"),
        "PARENT_ON_COMPUTER must stay verbatim with upstream relay.rs",
    )
    expect(
        NO_SESSION == "It has no agent session yet: its setup is still running, or it failed.",
        "NO_SESSION must stay verbatim with upstream session.rs",
    )
    parent = _tid(ctx, "busyp")
    child = _tid(ctx, "busyc")
    session_p = _sess(ctx, "busyp")
    pview = _wake(ctx, parent, session=session_p)
    cview = _wake(ctx, child, session=_sess(ctx, "busyc"), parent=parent)
    ctoken = cview["token"]
    cstore = _store_id(child)
    _seed_core_session(ctx, pview, session_p)
    for attempt in ("s04a09a", "s04a09b", "s04a09c"):
        code, data, raw = _relay(
            ctx,
            ctoken,
            cstore,
            {"action": "tell", "thread": parent, "parent": True, "request_id": attempt, "text": "busy probe"},
        )
        if code == 200:
            continue
        expect(
            code != 409 or data.get("error") == PARENT_BUSY,
            "busy relay must carry verbatim PARENT_BUSY (" + str(code) + "): " + raw,
        )


def s04_a10_relay_access_level_matrix(ctx: SuiteContext) -> None:
    frac_a = _tid(ctx, "matrixa")
    frac_b = _tid(ctx, "matrixb")
    parent = _tid(ctx, "matrixp")
    child = _tid(ctx, "matrixc")
    aview = _wake(ctx, frac_a, session=_sess(ctx, "matrixa"))
    _wake(ctx, frac_b, session=_sess(ctx, "matrixb"))
    _wake(ctx, parent, session=_sess(ctx, "matrixp"))
    cview = _wake(ctx, child, session=_sess(ctx, "matrixc"), parent=parent)
    atoken = aview["token"]
    astore = _store_id(frac_a)
    ctoken = cview["token"]
    cstore = _store_id(child)
    ctx.register_cleanup(lambda: ctx.desktop_post("thread-access", {"action": "set", "level": "full"}))
    _set_access(ctx, "read")
    code, level, raw = ctx.desktop_post("thread-access", {"action": "get"})
    expect(code == 200 and level.get("level") == "read", "access level get must echo read: " + raw)
    for action in WRITE_RELAY_ACTIONS:
        code, denied, raw = _relay(
            ctx,
            atoken,
            astore,
            {"action": action, "thread": frac_b, "request_id": "s04a10r" + action},
        )
        expect(
            code == 403 and denied.get("error") == GATE_DENIED,
            "read must block write relay " + action + " (" + str(code) + "): " + raw,
        )
    code, listed, raw = _relay(
        ctx, atoken, astore, {"action": "queue_list", "thread": frac_b, "request_id": "s04a10ql"}
    )
    expect(code != 403, "read must allow queue_list across threads (" + str(code) + "): " + raw)
    if code == 404:
        expect(listed == {"error": "Unknown session"}, "queue_list 404 must be Core verbatim: " + raw)
    code, bypass, raw = _relay(
        ctx, ctoken, cstore, {"action": "tell", "thread": parent, "request_id": "s04a10pc", "text": "hi"}
    )
    expect(
        code == 404 and bypass == {"error": "Unknown session"},
        "read must allow parent-child tell past the gate (" + str(code) + "): " + raw,
    )
    _set_access(ctx, "off")
    code, denied, raw = _relay(
        ctx, atoken, astore, {"action": "tell", "thread": frac_b, "request_id": "s04a10o1", "text": "x"}
    )
    expect(code == 403 and denied.get("error") == GATE_DENIED, "off must block tell: " + raw)
    code, _, raw = _relay(
        ctx, atoken, astore, {"action": "queue_list", "thread": frac_b, "request_id": "s04a10o2"}
    )
    expect(code == 403, "off must block even queue_list: " + raw)
    code, _, raw = _relay(
        ctx, atoken, astore, {"action": "pin", "thread": frac_b, "request_id": "s04a10o3"}
    )
    expect(code == 403, "off must block cross-thread pin: " + raw)
    code, selfpin, raw = _relay(
        ctx, atoken, astore, {"action": "pin", "thread": frac_a, "request_id": "s04a10self"}
    )
    expect(
        code == 200 and selfpin.get("pinned") is True,
        "off must still allow self pin (" + str(code) + "): " + raw,
    )
    code, reported, raw = _relay(
        ctx,
        ctoken,
        cstore,
        {"action": "report", "parent": True, "request_id": "s04a10rep", "state": "completed"},
    )
    expect(code != 403, "off must still allow report to own parent (" + str(code) + "): " + raw)
    if code == 404:
        expect(reported == {"error": "Unknown session"}, "report 404 must be Core verbatim: " + raw)
    for level_name in ("children", "project", "godmode"):
        code, _, raw = ctx.desktop_post(
            "thread-access", {"action": "set", "level": level_name}
        )
        expect(code == 400, "access level " + level_name + " must be rejected 400: " + raw)
    _set_access(ctx, "full")


def s04_a11_diagnostics_report_bad_shapes(ctx: SuiteContext) -> None:
    sender = _tid(ctx, "diagbad")
    view = _wake(ctx, sender)
    token = view["token"]
    store = _store_id(sender)
    code, data, raw = _core(ctx, "POST", "diagnostics", token, store, body={"k": 1})
    expect(
        code == 400 and data.get("error") == "Expected a JSON array of diagnostics.",
        "non-array diagnostics must be 400: " + raw,
    )
    code, _, raw = _core(ctx, "POST", "diagnostics", token, store, body="nope")
    expect(code == 400, "string diagnostics must be 400: " + raw)
    code, data, raw = _core(ctx, "POST", "report", token, store, body=[1])
    expect(
        code == 400 and data.get("error") == "Invalid report payload.",
        "non-object report must be 400: " + raw,
    )
    code, _, raw = _core(ctx, "POST", "report", token, store, body="nope")
    expect(code == 400, "string report must be 400: " + raw)
    code, _, raw = _core(ctx, "POST", "report", token, store, body=None)
    expect(code == 400, "empty report must be 400: " + raw)
    code, _, raw = ctx.req("POST", "/api/core/diagnostics", body=[{"k": 1}])
    expect(code == 401, "unauth diagnostics must be 401, got " + str(code) + ": " + raw)
    code, _, raw = ctx.req("POST", "/api/core/report", body={"state": "x"})
    expect(code == 401, "unauth report must be 401, got " + str(code) + ": " + raw)


def s04_a12_file_method_status_matrix(ctx: SuiteContext) -> None:
    probe_store = "st_probe_" + ctx.run_id
    probe_session = "cr_probe_" + ctx.run_id
    code, _, raw = ctx.req(
        "PUT",
        "/files/" + probe_store + "/" + probe_session + "/badname.txt",
        headers={"Content-Type": "application/gzip"},
        raw_bytes=b"bogus",
    )
    expect(code == 400, "PUT invalid chunk filename must return 400: " + raw)
    code, _, raw = ctx.req(
        "PUT",
        "/files/st_missing_" + ctx.run_id + "/cr_missing_" + ctx.run_id + "/00000000000000000001-00000000000000000001.jsonl.gz",
        headers={"If-None-Match": "*", "Content-Type": "application/gzip"},
        raw_bytes=b"bogus",
    )
    expect(code == 404, "PUT unknown store must return 404: " + raw)
    code, _, raw = ctx.req(
        "POST",
        "/files/" + probe_store + "/" + probe_session + "/00000000000000000001-00000000000000000001.jsonl.gz",
        headers={"Content-Type": "application/gzip"},
        raw_bytes=b"bogus",
    )
    expect(code == 405, "non-PUT file method must return 405: " + raw)


def s04_a13_previews_hijack(ctx: SuiteContext) -> None:
    owner = _tid(ctx, "prevown")
    rival = _tid(ctx, "prevrival")
    _wake(ctx, owner, session=_sess(ctx, "prevown"))
    _wake(ctx, rival, session=_sess(ctx, "prevrival"))
    code, _, raw = ctx.req(
        "POST", "/api/desktop/previews", body={"action": "register", "thread": owner, "port": 8322}
    )
    expect(code == 401, "unauthenticated preview register must be 401, got " + str(code) + ": " + raw)
    code, reg, raw = ctx.desktop_post(
        "previews", {"action": "register", "thread": owner, "port": 8322}, use_basic=True
    )
    expect(
        code == 200 and isinstance(reg.get("preview"), dict),
        "M3.2 preview register must succeed first (" + str(code) + "): " + raw,
    )
    preview_id = reg["preview"]["id"]
    code, _, raw = ctx.desktop_post(
        "previews", {"action": "teardown", "thread": rival, "id": preview_id}, use_basic=True
    )
    expect(code == 403, "cross-thread preview teardown must be 403, got " + str(code) + ": " + raw)
    code, _, raw = ctx.desktop_post(
        "previews", {"action": "register", "thread": rival, "port": 22}, use_basic=True
    )
    expect(code in (400, 403), "privileged host-port preview must be refused, got " + str(code) + ": " + raw)
    code, _, raw = ctx.desktop_post(
        "previews", {"action": "teardown", "thread": owner, "id": preview_id}, use_basic=True
    )
    expect(code == 200, "owner preview teardown must succeed: " + raw)


def s04_a14_mac_fail_closed(ctx: SuiteContext) -> None:
    locked = _tid(ctx, "maclocked")
    lview = _wake(ctx, locked, session=_sess(ctx, "maclocked"), allow_mac=False)
    code, refused, raw = _core(
        ctx,
        "POST",
        "mac",
        lview["token"],
        _store_id(locked),
        body={"request_id": "s04a14a", "task": "build"},
    )
    expect(
        code == 403,
        "M3.2 mac with allow_mac false must be 403, got (" + str(code) + "): " + raw,
    )
    expect(isinstance(refused, dict), "mac refusal must be a JSON error: " + raw)
    restricted = _tid(ctx, "macrestr")
    rview = _wake(
        ctx, restricted, session=_sess(ctx, "macrestr"), environment_id="env_s04_restricted"
    )
    code, _, raw = _core(
        ctx,
        "POST",
        "mac",
        rview["token"],
        _store_id(restricted),
        body={"request_id": "s04a14b", "task": "build"},
    )
    expect(code == 403, "M3.2 mac in restricted environment must be 403, got (" + str(code) + "): " + raw)


def get_manifest() -> SliceManifest:
    scenarios = (
        ScenarioSpec(
            id="S04-N-01",
            slice_id="S04",
            title="History chunk upload, gzip decode, first-wins dedup, pagination",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/uploads", "core-api/history/records"),
            oracle="Two overlapping gzip JSONL chunks decode to sequences [1,2,3] with first-wins text beta; after and limit paginate with exact more flags.",
            fn=s04_n01_history_upload_decode_dedup_pagination,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-02",
            slice_id="S04",
            title="Session continuation preserves old history and re-continues idempotently",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/thread",),
            oracle="Continue to a new session applies; the old session still reads its record; the new session is accepted; repeating the same continue target applies idempotently.",
            fn=s04_n02_session_continuation_preserves_history,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-03",
            slice_id="S04",
            title="Desktop records replay across sessions and after deletion",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("desktop/sandboxes/records", "core-api/history/replay"),
            oracle="Explicit sessions replay their own chunks, missing sessions replay empty, and both store-keyed and thread-keyed replay survive sandbox deletion.",
            fn=s04_n03_desktop_records_replay_and_post_delete,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-04",
            slice_id="S04",
            title="Desktop threads listing enriched from project catalog",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("desktop/sandboxes/threads", "desktop/projects/sync"),
            oracle="A launched thread appears with catalog project, project name, repository, title, and open state; a plain sandbox appears under personal.",
            fn=s04_n04_desktop_threads_enriched,
            timeout_s=300.0,
        ),
        ScenarioSpec(
            id="S04-N-05",
            slice_id="S04",
            title="Core projects callback with personal flag plus desktop upsert",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/query/projects", "desktop/projects/sync"),
            oracle="A synced project with harness, model, and reasoning defaults is visible to Core; personal appears only with include_personal enabled; an upserted project keeps its harness.",
            fn=s04_n05_core_projects_callback,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-06",
            slice_id="S04",
            title="Core threads search and archived superset",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/query/threads",),
            oracle="Search by thread id finds the sandbox, absent search is empty, more is false, and archived equals a superset of the default listing.",
            fn=s04_n06_core_threads_search_archived,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-07",
            slice_id="S04",
            title="Core chat self-read, parent-reads-child, enriched children",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/query/chat", "core-api/query/children"),
            oracle="Self chat returns both records with extracted reply; parent reads child chat; children carry parent link plus a real sandbox state; observed storeId pins derivation.",
            fn=s04_n07_core_chat_and_children,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S04-N-08",
            slice_id="S04",
            title="Core usage reports unlimited self-hosted plan",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/query/usage",),
            oracle="Usage returns plan self-hosted with credits_limit and threads_left 999999 and call_eligible true.",
            fn=s04_n08_core_usage_unlimited,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-N-09",
            slice_id="S04",
            title="Launch with explicit and default harness plus idempotent reach propagation",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/launch", "desktop/sandboxes/secrets"),
            oracle="Explicit-harness launch returns thr plus 16 hex with started true; the same request_id returns the same id; a harness-free launch spawns distinctly; secrets and allow_mac propagate.",
            fn=s04_n09_launch_idempotent_propagate,
            timeout_s=420.0,
        ),
        ScenarioSpec(
            id="S04-N-10",
            slice_id="S04",
            title="Child linkage with parent project inheritance",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/launch/child", "core-api/query/threads"),
            oracle="A child of a launched thread inherits its project id, links its parent, keeps its title, and appears in enriched children.",
            fn=s04_n10_child_linkage_project_inheritance,
            timeout_s=420.0,
        ),
        ScenarioSpec(
            id="S04-N-11",
            slice_id="S04",
            title="Relay pin without wake plus woken-Core verbatim verdicts",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http", "core_loopback"),
            inventory_refs=("core-api/relay/pin", "core-api/relay/forward", "core/sessions"),
            oracle="Pin returns pinned without waking; tell without a Core session passes 404 Unknown session verbatim and wakes; stop is accepted; tell into the paused queue is accepted with paused true.",
            fn=s04_n11_relay_pin_and_woken_core_verdicts,
            requires_server_exec=True,
            timeout_s=420.0,
        ),
        ScenarioSpec(
            id="S04-N-12",
            slice_id="S04",
            title="Relay report from child to parent is forwarded",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/relay/report",),
            oracle="Report via parent flag and via explicit thread is forwarded past the gate, wakes a stopped parent, and any 404 is the Core verbatim body.",
            fn=s04_n12_relay_report_to_parent,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S04-N-13",
            slice_id="S04",
            title="Diagnostics array save and report object send",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/diagnostics", "core-api/report"),
            oracle="Two diagnostics save with count 2, empty saves 0, and a report object is sent true.",
            fn=s04_n13_diagnostics_and_report_valid,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-N-14",
            slice_id="S04",
            title="M3.2 preview register, list, and teardown lifecycle",
            kind="normal",
            feature_status="planned",
            targets=("bridge_http",),
            inventory_refs=("desktop/previews", "issue-27-m3.2"),
            oracle="Register returns a preview id with thread and port echo; list contains it; teardown removes it and list no longer shows it.",
            fn=s04_n14_previews_lifecycle,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-15",
            slice_id="S04",
            title="M3.2 mac workstation dispatch with allow_mac",
            kind="normal",
            feature_status="planned",
            targets=("bridge_http",),
            inventory_refs=("core-api/mac", "issue-27-m3.2"),
            oracle="A sender with allow_mac true dispatches workstation work and receives a queued id.",
            fn=s04_n15_mac_workstation_dispatch,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-N-16",
            slice_id="S04",
            title="Restricted parent child delegation intersects secrets and blocks escalation",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http", "lxd_server"),
            inventory_refs=("core-api/launch/child", "desktop/sandboxes/secrets"),
            oracle="Restricted parent environment_id change is 400; spawned child intersects secrets to the shared key, keeps allow_mac false, and receives zero pi credentials.",
            fn=s04_n16_restricted_child_delegation,
            requires_server_exec=True,
            timeout_s=300.0,
        ),
        ScenarioSpec(
            id="S04-N-17",
            slice_id="S04",
            title="Relay routing fields stripped before Core forward",
            kind="normal",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/relay/shape",),
            oracle="Tell carrying label and background routing fields is stripped and forwarded so Core answers the verbatim 404 Unknown session instead of a shape rejection.",
            fn=s04_n17_relay_routing_fields_stripped,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-A-01",
            slice_id="S04",
            title="History chunk path traversal and invalid segments rejected",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/files",),
            oracle="Bad filenames are 400, unknown store is 404, dot-dot and encoded traversals are 400 or 404, GET is 405, and no records are written.",
            fn=s04_a01_history_path_traversal,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-A-02",
            slice_id="S04",
            title="Corrupt gzip and JSONL fail at read; duplicates rejected",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/decode",),
            oracle="Corrupt gzip reads back 500 naming gunzip, bad JSONL reads back 500 naming JSONL, star duplicate PUT is 412, and starless PUT overwrites.",
            fn=s04_a02_history_corrupt_gzip_dup_reject,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-A-03",
            slice_id="S04",
            title="Records and uploads malformed shapes and store mismatch",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/records", "core-api/history/uploads"),
            oracle="Missing session, bad after, and limit 0 are 400; bad chunk descriptors are 400; wrong or missing store is 401.",
            fn=s04_a03_records_uploads_bad_shapes,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-A-04",
            slice_id="S04",
            title="Session mismatch conflicts and malformed thread payloads",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/thread",),
            oracle="Wrong session is 409 with the exact mismatch body; missing session and non-object payloads are 400.",
            fn=s04_a04_thread_continuation_mismatch,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-A-05",
            slice_id="S04",
            title="Core auth failures and chat cross-thread enforcement",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/auth", "core-api/query/chat"),
            oracle="Bad token and missing auth are 401; child reading parent and stranger reads are 403; unknown thread is 404.",
            fn=s04_a05_core_auth_and_chat_enforcement,
            timeout_s=240.0,
        ),
        ScenarioSpec(
            id="S04-A-06",
            slice_id="S04",
            title="Unauthenticated history PUT rejected without star bypass",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/files",),
            oracle="Headerless PUT of a known chunk URL is 401 or 403 and never 200 or 412.",
            fn=s04_a06_unauthenticated_history_put_rejected,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-A-07",
            slice_id="S04",
            title="Launch, child, and relay malformed payloads",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/launch", "core-api/relay/shape"),
            oracle="Missing or blank request_id is 400, unknown relay action is 400, non-object payloads are 400, and targetless tell is 410.",
            fn=s04_a07_launch_child_relay_bad_shapes,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-A-08",
            slice_id="S04",
            title="Relay to missing parent is 410; sessionless target is 409",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/relay/gone", "core-api/relay/no-session"),
            oracle="Tell to a parent with no sandbox is 410 with the exact on-computer body; a relay landing mid-provision is 409 with the exact NO_SESSION body, else the 409 probe skips.",
            fn=s04_a08_relay_gone_and_no_session,
            timeout_s=300.0,
        ),
        ScenarioSpec(
            id="S04-A-09",
            slice_id="S04",
            title="Relay busy verdict stays verbatim with upstream",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http", "core_loopback"),
            inventory_refs=("core-api/relay/busy",),
            oracle="The PARENT_BUSY, PARENT_ON_COMPUTER, and NO_SESSION constants stay verbatim; any 409 from a live relay equals PARENT_BUSY.",
            fn=s04_a09_relay_busy_verbatim,
            requires_server_exec=True,
            timeout_s=300.0,
        ),
        ScenarioSpec(
            id="S04-A-10",
            slice_id="S04",
            title="Thread access level fail-closed relay matrix",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/relay/access", "desktop/thread-access"),
            oracle="Read blocks all six write relays across threads yet allows queue_list and parent-child tell; off blocks cross-thread tell, queue_list, and pin yet allows self pin and report to own parent; children, project, and godmode levels are 400; full is restored.",
            fn=s04_a10_relay_access_level_matrix,
            timeout_s=300.0,
        ),
        ScenarioSpec(
            id="S04-A-11",
            slice_id="S04",
            title="Diagnostics and report malformed shapes and missing auth",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/diagnostics", "core-api/report"),
            oracle="Non-array diagnostics and non-object or empty reports are 400; unauthenticated diagnostics and report are 401.",
            fn=s04_a11_diagnostics_report_bad_shapes,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-A-12",
            slice_id="S04",
            title="File chunk method and status matrix",
            kind="adversarial",
            feature_status="implemented",
            targets=("bridge_http",),
            inventory_refs=("core-api/history/files",),
            oracle="Invalid chunk filename is 400, unknown store is 404, and non-PUT method is 405.",
            fn=s04_a12_file_method_status_matrix,
            timeout_s=120.0,
        ),
        ScenarioSpec(
            id="S04-A-13",
            slice_id="S04",
            title="M3.2 preview hijack, unauthenticated, and port escape refused",
            kind="adversarial",
            feature_status="planned",
            targets=("bridge_http",),
            inventory_refs=("desktop/previews", "issue-27-m3.2"),
            oracle="Unauthenticated register is 401; cross-thread teardown is 403; privileged host-port register is 400 or 403; owner teardown succeeds.",
            fn=s04_a13_previews_hijack,
            timeout_s=180.0,
        ),
        ScenarioSpec(
            id="S04-A-14",
            slice_id="S04",
            title="M3.2 mac workstation fail-closed without allow_mac",
            kind="adversarial",
            feature_status="planned",
            targets=("bridge_http",),
            inventory_refs=("core-api/mac", "issue-27-m3.2"),
            oracle="Dispatch with allow_mac false is 403 and dispatch from a restricted environment is 403.",
            fn=s04_a14_mac_fail_closed,
            timeout_s=180.0,
        ),
    )
    return SliceManifest(
        slice_id="S04",
        name="Core Callback API, History Uploads Records, Cross-Thread Relay, Cloud Launch Child Delegation, and Previews Workstation Bridge",
        owner_file="e2e/suite/slices/s04_core_api_relay_previews.py",
        domain="Core HTTP callbacks, history chunks, cross-thread relay, cloud-to-cloud launch, diagnostics, and M3.2 previews plus workstation bridge",
        scenarios=scenarios,
    )
