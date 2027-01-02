from __future__ import annotations

import hashlib
import json
import socket
import threading
import urllib.error
import urllib.parse
import urllib.request

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, PreconditionSkip, ScenarioSpec, SliceManifest, expect

GATEWAY = "10.244.0.1"
LXC = "/snap/bin/lxc"

TCP_PROBE = 'import socket,sys;h=sys.argv[1];p=int(sys.argv[2]);t=float(sys.argv[3]);s=socket.socket();s.settimeout(t);s.connect((h,p));print("CONNECTED")'
TCP_GW53_PROBE = 'import socket;s=socket.socket();s.settimeout(4.0);s.connect(("10.244.0.1",53));print("GW53_OK")'
V6_PROBE = 'import socket;s=socket.socket(socket.AF_INET6,socket.SOCK_STREAM);s.settimeout(4);s.connect(("fd80::1",80))'
HTTP_PROBE = 'import sys,urllib.request;print(urllib.request.urlopen(sys.argv[1],timeout=8).status)'
DNS_PROBE = 'import socket;s=socket.socket(socket.AF_INET,socket.SOCK_DGRAM);s.settimeout(5);s.sendto(b"\\x12\\x34\\x01\\x00\\x00\\x01\\x00\\x00\\x00\\x00\\x00\\x00\\x07example\\x03com\\x00\\x00\\x01\\x00\\x01",("10.244.0.1",53));d=s.recvfrom(512)[0];assert len(d)>12 and d[0:2]==b"\\x12\\x34";print("DNS_OK")'
CORE_ENV_STAT_PROBE = 'import json,os;st=os.stat("/etc/cloudroom/core.env");print(json.dumps({"uid":st.st_uid,"mode":st.st_mode & 0o777}))'


def post_sandboxes(ctx: SuiteContext, payload: dict, timeout: float = 120.0):
    return ctx.desktop_post("sandboxes", payload, use_basic=True, timeout=timeout)


def lookup_thread(ctx: SuiteContext, thread_id: str) -> dict:
    code, view, raw = post_sandboxes(ctx, {"action": "lookup", "thread": thread_id})
    expect(code == 200 and isinstance(view, dict), f"lookup {thread_id} failed ({code}): {raw}")
    return view


def threads_row(ctx: SuiteContext, thread_id: str):
    code, data, raw = post_sandboxes(ctx, {"action": "threads"})
    expect(code == 200 and isinstance(data, dict), f"threads action failed ({code}): {raw}")
    rows = data.get("threads") or []
    for row in rows:
        if isinstance(row, dict) and row.get("thread") == thread_id:
            return row
    return None


def sandbox_name_of(ctx: SuiteContext, thread_id: str) -> str:
    row = threads_row(ctx, thread_id)
    expect(row is not None and bool(row.get("sandbox")), f"no threads row with sandbox name for {thread_id}")
    return row["sandbox"]


def expect_tcp_blocked(ctx: SuiteContext, sandbox: str, host: str, port: int, timeout: float = 5.0) -> None:
    res = ctx.sandbox_exec(sandbox, ["python3", "-c", TCP_PROBE, host, str(port), str(timeout)], timeout=timeout + 30.0)
    out = (res.stdout or "").strip()
    err = (res.stderr or "").strip()
    expect(res.returncode != 0 and "CONNECTED" not in out, f"{host}:{port} reachable from {sandbox} (rc={res.returncode} out={out} err={err})")


def lxc_json(ctx: SuiteContext, args: list, timeout: float = 60.0):
    res = ctx.server_exec([LXC, *args], timeout=timeout)
    expect(res.returncode == 0, f"lxc {' '.join(args)} failed: {(res.stderr or '').strip()}")
    return json.loads(res.stdout or "null")


def sandbox_name_for_thread(thread_id: str) -> str:
    slug: list[str] = []
    prev_dash = False
    for ch in thread_id:
        if "A" <= ch <= "Z":
            ch = chr(ord(ch) + 32)
        if ch.isascii() and ch.isalnum():
            slug.append(ch)
            prev_dash = False
        elif not prev_dash and slug:
            slug.append("-")
            prev_dash = True
    text = "".join(slug).strip("-")
    candidate = "room-sandbox" if not text else "room-" + text
    if len(candidate) <= 62:
        return candidate
    prefix = candidate[:53].rstrip("-")
    digest = hashlib.sha256(thread_id.encode("utf-8")).hexdigest()[:8]
    return prefix + "-" + digest


def store_id_for_thread(thread_id: str) -> str:
    return "st_" + hashlib.sha256(thread_id.encode("utf-8")).hexdigest()[:16]


def env_req(ctx: SuiteContext, body: dict):
    return ctx.desktop_post("environment", body)


def restore_env_defaults(ctx: SuiteContext) -> None:
    try:
        ctx.desktop_post("environment", {"action": "setup", "setup": ""})
    except Exception:
        pass
    try:
        ctx.desktop_post("environment", {"action": "commitEmail", "email": ""})
    except Exception:
        pass


def restore_policy_defaults(ctx: SuiteContext) -> None:
    try:
        ctx.desktop_post("thread-access", {"action": "set", "level": "full"})
    except Exception:
        pass
    try:
        ctx.desktop_post("auto-delete", {"action": "set", "days": None})
    except Exception:
        pass


def s03_n01(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n01")
    fresh = lookup_thread(ctx, tid)
    expect(fresh.get("state") == "new", f"fresh thread lookup is not new: {json.dumps(fresh)}")
    wake = ctx.ensure_sandbox(tid, timeout=300.0)
    expect(wake.get("state") == "awake", f"wake did not reach awake: {json.dumps(wake)}")
    expect(wake.get("thread") == tid, f"wake thread mismatch: {json.dumps(wake)}")
    expect(isinstance(wake.get("generation"), int) and wake["generation"] >= 1, f"bad generation: {json.dumps(wake)}")
    expect(wake.get("issue") is None, f"wake carries issue: {json.dumps(wake)}")
    expect(wake.get("vps") is False, f"wake vps flag wrong: {json.dumps(wake)}")
    origin = wake.get("origin")
    token = wake.get("token")
    expect(isinstance(origin, str) and origin.startswith("http://127.0.0.1:"), f"bad origin: {json.dumps(wake)}")
    expect(wake.get("coreUrl") == origin, f"coreUrl differs from origin: {json.dumps(wake)}")
    expect(isinstance(token, str) and len(token) == 64 and all(c in "0123456789abcdef" for c in token), f"bad core token: {json.dumps(wake)}")
    reach = wake.get("reach") or {}
    expect(reach.get("keys") is None and reach.get("environment") is None, f"default reach leaks keys or env: {json.dumps(reach)}")
    expect(reach.get("allow_mac") is True and reach.get("mac_jobs") is True, f"default reach mac flags wrong: {json.dumps(reach)}")
    expect(reach.get("unlockable") is False, f"default reach unlockable wrong: {json.dumps(reach)}")
    startup = wake.get("startup") or {}
    expect(startup.get("source") in ("template", "spare"), f"fresh wake source wrong: {json.dumps(wake)}")
    expect(isinstance(startup.get("duration_ms"), int), f"wake startup duration missing: {json.dumps(wake)}")
    view = lookup_thread(ctx, tid)
    expect(view.get("state") == "awake" and view.get("origin") == origin and view.get("token") == token, f"lookup after wake mismatch: {json.dumps(view)}")


def s03_n02(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n02")
    first = ctx.ensure_sandbox(tid, timeout=300.0)
    code, second, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid}, timeout=120.0)
    expect(code == 200 and isinstance(second, dict) and second.get("state") == "awake", f"second wake failed ({code}): {raw}")
    expect(second.get("origin") == first.get("origin") and second.get("token") == first.get("token"), f"reuse changed identity: {json.dumps(second)}")
    if "startup" in second:
        expect((second.get("startup") or {}).get("source") == "reuse", f"second wake source is not reuse: {json.dumps(second)}")


def s03_n03(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n03")
    first = ctx.ensure_sandbox(tid, timeout=300.0)
    origin0 = first.get("origin")
    token0 = first.get("token")
    code, stopped, raw = post_sandboxes(ctx, {"action": "stop", "thread": tid})
    expect(code == 200 and stopped.get("state") == "asleep", f"stop failed ({code}): {raw}")
    code, restored, raw = post_sandboxes(ctx, {"action": "restore", "thread": tid})
    expect(code == 200 and restored.get("state") == "asleep", f"restore after stop is not asleep ({code}): {raw}")
    view = lookup_thread(ctx, tid)
    expect(view.get("state") == "asleep", f"lookup after stop is not asleep: {json.dumps(view)}")
    code, resumed, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid}, timeout=300.0)
    expect(code == 200 and resumed.get("state") == "awake", f"resume wake failed ({code}): {raw}")
    expect(resumed.get("origin") == origin0 and resumed.get("token") == token0, f"resume changed identity: {json.dumps(resumed)}")
    if "startup" in resumed:
        expect((resumed.get("startup") or {}).get("source") == "resume", f"resume wake source is not resume: {json.dumps(resumed)}")


