from __future__ import annotations

import base64
import hashlib
import json

from ..client import SuiteContext
from ..icd import PreconditionSkip, ScenarioSpec, SliceManifest, expect

OWNER = "e2e/suite/slices/s01_auth_identity_policies.py"

STUB_PATHS = (
    "popups",
    "leaderboard",
    "referrals",
    "wrapped",
    "gpu",
    "gpu-offer",
    "loop-offer",
    "setup-events",
    "shares",
    "org",
    "push",
    "snippets",
    "plugins",
    "project-shares",
    "connectors",
    "decide",
    "director",
    "inference",
    "uncensored",
    "sandbox-resize",
    "setup-share",
    "project-suggest",
    "refusal-check",
    "search-rank",
    "skill-rank",
    "usage-request",
    "voice-token",
    "config",
)

CORE_SAAS_OPS = ("hosting", "storage", "connectors", "snippets", "mac", "limit")

THREAD_LEVELS = ("off", "read", "full")

SPOOF_CALLER_TOKEN = "s01-spoof-probe-token"

PROXY_HEALTH_URL = "http://127.0.0.1:39887/__tailnet_proxy_health"
PROXY_BASE_URL = "http://127.0.0.1:39887"
GUI_BASE_URL = "http://127.0.0.1:39886"


def _store_id(thread_id: str) -> str:
    digest = hashlib.sha256(thread_id.encode("utf-8")).hexdigest()
    return "st_" + digest[:16]


def _b64(text: str) -> str:
    return base64.b64encode(text.encode("utf-8")).decode("ascii")


def _current_thread_level(ctx: SuiteContext) -> str:
    code, data, raw = ctx.desktop_post("thread-access", {"action": "get"})
    expect(code == 200 and isinstance(data, dict), "thread-access get (" + str(code) + "): " + raw)
    expect(data.get("level") in THREAD_LEVELS, "unknown level: " + raw)
    return data["level"]


def _current_auto_days(ctx: SuiteContext):
    code, data, raw = ctx.desktop_post("auto-delete", {"action": "get"})
    expect(code == 200 and isinstance(data, dict), "auto-delete get (" + str(code) + "): " + raw)
    expect(data.get("days") in (None, 30, 90, 180, 365), "unknown days: " + raw)
    return data["days"]


def _curl_status(ctx: SuiteContext, url: str, headers=None, method: str = "GET"):
    argv = [
        "curl",
        "--disable",
        "--noproxy",
        "*",
        "--silent",
        "--output",
        "/dev/null",
        "--max-time",
        "8",
        "--write-out",
        "%{http_code}",
        "-X",
        method,
        url,
    ]
    for key, value in (headers or {}).items():
        argv.extend(["-H", key + ": " + value])
    res = ctx.server_exec(argv, timeout=20.0)
    if res.returncode != 0:
        return None
    try:
        return int(res.stdout.strip())
    except ValueError:
        return None


def n01_health_get(ctx: SuiteContext) -> None:
    for path in ("/health", "/healthz"):
        code, data, raw = ctx.req("GET", path)
        expect(code == 200, "GET " + path + " status " + str(code) + ": " + raw)
        expect(isinstance(data, dict) and data.get("ok") is True, "GET " + path + " ok: " + raw)
        expect(isinstance(data.get("uptimeSec"), int) and data["uptimeSec"] >= 0, "uptimeSec: " + raw)
        expect(isinstance(data.get("sandboxes"), int), "sandboxes count: " + raw)
        expect(data.get("stdbOk") in (True, False), "stdbOk: " + raw)
        if data.get("stdbOk") is False:
            expect(data.get("degraded") is True, "stdb down without degraded: " + raw)
        if "lxc" in data:
            lxc = data["lxc"]
            expect(isinstance(lxc, dict) and lxc.get("ok") is True, "lxc block: " + raw)
            expect(lxc.get("backend") == "lxd", "lxc backend: " + raw)
        if "lxcError" in data:
            expect(data.get("degraded") is True, "lxc error without degraded: " + raw)
        expect("activeTemplate" in data or "templateStateError" in data, "template field: " + raw)
        if "activeTemplate" in data:
            expect(data["activeTemplate"] is None or isinstance(data["activeTemplate"], str), "activeTemplate: " + raw)
        if "degraded" in data:
            expect(data["degraded"] is True, "degraded present but not true: " + raw)
        if "machineGatePort" in data:
            expect(isinstance(data["machineGatePort"], int) and data["machineGatePort"] != 0, "machineGatePort: " + raw)


def n02_health_head_and_method(ctx: SuiteContext) -> None:
    for path in ("/health", "/healthz"):
        code, _data, raw = ctx.req("HEAD", path)
        expect(code == 200, "HEAD " + path + " status " + str(code) + ": " + raw)
    code, _data, raw = ctx.req("POST", "/health")
    expect(code == 405, "POST /health status " + str(code) + ": " + raw)


