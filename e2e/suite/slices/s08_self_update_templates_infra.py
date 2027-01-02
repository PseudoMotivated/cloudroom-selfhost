from __future__ import annotations

import json
import os
import subprocess
import tempfile
import time

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, PreconditionSkip, ScenarioSpec, SliceManifest, expect

SU_BIN_SERVER = "/opt/cloudroom/cloudroom-self-update-apply"
SELF_UPDATE = "cloudroom-self-update"
REQ_DIR = "/var/lib/cloudroom-selfupdate"
INBOX_SPEC = REQ_DIR + "/inbox/spec.json"
RESULT_JSON = REQ_DIR + "/result.json"
TEMPLATE_STATE = REQ_DIR + "/template-state.json"
SELFUPDATE_CONF = "/etc/cloudroom-selfhost/self-update.conf"
TEMPLATE_PROFILES_DIR = "/etc/cloudroom-selfhost/templates"
E2E_CORE_VERSION = "0.1.99"
E2E_FAIL_CORE_VERSION = "0.1.98"
SENTINEL_PATH = "/tmp/s08-e2e-pwned-probe"
SU_REPO = "PseudoMotivated/cloudroom-selfhost"
SU_SHA40 = "a" * 40
SU_SHA64 = "b" * 64


def _run(ctx: SuiteContext, argv: list[str], timeout: float = 120.0, input_text: str | None = None):
    return ctx.server_exec(list(argv), input_text=input_text, timeout=timeout)


def _read_text(ctx: SuiteContext, path: str) -> str:
    res = _run(ctx, ["cat", path], timeout=30.0)
    expect(res.returncode == 0, f"cannot read {path}: {res.stderr.strip()}")
    return res.stdout


def _read_json(ctx: SuiteContext, path: str):
    raw = _read_text(ctx, path)
    try:
        return json.loads(raw)
    except json.JSONDecodeError as err:
        raise AssertionError(f"{path} is not valid JSON: {err}\n{raw[:2000]}")


def _path_exists(ctx: SuiteContext, path: str) -> bool:
    return _run(ctx, ["test", "-e", path], timeout=30.0).returncode == 0


def _is_symlink(ctx: SuiteContext, path: str) -> bool:
    return _run(ctx, ["test", "-L", path], timeout=30.0).returncode == 0


def _require_updater(ctx: SuiteContext) -> None:
    res = _run(ctx, ["test", "-x", SU_BIN_SERVER], timeout=30.0)
    if res.returncode != 0:
        raise PreconditionSkip(f"self-update-apply binary missing at {SU_BIN_SERVER}")


def _spec_id(ctx: SuiteContext) -> str | None:
    if _is_symlink(ctx, INBOX_SPEC) or not _path_exists(ctx, INBOX_SPEC):
        return None
    res = _run(ctx, ["cat", INBOX_SPEC], timeout=30.0)
    if res.returncode != 0:
        return None
    try:
        data = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None
    rid = data.get("id")
    return rid if isinstance(rid, str) else None


def _self_update(ctx: SuiteContext, args: list[str], timeout: float):
    if "--status" not in args:
        had_spec = _path_exists(ctx, INBOX_SPEC) or _is_symlink(ctx, INBOX_SPEC)
        prev_id = _spec_id(ctx) if had_spec else None

        def _cleanup_spec() -> None:
            if not had_spec or _spec_id(ctx) != prev_id:
                _remove_spec(ctx)

        ctx.register_cleanup(_cleanup_spec)
    return _run(
        ctx,
        ["runuser", "-u", "cloudroom-ctrl", "--", SELF_UPDATE, *args],
        timeout=timeout,
    )


def _apply_privileged(ctx: SuiteContext, timeout: float = 120.0):
    return _run(ctx, [SU_BIN_SERVER, "self-update-apply"], timeout=timeout)


def _show_status(ctx: SuiteContext) -> dict:
    res = _run(
        ctx,
        [SU_BIN_SERVER, "state", "show-status", "--state", TEMPLATE_STATE, "--result", RESULT_JSON],
        timeout=60.0,
    )
    expect(res.returncode == 0, f"show-status failed: {res.stderr.strip()}")
    try:
        return json.loads(res.stdout)
    except json.JSONDecodeError as err:
        raise AssertionError(f"show-status emitted invalid JSON: {err}\n{res.stdout[:2000]}")


def _active_template(ctx: SuiteContext) -> str:
    res = _run(
        ctx,
        [SU_BIN_SERVER, "state", "active-template", "--state", TEMPLATE_STATE],
        timeout=60.0,
    )
    expect(res.returncode == 0, f"active-template failed: {res.stderr.strip()}")
    return res.stdout.strip()


def _health(ctx: SuiteContext) -> dict:
    code, data, raw = ctx.req("GET", "/health", timeout=30.0)
    expect(code == 200, f"GET /health returned {code}: {raw[:1000]}")
    expect(isinstance(data, dict), f"/health is not a JSON object: {raw[:1000]}")
    return data


def _lxc_names(ctx: SuiteContext) -> list[str]:
    res = _run(ctx, ["/snap/bin/lxc", "list", "--format=csv", "-c", "n"], timeout=60.0)
    expect(res.returncode == 0, f"lxc list failed: {res.stderr.strip()}")
    return [line.strip() for line in res.stdout.splitlines() if line.strip()]


def _sandbox_for_thread(ctx: SuiteContext, thread_id: str) -> str:
    rows = ctx.stdb_sql(f"SELECT sandbox_name FROM sandbox WHERE thread_id = '{thread_id}'")
    try:
        name = rows[0]["rows"][0][0]
    except (IndexError, KeyError, TypeError):
        raise AssertionError(f"no sandbox row for thread {thread_id}: {rows!r}")
    expect(isinstance(name, str) and bool(name), f"empty sandbox name for {thread_id}")
    return name


def _conf_value(ctx: SuiteContext, key: str) -> str:
    if not _path_exists(ctx, SELFUPDATE_CONF):
        return ""
    for line in _read_text(ctx, SELFUPDATE_CONF).splitlines():
        stripped = line.strip()
        if stripped.startswith(key + "="):
            value = stripped.split("=", 1)[1].strip()
            if len(value) >= 2 and value[0] == value[-1] and value[0] in ("\"", "'"):
                return value[1:-1]
            return value
    return ""


def _fixture_repo(ctx: SuiteContext) -> str:
    repo = _conf_value(ctx, "LOCAL_SELFHOST_REPO")
    if not repo:
        raise PreconditionSkip("LOCAL_SELFHOST_REPO unset; template build fixtures unavailable")
    res = _run(ctx, ["test", "-d", repo + "/.git"], timeout=30.0)
    if res.returncode != 0:
        raise PreconditionSkip(f"fixture repo missing at {repo}")
    return repo


def _require_fixture_branch(ctx: SuiteContext, branch: str) -> str:
    repo = _fixture_repo(ctx)
    res = _run(ctx, ["git", "-C", repo, "branch", "--list", branch], timeout=30.0)
    if res.returncode != 0 or branch not in res.stdout:
        raise PreconditionSkip(f"fixture branch {branch} absent from {repo}")
    return repo


def _require_no_pending_spec(ctx: SuiteContext) -> None:
    if _path_exists(ctx, INBOX_SPEC) or _is_symlink(ctx, INBOX_SPEC):
        raise PreconditionSkip("inbox spec.json present; another update is pending")


def _plant_as_ctrl(ctx: SuiteContext, content: str) -> None:
    res = _run(
        ctx,
        ["runuser", "-u", "cloudroom-ctrl", "--", "tee", INBOX_SPEC],
        input_text=content,
        timeout=30.0,
    )
    expect(res.returncode == 0, f"could not plant inbox spec as cloudroom-ctrl: {res.stderr.strip()}")


def _backup_result(ctx: SuiteContext) -> str | None:
    if _path_exists(ctx, RESULT_JSON):
        return _read_text(ctx, RESULT_JSON)
    return None


def _restore_result(ctx: SuiteContext, backup: str | None) -> None:
    if backup is None:
        _run(ctx, ["rm", "-f", RESULT_JSON], timeout=30.0)
    else:
        _run(ctx, ["tee", RESULT_JSON], input_text=backup, timeout=30.0)
        _run(ctx, ["chmod", "644", RESULT_JSON], timeout=30.0)


def _remove_spec(ctx: SuiteContext) -> None:
    _run(ctx, ["rm", "-f", INBOX_SPEC], timeout=30.0)


def _wake_with_marker(ctx: SuiteContext, prefix: str) -> tuple[str, str, str]:
    thread_id = ctx.unique_id(prefix)
    ctx.ensure_sandbox(thread_id, register_cleanup=True)
    name = _sandbox_for_thread(ctx, thread_id)
    marker = f"{prefix}-marker-{ctx.run_id}"
    res = ctx.sandbox_exec(
        name, ["bash", "-lc", f"echo {marker} > /code/s08-marker.txt"], timeout=60.0
    )
    expect(res.returncode == 0, f"marker write failed in {name}: {res.stderr.strip()}")
    return thread_id, name, marker


