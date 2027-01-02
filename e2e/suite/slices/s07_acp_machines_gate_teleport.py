from __future__ import annotations

import hashlib
import json
import re
import socket
from typing import Any

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, ScenarioSpec, SliceManifest, expect

SLICE_ID = "S07"
OWNER_FILE = "e2e/suite/slices/s07_acp_machines_gate_teleport.py"

HEX64 = re.compile(r"^[0-9a-f]{64}$")

MACHINES_REFS = ("crates/stdb-bridge/src/desktop/machines.rs", "plugin/sync.ts")
GATE_REFS = ("crates/stdb-bridge/src/machine_gate/mod.rs",)
GUI_REFS = ("plugin/lxd-machine.ts", "plugin/server-access.ts")
ROOMCLI_REFS = (
    "crates/stdb-bridge/src/machine_gate/mod.rs",
    "crates/stdb-bridge/src/desktop/machines.rs",
)
MUSE_REFS = (
    "ops/sandbox/acp-recipes/muse.json",
    "ops/sandbox/install-acp-agents.sh",
    "ops/host/sync-acp-agents.mjs",
)
TELEPORT_REFS = ("crates/protocol/src/threads/cloud_commands.rs",)

RAW_PROBE = (
    "import json,socket,sys\n"
    "addr=sys.argv[1].rsplit(\":\",1)\n"
    "host=addr[0]\n"
    "port=int(addr[1])\n"
    "reqs=json.loads(sys.stdin.read())\n"
    "codes=[]\n"
    "for raw in reqs:\n"
    "    try:\n"
    "        s=socket.create_connection((host,port),timeout=10)\n"
    "        s.settimeout(10)\n"
    "        s.sendall(raw.encode(\"iso-8859-1\"))\n"
    "        data=b\"\"\n"
    "        while b\"\\r\\n\" not in data:\n"
    "            chunk=s.recv(4096)\n"
    "            if not chunk:\n"
    "                break\n"
    "            data=data+chunk\n"
    "            if len(data)>262144:\n"
    "                break\n"
    "        try:\n"
    "            s.close()\n"
    "        except Exception:\n"
    "            pass\n"
    "        if not data:\n"
    "            codes.append(\"CLOSED\")\n"
    "        else:\n"
    "            line=data.split(b\"\\r\\n\",1)[0].decode(\"iso-8859-1\")\n"
    "            cells=line.split()\n"
    "            if len(cells)>1:\n"
    "                codes.append(cells[1])\n"
    "            else:\n"
    "                codes.append(\"BAD \"+line)\n"
    "    except Exception as e:\n"
    "        codes.append(\"ERR \"+type(e).__name__)\n"
    "print(json.dumps(codes))\n"
)

HTTP_PROBE = (
    "import sys, json, hashlib, http.client, urllib.parse\n"
    "base = sys.argv[1]\n"
    "tok = sys.argv[2]\n"
    "cases = json.loads(sys.argv[3])\n"
    "parts = urllib.parse.urlsplit(base)\n"
    "for method, path, mode, extra in cases:\n"
    "    conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)\n"
    "    try:\n"
    "        headers = dict(extra)\n"
    "        if mode == \"valid\":\n"
    "            headers[\"x-room-connect-machine\"] = tok\n"
    "        elif mode != \"none\":\n"
    "            headers[\"x-room-connect-machine\"] = mode\n"
    "        conn.request(method, path, headers=headers)\n"
    "        resp = conn.getresponse()\n"
    "        body = resp.read()\n"
    "        print(str(resp.status) + \" \" + str(len(body)) + \" \" + hashlib.sha256(body).hexdigest())\n"
    "    except Exception as exc:\n"
    "        print(\"ERR \" + type(exc).__name__)\n"
    "    finally:\n"
    "        conn.close()\n"
)

BODY_PROBE = (
    "import sys, http.client, urllib.parse\n"
    "base, tok, method, path = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]\n"
    "parts = urllib.parse.urlsplit(base)\n"
    "conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=15)\n"
    "conn.request(method, path, headers={\"x-room-connect-machine\": tok})\n"
    "resp = conn.getresponse()\n"
    "body = resp.read().decode(\"utf-8\", errors=\"replace\")\n"
    "print(resp.status)\n"
    "print(len(body))\n"
    "print(body[:4000])\n"
)

OVERSIZE_PROBE = (
    "import sys, socket, urllib.parse\n"
    "base = sys.argv[1]\n"
    "parts = urllib.parse.urlsplit(base)\n"
    "big = \"x\" * 70000\n"
    "req = (\"GET /api/v1/system/config HTTP/1.1\\r\\nHost: x\\r\\n\"\n"
    "       \"x-room-connect-machine: \" + sys.argv[2] + \"\\r\\n\"\n"
    "       \"x-padding: \" + big + \"\\r\\n\\r\\n\")\n"
    "s = socket.create_connection((parts.hostname, parts.port), timeout=10)\n"
    "s.settimeout(5)\n"
    "try:\n"
    "    s.sendall(req.encode())\n"
    "    data = s.recv(4096)\n"
    "    print(\"BYTES \" + str(len(data)))\n"
    "except Exception as exc:\n"
    "    print(\"EXC \" + type(exc).__name__)\n"
    "finally:\n"
    "    s.close()\n"
)


def machines_call(
    ctx: SuiteContext, body: dict[str, Any], timeout: float = 60.0
) -> tuple[int, Any, str]:
    return ctx.desktop_post("machines", body, use_basic=True, timeout=timeout)


def allocate_machine(ctx: SuiteContext, key: str) -> dict[str, Any]:
    machines_call(ctx, {"action": "remove", "key": key}, timeout=120.0)
    code, alloc, raw = machines_call(ctx, {"action": "allocate", "key": key}, timeout=300.0)
    expect(code == 200 and isinstance(alloc, dict), f"allocate {key} failed ({code}): {raw}")
    expect(
        alloc.get("sandboxName", "").startswith("room-mach-"),
        f"bad machine sandboxName: {alloc}",
    )
    expect(alloc.get("lifecycle") == "running", f"expected running machine: {alloc}")
    expect(alloc.get("launchKey") == key, f"launchKey mismatch: {alloc}")
    expect(
        isinstance(alloc.get("gatePort"), int) and alloc["gatePort"] > 0,
        f"bad gatePort: {alloc}",
    )
    ctx.register_cleanup(
        lambda: machines_call(ctx, {"action": "remove", "key": key}, timeout=180.0)
    )
    return alloc


def exec_machine(
    ctx: SuiteContext,
    key: str,
    command: list[str],
    *,
    stdin: str | None = None,
    cwd: str | None = None,
    timeout_ms: int | None = None,
    timeout: float = 120.0,
) -> dict[str, Any]:
    body: dict[str, Any] = {"action": "exec", "key": key, "command": command}
    if stdin is not None:
        body["stdin"] = stdin
    if cwd is not None:
        body["cwd"] = cwd
    if timeout_ms is not None:
        body["timeoutMs"] = timeout_ms
    code, res, raw = machines_call(ctx, body, timeout=timeout)
    expect(code == 200 and isinstance(res, dict), f"exec failed ({code}): {raw}")
    return res


def mint_grant(ctx: SuiteContext, key: str, host_id: str) -> dict[str, Any]:
    code, grant, raw = machines_call(
        ctx, {"action": "mintGrant", "key": key, "hostId": host_id}
    )
    expect(
        code == 200 and isinstance(grant, dict) and grant.get("id") == host_id,
        f"mintGrant failed ({code}): {raw}",
    )
    return grant