def n03_bootstrap_handoff_and_redeem(ctx: SuiteContext) -> None:
    bearer = "Bearer " + ctx.bootstrap_token
    for method in ("GET", "POST"):
        code, hdrs, data, raw = ctx.req_with_headers(method, "/api/desktop/handoff", headers={"Authorization": bearer})
        expect(code == 200 and isinstance(data, dict), method + " handoff (" + str(code) + "): " + raw)
        expect(isinstance(data.get("account", {}).get("id"), str) and data["account"]["id"] != "", "account id: " + raw)
        expect(isinstance(data.get("sandboxes", {}).get("token"), str) and len(data["sandboxes"]["token"]) == 64, "desktop token: " + raw)
        expect(hdrs.get("cache-control") == "no-store", "handoff cache-control: " + str(hdrs))
    code, _hdrs, data, raw = ctx.req_with_headers("POST", "/api/desktop/redeem", headers={"Authorization": bearer})
    expect(code == 200 and isinstance(data, dict) and len(data["sandboxes"]["token"]) == 64, "redeem (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("GET", "/api/desktop/handoff", headers={"Authorization": "BEARER " + ctx.bootstrap_token})
    expect(code == 200, "uppercase BEARER scheme (" + str(code) + "): " + raw)


def n04_desktop_bearer_basic_parity(ctx: SuiteContext) -> None:
    ctx.bootstrap_handoff()
    for use_basic in (False, True):
        tag = "basic=" + str(use_basic)
        code, data, raw = ctx.desktop_post("sign-out", {}, use_basic=use_basic)
        expect(code == 200 and data == {"ok": True}, "sign-out " + tag + " (" + str(code) + "): " + raw)
        code, data, raw = ctx.desktop_req("GET", "connect", None, use_basic=use_basic)
        expect(code == 200 and data.get("connected") is True, "connect " + tag + " (" + str(code) + "): " + raw)
        expect(isinstance(data.get("url"), str) and data["url"] != "", "connect url " + tag + ": " + raw)
        code, data, raw = ctx.desktop_post("usage", {}, use_basic=use_basic)
        expect(code == 200 and data.get("plan") == "self-hosted", "usage " + tag + " (" + str(code) + "): " + raw)
        code, data, raw = ctx.desktop_post("thread-access", {"action": "get"}, use_basic=use_basic)
        expect(code == 200 and data.get("level") in THREAD_LEVELS, "thread-access " + tag + " (" + str(code) + "): " + raw)


def n05_stdb_snapshot_auth_parity(ctx: SuiteContext) -> None:
    auth = ctx.bootstrap_handoff()
    for header in (auth["bearer_auth"], auth["basic_auth"]):
        code, data, raw = ctx.req("GET", "/api/stdb/snapshot", headers={"Authorization": header})
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "snapshot (" + str(code) + "): " + raw)
        expect(data.get("consolidationPhase") == "2A", "consolidationPhase: " + raw)
        expect(isinstance(data.get("counts"), dict), "counts: " + raw)
    probe = ctx.unique_id("s01snap")
    code, data, raw = ctx.stdb_req("GET", "/api/stdb/threads/" + probe + "/events")
    expect(code == 200 and data.get("ok") is True and isinstance(data.get("events"), list), "thread-events (" + str(code) + "): " + raw)