def _assert_marker_intact(ctx: SuiteContext, name: str, marker: str) -> None:
    res = ctx.sandbox_exec(name, ["cat", "/code/s08-marker.txt"], timeout=60.0)
    expect(res.returncode == 0, f"marker lost in {name}: {res.stderr.strip()}")
    expect(res.stdout.strip() == marker, f"marker mismatch in {name}: {res.stdout.strip()!r}")
    res = ctx.sandbox_exec(name, ["systemctl", "is-active", "cloudroom.service"], timeout=60.0)
    expect(
        res.stdout.strip() == "active",
        f"cloudroom.service not active in {name}: {res.stdout.strip()!r} {res.stderr.strip()}",
    )


def _templates_catalog(ctx: SuiteContext) -> list | None:
    code, data, raw = ctx.desktop_post(
        "machines", {"action": "templates"}, use_basic=True, timeout=30.0
    )
    if code == 400 and "Unsupported machines action" in raw:
        return None
    expect(code == 200, f"templates catalog returned {code}: {raw[:1000]}")
    expect(
        isinstance(data, dict) and isinstance(data.get("templates"), list),
        f"templates catalog is not a list: {raw[:1000]}",
    )
    return data["templates"]


def _pool_members(ctx: SuiteContext) -> list | None:
    code, data, raw = ctx.desktop_post(
        "machines", {"action": "pool"}, use_basic=True, timeout=30.0
    )
    if code == 400 and "Unsupported machines action" in raw:
        return None
    expect(code == 200, f"pool query returned {code}: {raw[:1000]}")
    expect(
        isinstance(data, dict) and isinstance(data.get("members"), list),
        f"pool query is not a member list: {raw[:1000]}",
    )
    return data["members"]


def _su_local_bin(ctx: SuiteContext) -> str | None:
    cand = ctx.self_update_bin or ""
    if cand and os.path.isfile(cand) and os.access(cand, os.X_OK):
        return cand
    return None