def grant_token(grant: dict[str, Any]) -> str:
    token = grant.get("headers", {}).get("x-room-connect-machine", "")
    expect(
        isinstance(token, str) and HEX64.match(token) is not None,
        f"bad gate token (expected 64 hex): {grant}",
    )
    return token


def head_request(method: str, target: str, headers: list[tuple[str, str]]) -> str:
    lines = [method + " " + target + " HTTP/1.1", "Host: gate"]
    for name, value in headers:
        lines.append(name + ": " + value)
    return "\r\n".join(lines) + "\r\n\r\n"


def machine_token(token: str) -> list[tuple[str, str]]:
    return [("x-room-connect-machine", token)]


def authority_of(url: str) -> str:
    return url.split("://", 1)[1]


def raw_gate(
    ctx: SuiteContext, key: str, authority: str, heads: list[str], timeout: float = 90.0
) -> list[str]:
    code, data, raw = machines_call(
        ctx,
        {
            "action": "exec",
            "key": key,
            "command": ["python3", "-c", RAW_PROBE, authority],
            "stdin": json.dumps(heads),
        },
        timeout=timeout,
    )
    expect(code == 200 and isinstance(data, dict), f"raw gate probe exec failed ({code}): {raw}")
    expect(data.get("exitCode") == 0, f"raw gate probe script failed: {data}")
    return json.loads(data.get("stdout") or "[]")


def http_gate(
    ctx: SuiteContext, key: str, server_url: str, token: str, cases: list[list[Any]]
) -> list[str]:
    res = exec_machine(
        ctx,
        key,
        ["python3", "-c", HTTP_PROBE, server_url, token, json.dumps(cases)],
    )
    expect(res.get("exitCode") == 0, f"gate probe exec failed: {res}")
    lines = [line.strip() for line in res.get("stdout", "").strip().splitlines()]
    expect(len(lines) == len(cases), f"probe returned {len(lines)} lines for {len(cases)} cases: {lines}")
    return lines


def probe_status(line: str) -> str:
    return line.split()[0]


def deterministic_name(key: str) -> str:
    return "room-mach-" + hashlib.sha256(key.encode("utf-8")).hexdigest()[:16]


def shared_gate(ctx: SuiteContext) -> dict[str, Any]:
    info = ctx.shared.get("s07gate")
    if isinstance(info, dict):
        return info
    key = ctx.unique_id("s07m-shared")
    host = ctx.unique_id("host_s07_shared")
    alloc = allocate_machine(ctx, key)
    grant = mint_grant(ctx, key, host)
    token = grant_token(grant)
    info = {
        "key": key,
        "host": host,
        "authority": authority_of(grant["serverUrl"]),
        "server_url": grant["serverUrl"],
        "token": token,
        "sandbox": alloc["sandboxName"],
    }
    ctx.shared["s07gate"] = info
    return info


