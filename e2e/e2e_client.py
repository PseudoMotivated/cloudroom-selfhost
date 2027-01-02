from __future__ import annotations

import gzip
import json
import os
import subprocess
import time
import urllib.error
import urllib.request
from typing import Any

SERVER_URL = os.environ["E2E_SERVER_URL"].rstrip("/")
BOOTSTRAP_TOKEN = os.environ["E2E_BOOTSTRAP_TOKEN"]
ACTION_GRAPH = os.environ.get("E2E_ACTION_GRAPH", "/opt/cloudroom/action-graph.sh")
CONSOLIDATE_SH = os.environ.get("E2E_CONSOLIDATE_SH", "/opt/cloudroom/consolidate-to-stdb.sh")
PARENT_ON_COMPUTER = (
    "Not delivered: your parent runs on the user's computer, which this message can't reach. "
    "It still gets your reply when this turn ends."
)

passed: list[str] = []


def req(
    method: str,
    path_or_url: str,
    *,
    headers: dict[str, str] | None = None,
    body: Any = None,
    raw_bytes: bytes | None = None,
    timeout: float = 60.0,
) -> tuple[int, Any, str]:
    url = path_or_url if path_or_url.startswith("http") else f"{SERVER_URL}{path_or_url}"
    hdrs = {"Accept": "application/json", **(headers or {})}
    data: bytes | None = raw_bytes
    if body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs.setdefault("Content-Type", "application/json")
    r = urllib.request.Request(url, data=data, method=method, headers=hdrs)
    try:
        with urllib.request.urlopen(r, timeout=timeout) as resp:
            text = resp.read().decode("utf-8", errors="replace")
            try:
                return resp.status, json.loads(text) if text.strip() else None, text
            except json.JSONDecodeError:
                return resp.status, None, text
    except urllib.error.HTTPError as err:
        text = err.read().decode("utf-8", errors="replace")
        try:
            return err.code, json.loads(text) if text.strip() else None, text
        except json.JSONDecodeError:
            return err.code, None, text


def expect(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def run_step(name: str, fn) -> Any:
    t0 = time.monotonic()
    print(f"\n==> [{len(passed) + 1}] {name}", flush=True)
    res = fn()
    dt = time.monotonic() - t0
    passed.append(name)
    print(f"    PASS ({dt:.2f}s)", flush=True)
    return res


def gzip_jsonl(records: list[dict[str, Any]]) -> bytes:
    raw = "".join(json.dumps(r) + "\n" for r in records).encode("utf-8")
    return gzip.compress(raw)


def core_fixture_req(
    method: str, sandbox: dict[str, Any], path: str, *, body: Any = None
) -> tuple[int, Any, str]:
    url = f"{sandbox['origin']}{path}"
    bearer = f"Bearer {sandbox['token']}"
    ssh_target = os.environ.get("E2E_CORE_SSH_TARGET")
    if not ssh_target:
        try:
            return req(method, url, headers={"Authorization": bearer}, body=body)
        except urllib.error.URLError as error:
            raise RuntimeError(
                "Parent Core is on the E2E server's loopback. Set E2E_CORE_SSH_TARGET "
                "to the server's authenticated SSH destination when running from a separate client."
            ) from error

    config = [
        f"url = {json.dumps(url)}",
        f"request = {method}",
        f"header = {json.dumps(f'Authorization: {bearer}')}",
    ]
    if body is not None:
        config.append('header = "Content-Type: application/json"')
        config.append(f"data-binary = {json.dumps(json.dumps(body))}")
    result = subprocess.run(
        [
            "ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "--", ssh_target,
            "curl --disable --noproxy '*' --silent --show-error --max-time 20 --write-out '\\n%{http_code}' --config -",
        ],
        input="\n".join(config) + "\n",
        stdout=subprocess.PIPE,
        text=True,
        check=True,
        timeout=30,
    )
    raw, _, status = result.stdout.rpartition("\n")
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        data = None
    return int(status), data, raw