def _su_run(binpath: str, args: list[str], timeout: float = 60.0):
    proc = subprocess.run(
        [binpath, "state"] + args,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return proc.returncode, proc.stdout, proc.stderr


def _su_server(ctx: SuiteContext, body: str, timeout: float = 120.0):
    script = "set -u\nT=$(mktemp -d /tmp/s08-XXXXXX)\ntrap 'rm -rf \"$T\"' EXIT\nBIN=" + SU_BIN_SERVER + "\n" + body
    return ctx.server_exec(["bash", "-c", script], timeout=timeout)


def _seed_state(active: str, previous: str | None = None) -> dict:
    gen = {
        "name": active,
        "builderSha": SU_SHA40,
        "coreVersion": "0.1.99",
        "coreSha256": SU_SHA64,
        "gpu": False,
        "promotedAt": "2027-01-02T00:00:00Z",
    }
    pointer: dict = {"active": gen}
    if previous is not None:
        prev = dict(gen)
        prev["name"] = previous
        pointer["previous"] = prev
    return {"schemaVersion": 1, "pointer": pointer}


def _seed_json(active: str, previous: str | None = None) -> str:
    return json.dumps(_seed_state(active, previous), separators=(",", ":"))


def s08_n01_infra_plan(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    res = _self_update(ctx, ["--plan", "main"], timeout=420.0)
    tail = (res.stdout + res.stderr)[-2000:]
    expect(res.returncode == 0, f"--plan main exited {res.returncode}: {tail}")
    last = _show_status(ctx).get("lastResult") or {}
    expect(last.get("status") == "ok", f"infra_plan result not ok: {last}")
    expect(last.get("source") == "infra_plan", f"unexpected result source: {last}")


def s08_n02_status_schema(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    who = _run(ctx, ["runuser", "-u", "cloudroom-ctrl", "--", "id", "-u"], timeout=30.0)
    expect(who.returncode == 0 and who.stdout.strip() != "0", "cloudroom-ctrl must be unprivileged")
    res = _self_update(ctx, ["--status"], timeout=60.0)
    expect(res.returncode == 0, f"--status failed as cloudroom-ctrl: {res.stderr.strip()}")
    status = _show_status(ctx)
    state = status.get("templateState")
    expect(isinstance(state, dict), f"templateState missing from --status: {status}")
    expect(state.get("schemaVersion") == 1, f"unexpected schemaVersion: {state}")
    active = state.get("pointer", {}).get("active", {})
    for key in ("name", "builderSha", "coreVersion", "coreSha256", "gpu", "promotedAt"):
        expect(key in active, f"active generation missing {key}: {active}")
    last = status.get("lastResult")
    if last is not None:
        for key in ("id", "status", "source", "repo", "message", "finishedAt"):
            expect(key in last, f"lastResult missing {key}: {last}")
        expect(last["status"] in ("ok", "error"), f"bad lastResult status: {last}")


def s08_n03_template_promotion(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    _fixture_repo(ctx)
    _, sandbox, marker = _wake_with_marker(ctx, "thr_s08_promo")
    before = _active_template(ctx)
    ctx.shared["s08_active_before"] = before
    res = _self_update(
        ctx, ["--template", "main", "--core-version", E2E_CORE_VERSION], timeout=960.0
    )
    tail = (res.stdout + res.stderr)[-2000:]
    expect(res.returncode == 0, f"--template main failed: {tail}")
    after = _active_template(ctx)
    ctx.shared["s08_promoted"] = after
    expect(after != before, f"active pointer did not advance: {after}")
    expect(after.startswith("cloudroom-sandbox-"), f"unexpected generation name: {after}")
    health = _health(ctx)
    expect(
        health.get("activeTemplate") == after,
        f"/health activeTemplate {health.get('activeTemplate')!r} != {after}",
    )
    leaks = [name for name in _lxc_names(ctx) if name.startswith("room-canary-")]
    expect(not leaks, f"leaked canary containers after promotion: {leaks}")
    candidate = _show_status(ctx)["templateState"]["lastCandidate"]
    expect(candidate.get("status") == "promoted", f"lastCandidate not promoted: {candidate}")
    expect(
        candidate.get("generation", {}).get("name") == after,
        f"promoted generation mismatch: {candidate}",
    )
    _assert_marker_intact(ctx, sandbox, marker)


def s08_n04_fresh_clone(ctx: SuiteContext) -> None:
    promoted = ctx.shared.get("s08_promoted")
    if not promoted:
        raise PreconditionSkip("N-03 did not record a promoted generation")
    expect(_active_template(ctx) == promoted, "active template moved since N-03 promotion")
    thread_id = ctx.unique_id("thr_s08_clone")
    ctx.ensure_sandbox(thread_id, register_cleanup=True)
    name = _sandbox_for_thread(ctx, thread_id)
    res = ctx.sandbox_exec(name, ["cat", "/etc/cloudroom/template-meta.json"], timeout=60.0)
    expect(res.returncode == 0, f"template-meta.json unreadable in {name}: {res.stderr.strip()}")
    meta = json.loads(res.stdout)
    expect(meta.get("name") == promoted, f"clone is not from {promoted}: {meta}")
    expect(meta.get("coreVersion") == E2E_CORE_VERSION, f"clone core mismatch: {meta}")
    res = ctx.sandbox_exec(name, ["sudo", "-n", "true"], user="cloudroom-agent", timeout=60.0)
    expect(res.returncode == 0, f"agent passwordless sudo broken in fresh clone {name}")
    checks = [
        ["test", "-x", "/usr/local/bin/room-cli"],
        ["test", "-S", "/run/cloudroom/mac.sock"],
        ["test", "-S", "/run/cloudroom/preview.sock"],
        ["test", "-f", "/home/cloudroom-agent/.agents/skills/room-cli/SKILL.md"],
    ]
    for argv in checks:
        res = ctx.sandbox_exec(name, argv, timeout=60.0)
        expect(res.returncode == 0, f"fresh clone {name} failed {' '.join(argv[1:])}")
    res = ctx.sandbox_exec(
        name,
        ["/usr/local/bin/room-cli", "provider", "list", "--json"],
        user="cloudroom-agent",
        timeout=60.0,
    )
    providers = json.loads(res.stdout or "null")
    expect(
        isinstance(providers, list)
        and any(
            isinstance(entry, dict) and entry.get("id") == "codex" for entry in providers
        ),
        f"provider list lacks codex in {name}: {res.stdout[:500]}",
    )


def s08_n05_rollback_rollforward(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    state = _show_status(ctx)["templateState"]
    first = state["pointer"]["active"]["name"]
    prev = (state["pointer"].get("previous") or {}).get("name")
    if not prev:
        raise PreconditionSkip("no previous generation to roll back to")
    res = _self_update(ctx, ["--template-rollback"], timeout=240.0)
    expect(res.returncode == 0, f"rollback failed: {(res.stdout + res.stderr)[-1500:]}")
    mid = _active_template(ctx)
    expect(mid == prev, f"rollback landed on {mid}, expected previous {prev}")
    res = _self_update(ctx, ["--template-rollback"], timeout=240.0)
    expect(res.returncode == 0, f"roll-forward failed: {(res.stdout + res.stderr)[-1500:]}")
    rest = _active_template(ctx)
    expect(rest == first, f"roll-forward landed on {rest}, expected {first}")
    candidate = _show_status(ctx)["templateState"].get("lastCandidate") or {}
    expect(candidate.get("status") == "rolled_back", f"expected rolled_back: {candidate}")


def s08_n06_duplicate_request_id(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    _require_no_pending_spec(ctx)
    if not _path_exists(ctx, RESULT_JSON):
        raise PreconditionSkip("no result.json yet; run an update first")
    result = _read_json(ctx, RESULT_JSON)
    rid = result.get("id")
    finished = result.get("finishedAt")
    repo = result.get("repo")
    expect(rid and finished and repo, f"result.json lacks id/finishedAt/repo: {result}")
    ctx.register_cleanup(lambda: _remove_spec(ctx))
    _plant_as_ctrl(ctx, json.dumps({"id": rid, "source": "infra_plan", "ref": "main", "repo": repo}))
    res = _apply_privileged(ctx)
    expect(res.returncode == 0, f"duplicate request id failed: {(res.stdout + res.stderr)[-1000:]}")
    after = _read_json(ctx, RESULT_JSON)
    expect(
        after.get("id") == rid and after.get("finishedAt") == finished,
        f"duplicate id was re-executed: {after}",
    )


def s08_n07_restart_durability(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    for unit in ("spacetimedb.service", "cloudroom-bridge.service"):
        res = _run(ctx, ["systemctl", "show", "-p", "LoadState", "--value", unit], timeout=30.0)
        if res.returncode != 0 or res.stdout.strip() != "loaded":
            raise PreconditionSkip(f"systemd unit {unit} not present")
    before_raw = _read_text(ctx, TEMPLATE_STATE)
    before_active = _active_template(ctx)
    for unit in ("spacetimedb.service", "cloudroom-bridge.service"):
        res = _run(ctx, ["systemctl", "restart", unit], timeout=180.0)
        expect(res.returncode == 0, f"restart {unit} failed: {res.stderr.strip()}")
    deadline = time.monotonic() + 180.0
    health = None
    while time.monotonic() < deadline:
        try:
            health = _health(ctx)
            break
        except AssertionError:
            time.sleep(2.0)
    expect(health is not None, "bridge /health never recovered after restart")
    expect(
        health.get("activeTemplate") == before_active,
        f"activeTemplate changed across restart: {health.get('activeTemplate')!r}",
    )
    expect(_read_text(ctx, TEMPLATE_STATE) == before_raw, "template-state.json mutated across restart")
    ctx.shared.pop("desktop_token", None)


def _failed_candidate(ctx: SuiteContext, branch: str, stages: tuple[str, ...]) -> None:
    _require_updater(ctx)
    _require_fixture_branch(ctx, branch)
    _, sandbox, marker = _wake_with_marker(ctx, "thr_s08_fail")
    before = _active_template(ctx)
    previous = (_show_status(ctx)["templateState"]["pointer"].get("previous") or {}).get("name")
    res = _self_update(
        ctx, ["--template", branch, "--core-version", E2E_FAIL_CORE_VERSION], timeout=960.0
    )
    expect(res.returncode != 0, f"{branch} candidate unexpectedly succeeded")
    status = _show_status(ctx)
    state = status["templateState"]
    expect(state["pointer"]["active"]["name"] == before, f"active pointer mutated: {state['pointer']}")
    candidate = state.get("lastCandidate") or {}
    expect(candidate.get("status") == "failed", f"expected failed lastCandidate: {candidate}")
    expect(candidate.get("stage") in stages, f"unexpected failure stage: {candidate}")
    expect(candidate.get("reason"), f"failure record has empty reason: {candidate}")
    expect((status.get("lastResult") or {}).get("status") == "error", f"expected error result: {status}")
    allowed = {before} | ({previous} if previous else set())
    leaks = [
        name
        for name in _lxc_names(ctx)
        if (name.startswith("room-canary-") or name.startswith("cloudroom-sandbox-"))
        and name not in allowed
    ]
    expect(not leaks, f"leaked containers after rejected candidate: {leaks}")
    _assert_marker_intact(ctx, sandbox, marker)


def s08_a01_broken_core_rejected(ctx: SuiteContext) -> None:
    _failed_candidate(ctx, "broken-core-test", ("canary_systemd", "canary_core_health"))


def s08_a02_missing_harness_rejected(ctx: SuiteContext) -> None:
    _failed_candidate(ctx, "missing-harness-test", ("canary_harness",))


def _guard_inbox_boundary(ctx: SuiteContext) -> tuple[str | None, str]:
    _require_updater(ctx)
    _require_no_pending_spec(ctx)
    before_result = _backup_result(ctx)
    before_active = _active_template(ctx)
    ctx.register_cleanup(lambda: _remove_spec(ctx))
    ctx.register_cleanup(lambda: _restore_result(ctx, before_result))
    return before_result, before_active


def s08_a03_symlink_spec_rejected(ctx: SuiteContext) -> None:
    before_result, before_active = _guard_inbox_boundary(ctx)
    res = _run(
        ctx,
        ["runuser", "-u", "cloudroom-ctrl", "--", "ln", "-sf", "/etc/hostname", INBOX_SPEC],
        timeout=30.0,
    )
    expect(res.returncode == 0, f"symlink plant failed: {res.stderr.strip()}")
    expect(_is_symlink(ctx, INBOX_SPEC), "symlink fixture was not planted")
    res = _apply_privileged(ctx)
    combined = res.stdout + res.stderr
    expect(res.returncode != 0, "applier accepted a symlinked spec")
    expect(
        "Too many levels of symbolic links" in combined or "opening " in combined,
        f"unexpected rejection: {combined[-1000:]}",
    )
    expect(_is_symlink(ctx, INBOX_SPEC), "applier consumed the malicious symlink")
    expect(_backup_result(ctx) == before_result, "result.json changed for rejected symlink spec")
    expect(_active_template(ctx) == before_active, "active pointer moved for rejected symlink spec")


def s08_a04_fifo_spec_rejected(ctx: SuiteContext) -> None:
    before_result, before_active = _guard_inbox_boundary(ctx)
    res = _run(
        ctx, ["runuser", "-u", "cloudroom-ctrl", "--", "mkfifo", INBOX_SPEC], timeout=30.0
    )
    expect(res.returncode == 0, f"fifo plant failed: {res.stderr.strip()}")
    res = _apply_privileged(ctx, timeout=60.0)
    combined = res.stdout + res.stderr
    expect(res.returncode != 0, "applier accepted a FIFO spec")
    expect("regular file" in combined, f"unexpected rejection: {combined[-1000:]}")
    expect(_backup_result(ctx) == before_result, "result.json changed for rejected FIFO spec")
    expect(_active_template(ctx) == before_active, "active pointer moved for rejected FIFO spec")


def s08_a05_oversized_spec_rejected(ctx: SuiteContext) -> None:
    before_result, before_active = _guard_inbox_boundary(ctx)
    _plant_as_ctrl(ctx, "A" * (17 * 1024))
    res = _apply_privileged(ctx)
    combined = res.stdout + res.stderr
    expect(res.returncode != 0, "applier accepted an oversized spec")
    expect("16 KiB" in combined, f"unexpected rejection: {combined[-1000:]}")
    expect(_backup_result(ctx) == before_result, "result.json changed for oversized spec")
    expect(_active_template(ctx) == before_active, "active pointer moved for oversized spec")


def s08_a06_hostile_spec_values(ctx: SuiteContext) -> None:
    _, before_active = _guard_inbox_boundary(ctx)
    current = _read_json(ctx, RESULT_JSON) if _path_exists(ctx, RESULT_JSON) else {}
    repo = current.get("repo") or "PseudoMotivated/cloudroom-selfhost"
    cases = [
        ({"source": "infra_plan", "ref": "main", "repo": "evil/attacker-writes-here"}, "ALLOWED_REPOS"),
        ({"source": "infra_plan", "ref": "main;touch-pwned", "repo": repo}, "invalid spec.json"),
        ({"source": "drop_tables", "ref": "main", "repo": repo}, "invalid spec.json"),
    ]
    for idx, (fields, needle) in enumerate(cases):
        rid = f"s08a06-{ctx.run_id}-{idx}"
        doc = {"id": rid, **fields}
        _plant_as_ctrl(ctx, json.dumps(doc))
        res = _apply_privileged(ctx)
        combined = res.stdout + res.stderr
        expect(res.returncode != 0, f"applier accepted hostile spec {doc}")
        result = _read_json(ctx, RESULT_JSON)
        expect(result.get("id") == rid, f"result id {result.get('id')} != planted {rid}")
        expect(result.get("status") == "error", f"hostile spec not recorded as error: {result}")
        expect(needle in (result.get("message") or ""), f"message missing {needle!r}: {result}")
        expect(needle in combined, f"stderr missing {needle!r}: {combined[-1000:]}")
    expect(_active_template(ctx) == before_active, "active pointer moved for hostile specs")


def s08_a07_conf_injection_rejected(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    _require_no_pending_spec(ctx)
    existed = _path_exists(ctx, SELFUPDATE_CONF)
    original = _read_text(ctx, SELFUPDATE_CONF) if existed else ""
    mode = "600"
    if existed:
        res = _run(ctx, ["stat", "-c", "%a", SELFUPDATE_CONF], timeout=30.0)
        if res.returncode == 0 and res.stdout.strip():
            mode = res.stdout.strip()

    def _restore_conf() -> None:
        if existed:
            _run(ctx, ["tee", SELFUPDATE_CONF], input_text=original, timeout=30.0)
            _run(ctx, ["chmod", mode, SELFUPDATE_CONF], timeout=30.0)
        else:
            _run(ctx, ["rm", "-f", SELFUPDATE_CONF], timeout=30.0)

    ctx.register_cleanup(_restore_conf)
    _run(ctx, ["rm", "-f", SENTINEL_PATH], timeout=30.0)
    poisons = [
        f"EVIL_HOOK=$(touch {SENTINEL_PATH})",
        f"ALLOWED_REPOS=\"evil/x\"; touch {SENTINEL_PATH}",
        f"touch {SENTINEL_PATH}",
    ]
    for line in poisons:
        _run(ctx, ["tee", SELFUPDATE_CONF], input_text=original + line + "\n", timeout=30.0)
        _run(ctx, ["chmod", mode, SELFUPDATE_CONF], timeout=30.0)
        res = _apply_privileged(ctx)
        combined = res.stdout + res.stderr
        expect(res.returncode != 0, f"applier accepted poisoned conf line: {line}")
        expect(SELFUPDATE_CONF in combined, f"error does not cite conf: {combined[-1000:]}")
        expect(not _path_exists(ctx, SENTINEL_PATH), f"conf line executed by a shell: {line}")
    _restore_conf()
    res = _apply_privileged(ctx)
    expect(res.returncode == 0, f"applier unhealthy after conf restore: {(res.stdout + res.stderr)[-1000:]}")


def s08_n08_write_spec_template_op(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08n08")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "spec.json")
            rc, _, err = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "template", "--ref", "main", "--core-version", "0.1.99", "--gpu"])
            expect(rc == 0, f"write-spec failed: {err}")
            with open(f, encoding="utf-8") as fh:
                data = json.load(fh)
            expect(data.get("id") == rid and data.get("repo") == SU_REPO, f"spec identity wrong: {json.dumps(data)}")
            expect(data.get("source") == "template" and data.get("ref") == "main", f"spec operation wrong: {json.dumps(data)}")
            expect(data.get("coreVersion") == "0.1.99" and data.get("gpu") is True, f"template opts lost: {json.dumps(data)}")
        return
    body = "set -e\n\"$BIN\" state write-spec --file \"$T/spec.json\" --id " + rid + " --repo " + SU_REPO + " --source template --ref main --core-version 0.1.99 --gpu\npython3 - \"$T/spec.json\" <<'PY'\nimport json, sys\nd = json.load(open(sys.argv[1]))\nassert d[\"source\"] == \"template\", d\nassert d[\"coreVersion\"] == \"0.1.99\" and d[\"gpu\"] is True, d\nassert d[\"ref\"] == \"main\", d\nprint(\"SU_N08_OK\")\nPY\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server write-spec failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n09_write_spec_all_kinds(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08n09")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            for src in ("ci", "release", "gui", "infra_plan", "infra_apply"):
                f = os.path.join(tmp, src + ".json")
                rc, _, err = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", src, "--ref", "main"])
                expect(rc == 0, f"write-spec {src} failed: {err}")
                with open(f, encoding="utf-8") as fh:
                    expect(json.load(fh).get("source") == src, f"source mismatch for {src}")
            f = os.path.join(tmp, "rollback.json")
            rc, _, err = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "template_rollback"])
            expect(rc == 0, f"write-spec template_rollback failed: {err}")
            with open(f, encoding="utf-8") as fh:
                expect(json.load(fh).get("source") == "template_rollback", "rollback source wrong")
        return
    body = "set -e\nfor src in ci release gui infra_plan infra_apply; do \"$BIN\" state write-spec --file \"$T/$src.json\" --id " + rid + " --repo " + SU_REPO + " --source \"$src\" --ref main; done\n\"$BIN\" state write-spec --file \"$T/rb.json\" --id " + rid + " --repo " + SU_REPO + " --source template_rollback\necho SU_N09_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server write-spec matrix failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n10_active_template_seeded(ctx: SuiteContext) -> None:
    b = _su_local_bin(ctx)
    seed = _seed_state("cloudroom-sandbox")
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(seed, fh)
            rc, out, err = _su_run(b, ["active-template", "--state", f])
            expect(rc == 0, f"active-template failed: {err}")
            expect(out.strip() == "cloudroom-sandbox", f"wrong active template: {out}")
        return
    body = "set -e\nprintf '%s' '" + _seed_json("cloudroom-sandbox") + "' > \"$T/state.json\"\ngot=$(\"$BIN\" state active-template --state \"$T/state.json\")\ntest \"$got\" = \"cloudroom-sandbox\"\necho SU_N10_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server active-template failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n11_show_status_merge(ctx: SuiteContext) -> None:
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            sf = os.path.join(tmp, "state.json")
            rf = os.path.join(tmp, "result.json")
            with open(sf, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox"), fh)
            with open(rf, "w", encoding="utf-8") as fh:
                json.dump({"status": "ok", "id": "probe-1"}, fh)
            rc, out, err = _su_run(b, ["show-status", "--state", sf, "--result", rf])
            expect(rc == 0, f"show-status failed: {err}")
            data = json.loads(out)
            expect(data["templateState"]["pointer"]["active"]["name"] == "cloudroom-sandbox", f"state merge wrong: {out}")
            expect(data["lastResult"]["status"] == "ok", f"result merge wrong: {out}")
        return
    body = "set -e\nprintf '%s' '" + _seed_json("cloudroom-sandbox") + "' > \"$T/state.json\"\nprintf '%s' '{\"status\":\"ok\",\"id\":\"probe-1\"}' > \"$T/result.json\"\n\"$BIN\" state show-status --state \"$T/state.json\" --result \"$T/result.json\" > \"$T/status.json\"\npython3 - \"$T/status.json\" <<'PY'\nimport json, sys\nd = json.load(open(sys.argv[1]))\nassert d[\"templateState\"][\"pointer\"][\"active\"][\"name\"] == \"cloudroom-sandbox\", d\nassert d[\"lastResult\"][\"status\"] == \"ok\", d\nprint(\"SU_N11_OK\")\nPY\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server show-status failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n12_record_failure_preserves_active(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08n12")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox"), fh)
            rc, out, err = _su_run(b, ["record-failure", "--state", f, "--stage", "canary_harness", "--request-id", rid, "--candidate-name", "cloudroom-candidate-1", "--builder-sha", SU_SHA40, "--reason", "probe"])
            expect(rc == 0, f"record-failure failed: {err}")
            expect(json.loads(out).get("active") == "cloudroom-sandbox", f"active pointer mutated: {out}")
            rc, out, err = _su_run(b, ["active-template", "--state", f])
            expect(rc == 0 and out.strip() == "cloudroom-sandbox", f"active lost after failure: {out}{err}")
        return
    body = "set -e\nprintf '%s' '" + _seed_json("cloudroom-sandbox") + "' > \"$T/state.json\"\n\"$BIN\" state record-failure --state \"$T/state.json\" --stage canary_harness --request-id " + rid + " --candidate-name cloudroom-candidate-1 --builder-sha " + SU_SHA40 + " --reason probe\ngot=$(\"$BIN\" state active-template --state \"$T/state.json\")\ntest \"$got\" = \"cloudroom-sandbox\"\necho SU_N12_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server record-failure failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n13_local_rollback_restores_previous(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08n13")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox-b", "cloudroom-sandbox-a"), fh)
            rc, _, err = _su_run(b, ["rollback", "--state", f, "--request-id", rid])
            expect(rc == 0, f"rollback failed: {err}")
            rc, out, err = _su_run(b, ["active-template", "--state", f])
            expect(rc == 0 and out.strip() == "cloudroom-sandbox-a", f"rollback did not restore previous: {out}{err}")
        return
    body = "set -e\nprintf '%s' '" + _seed_json("cloudroom-sandbox-b", "cloudroom-sandbox-a") + "' > \"$T/state.json\"\n\"$BIN\" state rollback --state \"$T/state.json\" --request-id " + rid + "\ngot=$(\"$BIN\" state active-template --state \"$T/state.json\")\ntest \"$got\" = \"cloudroom-sandbox-a\"\necho SU_N13_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server rollback failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a08_write_spec_rejects_bad_source(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a08")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "spec.json")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "teleport", "--ref", "main"])
            expect(rc != 0, "unknown source accepted")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "ci"])
            expect(rc != 0, "ci without ref accepted")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "ci", "--ref", "main", "--core-version", "0.1.99"])
            expect(rc != 0, "template opts on ci accepted")
        return
    body = "set -u\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source teleport --ref main 2>/dev/null; then exit 1; fi\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source ci 2>/dev/null; then exit 1; fi\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source ci --ref main --core-version 0.1.99 2>/dev/null; then exit 1; fi\necho SU_A08_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server validation rejects failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a09_write_spec_rejects_malformed_ids(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a09")
    bad_id = "x" * 65
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "spec.json")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", "no-slash-here", "--source", "ci", "--ref", "main"])
            expect(rc != 0, "slashless repo accepted")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "ci", "--ref", "../escape"])
            expect(rc != 0, "dotdot ref accepted")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "template", "--ref", "main", "--core-version", "1.2"])
            expect(rc != 0, "partial semver accepted")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", bad_id, "--repo", SU_REPO, "--source", "ci", "--ref", "main"])
            expect(rc != 0, "oversized id accepted")
        return
    body = "set -u\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo no-slash-here --source ci --ref main 2>/dev/null; then exit 1; fi\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source ci --ref ../escape 2>/dev/null; then exit 1; fi\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source template --ref main --core-version 1.2 2>/dev/null; then exit 1; fi\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + bad_id + " --repo " + SU_REPO + " --source ci --ref main 2>/dev/null; then exit 1; fi\necho SU_A09_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server input rejects failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a10_write_spec_rollback_ref_rules(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a10")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "spec.json")
            rc, _, _ = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "template_rollback", "--ref", "main"])
            expect(rc != 0, "rollback with ref accepted")
            rc, _, err = _su_run(b, ["write-spec", "--file", f, "--id", rid, "--repo", SU_REPO, "--source", "template_rollback"])
            expect(rc == 0, f"valid rollback rejected: {err}")
            with open(f, encoding="utf-8") as fh:
                expect(json.load(fh).get("source") == "template_rollback", "rollback source wrong")
        return
    body = "set -u\nif \"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source template_rollback --ref main 2>/dev/null; then exit 1; fi\n\"$BIN\" state write-spec --file \"$T/s.json\" --id " + rid + " --repo " + SU_REPO + " --source template_rollback\necho SU_A10_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server rollback validation failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a11_state_cli_rejects_symlinks(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a11")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            real = os.path.join(tmp, "real.json")
            with open(real, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox"), fh)
            link = os.path.join(tmp, "link.json")
            os.symlink(real, link)
            rc, _, _ = _su_run(b, ["active-template", "--state", link])
            expect(rc != 0, "symlinked state accepted")
            target = os.path.join(tmp, "spec.json")
            os.symlink(target + ".real", target)
            rc, _, _ = _su_run(b, ["write-spec", "--file", target, "--id", rid, "--repo", SU_REPO, "--source", "ci", "--ref", "main"])
            expect(rc != 0, "symlinked spec path accepted")
        return
    body = "set -u\nprintf '%s' '" + _seed_json("cloudroom-sandbox") + "' > \"$T/real.json\"\nln -s \"$T/real.json\" \"$T/link.json\"\nif \"$BIN\" state active-template --state \"$T/link.json\" 2>/dev/null; then exit 1; fi\nln -s \"$T/spec.real.json\" \"$T/link2.json\"\nif \"$BIN\" state write-spec --file \"$T/link2.json\" --id " + rid + " --repo " + SU_REPO + " --source ci --ref main 2>/dev/null; then exit 1; fi\necho SU_A11_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server symlink rejects failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a12_state_cli_rejects_fifo_bounded(ctx: SuiteContext) -> None:
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            fifo = os.path.join(tmp, "state.fifo")
            os.mkfifo(fifo)
            rc, _, _ = _su_run(b, ["show-status", "--state", fifo, "--result", os.path.join(tmp, "r.json")], timeout=15.0)
            expect(rc != 0, "FIFO state accepted")
        return
    body = "set -u\nmkfifo \"$T/state.fifo\"\nif timeout 15 \"$BIN\" state show-status --state \"$T/state.fifo\" --result \"$T/r.json\" 2>/dev/null; then exit 1; fi\necho SU_A12_OK\n"
    rc_out = _su_server(ctx, body, timeout=60.0)
    expect(rc_out.returncode == 0, f"server FIFO reject failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a13_registry_rejects_identical_prev(ctx: SuiteContext) -> None:
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox", "cloudroom-sandbox"), fh)
            rc, _, _ = _su_run(b, ["active-template", "--state", f])
            expect(rc != 0, "previous==active pointer accepted")
        return
    body = "set -u\nprintf '%s' '" + _seed_json("cloudroom-sandbox", "cloudroom-sandbox") + "' > \"$T/state.json\"\nif \"$BIN\" state active-template --state \"$T/state.json\" 2>/dev/null; then exit 1; fi\necho SU_A13_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server N-1 invariant check failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a14_registry_rejects_unknown_schema(ctx: SuiteContext) -> None:
    b = _su_local_bin(ctx)
    seed = _seed_state("cloudroom-sandbox")
    seed["schemaVersion"] = 2
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(seed, fh)
            rc, _, _ = _su_run(b, ["active-template", "--state", f])
            expect(rc != 0, "unknown schemaVersion accepted")
        return
    bad = json.dumps(seed, separators=(",", ":"))
    body = "set -u\nprintf '%s' '" + bad + "' > \"$T/state.json\"\nif \"$BIN\" state active-template --state \"$T/state.json\" 2>/dev/null; then exit 1; fi\necho SU_A14_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server schema check failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a15_record_failure_refuses_invent(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a15")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            missing = os.path.join(tmp, "missing.json")
            rc, _, _ = _su_run(b, ["record-failure", "--state", missing, "--stage", "fetch", "--request-id", rid, "--candidate-name", "cloudroom-candidate-1", "--builder-sha", SU_SHA40, "--reason", "probe"])
            expect(rc != 0, "failure recorded without state")
            expect(not os.path.exists(missing), "missing state path was invented")
        return
    body = "set -u\nif \"$BIN\" state record-failure --state \"$T/missing.json\" --stage fetch --request-id " + rid + " --candidate-name cloudroom-candidate-1 --builder-sha " + SU_SHA40 + " --reason probe 2>/dev/null; then exit 1; fi\ntest ! -e \"$T/missing.json\"\necho SU_A15_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server missing-state refusal failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a16_rollback_fails_without_previous(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a16")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox"), fh)
            rc, _, _ = _su_run(b, ["rollback", "--state", f, "--request-id", rid])
            expect(rc != 0, "rollback without previous accepted")
        return
    body = "set -u\nprintf '%s' '" + _seed_json("cloudroom-sandbox") + "' > \"$T/state.json\"\nif \"$BIN\" state rollback --state \"$T/state.json\" --request-id " + rid + " 2>/dev/null; then exit 1; fi\necho SU_A16_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server rollback guard failed: {rc_out.stderr}{rc_out.stdout}")