def n06_thread_access_roundtrip(ctx: SuiteContext) -> None:
    orig = _current_thread_level(ctx)
    ctx.register_cleanup(lambda lv=orig: ctx.desktop_post("thread-access", {"action": "set", "level": lv}))
    code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "read"})
    expect(code == 200 and data.get("level") == "read", "set read (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "full"})
    expect(code == 200 and data.get("level") == "full", "set full (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "read"})
    expect(code == 200 and data.get("level") == "read", "lower read (" + str(code) + "): " + raw)
    expect(_current_thread_level(ctx) == "read", "level did not persist")
    code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": orig})
    expect(code == 200 and data.get("level") == orig, "restore (" + str(code) + "): " + raw)


def n07_auto_delete_roundtrip(ctx: SuiteContext) -> None:
    orig = _current_auto_days(ctx)
    ctx.register_cleanup(lambda dv=orig: ctx.desktop_post("auto-delete", {"action": "set", "days": dv}))
    code, data, raw = ctx.desktop_post("auto-delete", {"action": "deleted"})
    expect(code == 200 and data.get("threads") == [], "deleted (" + str(code) + "): " + raw)
    for days in (30, 90, 180, 365, None):
        code, data, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": days})
        expect(code == 200 and data.get("days") == days, "set " + repr(days) + " (" + str(code) + "): " + raw)
        code, data, raw = ctx.desktop_post("auto-delete", {"action": "get"})
        expect(code == 200 and data.get("days") == days, "get after set " + repr(days) + " (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": orig})
    expect(code == 200 and data.get("days") == orig, "restore (" + str(code) + "): " + raw)


def n08_saas_stubs_authenticated(ctx: SuiteContext) -> None:
    ctx.bootstrap_handoff()
    expect(len(STUB_PATHS) == 28, "stub inventory drift: " + str(len(STUB_PATHS)))
    for route in STUB_PATHS:
        for method in ("GET", "POST"):
            code, data, raw = ctx.desktop_req(method, route, {})
            expect(code == 200 and data == {}, method + " stub " + route + " (" + str(code) + "): " + raw)
    code, hdrs, _data, _raw = ctx.req_with_headers("GET", "/api/desktop/gpu", headers=ctx.desktop_headers())
    expect(code == 200 and hdrs.get("cache-control") == "no-store", "stub cache-control")


def n09_vps_usage_mode_shapes(ctx: SuiteContext) -> None:
    code, data, raw = ctx.desktop_post("vps", {})
    expect(code == 200 and data.get("connected") is False and data.get("state") == "disconnected", "vps status (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("vps", {"action": "code"})
    expect(code == 200 and data.get("code") == "SELFHOST", "vps code (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("vps", {"action": "nonsense"})
    expect(code == 200 and data.get("state") == "disconnected", "vps unknown action (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("usage", {})
    expect(code == 200 and data.get("plan") == "self-hosted" and data.get("credits_limit") == 999999, "usage (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("sandboxes", {"action": "mode"})
    expect(code == 200 and data.get("sandboxes") is True and data.get("plan") == "self-hosted", "mode (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("sandboxes", {"action": "usage"})
    expect(code == 200 and data.get("plan") == "self-hosted", "sandboxes usage (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("sandboxes", {"action": "usage_wave"})
    expect(code == 200 and data.get("wave") is None, "usage_wave (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("sandboxes", {"action": "usage_view"})
    expect(code == 200 and data.get("rows") == [] and data.get("plan") == "self-hosted", "usage_view (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("sandboxes", {"action": "thread_credits"})
    expect(code == 200 and data.get("minutes") == [] and data.get("gpu") == [], "thread_credits (" + str(code) + "): " + raw)
    code, _data, raw = ctx.desktop_req("GET", "usage/", None)
    expect(code == 200, "trailing-slash usage (" + str(code) + "): " + raw)


def n10_core_valid_auth_baseline(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("s01core")
    wake = ctx.ensure_sandbox(thread)
    token = wake["token"]
    store = _store_id(thread)
    code, data, raw = ctx.core_req("GET", "usage", token=token, store_id=store)
    expect(code == 200 and data.get("plan") == "self-hosted", "core usage (" + str(code) + "): " + raw)


def n11_proxy_health(ctx: SuiteContext) -> None:
    res = ctx.server_exec(["curl", "--disable", "--noproxy", "*", "--silent", "--show-error", "--max-time", "5", PROXY_HEALTH_URL], timeout=20.0)
    if res.returncode != 0:
        raise PreconditionSkip("tailnet proxy not listening: " + res.stderr.strip())
    try:
        payload = json.loads(res.stdout)
    except ValueError:
        raise PreconditionSkip("tailnet proxy health not JSON: " + res.stdout[:200])
    expect(payload.get("ok") is True, "proxy health ok: " + res.stdout[:200])
    expect(str(payload.get("upstream")).startswith("http"), "proxy upstream: " + res.stdout[:200])


def n12_auth_scheme_tolerance(ctx: SuiteContext) -> None:
    auth = ctx.bootstrap_handoff()
    dtok = auth["desktop_token"]
    acct = auth["account_id"]
    encoded = _b64(acct + ":" + dtok)
    for header in ("bearer " + dtok, "BEARER " + dtok, "  Bearer " + dtok + "  ", "basic " + encoded, "BASIC " + encoded):
        code, _data, raw = ctx.req("GET", "/api/desktop/sign-out", headers={"Authorization": header})
        expect(code == 200, "scheme variant " + repr(header[:12]) + " (" + str(code) + "): " + raw)


def a01_bootstrap_matrix(ctx: SuiteContext) -> None:
    good = ctx.bootstrap_token
    auth = ctx.bootstrap_handoff()
    dtok = auth["desktop_token"]
    vectors = [
        ("missing", None),
        ("empty", ""),
        ("bare-bearer", "Bearer "),
        ("bare-basic", "Basic "),
        ("wrong", "Bearer wrong-bootstrap-token"),
        ("prefix", "Bearer " + good[:16]),
        ("clipped", "Bearer " + good[:-2]),
        ("garbage-suffix", "Bearer " + good + " garbage"),
        ("no-scheme", good),
        ("basic-scheme", "Basic " + _b64("x:" + good)),
        ("token-scheme", "Token " + good),
        ("desktop-as-bootstrap", "Bearer " + dtok),
    ]
    for name, header in vectors:
        headers = {} if header is None else {"Authorization": header}
        for method, path in (("GET", "/api/desktop/handoff"), ("POST", "/api/desktop/handoff"), ("POST", "/api/desktop/redeem")):
            code, data, raw = ctx.req(method, path, headers=headers)
            expect(code == 401 and isinstance(data, dict) and data.get("code") == "bootstrap_unauthorized", name + " " + method + " " + path + " (" + str(code) + "): " + raw)
    code, hdrs, _data, _raw = ctx.req_with_headers("GET", "/api/desktop/handoff")
    expect(code == 401 and hdrs.get("cache-control") == "no-store", "bootstrap 401 cache-control")
    code, data, raw = ctx.req("GET", "/api/desktop/redeem", headers={"Authorization": "Bearer " + good})
    expect(code == 401 and data.get("code") == "desktop_signed_out", "GET redeem with bootstrap (" + str(code) + "): " + raw)


def a02_desktop_matrix(ctx: SuiteContext) -> None:
    auth = ctx.bootstrap_handoff()
    dtok = auth["desktop_token"]
    acct = auth["account_id"]
    vectors = [
        None,
        "",
        "Bearer ",
        "Basic ",
        "Bearer",
        "Basic",
        "Bearer wrong-token",
        "Bearer " + dtok + " trailing",
        "Bearer " + dtok[:-2],
        "Token " + dtok,
        dtok,
        "Basic !!!",
        "Basic " + _b64("no-colon-here"),
        "Basic " + _b64("wrong-account:" + dtok),
        "Basic " + _b64(acct + ":wrong-token"),
        "Basic " + _b64(acct + ":" + dtok + ":extra"),
        "Basic " + base64.b64encode(b"\xff\xfe:abc").decode("ascii"),
        "Bearer " + "A" * 8192,
    ]
    for header in vectors:
        headers = {} if header is None else {"Authorization": header}
        code, data, raw = ctx.req("GET", "/api/desktop/sign-out", headers=headers)
        label = "missing" if header is None else repr(header[:24])
        expect(code == 401 and isinstance(data, dict) and data.get("code") == "desktop_signed_out", label + " (" + str(code) + "): " + raw)
    code, data, raw = ctx.req("POST", "/api/desktop/usage", headers={"Authorization": "Bearer wrong"}, body={})
    expect(code == 401 and data.get("code") == "desktop_signed_out", "bad auth POST usage (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("POST", "/api/desktop/usage", headers={"Authorization": "Bearer wrong"}, raw_bytes=b"[not json")
    expect(code == 401, "auth must precede body parsing (" + str(code) + "): " + raw)


def a03_stdb_unauthenticated(ctx: SuiteContext) -> None:
    bad = {"Authorization": "Bearer wrong-token"}
    code, data, raw = ctx.req("GET", "/api/stdb/snapshot")
    expect(code == 401 and data.get("code") == "desktop_signed_out", "snapshot anon (" + str(code) + "): " + raw)
    code, data, raw = ctx.req("GET", "/api/stdb/snapshot", headers=bad)
    expect(code == 401 and data.get("code") == "desktop_signed_out", "snapshot bad (" + str(code) + "): " + raw)
    code, data, raw = ctx.req("GET", "/api/stdb/threads/thr_probe/events")
    expect(code == 401 and data.get("code") == "desktop_signed_out", "events anon (" + str(code) + "): " + raw)
    code, data, raw = ctx.req("GET", "/api/stdb/threads/thr_probe/events", headers=bad)
    expect(code == 401 and data.get("code") == "desktop_signed_out", "events bad (" + str(code) + "): " + raw)


def a04_core_auth_and_routing_matrix(ctx: SuiteContext) -> None:
    thread_a = ctx.unique_id("s01a")
    thread_b = ctx.unique_id("s01b")
    wake_a = ctx.ensure_sandbox(thread_a)
    wake_b = ctx.ensure_sandbox(thread_b)
    token_a = wake_a["token"]
    token_b = wake_b["token"]
    store_a = _store_id(thread_a)
    store_b = _store_id(thread_b)
    code, _data, raw = ctx.core_req("GET", "usage", token=token_a, store_id=store_a)
    expect(code == 200, "control A (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("GET", "usage", token=token_b, store_id=store_b)
    expect(code == 200, "control B (" + str(code) + "): " + raw)
    for token, store, name in ((token_a, store_b, "A-token/B-store"), (token_b, store_a, "B-token/A-store")):
        code, _data, raw = ctx.core_req("GET", "usage", token=token, store_id=store)
        expect(code == 401, "cross-spoof " + name + " (" + str(code) + "): " + raw)
    code, data, raw = ctx.core_req("GET", "usage", token="wrong-token", store_id=store_a)
    expect(code == 401, "wrong bearer (" + str(code) + "): " + raw)
    expect(data.get("error") == "This Core is not signed in to Cloudroom.", "core 401 shape: " + raw)
    code, _data, raw = ctx.req("GET", "/api/core/usage", headers={"X-Cloudroom-Store": store_a})
    expect(code == 401, "missing bearer (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("GET", "/api/core/usage", headers={"Authorization": "Bearer " + token_a})
    expect(code == 401, "missing store (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("GET", "usage", token=token_a, store_id="")
    expect(code == 401, "empty store (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("GET", "usage", token=token_a, store_id="st_deadbeefdeadbeef")
    expect(code == 401, "unknown store (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("GET", "/api/core/usage", headers={"Authorization": "Basic abc", "X-Cloudroom-Store": store_a})
    expect(code == 401, "basic scheme on core (" + str(code) + "): " + raw)
    code, data, raw = ctx.core_req("POST", "no-such-op", token=token_a, store_id=store_a, body={})
    expect(code == 404 and data.get("error") == "Not found.", "unknown core op (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("PUT", "thread", token=token_a, store_id=store_a, body={})
    expect(code == 405, "PUT thread (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("GET", "thread", token=token_a, store_id=store_a)
    expect(code == 405, "GET thread (" + str(code) + "): " + raw)
    code, _data, raw = ctx.core_req("POST", "no-such-op", token="wrong-token", store_id=store_a, body={})
    expect(code == 401, "core auth precedes routing (" + str(code) + "): " + raw)


def a05_desktop_body_limit(ctx: SuiteContext) -> None:
    headers = ctx.desktop_headers()
    limit = 2 * 1024 * 1024
    prefix = '{"pad":"'
    suffix = '"}'
    ok_body = (prefix + "x" * (limit - len(prefix) - len(suffix)) + suffix).encode("utf-8")
    expect(len(ok_body) == limit, "harness size arithmetic")
    code, _data, raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=ok_body)
    expect(code == 200, "2MiB body (" + str(code) + "): " + raw[:200])
    code, data, raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=ok_body + b"x")
    expect(code == 413, "2MiB+1 body (" + str(code) + "): " + raw[:200])
    expect(data.get("error") == "Request body too large.", "413 shape: " + raw[:200])


def a06_desktop_malformed_json(ctx: SuiteContext) -> None:
    headers = ctx.desktop_headers()
    for payload in (b"[1,2]", b"42", b'"str"', b"null", b"true", b'{"action":', b"{invalid}", b'{\xff\xfe}'):
        code, _data, raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=payload)
        expect(code == 400, "malformed " + repr(payload[:12]) + " (" + str(code) + "): " + raw[:200])
    code, data, _raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=b"[1]")
    expect(code == 400 and data.get("error") == "Expected a JSON object body.", "array shape")
    code, data, _raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=b"{")
    expect(code == 400 and data.get("error") == "Invalid JSON body.", "truncated shape")
    for payload in (b"", b"   \n\t  "):
        code, _data, raw = ctx.req("POST", "/api/desktop/usage", headers=headers, raw_bytes=payload)
        expect(code == 200, "empty body control " + repr(payload) + " (" + str(code) + "): " + raw[:200])


def a07_desktop_unknown_routes(ctx: SuiteContext) -> None:
    headers = ctx.desktop_headers()
    code, data, raw = ctx.req("GET", "/api/desktop/no-such-route", headers=headers)
    expect(code == 404 and "no-such-route" in str(data.get("error", "")), "unknown GET (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("POST", "/api/desktop/no-such-route", headers=headers, body={})
    expect(code == 404, "unknown POST (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("GET", "/api/desktop/redeem", headers=headers)
    expect(code == 404, "GET redeem authed (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("DELETE", "/api/desktop/no-such-route", headers=headers)
    expect(code == 404, "unknown DELETE (" + str(code) + "): " + raw)
    code, _data, raw = ctx.req("GET", "/api/desktop/no-such-route")
    expect(code == 401, "auth precedes desktop routing (" + str(code) + "): " + raw)


def a08_thread_access_invalid_and_clamp(ctx: SuiteContext) -> None:
    orig = _current_thread_level(ctx)
    ctx.register_cleanup(lambda lv=orig: ctx.desktop_post("thread-access", {"action": "set", "level": lv}))
    for level in ("admin", "FULL", " full", "full ", "", "none", "rw", "0"):
        code, _data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": level})
        expect(code == 400, "set " + repr(level) + " (" + str(code) + "): " + raw)
    code, _data, raw = ctx.desktop_post("thread-access", {"action": "set"})
    expect(code == 400, "set missing level (" + str(code) + "): " + raw)
    code, _data, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "bogus"})
    expect(code == 400, "lower bogus (" + str(code) + "): " + raw)
    expect(_current_thread_level(ctx) == orig, "rejected writes mutated level")
    code, _data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "off"})
    expect(code == 200, "set off (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "full"})
    expect(code == 200 and data.get("level") == "off", "lower must not raise from off (" + str(code) + "): " + raw)
    code, _data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": "read"})
    expect(code == 200, "set read (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("thread-access", {"action": "lower", "level": "full"})
    expect(code == 200 and data.get("level") == "read", "lower must not raise from read (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("thread-access", {"action": "set", "level": orig})
    expect(code == 200 and data.get("level") == orig, "restore (" + str(code) + "): " + raw)


def a09_auto_delete_invalid(ctx: SuiteContext) -> None:
    orig = _current_auto_days(ctx)
    ctx.register_cleanup(lambda dv=orig: ctx.desktop_post("auto-delete", {"action": "set", "days": dv}))
    for days in (7, -1, 0, 31, 3650, 30.5, 30.0, "30", "forever", True, [30], {"days": 30}):
        code, _data, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": days})
        expect(code == 400, "set " + repr(days) + " (" + str(code) + "): " + raw)
    expect(_current_auto_days(ctx) == orig, "rejected writes mutated policy")
    code, data, raw = ctx.desktop_post("auto-delete", {"action": "set"})
    expect(code == 200 and data.get("days") is None, "missing days coerces to null (" + str(code) + "): " + raw)
    code, data, raw = ctx.desktop_post("auto-delete", {"action": "set", "days": orig})
    expect(code == 200 and data.get("days") == orig, "restore (" + str(code) + "): " + raw)


def a10_saas_stubs_unauthenticated(ctx: SuiteContext) -> None:
    for route in STUB_PATHS:
        code, data, raw = ctx.req("GET", "/api/desktop/" + route)
        expect(code == 401 and isinstance(data, dict) and data.get("code") == "desktop_signed_out", "anon stub " + route + " (" + str(code) + "): " + raw)
    for route in ("gpu", "snippets", "config"):
        code, _data, raw = ctx.req("POST", "/api/desktop/" + route, body={"probe": 1})
        expect(code == 401, "anon stub POST " + route + " (" + str(code) + "): " + raw)


def a11_core_saas_ops_rejected(ctx: SuiteContext) -> None:
    thread = ctx.unique_id("s01saas")
    wake = ctx.ensure_sandbox(thread)
    token = wake["token"]
    store = _store_id(thread)
    expect(len(CORE_SAAS_OPS) == 6, "saas op inventory drift")
    for op in CORE_SAAS_OPS:
        code, data, raw = ctx.core_req("GET", op, token=token, store_id=store)
        expect(code == 404 and "self-hosted" in str(data.get("error", "")), "GET " + op + " (" + str(code) + "): " + raw)
        code, data, raw = ctx.core_req("POST", op, token=token, store_id=store, body={})
        expect(code == 404 and "self-hosted" in str(data.get("error", "")), "POST " + op + " (" + str(code) + "): " + raw)
    code, data, raw = ctx.core_req("POST", "push", token=token, store_id=store, body={})
    expect(code == 404 and "Push" in str(data.get("error", "")), "push (" + str(code) + "): " + raw)


def a12_proxy_strips_spoofed_caller(ctx: SuiteContext) -> None:
    res = ctx.server_exec(["curl", "--disable", "--noproxy", "*", "--silent", "--max-time", "5", PROXY_HEALTH_URL], timeout=20.0)
    if res.returncode != 0:
        raise PreconditionSkip("tailnet proxy not listening")
    spoofed = {"X-Cloudroom-Caller": SPOOF_CALLER_TOKEN}
    for path in ("/ws", "/"):
        direct_spoof = _curl_status(ctx, GUI_BASE_URL + path, spoofed)
        if direct_spoof is None:
            raise PreconditionSkip("GUI upstream unreachable; stripping unobservable")
        direct_plain = _curl_status(ctx, GUI_BASE_URL + path)
        proxy_plain = _curl_status(ctx, PROXY_BASE_URL + path)
        if proxy_plain is None:
            raise PreconditionSkip("tailnet proxy unreachable mid-run")
        if proxy_plain == 403:
            raise PreconditionSkip("proxy tailscale gate active; stripping unobservable")
        proxy_spoof = _curl_status(ctx, PROXY_BASE_URL + path, spoofed)
        if len({direct_spoof, direct_plain, proxy_plain, proxy_spoof}) == 1:
            continue
        expect(proxy_spoof == proxy_plain, "spoof changed proxied outcome on " + path + ": spoof=" + str(proxy_spoof) + " plain=" + str(proxy_plain))
        return
    raise PreconditionSkip("no caller-sensitive path observed; stripping unobservable")


def get_manifest() -> SliceManifest:
    bridge = ("bridge_http",)
    return SliceManifest(
        slice_id="S01",
        name="S01 Identity, Auth Boundaries, Settings and SaaS Boundary",
        owner_file=OWNER,
        domain="Identity, auth boundaries, settings lattices, tailnet proxy caller-proof, SaaS out-of-scope boundary",
        scenarios=(
            ScenarioSpec(id="S01-N-01", slice_id="S01", title="Health endpoints report ok shape", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:GET /health", "bridge:GET /healthz", "crates/stdb-bridge/src/lib.rs"), oracle="GET /health and /healthz return 200 with ok, uptimeSec, sandboxes, stdbOk, lxc, template and degraded-consistency fields", fn=n01_health_get),
            ScenarioSpec(id="S01-N-02", slice_id="S01", title="Health HEAD works and POST is rejected", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:HEAD /health", "crates/stdb-bridge/src/lib.rs"), oracle="HEAD /health and /healthz return 200; POST /health returns 405", fn=n02_health_head_and_method),
            ScenarioSpec(id="S01-N-03", slice_id="S01", title="Bootstrap handoff and redeem mint desktop token", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:handoff", "bridge:redeem", "crates/stdb-bridge/src/desktop/settings.rs"), oracle="GET and POST handoff plus POST redeem return 200 with account id and 64-char token and no-store", fn=n03_bootstrap_handoff_and_redeem),
            ScenarioSpec(id="S01-N-04", slice_id="S01", title="Desktop Bearer and Basic parity", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:DesktopPrincipal", "crates/stdb-bridge/src/auth.rs"), oracle="Bearer and Basic credentials both pass sign-out, connect, usage and thread-access get", fn=n04_desktop_bearer_basic_parity),
            ScenarioSpec(id="S01-N-05", slice_id="S01", title="Desktop auth accepted on stdb routes", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:GET /api/stdb/snapshot", "crates/stdb-bridge/src/stdb_sync/snapshot.rs"), oracle="Bearer and Basic return 200 on snapshot with phase 2A counts; thread events return ok list", fn=n05_stdb_snapshot_auth_parity),
            ScenarioSpec(id="S01-N-06", slice_id="S01", title="Thread access get set lower roundtrip", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:thread-access", "crates/protocol/src/sandbox.rs"), oracle="get, set and lower move through read and full and restore the original level", fn=n06_thread_access_roundtrip),
            ScenarioSpec(id="S01-N-07", slice_id="S01", title="Auto-delete get set deleted roundtrip", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:auto-delete", "crates/protocol/src/sandbox.rs"), oracle="deleted returns empty threads; set and get roundtrip 30, 90, 180, 365 and null; original restored", fn=n07_auto_delete_roundtrip),
            ScenarioSpec(id="S01-N-08", slice_id="S01", title="SaaS stubs return empty object when authenticated", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:SAAS_STUB_PATHS", "crates/stdb-bridge/src/desktop/mod.rs"), oracle="all 28 stub paths return 200 empty object for GET and POST with no-store", fn=n08_saas_stubs_authenticated),
            ScenarioSpec(id="S01-N-09", slice_id="S01", title="VPS usage and sandbox info shapes", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:vps", "bridge:usage", "crates/stdb-bridge/src/desktop/sandboxes.rs"), oracle="vps status and code, usage, mode, usage_wave, usage_view, thread_credits and trailing-slash usage match self-hosted shapes", fn=n09_vps_usage_mode_shapes),
            ScenarioSpec(id="S01-N-10", slice_id="S01", title="Core valid credential baseline", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:VerifiedCoreSandbox", "crates/stdb-bridge/src/core_api/mod.rs"), oracle="woken sandbox token plus store id returns 200 self-hosted usage", fn=n10_core_valid_auth_baseline, timeout_s=300.0),
            ScenarioSpec(id="S01-N-11", slice_id="S01", title="Tailnet proxy health endpoint", kind="normal", feature_status="implemented", targets=("lxd_server",), inventory_refs=("ops/host/tailnet-gui-proxy.mjs", "isnad:0008"), oracle="proxy health returns ok true with upstream URL; skips when proxy is not deployed", fn=n11_proxy_health, requires_server_exec=True),
            ScenarioSpec(id="S01-N-12", slice_id="S01", title="Auth scheme case and whitespace tolerance", kind="normal", feature_status="implemented", targets=bridge, inventory_refs=("bridge:auth-scheme", "crates/stdb-bridge/src/auth.rs"), oracle="lowercase, uppercase and padded Bearer and Basic schemes authenticate", fn=n12_auth_scheme_tolerance),
            ScenarioSpec(id="S01-A-01", slice_id="S01", title="Bootstrap credential attack matrix", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:BootstrapAuthPolicy", "crates/stdb-bridge/src/auth.rs"), oracle="missing, empty, wrong, prefix, clipped, suffixed, schemeless and cross-credential bootstrap vectors return 401 bootstrap_unauthorized on handoff and redeem with no-store", fn=a01_bootstrap_matrix),
            ScenarioSpec(id="S01-A-02", slice_id="S01", title="Desktop credential attack matrix", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:DesktopPrincipal", "crates/stdb-bridge/src/auth.rs"), oracle="18 malformed desktop vectors return 401 desktop_signed_out and auth is checked before body parsing", fn=a02_desktop_matrix),
            ScenarioSpec(id="S01-A-03", slice_id="S01", title="Stdb routes reject anonymous callers", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:/api/stdb/*", "crates/stdb-bridge/src/stdb_sync/mod.rs"), oracle="snapshot and thread events return 401 desktop_signed_out without and with wrong credentials", fn=a03_stdb_unauthenticated),
            ScenarioSpec(id="S01-A-04", slice_id="S01", title="Core credential and routing attack matrix", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:VerifiedCoreSandbox", "crates/stdb-bridge/src/core_api/mod.rs"), oracle="cross-sandbox spoof in both directions plus missing, wrong, empty and unknown credential parts return 401; unknown op 404; wrong method 405; auth precedes routing", fn=a04_core_auth_and_routing_matrix, timeout_s=300.0),
            ScenarioSpec(id="S01-A-05", slice_id="S01", title="Desktop body limit boundary", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:MAX_DESKTOP_BODY_BYTES", "crates/stdb-bridge/src/desktop/mod.rs"), oracle="exactly 2MiB passes with 200 and 2MiB plus one byte fails with 413", fn=a05_desktop_body_limit),
            ScenarioSpec(id="S01-A-06", slice_id="S01", title="Desktop malformed JSON rejected", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:read_json_object", "crates/stdb-bridge/src/desktop/mod.rs"), oracle="array, scalar, truncated, invalid-UTF8 and garbage bodies return 400 with exact error shapes; empty bodies pass", fn=a06_desktop_malformed_json),
            ScenarioSpec(id="S01-A-07", slice_id="S01", title="Desktop unknown route handling", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:desktop-routing", "crates/stdb-bridge/src/desktop/mod.rs"), oracle="unknown routes return 404 naming the route for GET, POST and DELETE; GET redeem is 404; anonymous unknown route is 401", fn=a07_desktop_unknown_routes),
            ScenarioSpec(id="S01-A-08", slice_id="S01", title="Thread access rejects invalid levels and never raises", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:ThreadAccessLevel", "crates/protocol/src/sandbox.rs"), oracle="invalid, cased, padded and missing levels return 400 without mutation; lower from off and read never raises; original restored", fn=a08_thread_access_invalid_and_clamp),
            ScenarioSpec(id="S01-A-09", slice_id="S01", title="Auto-delete rejects invalid day values", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:AutoDeletePolicy", "crates/protocol/src/sandbox.rs"), oracle="12 invalid day values return 400 without mutation; missing days coerces to null; original restored", fn=a09_auto_delete_invalid),
            ScenarioSpec(id="S01-A-10", slice_id="S01", title="SaaS stubs reject anonymous callers", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:SAAS_STUB_PATHS", "crates/stdb-bridge/src/desktop/mod.rs"), oracle="all 28 stub paths return 401 desktop_signed_out for anonymous GET and sampled POST", fn=a10_saas_stubs_unauthenticated),
            ScenarioSpec(id="S01-A-11", slice_id="S01", title="Core SaaS operations rejected", kind="adversarial", feature_status="implemented", targets=bridge, inventory_refs=("bridge:UNSUPPORTED_SAAS_OPS", "crates/stdb-bridge/src/core_api/mod.rs"), oracle="all 6 SaaS ops return 404 self-hosted message for GET and POST; push returns 404", fn=a11_core_saas_ops_rejected, timeout_s=300.0),
            ScenarioSpec(id="S01-A-12", slice_id="S01", title="Proxy neutralizes spoofed caller header", kind="adversarial", feature_status="implemented", targets=("lxd_server", "gui_plugin"), inventory_refs=("ops/host/tailnet-gui-proxy.mjs", "ops/host/gui-caller-proof.mjs", "isnad:0008"), oracle="spoofed caller header through the proxy yields the identical status as no header on a caller-sensitive path; skips when sensitivity is unobservable", fn=a12_proxy_strips_spoofed_caller, requires_server_exec=True, requires_gui=True),
        ),
    )