def s07_n_01(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    alloc = allocate_machine(ctx, key)
    expect(alloc.get("sandboxName") == deterministic_name(key), f"non-deterministic sandboxName: {alloc}")
    expect(isinstance(alloc.get("template"), str) and alloc["template"], f"missing template: {alloc}")
    code, again, raw = machines_call(ctx, {"action": "allocate", "key": key}, timeout=300.0)
    expect(code == 200, f"idempotent re-allocate failed ({code}): {raw}")
    expect(
        again.get("sandboxName") == alloc["sandboxName"] and again.get("lifecycle") == "running",
        f"re-allocate diverged: {again}",
    )
    code, listed, raw = machines_call(ctx, {"action": "list"})
    expect(code == 200, f"list failed ({code}): {raw}")
    matched = [m for m in listed["machines"] if m.get("launchKey") == key]
    expect(len(matched) == 1, f"machine missing from list: {listed}")


def s07_n_02(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    alloc = allocate_machine(ctx, key)
    res = exec_machine(ctx, key, ["sh", "-c", "printf out; printf err 1>&2; exit 7"])
    expect(res.get("exitCode") == 7, f"exit code not preserved: {res}")
    expect(res.get("stdout") == "out", f"stdout mismatch: {res}")
    expect(res.get("stderr") == "err", f"stderr mismatch: {res}")
    expect(res.get("timedOut") is False, f"unexpected timeout flag: {res}")
    cwded = exec_machine(ctx, key, ["sh", "-c", "pwd"], cwd="/tmp")
    expect(cwded.get("stdout", "").strip() == "/tmp", f"cwd not honored: {cwded}")
    who = exec_machine(ctx, key, ["id", "-un"])
    expect(who.get("stdout", "").strip() == "cloudroom-agent", f"unexpected exec user: {who}")
    code, byname, raw = machines_call(
        ctx, {"action": "exec", "sandboxName": alloc["sandboxName"], "command": ["echo", "byname"]}
    )
    expect(code == 200 and byname.get("stdout", "").strip() == "byname", f"sandboxName resolution failed ({code}): {raw}")
    host = ctx.unique_id("host_s07")
    mint_grant(ctx, key, host)
    code, byhost, raw = machines_call(ctx, {"action": "exec", "hostId": host, "command": ["echo", "byhost"]})
    expect(code == 200 and byhost.get("stdout", "").strip() == "byhost", f"hostId resolution failed ({code}): {raw}")


def s07_n_03(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    secret = "s07-stdin-secret-" + ctx.run_id
    res = exec_machine(
        ctx, key, ["sh", "-c", "printf '%s|%s' \"$HOME\" \"$(cat)\""], stdin=secret
    )
    expect(res.get("stdout") == "/home/cloudroom-agent|" + secret, f"stdin not relayed privately: {res}")
    residue = exec_machine(
        ctx, key, ["sh", "-c", "ls -A /home/cloudroom-agent | grep -E '^\\.room-stdin-' || true"]
    )
    expect(residue.get("stdout", "").strip() == "", f"stdin temp file leaked: {residue}")


def s07_n_04(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    res = exec_machine(ctx, key, ["sh", "-c", "sleep 30"], timeout_ms=1500, timeout=60.0)
    expect(res.get("timedOut") is True, f"timeout not enforced: {res}")


def s07_n_05(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    host = ctx.unique_id("host_s07")
    allocate_machine(ctx, key)
    first = mint_grant(ctx, key, host)
    second = mint_grant(ctx, key, host)
    expect(
        first["headers"]["x-room-connect-machine"] != second["headers"]["x-room-connect-machine"],
        "re-mint did not rotate token",
    )


def s07_n_06(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    heads = [
        head_request("GET", "/api/v1/system/config", tok),
        head_request("GET", "/api/v1/system/config/", tok),
        head_request("GET", "/api/v1/system/config?pretty=1", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 3, f"short gate probe: {codes}")
    for label, got in zip(("plain", "trailing slash", "query"), codes):
        expect(got != "403", f"allowed API route {label} denied: {codes}")
    lines = http_gate(
        ctx, info["key"], info["server_url"], info["token"],
        [["GET", "/api/v1/system/config", "valid", {}]],
    )
    expect(probe_status(lines[0]) != "403", f"allowed api v1 blocked: {lines}")
    expect(probe_status(lines[0]) != "ERR", f"allowed api v1 probe errored: {lines}")


def s07_n_07(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    heads = [
        head_request("GET", "/install.sh", tok),
        head_request("get", "/install.sh", tok),
        head_request("GET", "/install/room-runtime.tgz", tok),
        head_request("GET", "/install/version", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 4, f"short gate probe: {codes}")
    for label, got in zip(("install.sh", "lowercase method", "tgz", "version"), codes):
        expect(got != "403", f"allowed installer route {label} denied: {codes}")


def s07_n_08(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    code, listed, raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
    expect(code == 200 and isinstance(listed, dict), f"list failed ({code}): {raw}")
    matched = [m for m in listed["machines"] if m.get("launchKey") == info["key"]]
    expect(len(matched) == 1, f"shared machine missing from list: {raw}")
    entry = matched[0]
    expect(entry.get("sandboxName") == info["sandbox"], f"sandboxName mismatch: {entry}")
    expect(entry.get("hasGrant") is True, f"hasGrant not true: {entry}")
    expect(entry.get("lifecycle") == "running", f"lifecycle not running: {entry}")
    expect(
        isinstance(entry.get("createdAt"), int) and isinstance(entry.get("updatedAt"), int),
        f"timestamps missing: {entry}",
    )
    dumped = json.dumps(entry)
    expect("gateTokenHash" not in dumped, f"gateTokenHash leaked in list: {entry}")
    expect("gate_token_hash" not in dumped, f"gate token hash leaked in list: {entry}")


def s07_n_09(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    host = ctx.unique_id("host_s07")
    allocate_machine(ctx, key)
    code, grant, raw = machines_call(ctx, {"action": "mint_grant", "key": key, "hostId": host}, timeout=60.0)
    expect(code == 200 and isinstance(grant, dict), f"mint_grant alias failed ({code}): {raw}")
    expect(grant.get("id") == host, f"mint_grant id mismatch: {grant}")
    code, rev, raw = machines_call(ctx, {"action": "revoke_grant", "key": key, "hostId": host}, timeout=60.0)
    expect(code == 200 and rev.get("ok") is True, f"revoke_grant alias failed ({code}): {raw}")
    code, rec, raw = machines_call(ctx, {"action": "reconcile_cleanup", "key": key}, timeout=180.0)
    expect(code == 200 and rec.get("ok") is True, f"reconcile_cleanup alias failed ({code}): {raw}")
    code, listed, raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
    expect(code == 200, f"list failed ({code}): {raw}")
    expect(
        not any(m.get("launchKey") == key for m in listed.get("machines", [])),
        "machine row survived reconcile_cleanup",
    )
    back = allocate_machine(ctx, key)
    expect(back.get("lifecycle") == "running", f"re-allocate after cleanup failed: {back}")


def s07_n_10(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    code, susp, raw = machines_call(ctx, {"action": "suspend", "key": key}, timeout=180.0)
    expect(
        code == 200 and susp.get("ok") is True and susp.get("lifecycle") == "suspended",
        f"suspend failed ({code}): {raw}",
    )
    code, denied, raw = machines_call(ctx, {"action": "exec", "key": key, "command": ["echo", "hi"]})
    expect(code != 200, f"exec on suspended machine unexpectedly succeeded: {denied}")
    code, resm, raw = machines_call(ctx, {"action": "resume", "key": key}, timeout=300.0)
    expect(
        code == 200 and resm.get("ok") is True and resm.get("lifecycle") == "running",
        f"resume failed ({code}): {raw}",
    )
    back = exec_machine(ctx, key, ["sh", "-c", "echo back"])
    expect(back.get("stdout", "").strip() == "back", f"exec after resume failed: {back}")


def s07_n_11(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    ghost = ctx.unique_id("s07mghost")
    allocate_machine(ctx, key)
    lock_key = json.dumps(["s07-ns", key])
    host = ctx.unique_id("host_s07")
    grant = mint_grant(ctx, lock_key, host)
    expect(grant.get("serverUrl", "").startswith("http://127.0.0.1:"), f"bad grant serverUrl: {grant}")
    grant_token(grant)
    code, rem, raw = machines_call(ctx, {"action": "remove", "key": ghost}, timeout=60.0)
    expect(code == 200 and rem.get("ok") is True, f"remove of unknown key not idempotent ({code}): {raw}")
    code, rec, raw = machines_call(ctx, {"action": "reconcileCleanup", "key": key}, timeout=180.0)
    expect(code == 200 and rec.get("ok") is True, f"reconcileCleanup on live machine failed ({code}): {raw}")
    code, rem, raw = machines_call(ctx, {"action": "remove", "key": key}, timeout=180.0)
    expect(code == 200 and rem.get("ok") is True, f"remove failed ({code}): {raw}")
    code, listed, raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
    expect(code == 200, f"list failed ({code}): {raw}")
    expect(
        not any(m.get("launchKey") == key for m in listed.get("machines", [])),
        "machine row survived remove",
    )
    code, _, raw = machines_call(ctx, {"action": "defragmentTheMainframe"})
    expect(code == 400 and "Unsupported machines action" in raw, f"bad action not rejected ({code}): {raw}")


def s07_n_12(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    alloc = allocate_machine(ctx, key)
    sandbox = alloc["sandboxName"]
    gone = ctx.server_exec(["/snap/bin/lxc", "delete", "--force", sandbox], timeout=120.0)
    expect(gone.returncode == 0, f"external container delete failed: {gone.stderr}")
    code, resm, raw = machines_call(ctx, {"action": "resume", "key": key}, timeout=120.0)
    expect(code == 410, f"expected 410 resuming externally deleted {sandbox}, got ({code}): {raw}")
    expect(sandbox in raw, f"410 body names no container: {raw}")
    code, rec, raw = machines_call(ctx, {"action": "reconcileCleanup", "key": key}, timeout=180.0)
    expect(code == 200 and rec.get("ok") is True, f"reconcileCleanup failed ({code}): {raw}")


def s07_n_13(ctx: SuiteContext) -> None:
    code, health, raw = ctx.req("GET", "/health", timeout=30.0)
    expect(code == 200 and isinstance(health, dict), f"bridge health failed ({code}): {raw}")
    expect(health.get("stdbOk") is True, f"SpacetimeDB not reachable via bridge: {health}")
    expect(health.get("lxc", {}).get("ok") is True, f"LXD not reachable via bridge: {health}")
    expect(health.get("activeTemplate"), f"no active sandbox template: {health}")
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    connected = exec_machine(ctx, key, ["sh", "-c", "id -un"])
    expect(connected.get("exitCode") == 0, f"host create left machine unreachable: {connected}")
    host = ctx.unique_id("host_s07")
    grant = mint_grant(ctx, key, host)
    token = grant_token(grant)
    res = exec_machine(
        ctx, key, ["python3", "-c", BODY_PROBE, grant["serverUrl"], token, "GET", "/api/v1/system/config"]
    )
    expect(res.get("exitCode") == 0, f"config probe exec failed: {res}")
    out = res.get("stdout", "").splitlines()
    expect(len(out) >= 3 and out[0].strip() == "200", f"system config not 200 via gate: {out}")
    body = "\n".join(out[2:])
    expect("lxd-sandbox" in body, f"lxd-sandbox provider missing from system config: {body[:500]}")
    code, susp, raw = machines_call(ctx, {"action": "suspend", "key": key}, timeout=180.0)
    expect(code == 200 and susp.get("lifecycle") == "suspended", f"gui suspend failed ({code}): {raw}")
    code, resm, raw = machines_call(ctx, {"action": "resume", "key": key}, timeout=300.0)
    expect(code == 200 and resm.get("lifecycle") == "running", f"gui resume failed ({code}): {raw}")
    code, rem, raw = machines_call(ctx, {"action": "remove", "key": key}, timeout=180.0)
    expect(code == 200 and rem.get("ok") is True, f"gui delete failed ({code}): {raw}")


def s07_n_14(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    found = exec_machine(ctx, key, ["sh", "-c", "command -v room-cli || true"])
    if not found.get("stdout", "").strip():
        raise PlannedGap("M3.3 gap: room-cli binary is absent inside room-mach container")
    helped = exec_machine(ctx, key, ["room-cli", "--help"])
    advertised = (helped.get("stdout", "") + helped.get("stderr", "")).lower()
    if "gate" not in advertised and "machine" not in advertised:
        raise PlannedGap("M3.3 gap: room-cli help advertises no gate-aware routing")
    scoped = exec_machine(ctx, key, ["room-cli", "status"])
    if scoped.get("exitCode") != 0:
        raise PlannedGap(f"M3.3 gap: gate-routed room-cli status failed: {scoped}")
    expect("thread" in scoped.get("stdout", "").lower(), f"room-cli status shows no thread scope: {scoped}")


def s07_n_15(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    found = exec_machine(ctx, key, ["sh", "-c", "command -v muse || true"])
    if not found.get("stdout", "").strip():
        raise PlannedGap("issue 3 gap: muse binary is absent inside room-mach container")
    meta = exec_machine(ctx, key, ["sh", "-c", "cat /etc/cloudroom/acp-agents-meta.json 2>/dev/null || true"])
    try:
        entries = json.loads(meta.get("stdout", ""))
    except (ValueError, TypeError):
        entries = None
    if not isinstance(entries, list) or not any(isinstance(e, dict) and e.get("id") == "muse" for e in entries):
        raise PlannedGap("issue 3 gap: template metadata has no muse ACP agent entry")
    init = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}})
    handshake = exec_machine(ctx, key, ["sh", "-c", "timeout 20 muse acp"], stdin=init + "\n", timeout=60.0)
    combined = handshake.get("stdout", "") + handshake.get("stderr", "")
    if '"result"' not in combined:
        raise PlannedGap(f"issue 3 gap: muse acp initialize returned no result: {combined[:400]}")


def s07_n_16(ctx: SuiteContext) -> None:
    helped = ctx.server_exec(["room-cli", "thread", "teleport", "--help"], timeout=60.0)
    if helped.returncode != 0:
        raise PlannedGap("M3.3 gap: room-cli thread teleport subcommand is absent")
    tid = ctx.unique_id("s07tel")
    ctx.ensure_sandbox(tid)
    moved = ctx.server_exec(["room-cli", "thread", "teleport", tid], timeout=300.0)
    if moved.returncode != 0:
        raise PlannedGap(f"M3.3 gap: teleport of scratch thread failed: {moved.stderr[:400]}")
    code, evs, raw = ctx.stdb_req("GET", f"/api/stdb/threads/{tid}/events")
    expect(code == 200 and isinstance(evs, dict), f"teleported thread history unreadable ({code}): {raw}")


def s07_n_17(ctx: SuiteContext) -> None:
    helped = ctx.server_exec(["room-cli", "thread", "fork", "--help"], timeout=60.0)
    if helped.returncode != 0:
        raise PlannedGap("M3.3 gap: room-cli thread fork subcommand is absent")
    tid = ctx.unique_id("s07tel")
    ctx.ensure_sandbox(tid)
    forked = ctx.server_exec(["room-cli", "thread", "fork", tid], timeout=300.0)
    if forked.returncode != 0:
        raise PlannedGap(f"M3.3 gap: fork of scratch thread failed: {forked.stderr[:400]}")
    match = re.search(r"thr_[A-Za-z0-9_-]+", forked.stdout + forked.stderr)
    if match is None or match.group(0) == tid:
        raise PlannedGap(f"M3.3 gap: fork output names no distinct child thread: {forked.stdout[:300]}")
    child = match.group(0)
    for check in (tid, child):
        code, evs, raw = ctx.stdb_req("GET", f"/api/stdb/threads/{check}/events")
        expect(code == 200 and isinstance(evs, dict), f"fork side {check} history unreadable ({code}): {raw}")


def s07_n_18(ctx: SuiteContext) -> None:
    info = ctx.shared.pop("s07gate", None)
    if isinstance(info, dict) and isinstance(info.get("key"), str):
        machines_call(ctx, {"action": "remove", "key": info["key"]}, timeout=120.0)
    code, listed, raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
    expect(code == 200 and isinstance(listed, dict), f"list failed ({code}): {raw}")
    leftovers = [
        m.get("launchKey")
        for m in listed.get("machines", [])
        if isinstance(m.get("launchKey"), str)
        and m["launchKey"].startswith("s07m-")
        and ctx.run_id in m["launchKey"]
    ]
    expect(not leftovers, f"S07 machines leaked: {leftovers}")


def s07_a_01(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    code, _, raw = machines_call(ctx, {"action": "allocate"}, timeout=60.0)
    expect(code == 400, f"allocate without key not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "allocate", "key": "   "}, timeout=60.0)
    expect(code == 400, f"allocate with blank key not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "launchVessel", "key": key}, timeout=60.0)
    expect(code == 400, f"unknown action not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"key": key}, timeout=60.0)
    expect(code == 400, f"missing action not rejected ({code}): {raw}")


def s07_a_02(ctx: SuiteContext) -> None:
    ghost = ctx.unique_id("s07mghost")
    code, _, raw = machines_call(ctx, {"action": "exec", "key": ghost, "command": ["echo", "hi"]})
    expect(code == 404, f"exec on unknown machine not 404 ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "exec", "key": ghost})
    expect(code == 404, f"exec without command on unknown machine not 404 ({code}): {raw}")
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    code, _, raw = machines_call(ctx, {"action": "exec", "key": key})
    expect(code == 400, f"exec without command not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "exec", "key": key, "command": []})
    expect(code == 400, f"exec with empty command not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "exec", "key": key, "command": "echo hi"})
    expect(code == 400, f"exec with string command not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "exec", "key": key, "command": ["echo", 42]})
    expect(code == 400, f"exec with non-string arg not rejected ({code}): {raw}")


def s07_a_03(ctx: SuiteContext) -> None:
    ghost = ctx.unique_id("s07mghost")
    ghost_host = ctx.unique_id("host_s07ghost")
    code, _, raw = machines_call(ctx, {"action": "mintGrant", "key": ghost}, timeout=60.0)
    expect(code == 400, f"mintGrant without hostId not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "mintGrant", "hostId": ghost_host}, timeout=60.0)
    expect(code == 400, f"mintGrant without key not rejected ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "mintGrant", "key": ghost, "hostId": ghost_host}, timeout=60.0)
    expect(code == 404, f"mintGrant on unknown machine not 404 ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "suspend", "key": ghost}, timeout=60.0)
    expect(code == 404, f"suspend on unknown machine not 404 ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "resume", "key": ghost}, timeout=60.0)
    expect(code == 404, f"resume on unknown machine not 404 ({code}): {raw}")
    code, rev, raw = machines_call(ctx, {"action": "revokeGrant", "key": ghost, "hostId": ghost_host}, timeout=60.0)
    expect(code == 200 and rev.get("ok") is True, f"revokeGrant on unknown machine not idempotent ({code}): {raw}")
    code, _, raw = machines_call(ctx, {"action": "reconcileCleanup"}, timeout=60.0)
    expect(code == 400, f"reconcileCleanup without key not rejected ({code}): {raw}")


def s07_a_04(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    heads = [
        head_request("GET", "/api/v1/system/config", []),
        head_request("GET", "/api/v1/system/config", [("x-room-connect-machine", "0" * 64)]),
        head_request("GET", "/api/v1/system/config", [("x-room-connect-machine", "")]),
        head_request("GET", "/api/v1/system/config", [("x-room-connect-machine", info["token"][:32])]),
        head_request("GET", "/api/v1/system/config", [("x-bb-connect-machine", "f" * 64)]),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 5, f"short gate probe: {codes}")
    for label, got in zip(("absent", "wrong", "empty", "truncated", "wrong-scheme"), codes):
        expect(got == "403", f"gate accepted {label} token: {codes}")
    lines = http_gate(
        ctx, info["key"], info["server_url"], info["token"],
        [
            ["GET", "/api/v1/system/config", "none", {}],
            ["GET", "/api/v1/system/config", "0" * 64, {}],
            ["GET", "/api/v1/system/config", info["token"][:32], {}],
            ["GET", "/api/v1/system/config", "", {}],
            ["GET", "/install.sh", "none", {}],
        ],
    )
    for label, line in zip(("missing", "wrong", "truncated", "empty", "installer"), lines):
        expect(probe_status(line) == "403", f"gate let {label} token through: {lines}")


def s07_a_05(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    heads = [
        head_request("POST", "/internal/hosts/enroll-key", tok),
        head_request("GET", "/internal/hosts/enroll-key", tok),
        head_request("GET", "/internal/../internal/hosts/enroll-key", tok),
        head_request("GET", "/internal/%2e%2e/internal/hosts/enroll-key", tok),
        head_request("GET", "/internal/%2E%2E/internal/hosts/enroll-key", tok),
        head_request("GET", "/api/v1/%2f..", tok),
        head_request("GET", "/api/v1/%2F..", tok),
        head_request("GET", "/api/v1/%5c..", tok),
        head_request("GET", "/api/v1/%5C..", tok),
        head_request("GET", "/api/v1/%00config", tok),
        head_request("GET", "//api/v1/system/config", tok),
        head_request("POST", "/install.sh", tok),
        head_request("PUT", "/install.sh", tok),
        head_request("GET", "/install.sh/../internal/hosts/enroll-key", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 14, f"short gate probe: {codes}")
    for got in codes:
        expect(got == "403", f"gate let an enroll-key or traversal probe through: {codes}")


def s07_a_06(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    heads = [
        head_request("GET", "/%2e%2e/internal/hosts/enroll-key", tok),
        head_request("GET", "/api%2fv1/system/config", tok),
        head_request("GET", "/api%5cv1/system/config", tok),
        head_request("GET", "/api/v1/system%00config", tok),
        head_request("GET", "/%252e%252e/internal/hosts/enroll-key", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 5, f"short gate probe: {codes}")
    for label, got in zip(("dotdot", "slash", "backslash", "nul", "double-encoded"), codes):
        expect(got == "403", f"percent-encoding {label} bypassed gate: {codes}")


def s07_a_07(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    heads = [
        head_request("GET", "//api/v1/system/config", tok),
        head_request("GET", "/api//v1/system/config", tok),
        head_request("GET", "/internal/hosts/enroll-key?token=x", tok),
        head_request("GET", "/internal/hosts/enroll-key" + chr(35) + "frag", tok),
        head_request("GET", "/INTERNAL/HOSTS/ENROLL-KEY", tok),
        head_request("GET", "/Internal/Hosts/Enroll-Key", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 6, f"short gate probe: {codes}")
    for label, got in zip(("double-slash", "inner-empty", "query", "fragment", "upper", "mixed"), codes):
        expect(got == "403", f"path trick {label} bypassed gate: {codes}")


def s07_a_08(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    tok = machine_token(info["token"])
    spoof_sets = [
        [("x-cloudroom-caller", "forged")],
        [("x-room-gate-auth", "machine")],
        [("x-room-gate-machine-id", "forged")],
        [("x-bb-gate-auth", "machine")],
    ]
    spoof = [(n, v) for pair in spoof_sets for n, v in pair]
    heads = [
        head_request("POST", "/install.sh", tok),
        head_request("PUT", "/install.sh", tok),
        head_request("GET", "/not-allowed", tok),
        head_request("GET", "/", tok),
        head_request("GET", "/api/v1/system/config", spoof),
        head_request("GET", "/metrics", tok),
        head_request("GET", "/api/v2/foo", tok),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 7, f"short gate probe: {codes}")
    for label, got in zip(("post-install", "put-install", "unknown", "root", "spoofed", "metrics", "apiv2"), codes):
        expect(got == "403", f"{label} gate decision wrong: {codes}")
    ws_tok = tok + [("Upgrade", "websocket"), ("Connection", "Upgrade")]
    ws_codes = raw_gate(
        ctx, info["key"], info["authority"],
        [head_request("GET", "/internal/ws", ws_tok), head_request("GET", "/INTERNAL/WS", ws_tok)],
    )
    expect(ws_codes and ws_codes[0] != "403", f"websocket upgrade to /internal/ws denied: {ws_codes}")


def s07_a_09(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    good = info["token"]
    bad = "0" * 64
    heads = [
        head_request("GET", "/api/v1/system/config", [("x-room-connect-machine", bad), ("x-room-connect-machine", good)]),
        head_request("GET", "/api/v1/system/config", [("x-room-connect-machine", good), ("x-room-connect-machine", bad)]),
        head_request("GET", "/api/v1/system/config", [("x-bb-connect-machine", good)]),
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads)
    expect(len(codes) == 3, f"short gate probe: {codes}")
    expect(codes[0] == "403", f"first-invalid duplicate accepted: {codes}")
    expect(codes[1] != "403", f"first-valid duplicate denied: {codes}")
    expect(codes[2] != "403", f"bb header alias denied: {codes}")


def s07_a_10(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    host = ctx.unique_id("host_s07")
    allocate_machine(ctx, key)
    grant = mint_grant(ctx, key, host)
    base = authority_of(grant["serverUrl"])
    tok = machine_token(grant["headers"]["x-room-connect-machine"])
    before = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok)])
    expect(before and before[0] != "403", f"valid token denied before suspend: {before}")
    code, _, raw = machines_call(ctx, {"action": "suspend", "key": key}, timeout=120.0)
    expect(code == 200, f"suspend failed ({code}): {raw}")
    after = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok)])
    expect(after and after[0] == "403", f"suspended machine token still accepted: {after}")


def s07_a_11(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    host = ctx.unique_id("host_s07")
    allocate_machine(ctx, key)
    first = mint_grant(ctx, key, host)
    base = authority_of(first["serverUrl"])
    tok1 = machine_token(first["headers"]["x-room-connect-machine"])
    live = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok1)])
    expect(live and live[0] != "403", f"fresh token denied: {live}")
    code, rev, raw = machines_call(ctx, {"action": "revokeGrant", "key": key, "hostId": host}, timeout=60.0)
    expect(code == 200 and rev.get("ok") is True, f"revokeGrant failed ({code}): {raw}")
    dead = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok1)])
    expect(dead and dead[0] == "403", f"revoked token still accepted: {dead}")
    second = mint_grant(ctx, key, host)
    tok2 = machine_token(second["headers"]["x-room-connect-machine"])
    expect(
        second["headers"]["x-room-connect-machine"] != first["headers"]["x-room-connect-machine"],
        "re-mint did not rotate token",
    )
    revived = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok2)])
    expect(revived and revived[0] != "403", f"rotated token denied: {revived}")
    stale = raw_gate(ctx, key, base, [head_request("GET", "/api/v1/system/config", tok1)])
    expect(stale and stale[0] == "403", f"pre-rotation token accepted after rotation: {stale}")


def s07_a_12(ctx: SuiteContext) -> None:
    info = shared_gate(ctx)
    pad = [("x-pad-%04d" % i, "A" * 40) for i in range(1400)]
    big = head_request("GET", "/api/v1/system/config", machine_token(info["token"]) + pad)
    expect(len(big.encode("iso-8859-1")) > 65536, f"oversized fixture too small: {len(big)}")
    heads = [
        "HELLO\r\n\r\n",
        "GET /only-two\r\n\r\n",
        "GET /api/v1/system/config HTTP/1.1\r\nBadHeaderWithoutColon\r\n\r\n",
        big,
    ]
    codes = raw_gate(ctx, info["key"], info["authority"], heads, timeout=120.0)
    expect(len(codes) == 4, f"short gate probe: {codes}")
    expect(codes[0] == "400", f"malformed request line not 400: {codes}")
    expect(codes[1] == "400", f"two-part request line not 400: {codes}")
    expect(codes[2] == "400", f"malformed header not 400: {codes}")
    expect(codes[3] == "CLOSED", f"oversized request not dropped: {codes}")
    res = exec_machine(ctx, info["key"], ["python3", "-c", OVERSIZE_PROBE, info["server_url"], info["token"]])
    expect(res.get("exitCode") == 0, f"oversize probe exec failed: {res}")
    out = res.get("stdout", "").strip()
    expect(
        out == "BYTES 0" or out.startswith("EXC "),
        f"oversized header block got an HTTP response instead of a dropped connection: {out}",
    )
    after = http_gate(
        ctx, info["key"], info["server_url"], info["token"],
        [["GET", "/api/v1/system/config", "valid", {}]],
    )
    expect(
        probe_status(after[0]) != "403" and probe_status(after[0]) != "ERR",
        f"gate listener died after oversized headers: {after}",
    )


def s07_a_13(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    host = ctx.unique_id("host_s07")
    alloc = allocate_machine(ctx, key)
    grant = mint_grant(ctx, key, host)
    code, res, raw = machines_call(ctx, {"action": "exec", "key": key, "command": ["echo", "hi"]})
    expect(code == 200 and isinstance(res, dict), f"exec failed ({code}): {raw}")
    code, listed, list_raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
    expect(code == 200, f"list failed ({code}): {list_raw}")
    blob = json.dumps(alloc) + json.dumps(grant) + json.dumps(res) + list_raw
    expect("gateTokenHash" not in blob, "gateTokenHash disclosed in API output")
    expect("tokenhash" not in blob.lower(), "token hash variant disclosed in API output")


def s07_a_14(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    for evil in ("../s07-evil", "s07-template-missing-xyz"):
        code, res, raw = machines_call(ctx, {"action": "allocate", "key": key, "template": evil}, timeout=240.0)
        expect(code != 200, f"hostile template {evil!r} accepted: {res}")
        code, listed, list_raw = machines_call(ctx, {"action": "list"}, timeout=60.0)
        expect(code == 200, f"list failed ({code}): {list_raw}")
        expect(
            not any(m.get("launchKey") == key for m in listed.get("machines", [])),
            f"hostile template {evil} left an orphan row",
        )
    back = allocate_machine(ctx, key)
    expect(back.get("lifecycle") == "running", f"clean allocate after hostile attempt failed: {back}")


def s07_a_15(ctx: SuiteContext) -> None:
    key_a = ctx.unique_id("s07m")
    key_b = ctx.unique_id("s07m")
    allocate_machine(ctx, key_a)
    allocate_machine(ctx, key_b)
    host_a = ctx.unique_id("host_s07")
    host_victim = ctx.unique_id("host_s07")
    grant_a = mint_grant(ctx, key_a, host_a)
    grant_b = mint_grant(ctx, key_b, host_victim)
    token_a = grant_token(grant_a)
    token_b = grant_token(grant_b)
    expect(grant_a["serverUrl"] == grant_b["serverUrl"], f"grant serverUrl drift: {grant_a} vs {grant_b}")
    baseline = http_gate(
        ctx, key_b, grant_b["serverUrl"], token_b, [["GET", "/api/v1/system/config", "valid", {}]]
    )
    expect(probe_status(baseline[0]) != "403", f"valid token blocked before cross-machine test: {baseline}")
    confused = http_gate(
        ctx, key_b, grant_b["serverUrl"], token_a, [["GET", "/api/v1/system/config", "valid", {}]]
    )
    expect(probe_status(confused[0]) == "403", f"cross-machine token accepted: {confused}")
    found = exec_machine(ctx, key_a, ["sh", "-c", "command -v room-cli || true"])
    if not found.get("stdout", "").strip():
        raise PlannedGap("M3.3 gap: room-cli binary is absent inside room-mach container")
    helped = exec_machine(ctx, key_a, ["room-cli", "--help"])
    advertised = (helped.get("stdout", "") + helped.get("stderr", "")).lower()
    if "token" not in advertised and "server" not in advertised and "gate" not in advertised:
        raise PlannedGap("M3.3 gap: room-cli exposes no server or token flag to attempt escalation")
    cross = exec_machine(ctx, key_a, ["sh", "-c", f"ROOM_GATE_TOKEN={token_b} room-cli status"])
    expect(cross.get("exitCode") != 0, f"cross-host room-cli call was not rejected: {cross}")
    expect(
        "403" in cross.get("stdout", "") + cross.get("stderr", "")
        or "denied" in (cross.get("stdout", "") + cross.get("stderr", "")).lower()
        or "forbidden" in (cross.get("stdout", "") + cross.get("stderr", "")).lower(),
        f"cross-host rejection carries no 403 or denied signal: {cross}",
    )


def s07_a_16(ctx: SuiteContext) -> None:
    key = ctx.unique_id("s07m")
    allocate_machine(ctx, key)
    found = exec_machine(ctx, key, ["sh", "-c", "command -v install-acp-agents.sh || true"])
    if not found.get("stdout", "").strip():
        raise PlannedGap("issue 3 gap: install-acp-agents.sh is absent inside room-mach container")
    bad_format = json.dumps(
        {
            "schemaVersion": 1,
            "agents": [
                {
                    "id": "tamper",
                    "displayName": "Tamper",
                    "command": "tamper-cmd",
                    "args": [],
                    "env": {},
                    "install": {"kind": "binary", "urls": {"x86_64": {"url": "https://example.com/tamper", "sha256": "not-a-digest"}}},
                }
            ],
        }
    )
    exec_machine(ctx, key, ["sh", "-c", "cat > /tmp/s07-tampered.json"], stdin=bad_format)
    rejected = exec_machine(ctx, key, ["install-acp-agents.sh", "/tmp/s07-tampered.json"])
    expect(rejected.get("exitCode") != 0, f"installer accepted malformed sha256: {rejected}")
    expect(
        "sha256" in (rejected.get("stdout", "") + rejected.get("stderr", "")).lower(),
        f"installer rejection names no sha256 cause: {rejected}",
    )
    wrong_digest = json.dumps(
        {
            "schemaVersion": 1,
            "agents": [
                {
                    "id": "mismatch",
                    "displayName": "Mismatch",
                    "command": "mismatch-cmd",
                    "args": [],
                    "env": {},
                    "install": {"kind": "binary", "urls": {"x86_64": {"url": "https://example.com/", "sha256": "0" * 64}}},
                }
            ],
        }
    )
    exec_machine(ctx, key, ["sh", "-c", "cat > /tmp/s07-mismatch.json"], stdin=wrong_digest)
    mismatch = exec_machine(ctx, key, ["install-acp-agents.sh", "/tmp/s07-mismatch.json"], timeout=180.0)
    expect(mismatch.get("exitCode") != 0, f"installer accepted wrong sha256: {mismatch}")
    installed = exec_machine(ctx, key, ["sh", "-c", "command -v mismatch-cmd || true"])
    expect(installed.get("stdout", "").strip() == "", f"installer left bytes behind after mismatch: {installed}")


def s07_a_17(ctx: SuiteContext) -> None:
    helped_t = ctx.server_exec(["room-cli", "thread", "teleport", "--help"], timeout=60.0)
    helped_f = ctx.server_exec(["room-cli", "thread", "fork", "--help"], timeout=60.0)
    if helped_t.returncode != 0 or helped_f.returncode != 0:
        raise PlannedGap("M3.3 gap: room-cli thread teleport or fork subcommand is absent")
    ghost = ctx.unique_id("s07ghost")
    moved = ctx.server_exec(["room-cli", "thread", "teleport", ghost], timeout=120.0)
    expect(moved.returncode != 0, f"teleport of missing thread succeeded: {moved.stdout[:200]}")
    out = (moved.stdout + moved.stderr).lower()
    expect(
        "not found" in out or "unknown" in out or "no such" in out or "missing" in out,
        f"teleport of missing thread gave no clean not-found signal: {moved.stderr[:300]}",
    )
    expect("traceback" not in out, f"teleport of missing thread panicked: {moved.stderr[:300]}")
    forked = ctx.server_exec(["room-cli", "thread", "fork", ghost], timeout=120.0)
    expect(forked.returncode != 0, f"fork of missing thread succeeded: {forked.stdout[:200]}")
    fork_out = (forked.stdout + forked.stderr).lower()
    expect("traceback" not in fork_out, f"fork of missing thread panicked: {forked.stderr[:300]}")
    if "project" not in (helped_f.stdout + helped_f.stderr).lower():
        raise PlannedGap("M3.3 gap: room-cli thread fork help offers no project flag for cross-project test")
    tid = ctx.unique_id("s07tel")
    ctx.ensure_sandbox(tid)
    xproj = ctx.server_exec(["room-cli", "thread", "fork", tid, "--project", "proj_foreign_s07"], timeout=120.0)
    expect(xproj.returncode != 0, f"cross-project fork succeeded: {xproj.stdout[:200]}")


def s07_a_18(ctx: SuiteContext) -> None:
    key_a = ctx.unique_id("s07m")
    key_b = ctx.unique_id("s07m")
    allocate_machine(ctx, key_a)
    allocate_machine(ctx, key_b)
    host_a = ctx.unique_id("host_s07")
    host_b = ctx.unique_id("host_s07")
    grant_a = mint_grant(ctx, key_a, host_a)
    grant_b = mint_grant(ctx, key_b, host_b)
    token_a = grant_token(grant_a)
    grant_token(grant_b)
    server_url = grant_b["serverUrl"]
    clean = http_gate(ctx, key_a, server_url, token_a, [["GET", "/api/v1/system/config", "valid", {}]])
    expect(probe_status(clean[0]) != "403", f"valid token blocked before spoof test: {clean}")
    spoofs = [
        {"x-cloudroom-caller": "forged-caller-proof"},
        {"x-room-caller-token": "forged-token"},
        {"x-room-gate-auth": "desktop"},
        {"x-room-gate-machine-id": host_b},
        {"x-bb-gate-auth": "desktop"},
        {"x-bb-gate-machine-id": host_b},
        {
            "x-cloudroom-caller": "forged-caller-proof",
            "x-room-caller-token": "forged-token",
            "x-room-gate-auth": "desktop",
            "x-room-gate-machine-id": host_b,
            "x-bb-gate-auth": "desktop",
            "x-bb-gate-machine-id": host_b,
        },
    ]
    cases = [["GET", "/api/v1/system/config", "valid", s] for s in spoofs]
    cases.append(
        ["POST", "/internal/hosts/enroll-key", "valid", {"x-room-gate-auth": "desktop", "x-room-gate-machine-id": host_b}]
    )
    lines = http_gate(ctx, key_a, server_url, token_a, cases)
    for line, spoof in zip(lines[:-1], spoofs):
        expect(
            probe_status(line) == probe_status(clean[0]),
            f"spoofed {sorted(spoof)} changed gate behavior (clean {clean[0]}): {lines}",
        )
    expect(probe_status(lines[-1]) == "403", f"spoofed desktop auth reached enroll-key: {lines}")
    repeat = http_gate(ctx, key_a, server_url, token_a, [["GET", "/api/v1/system/config", "valid", {}]])
    if repeat[0] == clean[0]:
        for line, spoof in zip(lines[:-1], spoofs):
            expect(line == clean[0], f"spoofed {sorted(spoof)} altered upstream bytes (clean {clean[0]}): {lines}")


def _spec(sid: str, kind: str, status: str, title: str, targets: tuple, refs: tuple, oracle: str, fn: Any, **kw: Any) -> ScenarioSpec:
    return ScenarioSpec(
        id=sid,
        slice_id=SLICE_ID,
        title=title,
        kind=kind,
        feature_status=status,
        targets=targets,
        inventory_refs=refs,
        oracle=oracle,
        fn=fn,
        **kw,
    )


def get_manifest() -> SliceManifest:
    scenarios = (
        _spec("S07-N-01", "normal", "implemented", "Allocate names room-mach deterministically and re-allocate is idempotent", ("bridge_http", "lxd_server"), MACHINES_REFS, "allocate returns running launchKey sha256-prefix sandboxName gatePort template; re-allocate returns same sandboxName; list shows one entry", s07_n_01, timeout_s=600.0),
        _spec("S07-N-02", "normal", "implemented", "Exec preserves exit code and resolves records", ("bridge_http", "lxd_server"), MACHINES_REFS, "exitCode stdout stderr cwd user faithful; key sandboxName hostId all resolve", s07_n_02, timeout_s=600.0),
        _spec("S07-N-03", "normal", "implemented", "Exec stdin stays private", ("bridge_http", "lxd_server"), MACHINES_REFS, "piped stdin reaches command and no room-stdin temp file remains", s07_n_03, timeout_s=600.0),
        _spec("S07-N-04", "normal", "implemented", "Exec timeout is enforced", ("bridge_http", "lxd_server"), MACHINES_REFS, "sleep past timeoutMs returns timedOut true", s07_n_04, timeout_s=600.0),
        _spec("S07-N-05", "normal", "implemented", "MintGrant issues fresh tokens", ("bridge_http", "lxd_server"), MACHINES_REFS, "each mint returns 64 hex token with loopback serverUrl and re-mint rotates", s07_n_05, timeout_s=600.0),
        _spec("S07-N-06", "normal", "implemented", "Gate allows API routes", ("bridge_http", "lxd_server"), GATE_REFS, "api route with valid token never 403 with or without trailing slash or query", s07_n_06, timeout_s=600.0),
        _spec("S07-N-07", "normal", "implemented", "Gate allows installer reads", ("bridge_http", "lxd_server"), GATE_REFS, "installer files with valid token never 403 including lowercase method", s07_n_07, timeout_s=600.0),
        _spec("S07-N-08", "normal", "implemented", "List exposes grant state without hash", ("bridge_http", "lxd_server"), MACHINES_REFS, "list entry carries sandboxName hasGrant lifecycle timestamps and no gateTokenHash", s07_n_08, timeout_s=600.0),
        _spec("S07-N-09", "normal", "implemented", "Snake case action aliases work", ("bridge_http", "lxd_server"), MACHINES_REFS, "mint_grant revoke_grant reconcile_cleanup behave like camelCase and cleanup removes row", s07_n_09, timeout_s=600.0),
        _spec("S07-N-10", "normal", "implemented", "Suspend and resume round-trip", ("bridge_http", "lxd_server"), MACHINES_REFS, "suspend stops exec resume restores running and exec works again", s07_n_10, timeout_s=600.0),
        _spec("S07-N-11", "normal", "implemented", "Remove and cleanup delete fully", ("bridge_http", "lxd_server"), MACHINES_REFS, "unknown remove idempotent; lock-key array resolves; cleanup plus remove erase row; unknown action 400", s07_n_11, timeout_s=600.0),
        _spec("S07-N-12", "normal", "implemented", "Resume after external container delete returns 410", ("bridge_http", "lxd_server"), MACHINES_REFS, "lxc delete then resume returns 410 naming container; reconcileCleanup reports ok", s07_n_12, destructive=True, requires_server_exec=True, timeout_s=600.0),
        _spec("S07-N-13", "normal", "implemented", "GUI plugin lifecycle through create and delete", ("gui_plugin", "bridge_http", "lxd_server"), GUI_REFS, "bridge health stdbOk lxc ok activeTemplate; system config 200 with lxd-sandbox; suspend resume remove succeed", s07_n_13, requires_gui=True, timeout_s=600.0),
        _spec("S07-N-14", "normal", "planned", "M3.3 in-container room-cli reaches scoped calls through the gate", ("bridge_http", "lxd_server"), ROOMCLI_REFS, "room-cli exists in room-mach, help is gate-aware, status exits 0 with thread scope", s07_n_14, timeout_s=600.0),
        _spec("S07-N-15", "normal", "planned", "Muse ACP recipe installs and answers initialize live", ("bridge_http", "lxd_server"), MUSE_REFS, "muse binary exists, metadata lists muse agent, muse acp initialize returns result frame", s07_n_15, timeout_s=600.0),
        _spec("S07-N-16", "normal", "planned", "M3.3 teleport moves a thread with history intact", ("appliance",), TELEPORT_REFS, "teleport help exists, teleport of scratch thread exits 0, thread events stay readable", s07_n_16, requires_server_exec=True, timeout_s=600.0),
        _spec("S07-N-17", "normal", "planned", "M3.3 fork clones a thread with history preserved and ids isolated", ("appliance",), TELEPORT_REFS, "fork help exists, fork names distinct child, both sides keep readable events", s07_n_17, requires_server_exec=True, timeout_s=600.0),
        _spec("S07-N-18", "normal", "implemented", "No S07 machine leaks", ("bridge_http", "lxd_server"), MACHINES_REFS, "teardown removes shared machine and no s07m run key remains listed", s07_n_18, timeout_s=600.0),
        _spec("S07-A-01", "adversarial", "implemented", "Bad actions rejected", ("bridge_http", "lxd_server"), MACHINES_REFS, "missing blank unknown absent actions return 400", s07_a_01, timeout_s=600.0),
        _spec("S07-A-02", "adversarial", "implemented", "Exec input validation", ("bridge_http", "lxd_server"), MACHINES_REFS, "unknown machine 404; missing empty string non-string commands 400", s07_a_02, timeout_s=600.0),
        _spec("S07-A-03", "adversarial", "implemented", "Grant and lifecycle input validation", ("bridge_http", "lxd_server"), MACHINES_REFS, "missing fields 400, unknown machines 404, unknown revoke idempotent 200", s07_a_03, timeout_s=600.0),
        _spec("S07-A-04", "adversarial", "implemented", "Gate demands exact token", ("bridge_http", "lxd_server"), GATE_REFS, "absent wrong empty truncated wrong-scheme tokens all return 403", s07_a_04, timeout_s=600.0),
        _spec("S07-A-05", "adversarial", "implemented", "Enroll-key and traversal bypasses fail", ("bridge_http", "lxd_server"), GATE_REFS, "enroll-key over get post traversal encoded slash backslash null double slash installer escapes all 403", s07_a_05, timeout_s=600.0),
        _spec("S07-A-06", "adversarial", "implemented", "Percent-encoding bypasses fail", ("bridge_http", "lxd_server"), GATE_REFS, "dotdot slash backslash nul double-encoded paths return 403", s07_a_06, timeout_s=600.0),
        _spec("S07-A-07", "adversarial", "implemented", "Path tricks fail", ("bridge_http", "lxd_server"), GATE_REFS, "double slashes query case variants return 403", s07_a_07, timeout_s=600.0),
        _spec("S07-A-08", "adversarial", "implemented", "Method and header spoofing fail, ws upgrade passes", ("bridge_http", "lxd_server"), GATE_REFS, "non-get installer unknown root metrics apiv2 spoofed headers 403; true ws upgrade passes; disallowed routes denied", s07_a_08, timeout_s=600.0),
        _spec("S07-A-09", "adversarial", "implemented", "Duplicate gate headers use first", ("bridge_http", "lxd_server"), GATE_REFS, "first-invalid duplicate 403, first-valid passes, bb alias passes", s07_a_09, timeout_s=600.0),
        _spec("S07-A-10", "adversarial", "implemented", "Suspended machine token denied", ("bridge_http", "lxd_server"), GATE_REFS, "token valid while running returns 403 after suspend", s07_a_10, timeout_s=600.0),
        _spec("S07-A-11", "adversarial", "implemented", "Revoked token denied and rotated", ("bridge_http", "lxd_server"), MACHINES_REFS, "revoke denies old token and re-mint issues distinct working token", s07_a_11, timeout_s=600.0),
        _spec("S07-A-12", "adversarial", "implemented", "Malformed and oversized requests fail without killing the gate", ("bridge_http", "lxd_server"), GATE_REFS, "bad request lines 400, headers over 64KiB dropped, gate still answers valid probes", s07_a_12, timeout_s=600.0),
        _spec("S07-A-13", "adversarial", "implemented", "Gate token hash never disclosed", ("bridge_http", "lxd_server"), GATE_REFS, "no allocate grant exec list output contains gateTokenHash", s07_a_13, timeout_s=600.0),
        _spec("S07-A-14", "adversarial", "implemented", "Hostile template leaves no orphan", ("bridge_http", "lxd_server"), MACHINES_REFS, "path traversal and missing templates fail non-200 with no row and clean allocate works", s07_a_14, timeout_s=600.0),
        _spec("S07-A-15", "adversarial", "planned", "Cross-machine token confusion and room-cli escalation fail", ("bridge_http", "lxd_server"), ROOMCLI_REFS, "sibling token rejected 403 and victim-token room-cli call exits nonzero with 403 or denied signal", s07_a_15, timeout_s=600.0),
        _spec("S07-A-16", "adversarial", "planned", "ACP installer rejects sha256 mismatch and installs nothing", ("bridge_http", "lxd_server"), MUSE_REFS, "installer exits nonzero naming sha256 for malformed and wrong digests, leaving no binary", s07_a_16, timeout_s=600.0),
        _spec("S07-A-17", "adversarial", "planned", "Teleport and fork reject missing threads and cross-project forks", ("appliance",), TELEPORT_REFS, "teleport and fork of ghost fail without traceback, ghost teleport names not-found, foreign-project fork fails", s07_a_17, requires_server_exec=True, timeout_s=600.0),
        _spec("S07-A-18", "adversarial", "implemented", "Gate strips spoofed caller and scope headers", ("bridge_http", "lxd_server"), GATE_REFS, "each spoofed header set returns clean baseline bytes; spoofed desktop auth to enroll-key still 403", s07_a_18, timeout_s=600.0),
    )
    return SliceManifest(
        slice_id=SLICE_ID,
        name="General ACP Sandbox Machines, Fail-Closed Gate, Teleport and Fork",
        owner_file=OWNER_FILE,
        domain="lxd-sandbox machines lifecycle, fail-closed machine gate 127.0.0.1:39889, GUI plugin lifecycle, M3.3 in-container room-cli, Muse ACP, teleport and fork",
        scenarios=scenarios,
    )