def s08_a17_double_rollback_toggles(ctx: SuiteContext) -> None:
    rid = ctx.unique_id("s08a17")
    b = _su_local_bin(ctx)
    if b is not None:
        with tempfile.TemporaryDirectory(prefix="s08-") as tmp:
            f = os.path.join(tmp, "state.json")
            with open(f, "w", encoding="utf-8") as fh:
                json.dump(_seed_state("cloudroom-sandbox-b", "cloudroom-sandbox-a"), fh)
            rc, _, err = _su_run(b, ["rollback", "--state", f, "--request-id", rid])
            expect(rc == 0, f"first rollback failed: {err}")
            rc, out, err = _su_run(b, ["active-template", "--state", f])
            expect(rc == 0 and out.strip() == "cloudroom-sandbox-a", f"first rollback wrong: {out}{err}")
            rc, _, err = _su_run(b, ["rollback", "--state", f, "--request-id", rid + "-again"])
            expect(rc == 0, f"roll-forward failed: {err}")
            rc, out, err = _su_run(b, ["active-template", "--state", f])
            expect(rc == 0 and out.strip() == "cloudroom-sandbox-b", f"roll-forward wrong: {out}{err}")
        return
    body = "set -e\nprintf '%s' '" + _seed_json("cloudroom-sandbox-b", "cloudroom-sandbox-a") + "' > \"$T/state.json\"\n\"$BIN\" state rollback --state \"$T/state.json\" --request-id " + rid + "\ntest \"$(\"$BIN\" state active-template --state \"$T/state.json\")\" = \"cloudroom-sandbox-a\"\n\"$BIN\" state rollback --state \"$T/state.json\" --request-id " + rid + "-again\ntest \"$(\"$BIN\" state active-template --state \"$T/state.json\")\" = \"cloudroom-sandbox-b\"\necho SU_A17_OK\n"
    rc_out = _su_server(ctx, body)
    expect(rc_out.returncode == 0, f"server rollback toggle failed: {rc_out.stderr}{rc_out.stdout}")