def s03_n04(ctx: SuiteContext) -> None:
    tid_a = ctx.unique_id("thr_s03n04a")
    ctx.ensure_sandbox(tid_a, timeout=300.0)
    code, archived, raw = post_sandboxes(ctx, {"action": "archive", "thread": tid_a})
    expect(code == 200 and archived.get("state") == "archived", f"archive failed ({code}): {raw}")
    code, rewoke, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid_a}, timeout=300.0)
    expect(code == 200 and rewoke.get("state") == "awake", f"wake after archive failed ({code}): {raw}")
    tid_b = ctx.unique_id("thr_s03n04b")
    ctx.ensure_sandbox(tid_b, timeout=300.0)
    code, deleted, raw = post_sandboxes(ctx, {"action": "delete", "thread": tid_b})
    expect(code == 200 and deleted.get("state") == "deleted", f"delete failed ({code}): {raw}")
    view = lookup_thread(ctx, tid_b)
    expect(view.get("state") == "new", f"lookup after delete is not new: {json.dumps(view)}")
    expect(threads_row(ctx, tid_b) is None, f"threads still lists deleted thread {tid_b}")
    code, rec, raw = post_sandboxes(ctx, {"action": "records", "thread": tid_b})
    expect(code == 200 and isinstance(rec.get("records"), list) and isinstance(rec.get("more"), bool), f"records after delete broken ({code}): {raw}")
    code, removed, raw = post_sandboxes(ctx, {"action": "remove", "thread": tid_b})
    expect(code == 200 and removed.get("state") == "deleted", f"remove alias not idempotent ({code}): {raw}")


def s03_n05(ctx: SuiteContext) -> None:
    parent = ctx.unique_id("thr_s03n05p")
    child = ctx.unique_id("thr_s03n05c")
    ctx.ensure_sandbox(parent, timeout=300.0)
    ctx.ensure_sandbox(child, parent=parent, timeout=300.0)
    code, awake, raw = post_sandboxes(ctx, {"action": "awake"})
    expect(code == 200 and isinstance(awake, dict), f"awake failed ({code}): {raw}")
    live = {s.get("thread") for s in awake.get("sandboxes") or []}
    expect(parent in live and child in live, f"awake misses threads: {json.dumps(awake)}")
    prow = threads_row(ctx, parent)
    crow = threads_row(ctx, child)
    expect(prow is not None and crow is not None, "threads rows missing for parent or child")
    expect(str(prow.get("sandbox")).startswith("room-") and str(prow.get("session")).startswith("cr_"), f"parent threads row malformed: {json.dumps(prow)}")
    expect(crow.get("parent") == parent, f"child threads row parent wrong: {json.dumps(crow)}")
    code, kids, raw = post_sandboxes(ctx, {"action": "children", "thread": parent})
    expect(code == 200 and any(k.get("thread") == child for k in kids.get("children") or []), f"children misses child ({code}): {raw}")
    session = f"cr_s03n05_{ctx.run_id}"
    code, labeled, raw = post_sandboxes(ctx, {"action": "label", "thread": child, "session": session, "parent": parent})
    expect(code == 200 and labeled.get("saved") is True, f"label failed ({code}): {raw}")
    code, kids2, raw = post_sandboxes(ctx, {"action": "children", "thread": parent})
    expect(code == 200, f"children after label failed ({code}): {raw}")
    match = [k for k in kids2.get("children") or [] if k.get("thread") == child]
    expect(len(match) == 1 and match[0].get("session") == session, f"label did not round-trip: {json.dumps(kids2)}")
    code, moved, raw = post_sandboxes(ctx, {"action": "move", "thread": child})
    expect(code == 200 and moved.get("state") == "awake", f"move failed ({code}): {raw}")
    code, warmed, raw = post_sandboxes(ctx, {"action": "warm"})
    expect(code == 200 and warmed.get("ok") is True, f"warm failed ({code}): {raw}")


