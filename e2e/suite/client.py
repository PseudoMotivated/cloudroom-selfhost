from __future__ import annotations

import base64
import gzip
import json
import os
import secrets
import shlex
import socket
import subprocess
import time
import urllib.error
import urllib.request
from typing import Any, Callable

from .icd import PreconditionSkip, expect

PARENT_ON_COMPUTER = (
    "Not delivered: your parent runs on the user's computer, which this message can't reach. "
    "It still gets your reply when this turn ends."
)
PARENT_BUSY = "The other thread's Cloudroom is busy or updating. Try again shortly."
NO_SESSION = "It has no agent session yet: its setup is still running, or it failed."


class SuiteContext:
    def __init__(
        self,
        *,
        server_url: str,
        bootstrap_token: str,
        server_ct: str | None = None,
        core_ssh_target: str | None = None,
        tailnet_proxy_url: str | None = None,
        self_update_bin: str | None = None,
        action_graph_path: str = "/opt/cloudroom/action-graph.sh",
        consolidate_sh_path: str = "/opt/cloudroom/consolidate-to-stdb.sh",
        run_id: str | None = None,
    ) -> None:
        self.server_url = server_url.rstrip("/")
        self.bootstrap_token = bootstrap_token
        self.server_ct = server_ct or None
        self.core_ssh_target = core_ssh_target or None
        self.tailnet_proxy_url = tailnet_proxy_url.rstrip("/") if tailnet_proxy_url else None
        self.self_update_bin = self_update_bin or None
        self.action_graph_path = action_graph_path
        self.consolidate_sh_path = consolidate_sh_path
        self.run_id = run_id or f"{int(time.time())}_{secrets.token_hex(3)}"
        self.shared: dict[str, Any] = {}
        self._cleanups: list[Callable[[], None]] = []
        self._counter = 0

    @classmethod
    def from_env(cls) -> SuiteContext:
        return cls(
            server_url=os.environ.get("E2E_SERVER_URL", "http://127.0.0.1:9860"),
            bootstrap_token=os.environ.get(
                "E2E_BOOTSTRAP_TOKEN", "e2e-bootstrap-token-9988776655443322"
            ),
            server_ct=os.environ.get("E2E_SERVER_CT") or None,
            core_ssh_target=os.environ.get("E2E_CORE_SSH_TARGET") or None,
            tailnet_proxy_url=os.environ.get("E2E_TAILNET_PROXY_URL") or None,
            self_update_bin=os.environ.get("E2E_SELF_UPDATE_BIN") or None,
            action_graph_path=os.environ.get(
                "E2E_ACTION_GRAPH", "/opt/cloudroom/action-graph.sh"
            ),
            consolidate_sh_path=os.environ.get(
                "E2E_CONSOLIDATE_SH", "/opt/cloudroom/consolidate-to-stdb.sh"
            ),
            run_id=os.environ.get("E2E_RUN_ID") or None,
        )

    def unique_id(self, prefix: str) -> str:
        self._counter += 1
        return f"{prefix}_{self.run_id}_{self._counter}"

    def register_cleanup(self, fn: Callable[[], None]) -> None:
        self._cleanups.append(fn)

    def run_cleanups(self) -> list[str]:
        errors: list[str] = []
        while self._cleanups:
            fn = self._cleanups.pop()
            try:
                fn()
            except Exception as err:
                errors.append(f"{type(err).__name__}: {err}")
        return errors

    def req_with_headers(
        self,
        method: str,
        path_or_url: str,
        *,
        headers: dict[str, str] | None = None,
        body: Any = None,
        raw_bytes: bytes | None = None,
        timeout: float = 60.0,
    ) -> tuple[int, dict[str, str], Any, str]:
        url = (
            path_or_url
            if path_or_url.startswith("http://") or path_or_url.startswith("https://")
            else f"{self.server_url}{path_or_url}"
        )
        hdrs = {"Accept": "application/json", **(headers or {})}
        data: bytes | None = raw_bytes
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            hdrs.setdefault("Content-Type", "application/json")
        r = urllib.request.Request(url, data=data, method=method, headers=hdrs)
        try:
            with urllib.request.urlopen(r, timeout=timeout) as resp:
                resp_hdrs = {k.lower(): v for k, v in resp.headers.items()}
                text = resp.read().decode("utf-8", errors="replace")
                try:
                    return resp.status, resp_hdrs, json.loads(text) if text.strip() else None, text
                except json.JSONDecodeError:
                    return resp.status, resp_hdrs, None, text
        except urllib.error.HTTPError as err:
            resp_hdrs = {k.lower(): v for k, v in err.headers.items()} if err.headers else {}
            text = err.read().decode("utf-8", errors="replace")
            try:
                return err.code, resp_hdrs, json.loads(text) if text.strip() else None, text
            except json.JSONDecodeError:
                return err.code, resp_hdrs, None, text

    def req(
        self,
        method: str,
        path_or_url: str,
        *,
        headers: dict[str, str] | None = None,
        body: Any = None,
        raw_bytes: bytes | None = None,
        timeout: float = 60.0,
    ) -> tuple[int, Any, str]:
        status, _, data, raw = self.req_with_headers(
            method,
            path_or_url,
            headers=headers,
            body=body,
            raw_bytes=raw_bytes,
            timeout=timeout,
        )
        return status, data, raw

    def bootstrap_handoff(self) -> dict[str, Any]:
        if "desktop_token" in self.shared:
            return self.shared
        code, handoff, raw = self.req(
            "GET",
            "/api/desktop/handoff",
            headers={"Authorization": f"Bearer {self.bootstrap_token}"},
        )
        expect(code == 200 and isinstance(handoff, dict), f"handoff failed ({code}): {raw}")
        acct_id = handoff["account"]["id"]
        dtok = handoff["sandboxes"]["token"]
        expect(isinstance(dtok, str) and len(dtok) == 64, f"invalid desktop token: {handoff}")
        self.shared["account_id"] = acct_id
        self.shared["account_email"] = handoff["account"].get("email", "")
        self.shared["desktop_token"] = dtok
        self.shared["basic_auth"] = "Basic " + base64.b64encode(
            f"{acct_id}:{dtok}".encode("utf-8")
        ).decode("ascii")
        self.shared["bearer_auth"] = f"Bearer {dtok}"
        return self.shared

    def desktop_headers(self, *, use_basic: bool = False) -> dict[str, str]:
        auth = self.bootstrap_handoff()
        return {"Authorization": auth["basic_auth"] if use_basic else auth["bearer_auth"]}

    def desktop_req(
        self,
        method: str,
        route: str,
        body: Any = None,
        *,
        headers: dict[str, str] | None = None,
        use_basic: bool = False,
        raw_bytes: bytes | None = None,
        timeout: float = 60.0,
    ) -> tuple[int, Any, str]:
        hdrs = self.desktop_headers(use_basic=use_basic)
        if headers:
            hdrs.update(headers)
        clean = route.lstrip("/")
        return self.req(
            method,
            f"/api/desktop/{clean}",
            headers=hdrs,
            body=body,
            raw_bytes=raw_bytes,
            timeout=timeout,
        )

    def desktop_post(
        self,
        route: str,
        body: Any = None,
        *,
        use_basic: bool = False,
        timeout: float = 60.0,
    ) -> tuple[int, Any, str]:
        return self.desktop_req("POST", route, body=body, use_basic=use_basic, timeout=timeout)

    def stdb_req(
        self,
        method: str,
        path: str,
        body: Any = None,
        *,
        headers: dict[str, str] | None = None,
        timeout: float = 60.0,
    ) -> tuple[int, Any, str]:
        hdrs = self.desktop_headers(use_basic=False)
        if headers:
            hdrs.update(headers)
        clean = path if path.startswith("/") else f"/api/stdb/{path}"
        return self.req(method, clean, headers=hdrs, body=body, timeout=timeout)

    def core_req(
        self,
        method: str,
        op_or_path: str,
        *,
        token: str,
        store_id: str,
        body: Any = None,
        raw_bytes: bytes | None = None,
        extra_headers: dict[str, str] | None = None,
        timeout: float = 60.0,
    ) -> tuple[int, Any, str]:
        hdrs = {
            "Authorization": f"Bearer {token}",
            "X-Cloudroom-Store": store_id,
        }
        if extra_headers:
            hdrs.update(extra_headers)
        path = (
            op_or_path
            if op_or_path.startswith("/") or op_or_path.startswith("http")
            else f"/api/core/{op_or_path}"
        )
        return self.req(
            method,
            path,
            headers=hdrs,
            body=body,
            raw_bytes=raw_bytes,
            timeout=timeout,
        )

    def ensure_sandbox(
        self,
        thread_id: str,
        *,
        session: str | None = None,
        parent: str | None = None,
        secrets_list: Any = None,
        allow_mac: bool | None = None,
        environment_id: str | None = None,
        register_cleanup: bool = True,
        timeout: float = 120.0,
    ) -> dict[str, Any]:
        payload: dict[str, Any] = {"action": "wake", "thread": thread_id}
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
        code, wake, raw = self.desktop_post("sandboxes", payload, use_basic=True, timeout=timeout)
        expect(
            code == 200 and isinstance(wake, dict) and wake.get("state") == "awake",
            f"wake {thread_id} failed ({code}): {raw}",
        )
        if register_cleanup:
            self.register_cleanup(lambda tid=thread_id: self.delete_sandbox(tid))
        return wake

    def delete_sandbox(self, thread_id: str) -> None:
        self.desktop_post("sandboxes", {"action": "delete", "thread": thread_id}, use_basic=True)

    @staticmethod
    def gzip_jsonl(records: list[dict[str, Any]]) -> bytes:
        raw = "".join(json.dumps(r) + "\n" for r in records).encode("utf-8")
        return gzip.compress(raw)

    @staticmethod
    def make_fake_jwt(payload: dict[str, Any]) -> str:
        header = base64.urlsafe_b64encode(
            json.dumps({"alg": "none", "typ": "JWT"}).encode("utf-8")
        ).decode("ascii").rstrip("=")
        body = base64.urlsafe_b64encode(
            json.dumps(payload).encode("utf-8")
        ).decode("ascii").rstrip("=")
        return f"{header}.{body}.sig"

    def server_exec(
        self,
        argv: list[str],
        *,
        input_text: str | None = None,
        timeout: float = 120.0,
        check: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        if self.server_ct:
            cmd = ["lxc", "exec", self.server_ct, "--", *argv]
        elif self.core_ssh_target:
            quoted = " ".join(shlex.quote(a) for a in argv)
            cmd = [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "--",
                self.core_ssh_target,
                quoted,
            ]
        else:
            raise PreconditionSkip(
                "requires server execution channel (set E2E_SERVER_CT or E2E_CORE_SSH_TARGET)"
            )
        return subprocess.run(
            cmd,
            input=input_text,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=check,
            timeout=timeout,
        )

    def sandbox_exec(
        self,
        sandbox_name: str,
        argv: list[str],
        *,
        user: str | None = None,
        timeout: float = 60.0,
        check: bool = False,
    ) -> subprocess.CompletedProcess[str]:
        inner = ["runuser", "-u", user, "--", *argv] if user else argv
        return self.server_exec(
            ["/snap/bin/lxc", "exec", sandbox_name, "--", *inner],
            timeout=timeout,
            check=check,
        )

    def stdb_sql(self, query: str, *, db: str = "cloudroom") -> list[Any]:
        script = (
            "import json, sys, urllib.request\n"
            "req = urllib.request.Request("
            f"'http://127.0.0.1:3000/v1/database/{db}/sql', "
            "data=sys.stdin.read().encode('utf-8'), "
            "headers={'Content-Type': 'text/plain'})\n"
            "with urllib.request.urlopen(req, timeout=15) as r:\n"
            "    sys.stdout.write(r.read().decode('utf-8'))\n"
        )
        res = self.server_exec(["python3", "-c", script], input_text=query, timeout=30.0)
        expect(res.returncode == 0, f"stdb_sql failed: {res.stderr}")
        return json.loads(res.stdout)

    def stdb_sql_rows(self, query: str, *, db: str = "cloudroom") -> list[list[Any]]:
        data = self.stdb_sql(query, db=db)
        if not data:
            return []
        return data[0].get("rows", [])

    def stdb_call(self, reducer: str, args: list[Any], *, db: str = "cloudroom") -> None:
        script = (
            "import sys, urllib.request\n"
            f"req = urllib.request.Request('http://127.0.0.1:3000/v1/database/{db}/call/{reducer}', "
            "data=sys.stdin.read().encode('utf-8'), "
            "headers={'Content-Type': 'application/json'})\n"
            "with urllib.request.urlopen(req, timeout=15) as r:\n"
            "    r.read()\n"
        )
        res = self.server_exec(
            ["python3", "-c", script],
            input_text=json.dumps(args),
            timeout=30.0,
        )
        expect(res.returncode == 0, f"stdb_call({reducer}) failed: {res.stderr}")

    def sandbox_name_for_thread(self, thread_id: str) -> str:
        escaped = thread_id.replace("'", "''")
        rows = self.stdb_sql_rows(
            f"SELECT sandbox_name FROM sandbox WHERE thread_id = '{escaped}'"
        )
        expect(bool(rows), f"no sandbox row for thread {thread_id}")
        return str(rows[0][0])

    def sandbox_read_file(self, sandbox_name: str, path: str) -> str | None:
        probe = (
            "import json, pathlib, sys; "
            "p = pathlib.Path(sys.argv[1]); "
            "print(json.dumps(p.read_text(encoding='utf-8') if p.exists() else None))"
        )
        res = self.sandbox_exec(sandbox_name, ["python3", "-c", probe, path], timeout=30.0)
        if res.returncode == 0 and res.stdout.strip():
            return json.loads(res.stdout.strip())
        pull = self.server_exec(
            ["/snap/bin/lxc", "file", "pull", f"{sandbox_name}{path}", "-"],
            timeout=30.0,
        )
        if pull.returncode != 0:
            return None
        return pull.stdout

    def sandbox_write_file_stopped(self, sandbox_name: str, path: str, content: str) -> None:
        res = self.server_exec(
            ["/snap/bin/lxc", "file", "push", "-", f"{sandbox_name}{path}"],
            input_text=content,
            timeout=30.0,
        )
        expect(res.returncode == 0, f"lxc file push {sandbox_name}{path} failed: {res.stderr}")

    def core_loopback_req(
        self,
        method: str,
        sandbox: dict[str, Any],
        path: str,
        *,
        body: Any = None,
        timeout: float = 30.0,
    ) -> tuple[int, Any, str]:
        url = f"{sandbox['origin']}{path}"
        bearer = f"Bearer {sandbox['token']}"
        config = [
            f"url = {json.dumps(url)}",
            f"request = {method}",
            f"header = {json.dumps(f'Authorization: {bearer}')}",
        ]
        if body is not None:
            config.append('header = "Content-Type: application/json"')
            config.append(f"data-binary = {json.dumps(json.dumps(body))}")
        if self.server_ct or self.core_ssh_target:
            res = self.server_exec(
                [
                    "curl",
                    "--disable",
                    "--noproxy",
                    "*",
                    "--silent",
                    "--show-error",
                    "--max-time",
                    str(int(timeout)),
                    "--write-out",
                    "\n%{http_code}",
                    "--config",
                    "-",
                ],
                input_text="\n".join(config) + "\n",
                timeout=timeout + 10.0,
            )
            expect(res.returncode == 0, f"core_loopback_req curl failed: {res.stderr}")
            raw, _, status = res.stdout.rpartition("\n")
            try:
                data = json.loads(raw)
            except json.JSONDecodeError:
                data = None
            return int(status), data, raw
        return self.req(method, url, headers={"Authorization": bearer}, body=body, timeout=timeout)

    def has_gui_service(self) -> bool:
        try:
            res = self.server_exec(
                ["systemctl", "is-active", "--quiet", "cloudroom-gui.service"],
                timeout=15.0,
            )
            return res.returncode == 0
        except PreconditionSkip:
            return False

    @staticmethod
    def raw_tcp_request(
        host: str,
        port: int,
        payload: bytes,
        *,
        timeout: float = 10.0,
        max_bytes: int = 65536,
    ) -> bytes:
        with socket.create_connection((host, port), timeout=timeout) as sock:
            sock.settimeout(timeout)
            sock.sendall(payload)
            try:
                sock.shutdown(socket.SHUT_WR)
            except OSError:
                pass
            chunks: list[bytes] = []
            total = 0
            while total < max_bytes:
                try:
                    data = sock.recv(4096)
                except socket.timeout:
                    break
                if not data:
                    break
                chunks.append(data)
                total += len(data)
            return b"".join(chunks)