def s08_n14_profile_delta_build(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    profile_path = TEMPLATE_PROFILES_DIR + "/e2e-delta.json"
    if not _path_exists(ctx, profile_path):
        raise PlannedGap("no profile definition under templates dir (issue-21 M4.1)")
    res = _self_update(ctx, ["--template", "main", "--profile", "e2e-delta"], timeout=960.0)
    combined = res.stdout + res.stderr
    if res.returncode != 0 and "unknown option" in combined:
        raise PlannedGap("per-profile --template --profile not implemented (issue-21 M4.1)")
    expect(res.returncode == 0, f"--template --profile e2e-delta failed: {combined[-2000:]}")
    state = _show_status(ctx).get("templateState") or {}
    entry = (state.get("profiles") or {}).get("e2e-delta") or {}
    expect((entry.get("active") or {}).get("name", "").startswith("cloudroom-sandbox-"), f"no active delta generation: {entry}")
    leaks = [name for name in _lxc_names(ctx) if name.startswith("room-canary-")]
    expect(not leaks, f"leaked canary containers after delta promotion: {leaks}")


def s08_n15_profile_rollback(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    state = _show_status(ctx).get("templateState") or {}
    profiles = state.get("profiles")
    if not isinstance(profiles, dict) or not profiles:
        raise PlannedGap("per-profile template-state profiles.* not implemented (issue-21 M4.1)")
    pid = sorted(profiles)[0]
    entry = profiles[pid]
    expect("active" in entry and "previous" in entry, f"profile {pid} lacks N-1 pointers: {entry}")
    first = (entry.get("active") or {}).get("name")
    prev = ((entry.get("previous") or {}) or {}).get("name")
    if not first or not prev:
        raise PreconditionSkip(f"profile {pid} has no complete N-1 pair yet")
    res = _self_update(ctx, ["--template-rollback", "--profile", pid], timeout=240.0)
    combined = res.stdout + res.stderr
    if res.returncode != 0 and "unknown option" in combined:
        raise PlannedGap("per-profile --template-rollback --profile not implemented (issue-21 M4.1)")
    expect(res.returncode == 0, f"profile rollback failed: {combined[-1500:]}")
    moved = ((_show_status(ctx).get("templateState") or {}).get("profiles") or {}).get(pid) or {}
    expect((moved.get("active") or {}).get("name") == prev, f"profile {pid} did not roll back: {moved}")
    res = _self_update(ctx, ["--template-rollback", "--profile", pid], timeout=240.0)
    expect(res.returncode == 0, f"profile roll-forward failed: {(res.stdout + res.stderr)[-1500:]}")
    rest = ((_show_status(ctx).get("templateState") or {}).get("profiles") or {}).get(pid) or {}
    expect((rest.get("active") or {}).get("name") == first, f"profile {pid} did not roll forward: {rest}")


def s08_n16_template_catalog(ctx: SuiteContext) -> None:
    templates = _templates_catalog(ctx)
    if templates is None:
        raise PlannedGap("machines action templates not implemented (issue-21 M4.1)")
    expect(bool(templates), "templates catalog is empty")
    for entry in templates:
        for key in ("id", "displayName", "activeTemplate", "gpu"):
            expect(key in entry, f"catalog entry missing {key}: {entry}")
    expect(any(entry.get("id") == "base" for entry in templates), f"catalog lacks base profile: {templates}")


def s08_n17_profile_allocate(ctx: SuiteContext) -> None:
    templates = _templates_catalog(ctx)
    if templates is None:
        raise PlannedGap("machines action templates not implemented (issue-21 M4.1)")
    specialized = [
        entry
        for entry in templates
        if entry.get("id") != "base" and entry.get("deltaTool") and entry.get("activeTemplate")
    ]
    if not specialized:
        raise PlannedGap("no specialized ready profile with deltaTool in catalog (issue-21 M4.1)")
    target = specialized[0]
    thread_id = ctx.unique_id("thr_s08_prof")
    code, data, raw = ctx.desktop_post(
        "machines",
        {"action": "allocate", "profile": target["id"], "thread": thread_id},
        use_basic=True,
        timeout=180.0,
    )
    expect(code == 200, f"profile allocate returned {code}: {raw[:1000]}")
    expect(isinstance(data, dict), f"profile allocate is not an object: {raw[:1000]}")
    sandbox_name = data.get("sandboxName") or ""
    launch_key = data.get("launchKey") or ""
    expect(sandbox_name, f"allocate response lacks sandboxName: {data}")
    ctx.register_cleanup(
        lambda: ctx.desktop_post(
            "machines", {"action": "remove", "launchKey": launch_key}, use_basic=True, timeout=120.0
        )
    )
    expect(data.get("template") == target["activeTemplate"], f"allocate used wrong template: {data}")
    res = ctx.sandbox_exec(
        sandbox_name, ["sh", "-lc", f"command -v {target['deltaTool']}"], timeout=60.0
    )
    expect(
        res.returncode == 0 and res.stdout.strip(),
        f"delta tool {target['deltaTool']} not on PATH in {sandbox_name}: {res.stderr.strip()}",
    )


def s08_n18_gpu_lifecycle(ctx: SuiteContext) -> None:
    code, data, raw = ctx.desktop_req("GET", "gpu", timeout=30.0)
    if code == 404:
        raise PlannedGap("/api/desktop/gpu not implemented (issue-27 M4.3)")
    expect(code == 200, f"gpu availability returned {code}: {raw[:1000]}")
    expect(isinstance(data, dict), f"gpu availability is not an object: {raw[:1000]}")
    expect("available" in data or "gpus" in data, f"gpu availability lacks fields: {data}")
    available = data.get("available")
    if isinstance(available, bool) and not available:
        raise PreconditionSkip("pool reports no available GPU")
    if isinstance(data.get("gpus"), list) and not data["gpus"]:
        raise PreconditionSkip("pool reports an empty gpu list")
    thread_id = ctx.unique_id("thr_s08_gpu")
    ctx.ensure_sandbox(thread_id, register_cleanup=True)
    ctx.register_cleanup(
        lambda: ctx.desktop_post(
            "gpu", {"action": "detach", "thread": thread_id}, use_basic=True, timeout=60.0
        )
    )
    code, data, raw = ctx.desktop_post(
        "gpu", {"action": "attach", "thread": thread_id}, use_basic=True, timeout=120.0
    )
    expect(code == 200, f"gpu attach returned {code}: {raw[:1000]}")
    expect(
        isinstance(data, dict) and data.get("attached") is True,
        f"gpu attach did not confirm attached: {data}",
    )
    code, data, raw = ctx.desktop_post(
        "gpu", {"action": "detach", "thread": thread_id}, use_basic=True, timeout=120.0
    )
    expect(code == 200, f"gpu detach returned {code}: {raw[:1000]}")


def s08_n19_remote_pool_scheduling(ctx: SuiteContext) -> None:
    members = _pool_members(ctx)
    if members is None:
        raise PlannedGap("remote LXD pool interface not implemented (issue-27 M4.3)")
    expect(bool(members), "pool reports zero members")
    for member in members:
        for key in ("host", "fingerprint", "tls"):
            expect(key in member, f"pool member missing {key}: {member}")
    thread_id = ctx.unique_id("thr_s08_pool")
    code, data, raw = ctx.desktop_post(
        "machines",
        {"action": "allocate", "thread": thread_id, "pool": True},
        use_basic=True,
        timeout=180.0,
    )
    expect(code == 200, f"pool allocate returned {code}: {raw[:1000]}")
    expect(isinstance(data, dict) and data.get("sandboxName"), f"pool allocate lacks sandboxName: {data}")
    expect(data.get("hostId") in [m.get("host") for m in members], f"pool allocate landed off-pool: {data}")
    launch_key = data.get("launchKey") or ""
    ctx.register_cleanup(
        lambda: ctx.desktop_post(
            "machines", {"action": "remove", "launchKey": launch_key}, use_basic=True, timeout=120.0
        )
    )


def s08_a18_unknown_profile_failfast(ctx: SuiteContext) -> None:
    templates = _templates_catalog(ctx)
    if templates is None:
        raise PlannedGap("machines action templates not implemented (issue-21 M4.1)")
    code, _, raw = ctx.desktop_post(
        "machines",
        {"action": "allocate", "profile": "no-such-profile-s08", "thread": ctx.unique_id("thr_s08_badprof")},
        use_basic=True,
        timeout=120.0,
    )
    expect(code in (404, 409), f"unknown profile must fail fast with 404/409, got {code}: {raw[:1000]}")
    lowered = raw.lower()
    expect("awake" not in lowered, f"unknown profile silently allocated: {raw[:1000]}")
    expect("sandboxname" not in lowered, f"unknown profile silently fell back: {raw[:1000]}")


def s08_a19_delta_canary_rejection(ctx: SuiteContext) -> None:
    _require_updater(ctx)
    state = _show_status(ctx).get("templateState") or {}
    profiles = state.get("profiles")
    if not isinstance(profiles, dict) or not profiles:
        raise PlannedGap("per-profile template-state profiles.* not implemented (issue-21 M4.1)")
    pid = sorted(profiles)[0]
    active = (profiles[pid].get("active") or {}).get("name")
    expect(active, f"profile {pid} has no active generation: {profiles[pid]}")
    _require_fixture_branch(ctx, "broken-core-test")
    res = _self_update(
        ctx,
        ["--template", "broken-core-test", "--profile", pid, "--core-version", E2E_FAIL_CORE_VERSION],
        timeout=960.0,
    )
    combined = res.stdout + res.stderr
    if res.returncode != 0 and "unknown option" in combined:
        raise PlannedGap("per-profile --template --profile not implemented (issue-21 M4.1)")
    expect(res.returncode != 0, f"broken delta candidate for {pid} unexpectedly succeeded")
    moved = ((_show_status(ctx).get("templateState") or {}).get("profiles") or {}).get(pid) or {}
    expect((moved.get("active") or {}).get("name") == active, f"profile {pid} pointer mutated: {moved}")
    candidate = moved.get("lastCandidate") or {}
    expect(candidate.get("status") == "failed", f"expected failed delta candidate: {moved}")
    allowed = {active} | {((moved.get("previous") or {}) or {}).get("name")}
    leaks = [
        name
        for name in _lxc_names(ctx)
        if (name.startswith("room-canary-") or name.startswith("cloudroom-sandbox-"))
        and name not in allowed
    ]
    expect(not leaks, f"leaked containers after rejected delta: {leaks}")


def s08_a20_gpu_unavailable_failfast(ctx: SuiteContext) -> None:
    code, data, raw = ctx.desktop_req("GET", "gpu", timeout=30.0)
    if code == 404:
        raise PlannedGap("/api/desktop/gpu not implemented (issue-27 M4.3)")
    expect(code == 200, f"gpu availability returned {code}: {raw[:1000]}")
    expect(isinstance(data, dict), f"gpu availability is not an object: {raw[:1000]}")
    if data.get("available") is True or (isinstance(data.get("gpus"), list) and data["gpus"]):
        raise PreconditionSkip("pool has a GPU; empty-pool oracle needs none")
    thread_id = ctx.unique_id("thr_s08_nogpu")
    code, _, raw = ctx.desktop_post(
        "gpu", {"action": "attach", "thread": thread_id}, use_basic=True, timeout=60.0
    )
    expect(code != 200, f"gpu attach silently succeeded with no GPU in pool: {raw[:1000]}")
    expect("gpu" in raw.lower(), f"gpu failure is not explicit: {raw[:1000]}")
    expect("sandboxname" not in raw.lower(), f"gpu request silently fell back to non-GPU: {raw[:1000]}")


def s08_a21_untrusted_remote_rejected(ctx: SuiteContext) -> None:
    members = _pool_members(ctx)
    if members is None:
        raise PlannedGap("remote LXD pool interface not implemented (issue-27 M4.3)")
    before = sorted(member.get("host", "") for member in members)
    code, _, raw = ctx.desktop_post(
        "machines",
        {
            "action": "poolAddRemote",
            "endpoint": "https://127.0.0.1:18443",
            "trustPassword": "wrong-password-s08",
        },
        use_basic=True,
        timeout=60.0,
    )
    if code == 400 and "Unsupported machines action" in raw:
        raise PlannedGap("pool remote-join interface not implemented (issue-27 M4.3)")
    expect(code != 200, f"untrusted remote was accepted: {raw[:1000]}")
    lowered = raw.lower()
    expect(
        "trust" in lowered or "cert" in lowered or "tls" in lowered or "auth" in lowered,
        f"remote rejection is not an explicit TLS/auth failure: {raw[:1000]}",
    )
    members = _pool_members(ctx)
    expect(members is not None, "pool query vanished after rejected join")
    expect(
        sorted(member.get("host", "") for member in members) == before,
        f"pool membership changed after rejected join: {members}",
    )


def _spec(sid: str, kind: str, status: str, title: str, targets: tuple, refs: tuple, oracle: str, fn, timeout: float, server: bool = False, destructive: bool = False) -> ScenarioSpec:
    return ScenarioSpec(
        id=sid,
        slice_id="S08",
        title=title,
        kind=kind,
        feature_status=status,
        targets=targets,
        inventory_refs=refs,
        oracle=oracle,
        fn=fn,
        destructive=destructive,
        requires_server_exec=server,
        timeout_s=timeout,
    )


def get_manifest() -> SliceManifest:
    scenarios = (
        _spec("S08-N-01", "normal", "implemented", "Declarative drift plan as unprivileged cloudroom-ctrl", ("lxd_server",), ("ops/host/cloudroom-self-update.sh", "crates/stdb-bridge/src/self_update/infra.rs", "infra/server.yml"), "cloudroom-self-update --plan main exits 0 and lastResult is status ok with source infra_plan", s08_n01_infra_plan, 420.0, server=True),
        _spec("S08-N-02", "normal", "implemented", "Status JSON schema with templateState and lastResult", ("lxd_server",), ("ops/host/cloudroom-self-update.sh", "crates/stdb-bridge/src/state_cli/mod.rs", "crates/protocol/src/update/template.rs"), "--status as cloudroom-ctrl exits 0 with schemaVersion 1, full active generation, and a well-formed lastResult", s08_n02_status_schema, 120.0, server=True),
        _spec("S08-N-03", "normal", "implemented", "Atomic template promotion updates health and leaks nothing", ("bridge_http", "lxd_server"), ("ops/host/cloudroom-self-update.sh", "crates/stdb-bridge/src/self_update/template.rs", "crates/stdb-bridge/src/state_cli/canary.rs", "crates/stdb-bridge/src/lib.rs"), "--template main promotes a new cloudroom-sandbox-* generation, /health activeTemplate matches, zero room-canary-* remain, lastCandidate is promoted, live /code marker survives", s08_n03_template_promotion, 1200.0, server=True, destructive=True),
        _spec("S08-N-04", "normal", "implemented", "Fresh sandbox clones from promoted generation with verified provenance", ("bridge_http", "lxd_server"), ("crates/stdb-bridge/src/desktop/wake.rs", "ops/sandbox/build-sandbox-template.sh", "e2e/run-lxd-blackbox-e2e.sh"), "post-promotion wake carries template-meta.json name and coreVersion 0.1.99 plus working agent sudo, room-cli, sockets, and codex provider", s08_n04_fresh_clone, 300.0, server=True),
        _spec("S08-N-05", "normal", "implemented", "N-1 rollback then roll-forward restores the generation", ("lxd_server",), ("ops/host/cloudroom-self-update.sh", "crates/stdb-bridge/src/self_update/template.rs", "crates/protocol/src/update/template.rs"), "first --template-rollback lands on previous, second restores the original active, lastCandidate is rolled_back", s08_n05_rollback_rollforward, 300.0, server=True, destructive=True),
        _spec("S08-N-06", "normal", "implemented", "Duplicate request id is a safe no-op", ("lxd_server",), ("crates/stdb-bridge/src/self_update/mod.rs", "isnad-0004"), "resubmitting the committed result id exits 0 and leaves result.json id and finishedAt byte-identical", s08_n06_duplicate_request_id, 120.0, server=True),
        _spec("S08-N-07", "normal", "implemented", "Appliance restart preserves template registry and health", ("appliance",), ("e2e/run-appliance-blackbox-e2e.sh", "crates/stdb-bridge/src/lib.rs", "infra/server.yml"), "after restarting spacetimedb and bridge, /health recovers with the same activeTemplate and template-state.json is identical", s08_n07_restart_durability, 420.0, server=True, destructive=True),
        _spec("S08-N-08", "normal", "implemented", "write-spec accepts a full template operation", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update.rs", "isnad-0004"), "exit 0 and spec JSON carries template source with coreVersion and gpu", s08_n08_write_spec_template_op, 120.0),
        _spec("S08-N-09", "normal", "implemented", "write-spec accepts every operation kind", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update.rs", "isnad-0004"), "exit 0 for ci, release, gui, template_rollback, infra_plan and infra_apply", s08_n09_write_spec_all_kinds, 120.0),
        _spec("S08-N-10", "normal", "implemented", "active-template reads a seeded registry state", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update/template.rs", "isnad-0004"), "exit 0 printing the seeded active template name", s08_n10_active_template_seeded, 120.0),
        _spec("S08-N-11", "normal", "implemented", "show-status merges state and result files", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "isnad-0004"), "exit 0 with templateState active name and lastResult status present", s08_n11_show_status_merge, 120.0),
        _spec("S08-N-12", "normal", "implemented", "record-failure preserves the active pointer", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "isnad-0004"), "exit 0 and active-template still reports the pre-failure generation", s08_n12_record_failure_preserves_active, 120.0),
        _spec("S08-N-13", "normal", "implemented", "Local rollback restores the previous generation", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update/template.rs", "isnad-0004"), "exit 0 and active-template reports the previous generation name", s08_n13_local_rollback_restores_previous, 120.0),
        _spec("S08-N-14", "normal", "planned", "Layered profile delta build via per-profile promotion", ("lxd_server",), ("issue-21", "m4.1", "ops/host/cloudroom-self-update.sh", "isnad-0011"), "--template main --profile e2e-delta promotes a delta generation recorded under profiles.e2e-delta with zero leaked canaries", s08_n14_profile_delta_build, 1200.0, server=True, destructive=True),
        _spec("S08-N-15", "normal", "planned", "Per-profile N-1 rollback and roll-forward", ("lxd_server",), ("issue-21", "m4.1", "crates/protocol/src/update/template.rs"), "--template-rollback --profile swaps that profile active and previous pointers and back without touching other profiles", s08_n15_profile_rollback, 300.0, server=True, destructive=True),
        _spec("S08-N-16", "normal", "planned", "Bridge catalog lists ready template profiles", ("bridge_http",), ("issue-21", "m4.1", "crates/stdb-bridge/src/desktop/machines.rs"), "POST machines action templates returns 200 with id, displayName, activeTemplate, and gpu per entry including base", s08_n16_template_catalog, 60.0),
        _spec("S08-N-17", "normal", "planned", "Allocate from specialized profile exposes its delta tool", ("bridge_http", "lxd_server"), ("issue-21", "m4.1", "crates/stdb-bridge/src/desktop/machines.rs"), "profile allocate returns the profile activeTemplate and its deltaTool resolves on PATH inside the machine", s08_n17_profile_allocate, 300.0, server=True),
        _spec("S08-N-18", "normal", "planned", "GPU availability and per-thread attach lifecycle", ("bridge_http",), ("issue-27", "m4.3", "crates/stdb-bridge/src/desktop/wake.rs"), "GET gpu reports explicit availability and attach then detach round-trips 200 for a live thread", s08_n18_gpu_lifecycle, 180.0),
        _spec("S08-N-19", "normal", "planned", "Remote LXD pool scheduling places machines on members", ("bridge_http",), ("issue-27", "m4.3", "crates/stdb-bridge/src/desktop/machines.rs"), "pool query lists members with host, fingerprint, and tls, and pool allocate lands on a listed member", s08_n19_remote_pool_scheduling, 300.0),
        _spec("S08-A-01", "adversarial", "implemented", "Broken-core candidate rejected at systemd or core-health gate", ("bridge_http", "lxd_server"), ("crates/stdb-bridge/src/state_cli/canary.rs", "crates/protocol/src/update/template.rs", "e2e/run-lxd-blackbox-e2e.sh"), "broken-core-test fails the update, active pointer is immutable, lastCandidate is failed at canary_systemd or canary_core_health, lastResult is error, zero leaks, live marker survives", s08_a01_broken_core_rejected, 1200.0, server=True, destructive=True),
        _spec("S08-A-02", "adversarial", "implemented", "Missing-harness candidate rejected at harness gate", ("bridge_http", "lxd_server"), ("crates/stdb-bridge/src/state_cli/canary.rs", "crates/protocol/src/update/template.rs", "e2e/run-lxd-blackbox-e2e.sh"), "missing-harness-test fails the update, active pointer is immutable, lastCandidate is failed at canary_harness, lastResult is error, zero leaks, live marker survives", s08_a02_missing_harness_rejected, 1200.0, server=True, destructive=True),
        _spec("S08-A-03", "adversarial", "implemented", "Symlinked inbox spec rejected without side effects", ("lxd_server",), ("crates/stdb-bridge/src/self_update/mod.rs", "isnad-0004"), "O_NOFOLLOW open of a symlinked spec.json fails, result.json and active pointer are untouched, symlink is not consumed", s08_a03_symlink_spec_rejected, 120.0, server=True),
        _spec("S08-A-04", "adversarial", "implemented", "FIFO inbox spec rejected without side effects", ("lxd_server",), ("crates/stdb-bridge/src/self_update/mod.rs", "isnad-0004"), "FIFO spec.json fails the regular-file check, result.json and active pointer are untouched", s08_a04_fifo_spec_rejected, 120.0, server=True),
        _spec("S08-A-05", "adversarial", "implemented", "Oversized inbox spec rejected without side effects", ("lxd_server",), ("crates/stdb-bridge/src/self_update/mod.rs", "isnad-0004"), "spec over 16 KiB is rejected, result.json and active pointer are untouched", s08_a05_oversized_spec_rejected, 120.0, server=True),
        _spec("S08-A-06", "adversarial", "implemented", "Hostile spec values rejected and recorded as errors", ("lxd_server",), ("crates/stdb-bridge/src/self_update/mod.rs", "crates/protocol/src/update/spec.rs", "crates/stdb-bridge/src/self_update/conf.rs", "isnad-0004"), "unallowlisted repo, shell-metachar ref, and unknown source each fail and are recorded in result.json with status error and the planted id", s08_a06_hostile_spec_values, 180.0, server=True),
        _spec("S08-A-07", "adversarial", "implemented", "Shell-injection conf lines rejected by strict parser", ("lxd_server",), ("crates/stdb-bridge/src/self_update/conf.rs", "isnad-0010"), "command-substitution, semicolon, and bare-command conf lines each fail citing self-update.conf, no sentinel file is ever created, restore returns the applier to healthy", s08_a07_conf_injection_rejected, 180.0, server=True),
        _spec("S08-A-08", "adversarial", "implemented", "write-spec rejects unknown source and template opts on ci", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update.rs", "isnad-0004"), "exit nonzero for bad source, missing ref, and coreVersion on ci", s08_a08_write_spec_rejects_bad_source, 120.0),
        _spec("S08-A-09", "adversarial", "implemented", "write-spec rejects malformed identifiers", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update.rs", "isnad-0004"), "exit nonzero for slashless repo, dotdot ref, partial semver and oversized id", s08_a09_write_spec_rejects_malformed_ids, 120.0),
        _spec("S08-A-10", "adversarial", "implemented", "write-spec rejects ref on template_rollback", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "isnad-0004"), "exit nonzero with ref, exit 0 without", s08_a10_write_spec_rollback_ref_rules, 120.0),
        _spec("S08-A-11", "adversarial", "implemented", "State CLI rejects symlinked inbox and state paths", ("lxd_server",), ("crates/host-state/src/lib.rs", "crates/self-update/src/state_cli.rs", "isnad-0004"), "exit nonzero for symlinked --state and --file", s08_a11_state_cli_rejects_symlinks, 120.0),
        _spec("S08-A-12", "adversarial", "implemented", "State CLI rejects FIFO state paths without hanging", ("lxd_server",), ("crates/host-state/src/lib.rs", "crates/self-update/src/state_cli.rs", "isnad-0004"), "show-status on a FIFO exits nonzero within a bounded timeout", s08_a12_state_cli_rejects_fifo_bounded, 120.0),
        _spec("S08-A-13", "adversarial", "implemented", "Registry rejects previous equal to active", ("lxd_server",), ("crates/protocol/src/update/template.rs", "isnad-0004"), "active-template on a previous==active state exits nonzero", s08_a13_registry_rejects_identical_prev, 120.0),
        _spec("S08-A-14", "adversarial", "implemented", "Registry rejects unknown schema versions", ("lxd_server",), ("crates/protocol/src/update/template.rs", "isnad-0004"), "active-template on schemaVersion 2 exits nonzero", s08_a14_registry_rejects_unknown_schema, 120.0),
        _spec("S08-A-15", "adversarial", "implemented", "record-failure refuses to invent state", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "isnad-0004"), "exit nonzero on missing state and no file is created", s08_a15_record_failure_refuses_invent, 120.0),
        _spec("S08-A-16", "adversarial", "implemented", "rollback fails with no previous generation", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update/template.rs", "isnad-0004"), "rollback on a single-generation state exits nonzero", s08_a16_rollback_fails_without_previous, 120.0),
        _spec("S08-A-17", "adversarial", "implemented", "Double rollback toggles active and previous", ("lxd_server",), ("crates/self-update/src/state_cli.rs", "crates/protocol/src/update/template.rs", "isnad-0004"), "two rollbacks restore the original active generation", s08_a17_double_rollback_toggles, 120.0),
        _spec("S08-A-18", "adversarial", "planned", "Unknown profile fails fast with no silent fallback", ("bridge_http",), ("issue-21", "m4.1", "isnad-0011", "crates/stdb-bridge/src/desktop/machines.rs"), "allocate with an unknown profile returns 404 or 409 and allocates nothing, never base", s08_a18_unknown_profile_failfast, 120.0),
        _spec("S08-A-19", "adversarial", "planned", "Failing delta canary leaves the profile pointer immutable", ("lxd_server",), ("issue-21", "m4.1", "isnad-0011", "crates/stdb-bridge/src/state_cli/canary.rs"), "broken delta candidate fails, the profile active pointer is unchanged, its lastCandidate is failed, zero leaks", s08_a19_delta_canary_rejection, 1200.0, server=True, destructive=True),
        _spec("S08-A-20", "adversarial", "planned", "GPU request with empty pool fails fast with no silent fallback", ("bridge_http",), ("issue-27", "m4.3", "isnad-0011"), "gpu attach with no GPU available returns an explicit gpu error and creates no non-GPU sandbox", s08_a20_gpu_unavailable_failfast, 120.0),
        _spec("S08-A-21", "adversarial", "planned", "Untrusted remote endpoint rejected fail-closed", ("bridge_http",), ("issue-27", "m4.3", "crates/stdb-bridge/src/desktop/machines.rs"), "joining a remote with wrong trust material fails with an explicit TLS or auth error and pool membership is unchanged", s08_a21_untrusted_remote_rejected, 120.0),
    )
    return SliceManifest(
        slice_id="S08",
        name="Atomic Self-Update, Layered Multi-Templates, Declarative Infra, Remote LXD and GPU Pools",
        owner_file="e2e/suite/slices/s08_self_update_templates_infra.py",
        domain="self-update inbox security, canary template promotion, N-1 rollback, declarative infra, layered profiles, multinode pools",
        scenarios=scenarios,
    )