def s03_n06(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n06")
    keys = ["S03_ALPHA", "S03_BETA"]
    wake = ctx.ensure_sandbox(tid, secrets_list=keys, timeout=300.0)
    expect((wake.get("reach") or {}).get("keys") == keys, f"wake reach keys wrong: {json.dumps(wake)}")
    code, data, raw = post_sandboxes(ctx, {"action": "secrets", "thread": tid})
    expect(code == 200 and isinstance(data, dict), f"secrets failed ({code}): {raw}")
    expect(data.get("keys") == keys and data.get("found") is True, f"secrets keys wrong: {json.dumps(data)}")
    expect(data.get("allow_mac") is True and data.get("unlockable") is True, f"secrets flags wrong: {json.dumps(data)}")


def _resolve_action_graph(ctx: SuiteContext) -> str:
    candidates = (ctx.action_graph_path, "/usr/local/bin/cloudroom-action-graph")
    for candidate in candidates:
        res = ctx.server_exec(["test", "-x", candidate], timeout=15.0)
        if res.returncode == 0:
            return candidate
    raise AssertionError(
        f"action-graph script not executable on server; checked {', '.join(candidates)}"
    )


def s03_n07(ctx: SuiteContext) -> None:
    script = _resolve_action_graph(ctx)
    base = ["bash", script, "--bridge-url", "http://127.0.0.1:9860", "--token", ctx.bootstrap_handoff()["desktop_token"]]

    def cli(*args: str, timeout: float = 120.0):
        res = ctx.server_exec([*base, *args], timeout=timeout)
        expect(res.returncode == 0, f"action-graph {' '.join(args)} rc={res.returncode}: {(res.stderr or '').strip()}")
        return json.loads(res.stdout or "null")

    tid = ctx.unique_id("thr_s03n07")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    woke = cli("wake", tid, timeout=300.0)
    expect(isinstance(woke, dict) and woke.get("state") == "awake", f"cli wake failed: {json.dumps(woke)}")
    looked = cli("lookup", tid)
    expect(isinstance(looked, dict) and looked.get("state") == "awake", f"cli lookup failed: {json.dumps(looked)}")
    awake = cli("awake")
    expect(isinstance(awake, dict) and any(s.get("thread") == tid for s in awake.get("sandboxes") or []), f"cli awake misses thread: {json.dumps(awake)}")
    stopped = cli("stop", tid)
    expect(isinstance(stopped, dict) and stopped.get("state") == "asleep", f"cli stop failed: {json.dumps(stopped)}")
    deleted = cli("delete", tid)
    expect(isinstance(deleted, dict) and deleted.get("state") == "deleted", f"cli delete failed: {json.dumps(deleted)}")


def s03_n08(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n08")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    url = f"http://{GATEWAY}:9860/health"
    res = ctx.sandbox_exec(name, ["python3", "-c", HTTP_PROBE, url], timeout=60.0)
    expect(res.returncode == 0 and (res.stdout or "").strip() == "200", f"gateway callback {url} failed from {name}: rc={res.returncode} out={(res.stdout or '').strip()} err={(res.stderr or '').strip()}")
    res = ctx.sandbox_exec(name, ["python3", "-c", DNS_PROBE], timeout=60.0)
    expect(res.returncode == 0 and "DNS_OK" in (res.stdout or ""), f"gateway DNS :53 failed from {name}: rc={res.returncode} out={(res.stdout or '').strip()} err={(res.stderr or '').strip()}")
    res = ctx.sandbox_exec(name, ["python3", "-c", TCP_GW53_PROBE], timeout=60.0)
    expect(res.returncode == 0 and "GW53_OK" in (res.stdout or ""), f"gateway TCP :53 failed from {name}: rc={res.returncode} out={(res.stdout or '').strip()} err={(res.stderr or '').strip()}")


def s03_n09(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n09")
    wake = ctx.ensure_sandbox(tid, timeout=300.0)
    has_channel = bool(ctx.server_ct or ctx.core_ssh_target)
    try:
        code, body, raw = ctx.core_loopback_req("POST", wake, "/v1/drain", body={"hold": True}, timeout=15.0)
    except urllib.error.URLError as err:
        if not has_channel:
            raise PreconditionSkip(f"core loopback unreachable from runner: {err}")
        raise
    expect(code == 200 and isinstance(body, dict) and isinstance(body.get("drained"), bool), f"drain contract broken ({code}): {raw}")
    code, stopped, raw = post_sandboxes(ctx, {"action": "stop", "thread": tid})
    expect(code == 200 and stopped.get("state") == "asleep", f"stop after drain failed ({code}): {raw}")


def s03_n10(ctx: SuiteContext) -> None:
    res = ctx.server_exec([LXC, "profile", "device", "show", "cloudroom-sandbox"], timeout=30.0)
    expect(res.returncode == 0, f"profile device show failed: {(res.stderr or '').strip()}")
    pool = ""
    for line in (res.stdout or "").splitlines():
        if "pool:" in line:
            pool = line.split("pool:", 1)[1].strip().strip("\"'")
    expect(bool(pool), f"no root pool in cloudroom-sandbox profile: {res.stdout or ''}")
    pools = lxc_json(ctx, ["storage", "list", "--format=json"])
    drivers = {p.get("name"): p.get("driver") for p in pools if isinstance(p, dict)}
    expect(drivers.get(pool) in ("btrfs", "zfs"), f"pool {pool} driver is not CoW: {json.dumps(drivers)}")
    tid_a = ctx.unique_id("thr_s03n10a")
    tid_b = ctx.unique_id("thr_s03n10b")
    ctx.ensure_sandbox(tid_a, timeout=300.0)
    ctx.ensure_sandbox(tid_b, timeout=300.0)
    name_a = sandbox_name_of(ctx, tid_a)
    name_b = sandbox_name_of(ctx, tid_b)
    marker = f"/code/s03-cow-{ctx.run_id}"
    res = ctx.sandbox_exec(name_a, ["sh", "-c", f"echo {ctx.run_id} > {marker} && cat {marker}"], timeout=60.0)
    expect(res.returncode == 0 and ctx.run_id in (res.stdout or ""), f"write in {name_a} failed: {(res.stderr or '').strip()}")
    res = ctx.sandbox_exec(name_b, ["sh", "-c", f"test ! -e {marker}"], timeout=60.0)
    expect(res.returncode == 0, f"file bled from {name_a} into sibling {name_b}")
    code, stopped, raw = post_sandboxes(ctx, {"action": "stop", "thread": tid_a})
    expect(code == 200 and stopped.get("state") == "asleep", f"stop failed ({code}): {raw}")
    code, resumed, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid_a}, timeout=300.0)
    expect(code == 200 and resumed.get("state") == "awake", f"resume failed ({code}): {raw}")
    res = ctx.sandbox_exec(name_a, ["cat", marker], timeout=60.0)
    expect(res.returncode == 0 and ctx.run_id in (res.stdout or ""), f"file did not survive stop and resume in {name_a}")


def s03_n11(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n11")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    res = ctx.server_exec([LXC, "config", "get", name, "security.privileged"], timeout=30.0)
    expect(res.returncode == 0 and (res.stdout or "").strip() == "false", f"{name} is not unprivileged: rc={res.returncode} out={(res.stdout or '').strip()}")
    res = ctx.sandbox_exec(name, ["sudo", "-n", "true"], user="cloudroom-agent", timeout=30.0)
    expect(res.returncode == 0, f"cloudroom-agent passwordless sudo failed in {name}: {(res.stderr or '').strip()}")
    res = ctx.sandbox_exec(name, ["sh", "-c", "id -Gn cloudroom-agent"], user="cloudroom-agent", timeout=30.0)
    expect(res.returncode == 0 and (res.stdout or "").split() == ["cloudroom-agent"], f"supplementary groups leak in {name}: {(res.stdout or '').strip()}")
    res = ctx.sandbox_exec(name, ["cat", "/etc/systemd/system/cloudroom.service.d/template-guard.conf"], timeout=30.0)
    expect(res.returncode == 0 and "NoNewPrivileges=no" in (res.stdout or ""), f"template-guard.conf wrong in {name}: {(res.stdout or '').strip()}")
    expect("CapabilityBoundingSet=~" in (res.stdout or ""), f"template-guard.conf bounding set wrong in {name}")
    res = ctx.sandbox_exec(name, ["systemctl", "is-enabled", "udisks2.service"], timeout=30.0)
    expect("masked" in (res.stdout or ""), f"udisks2.service not masked in {name}: {(res.stdout or '').strip()}")
    res = ctx.sandbox_exec(name, ["cat", "/etc/cloudroom/storage.json"], timeout=30.0)
    expect(res.returncode == 0, f"storage.json unreadable in {name}")
    expect(json.loads(res.stdout or "null").get("agent_sudo") is True, f"agent_sudo not true in {name}: {res.stdout or ''}")
    res = ctx.sandbox_exec(name, ["python3", "-c", CORE_ENV_STAT_PROBE], timeout=30.0)
    expect(res.returncode == 0, f"core.env stat failed in {name}: {(res.stderr or '').strip()}")
    found = json.loads(res.stdout or "null")
    expect(found.get("uid") == 0, f"core.env not root-owned in {name}: {res.stdout or ''}")
    expect(found.get("mode") == 416, f"core.env mode not 0640 in {name}: {res.stdout or ''}")
    res = ctx.sandbox_exec(name, ["sh", "-c", "command -v room-cli && test -x /usr/local/bin/room-cli"], timeout=30.0)
    expect(res.returncode == 0, f"room-cli missing in {name}: {(res.stderr or '').strip()}")


def s03_n12(ctx: SuiteContext) -> None:
    made: list[str] = []
    observed = False
    for _ in range(8):
        tid = ctx.unique_id("thr_s03n12")
        ctx.ensure_sandbox(tid, timeout=300.0)
        made.append(tid)
        code, data, raw = post_sandboxes(ctx, {"action": "awake"})
        expect(code == 200 and isinstance(data, dict), f"awake failed ({code}): {raw}")
        live = {s.get("thread") for s in data.get("sandboxes") or []}
        if any(t not in live for t in made):
            observed = True
            break
    if not observed:
        raise PreconditionSkip("max_running cap not observed after 8 wakes; LRU unverifiable here")
    first = lookup_thread(ctx, made[0])
    expect(first.get("state") == "asleep", f"oldest sandbox was not LRU-evicted first: {json.dumps(first)}")
    last = lookup_thread(ctx, made[-1])
    expect(last.get("state") == "awake", f"newest sandbox is not awake: {json.dumps(last)}")


def s03_n13(ctx: SuiteContext) -> None:
    code, mode, raw = post_sandboxes(ctx, {"action": "mode"})
    expect(code == 200 and mode.get("plan") == "self-hosted", f"mode failed ({code}): {raw}")
    expect(mode.get("sandboxes") is True, f"mode sandboxes must be true: {json.dumps(mode)}")
    code, usage, raw = post_sandboxes(ctx, {"action": "usage"})
    expect(code == 200, f"usage failed ({code}): {raw}")
    expect(usage.get("credits_limit") == 999999, f"usage credits_limit mismatch: {json.dumps(usage)}")
    code, wave, raw = post_sandboxes(ctx, {"action": "usage_wave"})
    expect(code == 200 and wave.get("wave") is None, f"usage_wave failed ({code}): {raw}")
    code, view, raw = post_sandboxes(ctx, {"action": "usage_view"})
    expect(code == 200, f"usage_view failed ({code}): {raw}")
    expect(view.get("plan") == "self-hosted" and view.get("threads_left") == 999999, f"usage_view mismatch: {json.dumps(view)}")
    expect(isinstance(view.get("rows"), list), f"usage_view rows must be a list: {json.dumps(view)}")
    code, credits, raw = post_sandboxes(ctx, {"action": "thread_credits"})
    expect(code == 200, f"thread_credits failed ({code}): {raw}")
    expect(isinstance(credits.get("since"), str) and isinstance(credits.get("minutes"), list), f"thread_credits shape: {json.dumps(credits)}")
    code, caps, raw = post_sandboxes(ctx, {"action": "capabilities"})
    expect(code == 200 and caps.get("capabilities") is None, f"capabilities failed ({code}): {raw}")


def s03_n14(ctx: SuiteContext) -> None:
    name = ctx.unique_id("S03N14KEY").upper().replace("-", "_")
    value = "e2e-value-314159"
    ctx.register_cleanup(lambda key=name: env_req(ctx, {"action": "remove", "name": key}))
    code, data, raw = env_req(ctx, {"action": "set", "variables": {name: value}})
    expect(code == 200, f"env set failed ({code}): {raw}")
    hints = {v.get("name"): v.get("hint") for v in data.get("variables", [])}
    expect(name in hints, f"key missing from env list: {json.dumps(hints)}")
    expect(value not in (hints[name] or ""), f"raw secret leaked in hint: {json.dumps(hints)}")
    expect((hints[name] or "").endswith(value[-4:]), f"hint must end with value tail: {json.dumps(hints)}")
    code, data, raw = env_req(ctx, {"action": "get"})
    expect(code == 200, f"env get failed ({code}): {raw}")
    expect(any(v.get("name") == name for v in data.get("variables", [])), f"key missing after get: {json.dumps(data)}")
    code, _, raw = env_req(ctx, {"action": "remove", "name": name})
    expect(code == 200, f"env remove failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "get"})
    expect(code == 200, f"env get after remove failed ({code}): {raw}")
    expect(all(v.get("name") != name for v in data.get("variables", [])), f"key survived remove: {json.dumps(data)}")


def s03_n15(ctx: SuiteContext) -> None:
    repo = "octocat/Hello-World"
    mcp_key = ctx.unique_id("s03n15mcp")
    ctx.register_cleanup(lambda: restore_env_defaults(ctx))
    code, data, raw = env_req(ctx, {"action": "setup", "setup": "echo s03n15"})
    expect(code == 200 and data.get("setup") == "echo s03n15", f"setup failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "commitEmail", "email": "s03n15@example.com"})
    expect(code == 200 and data.get("commitEmail") == "s03n15@example.com", f"commitEmail failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "mcp", "servers": {mcp_key: {"command": "true"}}})
    expect(code == 200 and mcp_key in data.get("mcp", []), f"mcp add failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "addRepo", "repo": repo})
    expect(code == 200 and repo in data.get("repos", []), f"addRepo failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "repoSync", "repo": repo, "branch": "main", "every": 60, "on": True})
    expect(code == 200, f"repoSync add failed ({code}): {raw}")
    synced = [e.get("repo") for e in data.get("repoSync", [])]
    expect(repo in synced, f"repoSync entry missing: {json.dumps(data)}")
    code, data, raw = env_req(ctx, {"action": "repoSync", "repo": repo, "remove": True})
    expect(code == 200, f"repoSync remove failed ({code}): {raw}")
    expect(all(e.get("repo") != repo for e in data.get("repoSync", [])), f"repoSync entry survived: {json.dumps(data)}")
    code, data, raw = env_req(ctx, {"action": "removeRepo", "repo": repo})
    expect(code == 200 and repo not in data.get("repos", []), f"removeRepo failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "mcp", "remove": [mcp_key]})
    expect(code == 200 and mcp_key not in data.get("mcp", []), f"mcp remove failed ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "githubRepos"})
    expect(code == 200 and isinstance(data.get("available"), list), f"githubRepos failed ({code}): {raw}")


def s03_n16(ctx: SuiteContext) -> None:
    ctx.register_cleanup(lambda: restore_policy_defaults(ctx))
    code, cur, raw = ctx.desktop_post("thread-access", {"action": "get"})
    expect(code == 200 and cur.get("level") in ("off", "read", "full"), f"thread-access get failed ({code}): {raw}")
    code, r1, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "read"})
    expect(code == 200 and r1.get("level") == "read", f"set read failed ({code}): {raw}")
    code, r2, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "full"})
    expect(code == 200 and r2.get("level") == "read", f"lower must never raise level ({code}): {raw}")
    code, r3, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "off"})
    expect(code == 200 and r3.get("level") == "off", f"lower to off failed ({code}): {raw}")
    code, r4, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "full"})
    expect(code == 200 and r4.get("level") == "full", f"set full failed ({code}): {raw}")


def s03_n17(ctx: SuiteContext) -> None:
    ctx.register_cleanup(lambda: restore_policy_defaults(ctx))
    code, d90, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": 90})
    expect(code == 200 and d90.get("days") == 90, f"auto-delete 90 failed ({code}): {raw}")
    code, got, raw = ctx.desktop_post("auto-delete", {"action": "get"})
    expect(code == 200 and got.get("days") == 90, f"auto-delete get failed ({code}): {raw}")
    code, deleted, raw = ctx.desktop_post("auto-delete", {"action": "deleted"})
    expect(code == 200 and deleted.get("threads") == [], f"auto-delete deleted failed ({code}): {raw}")
    code, d30, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": 30})
    expect(code == 200 and d30.get("days") == 30, f"auto-delete 30 failed ({code}): {raw}")
    code, nulled, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": None})
    expect(code == 200 and nulled.get("days") is None, f"auto-delete null failed ({code}): {raw}")


def s03_n18(ctx: SuiteContext) -> None:
    key_a = ctx.unique_id("S03N18A").upper().replace("-", "_")
    key_b = ctx.unique_id("S03N18B").upper().replace("-", "_")
    key_c = ctx.unique_id("S03N18C").upper().replace("-", "_")
    for key, val in ((key_a, "val-a-111"), (key_b, "val-b-222"), (key_c, "val-c-333")):
        code, _, raw = env_req(ctx, {"action": "set", "variables": {key: val}})
        expect(code == 200, f"env set {key} failed ({code}): {raw}")
        ctx.register_cleanup(lambda k=key: env_req(ctx, {"action": "remove", "name": k}))
    tid = ctx.unique_id("thr_s03n18")
    code, wake, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid, "secrets": [key_a, key_b], "allow_mac": False}, timeout=300.0)
    expect(code == 200 and wake.get("state") == "awake", f"wake restricted parent failed ({code}): {raw}")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    name = sandbox_name_of(ctx, tid)
    code, sec, raw = post_sandboxes(ctx, {"action": "secrets", "thread": tid})
    expect(code == 200 and sec.get("keys") == [key_a, key_b] and sec.get("allow_mac") is False, f"restricted reach mismatch: {json.dumps(sec)}")
    env_text = ctx.sandbox_read_file(name, "/var/lib/cloudroom/history/environment") or ""
    expect(key_a in env_text and key_b in env_text and key_c not in env_text, f"restricted env leak: {env_text!r}")
    code, unlocked, raw = post_sandboxes(ctx, {"action": "unlock_access", "thread": tid})
    expect(code == 200 and unlocked.get("secrets") is None and unlocked.get("allow_mac") is True, f"unlock_access failed ({code}): {raw}")
    reconciled = ctx.sandbox_read_file(name, "/var/lib/cloudroom/history/environment") or ""
    expect(key_c in reconciled, f"unlock_access did not reconcile {key_c}: {reconciled!r}")


def s03_n19(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n19")
    row_name = f"room-canonical-{ctx.run_id}"
    row_store = f"st_canonical_{ctx.run_id}"
    ctx.stdb_call("upsert_sandbox", [tid, row_name, row_store, 29992, "http://127.0.0.1:29992", "b" * 64, {"none": []}, {"none": []}, {"none": []}, True, False, {"stopped": []}, {"stopped": {"none": []}}, 1])
    try:
        code, health, raw = ctx.req("GET", "/health")
        expect(code == 200 and health.get("stdbOk") is True and health.get("degraded") is None, f"canonical row broke health ({code}): {raw}")
        code, sec, raw = post_sandboxes(ctx, {"action": "secrets", "thread": tid})
        expect(code == 200 and sec.get("found") is True and sec.get("keys") is None and sec.get("environment") is None and sec.get("allow_mac") is True, f"canonical row decode mismatch ({code}): {raw}")
    finally:
        ctx.stdb_call("delete_sandbox", [tid])


def s03_n20(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n20")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    code, data, raw = ctx.desktop_post("sandbox-resize", {"thread": tid, "memory": "12GiB", "cpu": "6"}, use_basic=True, timeout=120.0)
    if code == 200 and data == {}:
        raise PlannedGap("sandbox-resize returns the stub empty object; live resize unimplemented")
    expect(code == 200 and isinstance(data, dict), f"sandbox-resize failed ({code}): {raw}")
    nested = data.get("limits") if isinstance(data.get("limits"), dict) else {}
    expect(data.get("memory") == "12GiB" or nested.get("memory") == "12GiB", f"resize response lacks applied memory: {raw}")
    expect(data.get("cpu") == "6" or nested.get("cpu") == "6", f"resize response lacks applied cpu: {raw}")
    res = ctx.server_exec([LXC, "config", "get", name, "limits.memory"], timeout=30.0)
    expect((res.stdout or "").strip() == "12GiB", f"LXD limits.memory not resized: {(res.stdout or '').strip()}")
    res = ctx.server_exec([LXC, "config", "get", name, "limits.cpu"], timeout=30.0)
    expect((res.stdout or "").strip() == "6", f"LXD limits.cpu not resized: {(res.stdout or '').strip()}")


def s03_n21(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n21")
    wake = ctx.ensure_sandbox(tid, timeout=300.0)
    store = store_id_for_thread(tid)
    code, data, raw = ctx.core_req("POST", "sandbox", token=wake["token"], store_id=store, body={"action": "disk"})
    if code == 404:
        raise PlannedGap("core sandbox disk inspection is 404; disk accounting unimplemented")
    expect(code == 200 and isinstance(data, dict), f"sandbox disk inspection failed ({code}): {raw}")
    expect(isinstance(data.get("used_bytes"), int) and isinstance(data.get("limit_bytes"), int), f"disk usage shape wrong: {raw}")
    code, data, raw = ctx.core_req("POST", "sandbox", token=wake["token"], store_id=store, body={"action": "clear-disk", "paths": ["/tmp", "/var/tmp"]})
    expect(code == 200 and isinstance(data, dict), f"clear-disk failed ({code}): {raw}")
    expect(isinstance(data.get("reclaimed_bytes"), int) and data["reclaimed_bytes"] >= 0, f"clear-disk receipt shape wrong: {raw}")


def s03_n22(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03n22")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    code, data, raw = ctx.desktop_post("local-models", {"action": "status", "thread": tid}, use_basic=True, timeout=60.0)
    if code == 404:
        raise PlannedGap("desktop route local-models is 404; local-model bridge unimplemented")
    expect(code == 200 and isinstance(data, dict), f"local-models status failed ({code}): {raw}")
    endpoints = data.get("endpoints") or []
    expect(isinstance(endpoints, list) and len(endpoints) > 0, f"no local-model endpoints: {raw}")
    first = endpoints[0]
    expect(isinstance(first, dict) and first.get("url", "").startswith("http"), f"endpoint shape wrong: {raw}")
    res = ctx.sandbox_exec(name, ["python3", "-c", HTTP_PROBE, first["url"]], timeout=60.0)
    expect(res.returncode == 0 and (res.stdout or "").strip() == "200", f"allowed model route unreachable from {name}: {raw}")


def s03_a01(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a01")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    for host, port in (("10.0.0.5", 80), ("172.16.0.5", 80), ("192.168.1.5", 80), ("169.254.169.254", 80), ("100.120.45.67", 80)):
        expect_tcp_blocked(ctx, name, host, port)


def s03_a02(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a02")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    for port in (3000, 22, 39886, 39887):
        expect_tcp_blocked(ctx, name, GATEWAY, port)
    res = ctx.sandbox_exec(name, ["ping", "-c1", "-W2", GATEWAY], timeout=30.0)
    if res.returncode == 127 or "not found" in (res.stderr or "").lower():
        raise PreconditionSkip("ping binary absent in sandbox")
    expect(res.returncode != 0, f"ICMP to gateway {GATEWAY} answered from {name}: {(res.stdout or '').strip()}")


def s03_a03(ctx: SuiteContext) -> None:
    tid_a = ctx.unique_id("thr_s03a03a")
    tid_b = ctx.unique_id("thr_s03a03b")
    ctx.ensure_sandbox(tid_a, timeout=300.0)
    ctx.ensure_sandbox(tid_b, timeout=300.0)
    name_a = sandbox_name_of(ctx, tid_a)
    name_b = sandbox_name_of(ctx, tid_b)
    res = ctx.sandbox_exec(name_b, ["sh", "-c", "hostname -I | awk '{print $1}'"], timeout=30.0)
    peer_ip = (res.stdout or "").strip().split()[0] if (res.stdout or "").strip() else ""
    expect(res.returncode == 0 and peer_ip.startswith("10.244.0."), f"no bridge IP for {name_b}: out={(res.stdout or '').strip()} err={(res.stderr or '').strip()}")
    for port in (9840, 22):
        expect_tcp_blocked(ctx, name_a, peer_ip, port)


def s03_a04(ctx: SuiteContext) -> None:
    res = ctx.server_exec([LXC, "network", "get", "cloudroom-br0", "ipv6.address"], timeout=30.0)
    expect(res.returncode == 0 and (res.stdout or "").strip() == "none", f"bridge IPv6 not disabled: {(res.stdout or '').strip()}")
    res = ctx.server_exec([LXC, "network", "get", "cloudroom-br0", "security.acls"], timeout=30.0)
    expect(res.returncode == 0 and "cloudroom-sandbox-acl" in (res.stdout or ""), f"ACL not attached to bridge: {(res.stdout or '').strip()}")
    res = ctx.server_exec([LXC, "network", "acl", "show", "cloudroom-sandbox-acl"], timeout=30.0)
    expect(res.returncode == 0 and "reject" in (res.stdout or "") and "9860" in (res.stdout or ""), "sandbox ACL missing reject rules or callback port")
    tid = ctx.unique_id("thr_s03a04")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    res = ctx.sandbox_exec(name, ["python3", "-c", V6_PROBE], timeout=30.0)
    expect(res.returncode != 0, f"IPv6 egress unexpectedly works from {name}")
    res = ctx.sandbox_exec(name, ["sh", "-c", "ip -6 addr show scope global 2>/dev/null || true"], timeout=30.0)
    expect("inet6" not in (res.stdout or ""), f"sandbox {name} holds a global IPv6 address: {(res.stdout or '').strip()}")


def s03_a05(ctx: SuiteContext) -> None:
    tid = "thr_S03_" + "n" * 100 + "_MIXED-LaNg.Unicode!$%@"
    expected = sandbox_name_for_thread(tid)
    expect(len(expected) <= 62, f"derived name exceeds 62 chars: {expected}")
    expect(expected.startswith("room-"), f"derived name missing room- prefix: {expected}")
    expect(all(c in "abcdefghijklmnopqrstuvwxyz0123456789-" for c in expected), f"derived name has illegal chars: {expected}")
    expect(len(expected) > 54 and expected[-9] == "-" and all(c in "0123456789abcdef" for c in expected[-8:]), f"long name lacks hash suffix: {expected}")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    barrier = threading.Barrier(6)
    results: list = [None] * 6
    errors: list[str] = []

    def worker(idx: int) -> None:
        try:
            barrier.wait(timeout=60.0)
            results[idx] = post_sandboxes(ctx, {"action": "wake", "thread": tid}, timeout=300.0)
        except Exception as err:
            errors.append(repr(err))

    workers = [threading.Thread(target=worker, args=(i,), daemon=True) for i in range(6)]
    for w in workers:
        w.start()
    for w in workers:
        w.join(timeout=330.0)
    expect(not any(w.is_alive() for w in workers), "concurrent wake workers stuck")
    expect(not errors, f"concurrent wake raised: {'; '.join(errors)}")
    origins = set()
    for item in results:
        code, body, raw = item
        expect(code == 200 and isinstance(body, dict) and body.get("state") == "awake", f"concurrent wake failed ({code}): {raw}")
        origins.add(body.get("origin"))
    expect(len(origins) == 1, f"concurrent wakes diverged: {origins}")
    row = threads_row(ctx, tid)
    expect(row is not None and row.get("sandbox") == expected, f"sandbox name is not deterministic: {json.dumps(row)} (want {expected})")
    insts = lxc_json(ctx, ["list", "--format=json"])
    names = [i.get("name") for i in insts if isinstance(i, dict)]
    expect(names.count(expected) == 1, f"duplicate containers for {tid}: {names}")


def s03_a06(ctx: SuiteContext) -> None:
    ghost = ctx.unique_id("thr_s03a06ghost")
    code, _, raw = post_sandboxes(ctx, {"action": "lookup"})
    expect(code == 400 and "Missing thread id." in raw, f"lookup without thread is not 400 ({code}): {raw}")
    code, _, raw = post_sandboxes(ctx, {"action": "wake", "thread": ""})
    expect(code == 400 and "Missing thread id." in raw, f"wake with empty thread is not 400 ({code}): {raw}")
    code, _, raw = post_sandboxes(ctx, {"action": "wake", "thread": "   "})
    expect(code == 400, f"wake with blank thread must be 400, got ({code}): {raw}")
    code, _, raw = post_sandboxes(ctx, {"action": "s03-no-such-action", "thread": ghost})
    expect(code == 400 and "Unknown sandbox action" in raw, f"unknown action is not 400 ({code}): {raw}")
    code, _, raw = post_sandboxes(ctx, {"action": "allow_mac", "thread": ghost})
    expect(code == 404, f"allow_mac on missing thread is not 404 ({code}): {raw}")
    code, _, raw = post_sandboxes(ctx, {"action": "unlock_access", "thread": ghost})
    expect(code == 404, f"unlock_access on missing thread is not 404 ({code}): {raw}")
    code, data, raw = post_sandboxes(ctx, {"action": "delete", "thread": ghost})
    expect(code == 200 and data.get("state") == "deleted", f"delete on missing thread is not idempotent ({code}): {raw}")
    code, data, raw = post_sandboxes(ctx, {"action": "stop", "thread": ghost})
    expect(code == 200 and data.get("state") == "asleep", f"stop on missing thread is not idempotent ({code}): {raw}")
    headers = dict(ctx.desktop_headers(use_basic=True))
    headers["Content-Type"] = "application/json"
    code, _, raw = ctx.req("POST", "/api/desktop/sandboxes", headers=headers, raw_bytes=b"[1,2]")
    expect(code == 400 and "object" in raw.lower(), f"non-object body is not 400 ({code}): {raw}")
    code, _, raw = ctx.req("GET", "/api/desktop/s03-no-such-route", headers=ctx.desktop_headers())
    expect(code == 404 and "Unknown desktop route" in raw, f"unknown route is not 404 ({code}): {raw}")


def s03_a07(ctx: SuiteContext) -> None:
    evil = "../../" + ctx.unique_id("thr_s03a07")
    ctx.register_cleanup(lambda: ctx.delete_sandbox(evil))
    code, _, raw = post_sandboxes(ctx, {"action": "wake", "thread": evil}, timeout=120.0)
    expect(code == 400, f"traversal thread must be rejected with 400, got ({code}): {raw}")
    evil = ctx.unique_id("thr_s03a07") + "' OR '1'='1"
    ctx.register_cleanup(lambda e=evil: ctx.delete_sandbox(e))
    code, _, raw = post_sandboxes(ctx, {"action": "wake", "thread": evil}, timeout=120.0)
    expect(code == 400, f"SQL metachar thread must be rejected with 400, got ({code}): {raw}")
    evil = ctx.unique_id("thr_s03a07") + "x" * 2000
    ctx.register_cleanup(lambda e=evil: ctx.delete_sandbox(e))
    code, _, raw = post_sandboxes(ctx, {"action": "wake", "thread": evil}, timeout=120.0)
    expect(code == 400, f"oversized thread must be rejected with 400, got ({code}): {raw}")


def s03_a08(ctx: SuiteContext) -> None:
    csv_tid = ctx.unique_id("thr_s03a08csv")
    wake = ctx.ensure_sandbox(csv_tid, secrets_list="S03_CSV_A, S03_CSV_B", timeout=300.0)
    expect((wake.get("reach") or {}).get("keys") == ["S03_CSV_A", "S03_CSV_B"], f"CSV secrets misparsed: {json.dumps(wake)}")
    code, data, raw = post_sandboxes(ctx, {"action": "secrets", "thread": csv_tid})
    expect(code == 200 and data.get("keys") == ["S03_CSV_A", "S03_CSV_B"], f"CSV secrets view wrong ({code}): {raw}")
    json_tid = ctx.unique_id("thr_s03a08json")
    wake = ctx.ensure_sandbox(json_tid, secrets_list='["S03_JSON_A"]', timeout=300.0)
    expect((wake.get("reach") or {}).get("keys") == ["S03_JSON_A"], f"JSON-string secrets misparsed: {json.dumps(wake)}")
    env_tid = ctx.unique_id("thr_s03a08env")
    ctx.register_cleanup(lambda cleanup_tid=env_tid: ctx.delete_sandbox(cleanup_tid))
    code, w, raw = post_sandboxes(ctx, {"action": "wake", "thread": env_tid, "secrets": ["S03_LOCKED"], "allow_mac": True, "environment_id": "env-s03-locked"}, timeout=300.0)
    expect(code == 200 and w.get("state") == "awake", f"restricted-env wake failed ({code}): {raw}")
    code, data, raw = post_sandboxes(ctx, {"action": "secrets", "thread": env_tid})
    expect(code == 200, f"restricted secrets failed ({code}): {raw}")
    expect(data.get("secrets") == [] and data.get("allow_mac") is False and data.get("mac_jobs") is False, f"restricted env not masked: {json.dumps(data)}")
    expect(data.get("keys") == ["S03_LOCKED"] and data.get("environment") == "env-s03-locked", f"restricted env lost keys or env: {json.dumps(data)}")
    code, data, raw = post_sandboxes(ctx, {"action": "allow_mac", "thread": env_tid})
    expect(code == 200 and data.get("ok") is True, f"allow_mac failed ({code}): {raw}")
    code, data, raw = post_sandboxes(ctx, {"action": "secrets", "thread": env_tid})
    expect(data.get("allow_mac") is False, f"allow_mac escaped restricted env: {json.dumps(data)}")
    code, data, raw = post_sandboxes(ctx, {"action": "unlock_access", "thread": env_tid})
    expect(code == 200 and data.get("ok") is True, f"unlock_access failed ({code}): {raw}")
    code, data, raw = post_sandboxes(ctx, {"action": "secrets", "thread": env_tid})
    expect(data.get("keys") is None and data.get("secrets") == [] and data.get("environment") == "env-s03-locked", f"unlock state wrong: {json.dumps(data)}")


def s03_a09(ctx: SuiteContext) -> None:
    ctx.register_cleanup(lambda: restore_policy_defaults(ctx))
    code, base, raw = ctx.desktop_post("thread-access", {"action": "get"})
    expect(code == 200, f"baseline get failed ({code}): {raw}")
    for bad in ("godmode", "FULL", "Read ", "", "null"):
        code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": bad})
        expect(code == 400, f"level {bad!r} must be 400, got ({code}): {raw}")
    code, after, raw = ctx.desktop_post("thread-access", {"action": "get"})
    expect(code == 200 and after.get("level") == base.get("level"), f"rejected set mutated level: {json.dumps(after)} vs {json.dumps(base)}")


def s03_a10(ctx: SuiteContext) -> None:
    ctx.register_cleanup(lambda: restore_policy_defaults(ctx))
    code, base, raw = ctx.desktop_post("auto-delete", {"action": "get"})
    expect(code == 200, f"baseline get failed ({code}): {raw}")
    for bad in (42, -1, 31, "never", 90.5, "90"):
        code, data, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": bad})
        expect(code == 400, f"days {bad!r} must be 400, got ({code}): {raw}")
    code, after, raw = ctx.desktop_post("auto-delete", {"action": "get"})
    expect(code == 200 and after.get("days") == base.get("days"), f"rejected set mutated policy: {json.dumps(after)} vs {json.dumps(base)}")


def s03_a11(ctx: SuiteContext) -> None:
    for bad in ("not-a-repo", "../../../etc/passwd", "", "owner/", "/name", "a/b/c"):
        code, data, raw = env_req(ctx, {"action": "githubBranches", "repo": bad})
        expect(code == 400, f"repo {bad!r} must be 400, got ({code}): {raw}")
    code, data, raw = env_req(ctx, {"action": "repoSync", "repo": "   "})
    expect(code == 200, f"blank repoSync repo must be a no-op 200 ({code}): {raw}")


def s03_a12(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a12")
    env_id = ctx.unique_id("s03a12env")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    code, wake, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid, "environment_id": env_id}, timeout=300.0)
    expect(code == 200 and wake.get("state") == "awake", f"wake failed ({code}): {raw}")
    reach = wake.get("reach") or {}
    expect(reach.get("environment") == env_id, f"reach must pin environment_id: {json.dumps(wake)}")
    expect(reach.get("allow_mac") is False, f"restricted env must force allow_mac false: {json.dumps(wake)}")
    code, sec, raw = post_sandboxes(ctx, {"action": "secrets", "thread": tid})
    expect(code == 200, f"secrets failed ({code}): {raw}")
    expect(sec.get("secrets") == [], f"restricted env must hide secrets: {json.dumps(sec)}")
    expect(sec.get("allow_mac") is False, f"restricted env must report allow_mac false: {json.dumps(sec)}")
    expect(sec.get("environment") == env_id, f"secrets must echo environment_id: {json.dumps(sec)}")


def s03_a13(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a13")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    res = ctx.sandbox_exec(name, ["sudo", "-k", "-n", "true"], user="cloudroom-agent", timeout=30.0)
    expect(res.returncode == 0, f"NOPASSWD sudo without timestamp failed in {name}: {(res.stderr or '').strip()}")
    res = ctx.sandbox_exec(name, ["sh", "-c", "su -s /bin/sh root -c true </dev/null"], user="cloudroom-agent", timeout=30.0)
    expect(res.returncode != 0, f"su to root succeeded without password in {name}")


def s03_a14(ctx: SuiteContext) -> None:
    host = urllib.parse.urlsplit(ctx.server_url).hostname or ""
    expect(bool(host), f"cannot parse server host from {ctx.server_url}")
    try:
        sock = socket.create_connection((host, 3000), timeout=5.0)
    except OSError:
        sock = None
    expect(sock is None, f"SpacetimeDB :3000 reachable over network at {host}; loopback-only violated")
    if sock is not None:
        sock.close()
    try:
        urllib.request.urlopen(f"http://{host}:3000/v1/ping", timeout=5.0).read()
        open3000 = True
    except Exception:
        open3000 = False
    expect(not open3000, f"SpacetimeDB HTTP reachable at {host}:3000")
    code, _, raw = ctx.req("GET", "/health", timeout=10.0)
    expect(code == 200, f"control-plane health check failed ({code}): {raw}")


def s03_a15(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a15")
    rejected = False
    try:
        ctx.stdb_call("upsert_sandbox", [tid, f"room-malformed-{ctx.run_id}", f"st_malformed_{ctx.run_id}", 29991, "http://127.0.0.1:29991", "a" * 64, {"none": []}, {"some": ""}, {"some": "null"}, True, False, {"stopped": []}, {"stopped": {"none": []}}, 1])
    except Exception:
        rejected = True
    expect(rejected, "non-canonical sandbox row must be rejected by upsert_sandbox reducer")
    bad_loop = False
    try:
        ctx.stdb_call("upsert_loop", [f"lp_bad_{ctx.run_id}", "proj_s03", "bad-cron", json.dumps({"cron": "not a cron"}), json.dumps({"prompt": "hi"}), {"manualOnly": []}])
    except Exception:
        bad_loop = True
    expect(bad_loop, "invalid loop schedule_json must be rejected by upsert_loop reducer")
    code, health, raw = ctx.req("GET", "/health")
    expect(code == 200 and health.get("stdbOk") is True and health.get("degraded") is None, f"rejected writes must not degrade health ({code}): {raw}")


def s03_a16(ctx: SuiteContext) -> None:
    key_a = ctx.unique_id("S03A16A").upper().replace("-", "_")
    code, _, raw = env_req(ctx, {"action": "set", "variables": {key_a: "val-a-111"}})
    expect(code == 200, f"env set failed ({code}): {raw}")
    ctx.register_cleanup(lambda k=key_a: env_req(ctx, {"action": "remove", "name": k}))
    tid = ctx.unique_id("thr_s03a16")
    code, wake, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid, "secrets": [key_a], "allow_mac": False}, timeout=300.0)
    expect(code == 200 and wake.get("state") == "awake", f"wake failed ({code}): {raw}")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    gen = int(wake.get("generation"))
    rows = ctx.stdb_sql_rows(f"SELECT sandbox_name, store_id, generation FROM sandbox WHERE thread_id = '{tid}'")
    expect(bool(rows), f"no sandbox row for {tid}")
    ct, store, db_gen = rows[0][0], rows[0][1], int(rows[0][2])
    retained = {"access": {"Restricted": {"keys": [key_a], "mac": False}}, "parent": None, "store": store, "session": f"cr_s03a16_{ctx.run_id}", "generation": db_gen}
    ctx.stdb_call("set_config", [f"thread-policy.v1.{tid}", json.dumps(retained)])
    res = ctx.server_exec([LXC, "delete", "--force", ct], timeout=120.0)
    expect(res.returncode == 0, f"lxc delete failed: {(res.stderr or '').strip()}")
    ctx.stdb_call("delete_sandbox", [tid])
    code, rewoken, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid, "secrets": "all", "allow_mac": True}, timeout=300.0)
    expect(code == 200 and rewoken.get("state") == "awake" and int(rewoken.get("generation")) == gen + 1, f"auto-deleted re-wake mismatch ({code}): {raw}")
    expect((rewoken.get("reach") or {}).get("keys") == [key_a] and (rewoken.get("reach") or {}).get("allow_mac") is False, f"retained auto-delete policy bypassed: {json.dumps(rewoken)}")
    rows2 = ctx.stdb_sql_rows(f"SELECT sandbox_name, store_id FROM sandbox WHERE thread_id = '{tid}'")
    expect(rows2[0][1] == store, f"retained store_id changed: {rows2[0][1]} != {store}")
    code, _, raw = post_sandboxes(ctx, {"action": "delete", "thread": tid})
    expect(code == 200, f"explicit delete failed ({code}): {raw}")
    code, fresh, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid, "secrets": "all", "allow_mac": True}, timeout=300.0)
    expect(code == 200 and (fresh.get("reach") or {}).get("keys") is None and (fresh.get("reach") or {}).get("allow_mac") is True, f"explicit delete did not clear retained policy: {json.dumps(fresh)}")


def s03_a17(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a17")
    ctx.register_cleanup(lambda cleanup_tid=tid: ctx.delete_sandbox(cleanup_tid))
    outcomes: list = []

    def one() -> None:
        try:
            code, data, raw = post_sandboxes(ctx, {"action": "wake", "thread": tid}, timeout=300.0)
            outcomes.append((code, (data or {}).get("state"), (data or {}).get("token")))
        except Exception as err:
            outcomes.append(("exc", str(err)[:120], ""))

    workers = [threading.Thread(target=one, daemon=True) for _ in range(2)]
    for w in workers:
        w.start()
    for w in workers:
        w.join(timeout=330.0)
    expect(len(outcomes) == 2, f"both concurrent wakes must report: {outcomes}")
    for code, state, _ in outcomes:
        expect(code == 200 and state == "awake", f"concurrent wake must end awake: {outcomes}")
    expect(outcomes[0][2] and outcomes[0][2] == outcomes[1][2], f"concurrent wakes must converge on one token: {outcomes}")
    code, awake, raw = post_sandboxes(ctx, {"action": "awake"})
    ids = [s.get("thread") for s in awake.get("sandboxes", [])]
    expect(ids.count(tid) == 1, f"exactly one awake row expected: {ids}")


def s03_a18(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a18")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    before = ctx.server_exec([LXC, "config", "get", name, "limits.memory"], timeout=30.0)
    bad_payloads = [
        {"thread": tid, "memory": "-1GiB", "cpu": "2"},
        {"thread": tid, "memory": "0GiB", "cpu": "2"},
        {"thread": tid, "memory": "8XB", "cpu": "2"},
        {"thread": tid, "memory": "12GiB", "cpu": "0"},
        {"thread": tid, "memory": "12GiB", "cpu": "-2"},
        {"thread": tid, "memory": "12GiB", "cpu": "two"},
        {"memory": "12GiB", "cpu": "2"},
        {"thread": ctx.unique_id("thr_s03a18ghost"), "memory": "12GiB", "cpu": "2"},
    ]
    for payload in bad_payloads:
        code, data, raw = ctx.desktop_post("sandbox-resize", payload, use_basic=True, timeout=60.0)
        if code == 200 and data == {}:
            raise PlannedGap("sandbox-resize returns the stub empty object; live resize unimplemented")
        expect(code in (400, 404, 422), f"resize accepted {json.dumps(payload)} ({code}): {raw}")
    after = ctx.server_exec([LXC, "config", "get", name, "limits.memory"], timeout=30.0)
    expect(after.returncode == before.returncode and (after.stdout or "") == (before.stdout or ""), "rejected resize mutated LXD limits")


def s03_a19(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a19")
    wake = ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    store = store_id_for_thread(tid)
    code, _, _ = ctx.core_req("POST", "sandbox", token=wake["token"], store_id=store, body={"action": "disk"})
    if code == 404:
        raise PlannedGap("core sandbox disk inspection is 404; disk accounting unimplemented")
    for paths in (["../../../../etc/passwd"], ["/etc/shadow"], ["/"], ["/etc/cloudroom/core.env"], [""]):
        code, _, raw = ctx.core_req("POST", "sandbox", token=wake["token"], store_id=store, body={"action": "clear-disk", "paths": paths})
        expect(code in (400, 403, 422), f"clear-disk accepted escape {json.dumps(paths)} ({code}): {raw}")
    code, _, raw = ctx.core_req("POST", "sandbox", token="0" * 64, store_id=store, body={"action": "clear-disk", "paths": ["/tmp"]})
    expect(code == 401, f"clear-disk with bad token is not 401 ({code}): {raw}")
    code, _, raw = ctx.core_req("POST", "sandbox", token=wake["token"], store_id="st_ffffffffffffffff", body={"action": "clear-disk", "paths": ["/tmp"]})
    expect(code == 401, f"clear-disk with bad store is not 401 ({code}): {raw}")
    res = ctx.sandbox_exec(name, ["cat", "/etc/passwd"], timeout=30.0)
    expect(res.returncode == 0 and "root:" in (res.stdout or ""), f"passwd damaged after escape attempts in {name}")


def s03_a20(ctx: SuiteContext) -> None:
    tid = ctx.unique_id("thr_s03a20")
    ctx.ensure_sandbox(tid, timeout=300.0)
    name = sandbox_name_of(ctx, tid)
    for host, port in (("169.254.169.254", 80), ("10.244.0.1", 3000), ("192.168.1.1", 11434)):
        expect_tcp_blocked(ctx, name, host, port)
    for target in ("http://169.254.169.254/latest/meta-data/", "http://10.244.0.1:3000/v1/database/cloudroom/sql", "http://192.168.1.1:11434/api/generate"):
        code, _, raw = ctx.desktop_post("local-models", {"action": "proxy", "thread": tid, "url": target}, use_basic=True, timeout=60.0)
        if code == 404:
            raise PlannedGap("desktop route local-models is 404; local-model bridge unimplemented")
        expect(code in (400, 403, 422), f"model bridge proxied SSRF target {target} ({code}): {raw}")


def get_manifest() -> SliceManifest:
    return SliceManifest(
        slice_id="S03",
        name="Sandbox Lifecycle, Unified Activation, Policy Retention, Network and Privilege Isolation",
        owner_file="e2e/suite/slices/s03_sandbox_lifecycle_isolation.py",
        domain="sandbox lifecycle, unified activation, policy retention, network ACL isolation, privilege boundary, CoW storage, reaper and LRU, sizing and local-model bridge",
        scenarios=(
            ScenarioSpec(id="S03-N-01", slice_id="S03", title="Fresh thread wakes to full awake view", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/wake", "ADR-0006"), oracle="lookup is new before wake; wake is awake with origin, coreUrl, 64-hex token, default reach, and template or spare startup", fn=s03_n01, timeout_s=300.0),
            ScenarioSpec(id="S03-N-02", slice_id="S03", title="Repeat wake reuses running sandbox", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/reuse", "ADR-0006"), oracle="second wake returns identical origin and token with reuse startup source", fn=s03_n02, timeout_s=300.0),
            ScenarioSpec(id="S03-N-03", slice_id="S03", title="Stop, restore, and resume preserve identity", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/stop-resume", "ADR-0006"), oracle="stop and restore report asleep; re-wake is awake with identical origin and token and resume source", fn=s03_n03, timeout_s=300.0),
            ScenarioSpec(id="S03-N-04", slice_id="S03", title="Archive and delete end the lifecycle", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/archive-delete", "ADR-0006"), oracle="archive reports archived and re-wake works; delete reports deleted, lookup is new, threads drops it, records still answers 200, remove is idempotent", fn=s03_n04, timeout_s=600.0),
            ScenarioSpec(id="S03-N-05", slice_id="S03", title="Control-plane reads, label, move, warm", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/reads",), oracle="awake, threads, and children list parent and child; label round-trips session; move is awake; warm is ok", fn=s03_n05, timeout_s=600.0),
            ScenarioSpec(id="S03-N-06", slice_id="S03", title="Secrets array allowlist", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/secrets",), oracle="wake with a secrets array surfaces identical keys in reach and in the secrets view with found and unlockable flags", fn=s03_n06, timeout_s=300.0),
            ScenarioSpec(id="S03-N-07", slice_id="S03", title="action-graph CLI round-trip", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/cli",), oracle="CLI wake, lookup, awake, stop, and delete return the same states as the HTTP API", fn=s03_n07, requires_server_exec=True, timeout_s=600.0),
            ScenarioSpec(id="S03-N-08", slice_id="S03", title="Gateway callback, DNS, and TCP 53 allowed", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/network-acl/allow", "ADR-0002"), oracle="GET 10.244.0.1:9860/health returns 200 and UDP plus TCP DNS to :53 answer from inside the sandbox", fn=s03_n08, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-N-09", slice_id="S03", title="Drain contract before stop", kind="normal", feature_status="implemented", targets=("bridge_http", "core_loopback"), inventory_refs=("S03/reaper/drain", "ADR-0006"), oracle="POST /v1/drain with hold true returns a boolean drained flag and stop then reaches asleep", fn=s03_n09, timeout_s=300.0),
            ScenarioSpec(id="S03-N-10", slice_id="S03", title="CoW pool and file isolation", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/cow", "ADR-0005"), oracle="profile root pool driver is btrfs or zfs; a file written in one sandbox is absent in its sibling and survives stop and resume", fn=s03_n10, requires_server_exec=True, timeout_s=600.0),
            ScenarioSpec(id="S03-N-11", slice_id="S03", title="Sandbox privilege boundary", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/privilege", "ADR-0003"), oracle="security.privileged is false, agent sudo passes, primary group only, template-guard set, udisks2 masked, agent_sudo true, core.env 0640 root-owned, room-cli present", fn=s03_n11, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-N-12", slice_id="S03", title="LRU eviction under max_running", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/reaper-lru", "ADR-0006"), oracle="the oldest sandbox sleeps first once the running cap is hit while the newest stays awake; skips when the cap is unobservable", fn=s03_n12, timeout_s=900.0),
            ScenarioSpec(id="S03-N-13", slice_id="S03", title="Static plan contracts hold", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/mode-usage",), oracle="mode, usage, usage_wave, usage_view, thread_credits, and capabilities return self-hosted unlimited constants", fn=s03_n13, timeout_s=120.0),
            ScenarioSpec(id="S03-N-14", slice_id="S03", title="Environment secrets redact values", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/environment",), oracle="set echoes only a tail hint, get lists the key, and remove deletes it", fn=s03_n14, timeout_s=120.0),
            ScenarioSpec(id="S03-N-15", slice_id="S03", title="Setup email mcp repos and sync round-trip", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/environment",), oracle="setup, commitEmail, mcp, addRepo, and repoSync each round-trip and each removal sticks", fn=s03_n15, timeout_s=120.0),
            ScenarioSpec(id="S03-N-16", slice_id="S03", title="Thread access lower never raises", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/thread-access",), oracle="get, set, and lower follow full, read, off monotonicity and finish restored to full", fn=s03_n16, timeout_s=120.0),
            ScenarioSpec(id="S03-N-17", slice_id="S03", title="Auto-delete policy accepts the allowlist", kind="normal", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/auto-delete",), oracle="set, get, and deleted follow the null, 30, 90 contract and finish restored to null", fn=s03_n17, timeout_s=120.0),
            ScenarioSpec(id="S03-N-18", slice_id="S03", title="unlock_access reconciles secrets live", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/activation/unlock",), oracle="restricted wake hides the third key and unlock_access clears secrets, grants mac, and reconciles the missing key into the sandbox env file", fn=s03_n18, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-N-19", slice_id="S03", title="Canonical sandbox row decodes", kind="normal", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/activation/canonical",), oracle="a canonical sandbox row keeps health stdbOk true and secrets decodes found with null keys, null environment, and allow_mac true", fn=s03_n19, requires_server_exec=True, timeout_s=120.0),
            ScenarioSpec(id="S03-N-20", slice_id="S03", title="Live resize applies LXD limits", kind="normal", feature_status="planned", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/sizing",), oracle="sandbox-resize echoes applied memory and cpu and LXD limits.memory and limits.cpu match; PlannedGap while the stub returns empty object", fn=s03_n20, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-N-21", slice_id="S03", title="Disk inspection and clear-disk", kind="normal", feature_status="planned", targets=("bridge_http", "core_loopback"), inventory_refs=("S03/sizing",), oracle="core sandbox disk reports used and limit bytes and clear-disk on temp dirs returns reclaimed_bytes", fn=s03_n21, timeout_s=300.0),
            ScenarioSpec(id="S03-N-22", slice_id="S03", title="Local-model bridge route", kind="normal", feature_status="planned", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/local-models",), oracle="local-models status lists an endpoint URL that answers 200 from inside the sandbox", fn=s03_n22, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-01", slice_id="S03", title="RFC1918, link-local, and CGNAT egress blocked", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/network-acl/egress", "ADR-0002"), oracle="TCP to 10/8, 172.16/12, 192.168/16, 169.254.169.254, and 100.64/10 never connects from inside the sandbox", fn=s03_a01, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-02", slice_id="S03", title="Gateway non-callback ports and ICMP blocked", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/network-acl/gateway", "ADR-0002"), oracle="gateway ports 3000, 22, 39886, and 39887 never connect and ping to the gateway fails", fn=s03_a02, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-03", slice_id="S03", title="Lateral container traffic blocked", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/network-acl/lateral", "ADR-0002"), oracle="TCP from one sandbox to its sibling bridge IP on ports 9840 and 22 never connects", fn=s03_a03, requires_server_exec=True, timeout_s=600.0),
            ScenarioSpec(id="S03-A-04", slice_id="S03", title="IPv6 disabled and ACL attached", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/network-acl/ipv6", "ADR-0002"), oracle="bridge ipv6.address is none, security.acls is set, the ACL holds reject and 9860 rules, and the sandbox has no v6 egress or global address", fn=s03_a04, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-05", slice_id="S03", title="Deterministic naming and concurrent wake", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/naming",), oracle="a long special-char thread maps to one 62-char-max LXD name with hash suffix and six racing wakes yield a single container", fn=s03_a05, requires_server_exec=True, timeout_s=420.0),
            ScenarioSpec(id="S03-A-06", slice_id="S03", title="Sandbox error contract", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/errors",), oracle="missing or blank thread is 400, unknown action is 400, missing allow_mac and unlock are 404, delete and stop are idempotent, bad body and route are rejected", fn=s03_a06, timeout_s=120.0),
            ScenarioSpec(id="S03-A-07", slice_id="S03", title="Traversal, SQL, and oversized thread ids rejected", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/errors",), oracle="path traversal, SQL metachar, and 2000-char thread ids are each rejected with 400 and create nothing", fn=s03_a07, timeout_s=300.0),
            ScenarioSpec(id="S03-A-08", slice_id="S03", title="Secrets variants and restricted environment", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/secrets",), oracle="CSV and JSON-string secrets parse to key lists; a restricted environment masks secrets and mac flags and survives allow_mac and unlock", fn=s03_a08, timeout_s=600.0),
            ScenarioSpec(id="S03-A-09", slice_id="S03", title="Bad access levels change nothing", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/thread-access",), oracle="invalid levels return 400 and the stored level is unchanged", fn=s03_a09, timeout_s=120.0),
            ScenarioSpec(id="S03-A-10", slice_id="S03", title="Bad retention values change nothing", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/auto-delete",), oracle="non-allowlist days return 400 and the stored policy is unchanged", fn=s03_a10, timeout_s=120.0),
            ScenarioSpec(id="S03-A-11", slice_id="S03", title="Bad github repo shapes rejected", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/environment",), oracle="malformed repos return 400 and a blank repoSync repo is a no-op 200", fn=s03_a11, timeout_s=120.0),
            ScenarioSpec(id="S03-A-12", slice_id="S03", title="Environment id locks down secrets", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/environment",), oracle="wake with environment_id pins reach, forces allow_mac false, and hides secrets", fn=s03_a12, timeout_s=300.0),
            ScenarioSpec(id="S03-A-13", slice_id="S03", title="Sudo needs no timestamp and su fails", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/privilege", "ADR-0003"), oracle="sudo -k -n true passes as cloudroom-agent and su to root fails without a password", fn=s03_a13, requires_server_exec=True, timeout_s=120.0),
            ScenarioSpec(id="S03-A-14", slice_id="S03", title="SpacetimeDB loopback-only and control-plane health", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/network-acl/loopback",), oracle="TCP and HTTP to server port 3000 fail from the runner while GET health returns 200", fn=s03_a14, timeout_s=120.0),
            ScenarioSpec(id="S03-A-15", slice_id="S03", title="Non-canonical sandbox and loop rows rejected at write boundary", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/activation/write-boundary",), oracle="malformed sandbox rows and invalid loop schedules are rejected by SpacetimeDB reducers and health stays stdbOk true", fn=s03_a15, requires_server_exec=True, timeout_s=120.0),
            ScenarioSpec(id="S03-A-16", slice_id="S03", title="Retained policy survives re-wake, dies on delete", kind="adversarial", feature_status="implemented", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/activation/retained-policy",), oracle="a retained restricted policy and store_id survive container loss and re-wake but an explicit delete clears them", fn=s03_a16, requires_server_exec=True, timeout_s=600.0),
            ScenarioSpec(id="S03-A-17", slice_id="S03", title="Concurrent wakes converge", kind="adversarial", feature_status="implemented", targets=("bridge_http",), inventory_refs=("S03/lifecycle/locks",), oracle="two racing wakes both end awake on one token with a single awake row", fn=s03_a17, timeout_s=420.0),
            ScenarioSpec(id="S03-A-18", slice_id="S03", title="Resize rejects invalid bounds", kind="adversarial", feature_status="planned", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/sizing",), oracle="negative, zero, bad-unit, missing, and ghost resizes are 400, 404, or 422 and LXD limits stay unchanged", fn=s03_a18, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-19", slice_id="S03", title="Clear-disk rejects escapes", kind="adversarial", feature_status="planned", targets=("bridge_http", "core_loopback"), inventory_refs=("S03/sizing",), oracle="path escapes are 400, 403, or 422, bad token and store are 401, and passwd stays intact", fn=s03_a19, requires_server_exec=True, timeout_s=300.0),
            ScenarioSpec(id="S03-A-20", slice_id="S03", title="Model bridge blocks SSRF", kind="adversarial", feature_status="planned", targets=("bridge_http", "lxd_server"), inventory_refs=("S03/local-models",), oracle="direct RFC1918 probes stay blocked and proxying metadata or RFC1918 URLs is rejected", fn=s03_a20, requires_server_exec=True, timeout_s=300.0),
        ),
    )
