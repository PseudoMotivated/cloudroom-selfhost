from __future__ import annotations

import json
import time
import uuid

from e2e.suite.client import SuiteContext
from e2e.suite.icd import PlannedGap, ScenarioSpec, SliceManifest, expect

SLICE_ID = "S02"
OWNER_FILE = "e2e/suite/slices/s02_logins_credentials_env.py"

LOGIN_REFS = ("slice-02", "credential-authority", "desktop-logins")
CODEX_REFS = ("slice-02", "credential-authority", "codex-accounts")
AGY_REFS = ("slice-02", "credential-authority", "antigravity")
ENV_REFS = ("slice-02", "cloud-environment")
INJECT_REFS = ("slice-02", "credential-fanout", "sandbox-injection")
TOOL_REFS = ("slice-02", "sandbox-tooling")
DESKTOP_REFS = ("m3.1", "virtual-desktop")
GITLAB_REFS = ("m4.5", "gitlab-auth")
HOT_REFS = ("m4.5", "hot-reload")
BYOK_REFS = ("m4.5", "byok", "adr-0011")

KNOWN_LOGINS = (
    "claude",
    "codex",
    "pi",
    "github",
    "cursor",
    "opencode",
    "mcp",
    "hermes",
    "devin",
    "kimi",
    "antigravity",
    "openclaw",
    "agent-zero",
    "omp",
    "a0lite",
)


def _post(ctx, route, body):
    return ctx.desktop_post(route, body=body, use_basic=True)


def _login(ctx, body):
    return _post(ctx, "logins", body)


def _login_save(ctx, name, value):
    return _login(ctx, {"action": "save", "name": name, "value": value})


def _login_get(ctx, name):
    code, data, raw = _login(ctx, {"action": "get", "name": name})
    expect(
        code == 200 and isinstance(data, dict) and "value" in data,
        "login get " + name + " failed (" + str(code) + "): " + raw,
    )
    return data.get("value")


def _login_remove(ctx, name):
    return _login(ctx, {"action": "remove", "name": name})


def _snap(ctx, names):
    return {name: _login_get(ctx, name) for name in names}


def _restore(ctx, snap):
    for name, stored in snap.items():
        if stored is None:
            _login_remove(ctx, name)
        else:
            try:
                value = json.loads(stored)
            except ValueError:
                value = stored
            _login_save(ctx, name, value)


def _codex(ctx, body):
    return _post(ctx, "codex-accounts", body)


def _codex_list(ctx):
    code, data, raw = _codex(ctx, {"action": "list"})
    expect(
        code == 200 and isinstance(data, dict),
        "codex list failed (" + str(code) + "): " + raw,
    )
    expect(
        isinstance(data.get("accounts"), list),
        "codex list must carry an accounts array: " + raw,
    )
    return data


def _codex_cleanup(ctx, keep_ids, keep_selected):
    data = _codex_list(ctx)
    for acct in data.get("accounts", []):
        aid = acct.get("id")
        if aid not in keep_ids:
            _codex(ctx, {"action": "remove", "id": aid})
    if keep_selected is not None:
        _codex(ctx, {"action": "use", "id": keep_selected})
    else:
        _codex(ctx, {"action": "use"})


def _agy(ctx, body):
    return _post(ctx, "antigravity", body)


def _env_get(ctx):
    code, data, raw = _post(ctx, "environment", {"action": "get"})
    expect(code == 200 and isinstance(data, dict), "environment get failed: " + str(code) + " " + raw[:300])
    return data, raw


def _env_vars(data):
    out = {}
    for item in data.get("variables", []):
        if isinstance(item, dict) and "name" in item:
            out[item["name"]] = item.get("hint")
    return out


def _logins_status(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "status"})
    expect(code == 200 and isinstance(data, dict), "logins status failed: " + str(code) + " " + raw[:300])
    return data, raw


def _sandbox_path(thread):
    slug = []
    prev_dash = False
    for ch in thread.lower():
        if ch.isascii() and ch.isalnum():
            slug.append(ch)
            prev_dash = False
        elif not prev_dash and slug:
            slug.append("-")
            prev_dash = True
    name = "".join(slug).strip("-")
    return "room-" + name if name else "room-sandbox"


def _read_file(ctx, sandbox, path):
    res = ctx.sandbox_exec(sandbox, ["cat", path])
    expect(res.returncode == 0, "cannot read " + path + " in " + sandbox + ": " + res.stderr[:200])
    return res.stdout


def _stat_mode(ctx, sandbox, path):
    res = ctx.sandbox_exec(sandbox, ["stat", "-c", "%a", path])
    expect(res.returncode == 0, "cannot stat " + path + " in " + sandbox + ": " + res.stderr[:200])
    return res.stdout.strip()


def _mach_read(ctx, key, path):
    probe = "import json, pathlib, sys; p = pathlib.Path(sys.argv[1]); print(json.dumps(p.read_text(encoding='utf-8') if p.exists() else None))"
    code, data, raw = _post(
        ctx, "machines", {"action": "exec", "key": key, "command": ["python3", "-c", probe, path]}
    )
    expect(code == 200 and data["exitCode"] == 0, "machine read " + key + ":" + path + " failed (" + str(code) + "): " + raw)
    return json.loads(data["stdout"].strip())


def _jwt(email, account_id, plan, extra=None):
    payload = {"sub": "user_" + account_id, "email": email, "https://api.openai.com/auth": {"chatgpt_account_id": account_id, "chatgpt_plan_type": plan}}
    if extra:
        payload.update(extra)
    return SuiteContext.make_fake_jwt(payload)


def _spec(sid, title, kind, status, targets, refs, oracle, fn, exec_sandbox=False, timeout=120.0):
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
        requires_server_exec=exec_sandbox,
        timeout_s=timeout,
    )


def s02_n01_status_shape(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "status"})
    expect(code == 200 and isinstance(data, dict), "login status failed (" + str(code) + "): " + raw)
    expect(set(data.keys()) == set(KNOWN_LOGINS), "status keys must equal the 15 LOGIN_NAMES, got " + str(sorted(data.keys())))
    for name in KNOWN_LOGINS:
        expect(isinstance(data[name], bool), "status flag for " + name + " must be boolean: " + raw)


def s02_n02_object_roundtrip(ctx):
    snap = _snap(ctx, ["cursor"])
    try:
        value = {"apiKey": "cur_" + uuid.uuid4().hex}
        code, data, raw = _login_save(ctx, "cursor", value)
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "cursor save failed (" + str(code) + "): " + raw)
        got = _login_get(ctx, "cursor")
        expect(isinstance(got, str), "cursor get must return a JSON string: " + repr(got))
        expect(json.loads(got) == value, "cursor get must round-trip the saved object")
        code, data, raw = _post(ctx, "logins", {"action": "status"})
        expect(data.get("cursor") is True, "status must show cursor present after save")
        code, data, raw = _login_remove(ctx, "cursor")
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "cursor remove failed (" + str(code) + "): " + raw)
        expect(_login_get(ctx, "cursor") is None, "cursor get must be null after remove")
    finally:
        _restore(ctx, snap)


def s02_n03_string_roundtrip(ctx):
    snap = _snap(ctx, ["openclaw"])
    try:
        value = "oc_" + ctx.unique_id("s02plain")
        code, data, raw = _login_save(ctx, "openclaw", value)
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "openclaw save failed (" + str(code) + "): " + raw)
        expect(_login_get(ctx, "openclaw") == value, "plain string logins must round-trip byte-identical")
    finally:
        _restore(ctx, snap)


def s02_n04_github_save_get_account(ctx):
    snap = _snap(ctx, ["github"])
    try:
        token = "ghp_" + uuid.uuid4().hex
        code, data, raw = _login_save(ctx, "github", {"token": token, "name": "S02 User", "email": "s02@example.com"})
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "github save failed (" + str(code) + "): " + raw)
        got = _login_get(ctx, "github")
        expect(isinstance(got, str), "github get must return a JSON string")
        expect(json.loads(got).get("token") == token, "github get must preserve the saved token")
        code, data, raw = _post(ctx, "logins", {"action": "github"})
        expect(code == 200 and isinstance(data, dict) and "account" in data, "github account failed (" + str(code) + "): " + raw)
        expect(data.get("account") is None, "synthetic github token must not fabricate an account: " + raw)
    finally:
        _restore(ctx, snap)


def s02_n05_status_reflects_save_remove(ctx):
    snap = _snap(ctx, ["pi"])
    try:
        code, data, raw = _login_save(ctx, "pi", {"token": "pi_" + uuid.uuid4().hex})
        expect(code == 200, "pi save failed (" + str(code) + "): " + raw)
        code, data, raw = _post(ctx, "logins", {"action": "status"})
        expect(data.get("pi") is True, "status must show pi present after save")
        _login_remove(ctx, "pi")
        code, data, raw = _post(ctx, "logins", {"action": "status"})
        expect(data.get("pi") is False, "status must show pi absent after remove")
    finally:
        _restore(ctx, snap)


def s02_n06_codex_list_shape(ctx):
    data = _codex_list(ctx)
    expect("selected" in data, "codex list must carry a selected key")
    for acct in data["accounts"]:
        expect(isinstance(acct.get("id"), str) and acct["id"], "codex account needs an id")
        expect(isinstance(acct.get("accessToken"), str) and acct["accessToken"], "codex public account must expose its accessToken")


def s02_n07_codex_lifecycle(ctx):
    before = _codex_list(ctx)
    keep_ids = {a.get("id") for a in before.get("accounts", [])}
    keep_selected = before.get("selected")
    try:
        tag = uuid.uuid4().hex[:8]
        code, data, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": "sk-s02-" + tag, "refresh_token": "rt-s02-" + tag, "id_token": _jwt("s02a+" + tag + "@example.com", "acct_" + tag, "plus")}, "name": "S02 First", "use": True})
        expect(code == 200, "codex add failed (" + str(code) + "): " + raw)
        listed = _codex_list(ctx)
        fresh = [i for i in [a.get("id") for a in listed["accounts"]] if i not in keep_ids]
        expect(bool(fresh), "codex add must append an account")
        first_id = fresh[0]
        first = [a for a in listed["accounts"] if a.get("id") == first_id][0]
        expect(first.get("email") == "s02a+" + tag + "@example.com", "codex add must decode email from the JWT")
        expect(first.get("plan") == "plus", "codex add must decode plan from the JWT")
        expect(listed.get("selected") == first_id, "codex add with use:true must select the new account")
        code, data, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": "sk-s02b-" + tag, "id_token": _jwt("s02b+" + tag + "@example.com", "acct2_" + tag, "pro")}, "name": "S02 Second"})
        expect(code == 200, "second codex add failed (" + str(code) + "): " + raw)
        listed = _codex_list(ctx)
        second_id = [i for i in [a.get("id") for a in listed["accounts"]] if i not in keep_ids and i != first_id][0]
        expect(listed.get("selected") == first_id, "add without use must keep prior selection")
        code, data, raw = _codex(ctx, {"action": "use", "id": second_id})
        expect(code == 200, "codex use failed (" + str(code) + "): " + raw)
        expect(_codex_list(ctx).get("selected") == second_id, "codex use must switch selection")
        code, data, raw = _codex(ctx, {"action": "remove", "id": second_id})
        expect(code == 200, "codex remove failed (" + str(code) + "): " + raw)
        after = _codex_list(ctx)
        expect(all(a.get("id") != second_id for a in after["accounts"]), "removed account must vanish from list")
        expect(after.get("selected") == first_id, "removing selected must fall back to first account")
    finally:
        _codex_cleanup(ctx, keep_ids, keep_selected)


def s02_n08_codex_rename_move(ctx):
    before = _codex_list(ctx)
    keep_ids = {a.get("id") for a in before.get("accounts", [])}
    keep_selected = before.get("selected")
    try:
        tag = uuid.uuid4().hex[:8]
        for suffix in ("m1", "m2"):
            code, _d, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": "sk-" + suffix + tag, "id_token": _jwt("s02" + suffix + "+" + tag + "@example.com", "a_" + suffix + tag, "plus")}, "name": "S02 " + suffix})
            expect(code == 200, "codex add " + suffix + " failed: " + raw)
        listed = _codex_list(ctx)
        fresh = [a.get("id") for a in listed["accounts"] if a.get("id") not in keep_ids]
        expect(len(fresh) == 2, "expected two fresh accounts for rename/move")
        new_name = "S02 Renamed " + tag
        code, _d, raw = _codex(ctx, {"action": "rename", "id": fresh[0], "name": new_name})
        expect(code == 200, "codex rename failed (" + str(code) + "): " + raw)
        renamed = [a for a in _codex_list(ctx)["accounts"] if a.get("id") == fresh[0]][0]
        expect(renamed.get("name") == new_name, "codex rename must persist the new name")
        order_before = [a.get("id") for a in _codex_list(ctx)["accounts"]]
        code, _d, raw = _codex(ctx, {"action": "move", "id": fresh[1], "direction": "up"})
        expect(code == 200, "codex move failed (" + str(code) + "): " + raw)
        order_after = [a.get("id") for a in _codex_list(ctx)["accounts"]]
        expect(order_after.index(fresh[1]) == order_before.index(fresh[1]) - 1, "codex move up must swap the account one slot earlier")
    finally:
        _codex_cleanup(ctx, keep_ids, keep_selected)


def s02_n09_antigravity_disconnected(ctx):
    snap = _snap(ctx, ["antigravity"])
    try:
        _agy(ctx, {"action": "disconnect"})
        code, data, raw = _agy(ctx, {"action": "status"})
        expect(code == 200 and isinstance(data, dict), "antigravity status failed (" + str(code) + "): " + raw)
        expect(data.get("connected") is False, "status must report disconnected: " + raw)
        expect(data.get("email") is None, "disconnected status must carry null email: " + raw)
        expect(data.get("catalog") is None, "disconnected status must carry null catalog: " + raw)
        expect("refreshDue" in data, "status must carry refreshDue: " + raw)
    finally:
        _restore(ctx, snap)


def s02_n10_antigravity_key_flow(ctx):
    snap = _snap(ctx, ["antigravity"])
    try:
        key = "agk_" + uuid.uuid4().hex
        code, data, raw = _agy(ctx, {"action": "key", "apiKey": key})
        expect(code == 200 and isinstance(data, dict) and data.get("connected") is True, "antigravity key must connect (" + str(code) + "): " + raw)
        expect(data.get("email") is None, "key flow must carry null email: " + raw)
        expect(key not in raw, "antigravity key response must not leak the raw apiKey")
        code, data, raw = _agy(ctx, {"action": "status"})
        expect(data.get("connected") is True, "status must stay connected after key: " + raw)
        expect(_login_get(ctx, "antigravity") is not None, "key login must persist")
        code, data, raw = _agy(ctx, {"action": "disconnect"})
        expect(code == 200 and isinstance(data, dict) and data.get("connected") is False, "disconnect must report disconnected (" + str(code) + "): " + raw)
        expect(_login_get(ctx, "antigravity") is None, "disconnect must delete the stored login")
    finally:
        _restore(ctx, snap)


def s02_n11_antigravity_sync_flow(ctx):
    snap = _snap(ctx, ["antigravity"])
    try:
        email = "s02sync+" + uuid.uuid4().hex[:8] + "@example.com"
        oauth = {"id_token_email": email, "access_token": "ya29.s02-" + uuid.uuid4().hex}
        catalog = "gemini-3\tGemini 3\thigh"
        code, data, raw = _agy(ctx, {"action": "sync", "oauth": oauth, "catalog": catalog})
        expect(code == 200 and isinstance(data, dict) and data.get("connected") is True, "antigravity sync must connect (" + str(code) + "): " + raw)
        expect(data.get("email") == email, "sync must surface the oauth email: " + raw)
        expect(data.get("catalog") == catalog, "sync must echo the pushed catalog: " + raw)
        code, data, raw = _agy(ctx, {"action": "status"})
        expect(data.get("connected") is True, "status must stay connected after sync: " + raw)
        expect(data.get("email") == email, "status must keep the synced email: " + raw)
    finally:
        _restore(ctx, snap)


def s02_n12_antigravity_begin_cancel(ctx):
    code, data, raw = _agy(ctx, {"action": "cancel", "ticket": "s02-no-such-ticket"})
    expect(code == 200 and isinstance(data, dict) and data.get("cancelled") is True, "cancel of an unknown ticket must still report cancelled (" + str(code) + "): " + raw)
    code, data, raw = _agy(ctx, {"action": "begin"})
    expect(code in (200, 400, 500, 502), "begin must use a deterministic status code, got " + str(code))
    expect(isinstance(data, dict), "begin must return a JSON object: " + raw)
    if code == 200:
        expect(isinstance(data.get("ticket"), str) and data["ticket"], "begin success must carry a ticket: " + raw)
        expect(isinstance(data.get("url"), str) and data["url"].startswith("https://"), "begin success must carry a sign-in URL: " + raw)
        _agy(ctx, {"action": "cancel", "ticket": data["ticket"]})
    else:
        expect(isinstance(data.get("error"), str) and data["error"], "begin failure must explain itself: " + raw)


def s02_n13_sandbox_github_hook_no_thread(ctx):
    code, data, raw = _post(ctx, "sandboxes", {"action": "github", "thread": ctx.unique_id("s02ghost")})
    expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "github refresh hook must succeed with no live sandbox (" + str(code) + "): " + raw)
    code, data, raw = _post(ctx, "sandboxes", {"action": "github"})
    expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "github refresh hook without a thread must succeed (" + str(code) + "): " + raw)


def s02_n14_deepapi_stubs(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "deepapi"})
    expect(code == 200 and isinstance(data, dict) and data.get("key") is None and data.get("enabled") is False, "deepapi stub must report disabled (" + str(code) + "): " + raw)
    code, data, raw = _post(ctx, "logins", {"action": "deepapi-consent"})
    expect(code == 200 and isinstance(data, dict) and data.get("ok") is True and data.get("approved") is False, "deepapi-consent stub must report unapproved (" + str(code) + "): " + raw)


def s02_n15_get_unknown_login(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "get", "name": "s02-never-saved"})
    expect(code == 200 and isinstance(data, dict) and data.get("value") is None, "get of an unknown login must return null value (" + str(code) + "): " + raw)


def s02_n16_remove_unknown_login(ctx):
    code, data, raw = _login_remove(ctx, "s02-never-saved-" + uuid.uuid4().hex[:8])
    expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "remove of an unknown login must stay idempotent (" + str(code) + "): " + raw)


def s02_n17_github_files_land(ctx):
    snap = _snap(ctx, ["github"])
    thread = ctx.unique_id("s02ghfiles")
    token = "ghp_" + uuid.uuid4().hex
    try:
        code, _d, raw = _login_save(ctx, "github", {"token": token, "name": "S02 Files", "email": "s02f@example.com", "login": "s02fileuser"})
        expect(code == 200, "github save failed (" + str(code) + "): " + raw)
        ctx.ensure_sandbox(thread, timeout=300.0)
        sandbox = ctx.sandbox_name_for_thread(thread)
        code, data, raw = _post(ctx, "sandboxes", {"action": "github", "thread": thread})
        expect(code == 200 and isinstance(data, dict) and data.get("ok") is True, "github refresh hook failed (" + str(code) + "): " + raw)
        hosts = _read_file(ctx, sandbox, "/home/cloudroom-agent/.config/gh/hosts.yml")
        expect(token in hosts, "hosts.yml must carry the saved oauth token")
        expect("s02fileuser" in hosts, "hosts.yml must carry the github login name")
        gitconfig = _read_file(ctx, sandbox, "/home/cloudroom-agent/.gitconfig")
        expect("S02 Files" in gitconfig, "gitconfig must carry the saved display name")
        expect("s02f@example.com" in gitconfig, "gitconfig must carry the saved email")
    finally:
        _restore(ctx, snap)


def s02_n18_env_secret_masking(ctx):
    short_name = ctx.unique_id("S02SHORT").upper().replace("_", "")
    long_name = ctx.unique_id("S02LONG").upper().replace("_", "")
    short_value = "s2" + ctx.run_id.replace("_", "")[-4:]
    long_value = "s02-long-" + ctx.run_id + "-Zx9q"
    code, _, set_raw = _post(ctx, "environment", {"action": "set", "variables": {short_name: short_value, long_name: long_value}})
    expect(code == 200, "environment set failed: " + str(code) + " " + set_raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": short_name}))
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": long_name}))
    expect(short_value not in set_raw and long_value not in set_raw, "set response leaks raw secret")
    data, raw = _env_get(ctx)
    hints = _env_vars(data)
    expect(hints.get(short_name) == "set", "short value hint must be set, got " + repr(hints.get(short_name)))
    expect(hints.get(long_name) == "\u2026" + long_value[-4:], "long value hint must be ellipsis plus last 4, got " + repr(hints.get(long_name)))
    expect(short_value not in raw and long_value not in raw, "get response leaks raw secret")


def s02_n19_env_secret_remove(ctx):
    name = ctx.unique_id("S02RM").upper().replace("_", "")
    value = "s02-remove-" + ctx.run_id + "-tail"
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {name: value}})
    expect(code == 200, "environment set failed: " + str(code) + " " + raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": name}))
    expect(name in _env_vars(_env_get(ctx)[0]), "secret missing after set: " + name)
    code, _, raw = _post(ctx, "environment", {"action": "remove", "name": name})
    expect(code == 200, "environment remove failed: " + str(code) + " " + raw[:300])
    expect(name not in _env_vars(_env_get(ctx)[0]), "secret still present after remove: " + name)


def s02_n20_setup_and_commit_email(ctx):
    setup_text = "echo s02-setup-" + ctx.run_id
    email = "s02-" + ctx.run_id.replace("_", "") + "@example.com"
    code, _, raw = _post(ctx, "environment", {"action": "setup", "setup": setup_text})
    expect(code == 200, "environment setup failed: " + str(code) + " " + raw[:300])
    code, _, raw = _post(ctx, "environment", {"action": "commitEmail", "email": email})
    expect(code == 200, "environment commitEmail failed: " + str(code) + " " + raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "setup", "setup": ""}))
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "commitEmail", "email": ""}))
    data, _ = _env_get(ctx)
    expect(data.get("setup") == setup_text, "setup script not persisted")
    expect(data.get("commitEmail") == email, "commitEmail not persisted")


def s02_n21_repos_add_remove(ctx):
    repo = "s02fixture/s02-" + ctx.run_id.replace("_", "")
    code, _, raw = _post(ctx, "environment", {"action": "addRepo", "repo": repo})
    expect(code == 200, "addRepo failed: " + str(code) + " " + raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "removeRepo", "repo": repo}))
    code, _, raw = _post(ctx, "environment", {"action": "addRepo", "repo": repo})
    expect(code == 200, "duplicate addRepo failed: " + str(code) + " " + raw[:300])
    repos = [r for r in _env_get(ctx)[0].get("repos", []) if isinstance(r, str)]
    expect(repos.count(repo) == 1, "repo must appear exactly once, got " + repr(repos))
    code, _, raw = _post(ctx, "environment", {"action": "removeRepo", "repo": repo})
    expect(code == 200, "removeRepo failed: " + str(code) + " " + raw[:300])
    repos = [r for r in _env_get(ctx)[0].get("repos", []) if isinstance(r, str)]
    expect(repo not in repos, "repo still present after removeRepo: " + repo)


def s02_n22_mcp_add_remove(ctx):
    server = "s02probe" + ctx.run_id.replace("_", "")
    code, _, raw = _post(ctx, "environment", {"action": "mcp", "servers": {server: {"command": "true", "args": []}}})
    expect(code == 200, "mcp add failed: " + str(code) + " " + raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "mcp", "remove": [server]}))
    expect(server in _env_get(ctx)[0].get("mcp", []), "mcp server missing after add: " + server)
    code, _, raw = _post(ctx, "environment", {"action": "mcp", "remove": [server]})
    expect(code == 200, "mcp remove failed: " + str(code) + " " + raw[:300])
    expect(server not in _env_get(ctx)[0].get("mcp", []), "mcp server still present after remove: " + server)


def s02_n23_reposync_lifecycle(ctx):
    repo = "s02fixture/sync-" + ctx.run_id.replace("_", "")
    code, _, raw = _post(ctx, "environment", {"action": "repoSync", "repo": repo, "branch": "main", "every": 60, "on": True})
    expect(code == 200, "repoSync add failed: " + str(code) + " " + raw[:300])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "repoSync", "repo": repo, "remove": True}))
    entries = [e for e in _env_get(ctx)[0].get("repoSync", []) if isinstance(e, dict) and e.get("repo") == repo]
    expect(len(entries) == 1 and entries[0].get("on") is True, "repoSync entry missing after add")
    code, _, raw = _post(ctx, "environment", {"action": "repoSync", "repo": repo, "on": False})
    expect(code == 200, "repoSync update failed: " + str(code) + " " + raw[:300])
    entries = [e for e in _env_get(ctx)[0].get("repoSync", []) if isinstance(e, dict) and e.get("repo") == repo]
    expect(len(entries) == 1 and entries[0].get("on") is False and entries[0].get("branch") == "main", "repoSync update lost fields: " + repr(entries))
    code, _, raw = _post(ctx, "environment", {"action": "repoSync", "repo": repo, "remove": True})
    expect(code == 200, "repoSync remove failed: " + str(code) + " " + raw[:300])
    entries = [e for e in _env_get(ctx)[0].get("repoSync", []) if isinstance(e, dict) and e.get("repo") == repo]
    expect(not entries, "repoSync entry still present after remove")


def s02_n24_wake_injects_cloud_environment(ctx):
    tag = ctx.run_id.replace("_", "")
    email = "s02wake" + tag + "@example.com"
    server = "s02wake" + tag
    marker = "s02setup" + tag
    setup_text = "echo " + marker + " > /tmp/" + marker + ".txt"
    for action, key, val in (("setup", "setup", setup_text), ("commitEmail", "email", email)):
        code, _, raw = _post(ctx, "environment", {"action": action, key: val})
        expect(code == 200, "environment " + action + " failed: " + str(code) + " " + raw[:200])
    code, _, raw = _post(ctx, "environment", {"action": "mcp", "servers": {server: {"command": "true"}}})
    expect(code == 200, "environment mcp failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "setup", "setup": ""}))
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "commitEmail", "email": ""}))
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "mcp", "remove": [server]}))
    thread = ctx.unique_id("s02n24")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    deadline = time.time() + 120.0
    status = ""
    while time.time() < deadline:
        res = ctx.sandbox_exec(sandbox, ["cat", "/var/lib/cloudroom-setup/status"])
        if res.returncode == 0:
            status = res.stdout.strip()
            if status not in ("", "running"):
                break
        time.sleep(2.0)
    expect(status == "ok", "setup status must be ok, got " + repr(status))
    expect(marker in _read_file(ctx, sandbox, "/tmp/" + marker + ".txt"), "setup script marker missing in container")
    res = ctx.sandbox_exec(sandbox, ["runuser", "-u", "cloudroom-agent", "--", "git", "config", "--global", "user.email"])
    expect(res.returncode == 0 and res.stdout.strip() == email, "git user.email not injected")
    mcp_doc = json.loads(_read_file(ctx, sandbox, "/home/cloudroom-agent/.mcp.json"))
    expect(server in mcp_doc.get("mcpServers", {}), "mcp server not merged into .mcp.json")
    expect(_stat_mode(ctx, sandbox, "/home/cloudroom-agent/.mcp.json") == "600", ".mcp.json mode must be 600")


def s02_n25_logins_save_status_remove(ctx):
    tag = ctx.run_id.replace("_", "")
    fixtures = (
        ("codex", {"tokens": {"access_token": "s02-codex-" + tag, "refresh_token": "s02-r", "id_token": ""}}),
        ("openclaw", {"openclaw.json": "{\"s02key\": \"s02-openclaw-" + tag + "\"}"}),
        ("claude", {"token": "s02-claude-" + tag, "plan": "pro"}),
        ("github", {"token": "s02-gh-" + tag, "login": "s02login", "name": "S02", "email": "s02@example.com"}),
    )
    for name, value in fixtures:
        code, _, raw = _login(ctx, {"action": "save", "name": name, "value": value})
        expect(code == 200, "logins save " + name + " failed: " + str(code) + " " + raw[:200])
        ctx.register_cleanup(lambda n=name: _login(ctx, {"action": "remove", "name": n}))
    data, _ = _logins_status(ctx)
    for name, _v in fixtures:
        expect(data.get(name) is True, "logins status missing " + name)
    for name, _v in fixtures:
        code, _, raw = _login(ctx, {"action": "remove", "name": name})
        expect(code == 200, "logins remove " + name + " failed: " + str(code) + " " + raw[:200])
    data, _ = _logins_status(ctx)
    for name, _v in fixtures:
        expect(data.get(name) is False, "logins status still true for " + name)


def s02_n26_codex_file_restricted(ctx):
    tag = ctx.run_id.replace("_", "")
    token = "s02-codex-" + tag
    code, _, raw = _login(ctx, {"action": "save", "name": "codex", "value": {"tokens": {"access_token": token}}})
    expect(code == 200, "logins save codex failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "codex"}))
    thread = ctx.unique_id("s02n26")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    path = "/home/cloudroom-agent/.codex/auth.json"
    expect(_stat_mode(ctx, sandbox, path) == "600", "codex auth.json mode must be 600")
    expect(token in _read_file(ctx, sandbox, path), "injected codex auth.json lacks saved token")


def s02_n27_codex_accounts_no_refresh_leak(ctx):
    tag = ctx.run_id.replace("_", "")
    access = "s02-access-" + tag
    code, data, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": access, "refresh_token": "s02-refresh-" + tag, "id_token": ""}, "name": "s02acct", "use": True})
    expect(code == 200 and isinstance(data, dict), "codex add failed: " + str(code) + " " + raw[:300])
    created = data.get("selected")
    expect(isinstance(created, str) and created, "codex add returned no selected id")
    ctx.register_cleanup(lambda: _codex(ctx, {"action": "remove", "id": created}))
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "codex"}))
    expect(created in [a.get("id") for a in data.get("accounts", []) if isinstance(a, dict)], "new codex account missing from list")
    expect("refreshToken" not in raw and "idToken" not in raw, "codex list leaks refresh or id token")
    code, data, raw = _codex(ctx, {"action": "rename", "id": created, "name": "s02renamed"})
    expect(code == 200, "codex rename failed: " + str(code) + " " + raw[:200])
    expect({a.get("id"): a.get("name") for a in data.get("accounts", []) if isinstance(a, dict)}.get(created) == "s02renamed", "codex rename not applied")
    code, _, raw = _codex(ctx, {"action": "remove", "id": created})
    expect(code == 200, "codex remove failed: " + str(code) + " " + raw[:200])
    code, data, raw = _codex(ctx, {"action": "list"})
    expect(code == 200, "codex list failed: " + str(code) + " " + raw[:200])
    expect(created not in [a.get("id") for a in data.get("accounts", []) if isinstance(a, dict)], "codex account still present after remove")


def s02_n28_antigravity_no_leak_invalid_shaped(ctx):
    tag = ctx.run_id.replace("_", "")
    api_key = "s02-agy-" + tag
    code, data, raw = _agy(ctx, {"action": "key", "apiKey": api_key})
    expect(code == 200 and isinstance(data, dict), "antigravity key failed: " + str(code) + " " + raw[:200])
    expect(data.get("connected") is True, "antigravity key must connect")
    expect(api_key not in raw, "antigravity key response leaks raw apiKey")
    ctx.register_cleanup(lambda: _agy(ctx, {"action": "disconnect"}))
    code, data, raw = _agy(ctx, {"action": "status"})
    expect(code == 200 and isinstance(data, dict), "antigravity status failed: " + str(code) + " " + raw[:200])
    expect(data.get("connected") is True, "antigravity status must show connected")
    expect(api_key not in raw, "antigravity status leaks raw apiKey")
    code, data, raw = _agy(ctx, {"action": "bogus-s02"})
    expect(code == 200 and isinstance(data, dict), "invalid antigravity action must stay 200")
    expect("connected" in data and "email" in data and "catalog" in data, "invalid antigravity action broke response shape")
    expect(api_key not in raw, "invalid antigravity action leaks raw apiKey")
    code, data, raw = _agy(ctx, {"action": "disconnect"})
    expect(code == 200, "antigravity disconnect failed: " + str(code) + " " + raw[:200])
    expect(data.get("connected") is False, "antigravity must disconnect")


def s02_n29_tooling_skills_provider(ctx):
    thread = ctx.unique_id("s02n29")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    res = ctx.sandbox_exec(sandbox, ["test", "-x", "/usr/local/bin/room-cli"])
    expect(res.returncode == 0, "room-cli missing or not executable in " + sandbox)
    for sock in ("/run/cloudroom/mac.sock", "/run/cloudroom/preview.sock"):
        res = ctx.sandbox_exec(sandbox, ["test", "-S", sock])
        expect(res.returncode == 0, "socket missing in " + sandbox + ": " + sock)
    for skill in ("room-cli", "cloud-preview", "user-computer", "cloud-mac", "cloud-secrets", "director-scan"):
        res = ctx.sandbox_exec(sandbox, ["test", "-f", "/home/cloudroom-agent/.agents/skills/" + skill + "/SKILL.md"])
        expect(res.returncode == 0, "built-in skill missing in " + sandbox + ": " + skill)
    res = ctx.sandbox_exec(sandbox, ["runuser", "-u", "cloudroom-agent", "--", "/usr/local/bin/room-cli", "provider", "list", "--json"])
    expect(res.returncode == 0, "room-cli provider list failed: " + res.stderr[:300])
    try:
        entries = json.loads(res.stdout)
    except ValueError:
        entries = None
    expect(isinstance(entries, list), "provider list is not a JSON array: " + res.stdout[:200])
    expect("codex" in [e.get("id") for e in entries if isinstance(e, dict)], "provider list lacks codex: " + repr(entries))


def s02_n30_virtual_desktop(ctx):
    thread = ctx.unique_id("s02n30")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    skill = ctx.sandbox_exec(sandbox, ["test", "-f", "/home/cloudroom-agent/.agents/skills/computer-use/SKILL.md"])
    help_res = ctx.sandbox_exec(sandbox, ["runuser", "-u", "cloudroom-agent", "--", "/usr/local/bin/room-cli", "computer-use", "--help"])
    if skill.returncode != 0 and help_res.returncode != 0:
        raise PlannedGap("M3.1 virtual desktop absent: no computer-use skill or room-cli computer-use")
    expect(help_res.returncode == 0, "room-cli computer-use must run: " + help_res.stderr[:300])
    shot = ctx.sandbox_exec(sandbox, ["runuser", "-u", "cloudroom-agent", "--", "/usr/local/bin/room-cli", "computer-use", "screenshot", "/tmp/s02shot.png"])
    expect(shot.returncode == 0, "computer-use screenshot failed: " + shot.stderr[:300])
    size = ctx.sandbox_exec(sandbox, ["stat", "-c", "%s", "/tmp/s02shot.png"])
    expect(size.returncode == 0 and int(size.stdout.strip()) > 0, "screenshot produced empty file")
    a11y = ctx.sandbox_exec(sandbox, ["sh", "-c", "ls /run/at-spi/bus* 2>/dev/null || ls /tmp/at-spi* 2>/dev/null"])
    expect(bool(a11y.stdout.strip()), "AT-SPI accessibility bus socket missing")


def s02_n31_gitlab_auth(ctx):
    tag = ctx.run_id.replace("_", "")
    token = "s02-gitlab-" + tag
    code, _, raw = _login(ctx, {"action": "save", "name": "gitlab", "value": {"token": token, "host": "gitlab.com"}})
    expect(code == 200, "logins save gitlab failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "gitlab"}))
    data, _ = _logins_status(ctx)
    if "gitlab" not in data:
        raise PlannedGap("M4.5 gitlab is not a known harness in logins status")
    expect(data.get("gitlab") is True, "logins status must report saved gitlab")
    thread = ctx.unique_id("s02n31")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    found = ctx.sandbox_exec(sandbox, ["sh", "-c", "grep -rl " + token + " /home/cloudroom-agent/.config 2>/dev/null | head -1"])
    if not found.stdout.strip():
        raise PlannedGap("M4.5 gitlab credential never landed inside the woken sandbox")
    expect(_stat_mode(ctx, sandbox, found.stdout.strip()) == "600", "gitlab credential mode must be 600")


def s02_n32_hot_reload(ctx):
    name = ctx.unique_id("S02HOT").upper().replace("_", "")
    first = "s02-hot-first-" + ctx.run_id
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {name: first}})
    expect(code == 200, "environment set failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": name}))
    thread = ctx.unique_id("s02n32")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    expect(name in _read_file(ctx, sandbox, "/etc/cloudroom/core.env"), "initial env missing from core.env before hot-reload check")
    second = "s02-hot-second-" + ctx.run_id
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {name: second}})
    expect(code == 200, "environment update failed: " + str(code) + " " + raw[:200])
    deadline = time.time() + 45.0
    seen = False
    while time.time() < deadline:
        res = ctx.sandbox_exec(sandbox, ["cat", "/etc/cloudroom/core.env"])
        if res.returncode == 0 and second in res.stdout:
            seen = True
            break
        time.sleep(3.0)
    if not seen:
        raise PlannedGap("M4.5 hot-reload absent: running sandbox core.env kept the stale value")


def s02_n33_byok_decide_transcribe(ctx):
    tag = ctx.run_id.replace("_", "")
    byok = "s02-byok-" + tag
    code, data, raw = _post(ctx, "decide", {"apiKey": byok, "prompt": "s02 ping", "model": "s02-test"})
    if code == 200 and data == {}:
        raise PlannedGap("M4.5 BYOK decide unimplemented: decide is still a SaaS stub")
    expect(code == 200 and isinstance(data, dict), "BYOK decide failed: " + str(code) + " " + raw[:300])
    expect(byok not in raw, "BYOK decide echoes the user key")
    expect("decision" in data or "output" in data, "BYOK decide returned no decision payload")
    code, data, raw = _post(ctx, "transcribe", {"apiKey": byok, "audio": "s02"})
    if code == 404:
        raise PlannedGap("M4.5 BYOK transcribe unimplemented: unknown desktop route")
    expect(code == 200 and isinstance(data, dict), "BYOK transcribe failed: " + str(code) + " " + raw[:300])
    expect(byok not in raw, "BYOK transcribe echoes the user key")
    expect("transcript" in data or "text" in data, "BYOK transcribe returned no transcript")


def s02_a01_save_missing_name(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "save", "value": {"token": "x"}})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "save without a name must be rejected with 400, got (" + str(code) + "): " + raw)
    code, data, raw = _post(ctx, "logins", {"action": "save", "name": "   ", "value": {"token": "x"}})
    expect(code == 400, "save with a blank name must be rejected with 400, got " + str(code))


def s02_a02_save_missing_value(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "save", "name": "cursor"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "save without a value must be rejected with 400, got (" + str(code) + "): " + raw)


def s02_a03_get_missing_name(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "get"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "get without a name must be rejected with 400, got (" + str(code) + "): " + raw)


def s02_a04_remove_missing_name(ctx):
    code, data, raw = _post(ctx, "logins", {"action": "remove"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "remove without a name must be rejected with 400, got (" + str(code) + "): " + raw)


def s02_a05_codex_add_missing_tokens(ctx):
    code, data, raw = _codex(ctx, {"action": "add", "name": "S02 No Tokens"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "codex add without tokens must be rejected with 400, got (" + str(code) + "): " + raw)
    before = _codex_list(ctx)
    code, data, raw = _codex(ctx, {"action": "add", "tokens": "not-an-object"})
    expect(code == 400, "codex add with non-object tokens must be rejected, got " + str(code))
    expect([a.get("id") for a in _codex_list(ctx)["accounts"]] == [a.get("id") for a in before["accounts"]], "rejected codex adds must not mutate the account list")


def s02_a06_codex_add_missing_access_token(ctx):
    before = _codex_list(ctx)
    try:
        code, data, raw = _codex(ctx, {"action": "add", "tokens": {"refresh_token": "rt-only", "id_token": "x.y.z"}})
        expect(code == 400 and isinstance(data, dict) and "error" in data, "codex add without access_token must be rejected with 400, got (" + str(code) + "): " + raw)
        expect([a.get("id") for a in _codex_list(ctx)["accounts"]] == [a.get("id") for a in before["accounts"]], "rejected codex add must not mutate the account list")
    finally:
        _codex_cleanup(ctx, {a.get("id") for a in before.get("accounts", [])}, before.get("selected"))


def s02_a07_codex_use_invalid_id(ctx):
    before = _codex_list(ctx)
    keep_ids = {a.get("id") for a in before.get("accounts", [])}
    keep_selected = before.get("selected")
    try:
        tag = uuid.uuid4().hex[:8]
        far_exp = int(time.time()) + 30 * 86_400
        acc_tok = ctx.make_fake_jwt({"exp": far_exp, "https://api.openai.com/auth": {"chatgpt_account_id": "acct_" + tag, "chatgpt_plan_type": "plus"}})
        code, _d, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": acc_tok, "refresh_token": "rt-use-" + tag, "id_token": _jwt("s02use+" + tag + "@example.com", "u_" + tag, "plus")}, "name": "S02 Use"})
        expect(code == 200, "codex add failed: " + raw)
        listed = _codex_list(ctx)
        valid_id = [a.get("id") for a in listed["accounts"] if a.get("id") not in keep_ids][0]
        bogus = "cdx_" + uuid.uuid4().hex[:12]
        code, data, raw = _codex(ctx, {"action": "use", "id": bogus})
        expect(code in (200, 400), "codex use of a bogus id must answer 200 or 400, got " + str(code))
        selected = _codex_list(ctx).get("selected")
        live_ids = {a.get("id") for a in _codex_list(ctx)["accounts"]}
        expect(selected is None or selected in live_ids, "selection must reference a live account or null after bogus use, got " + repr(selected))
        expect(selected != bogus, "selection must never become the bogus id")
        expect(valid_id in live_ids, "bogus use must not drop the live account")
    finally:
        _codex_cleanup(ctx, keep_ids, keep_selected)


def s02_a08_remove_last_clears_login(ctx):
    before = _codex_list(ctx)
    if before.get("accounts"):
        ctx.register_cleanup(lambda: _codex_cleanup(ctx, {a.get("id") for a in before.get("accounts", [])}, before.get("selected")))
        for acct in _codex_list(ctx)["accounts"]:
            _codex(ctx, {"action": "remove", "id": acct.get("id")})
    snap = _snap(ctx, ["codex"])
    try:
        tag = uuid.uuid4().hex[:8]
        code, _d, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": "sk-last" + tag, "id_token": _jwt("s02last+" + tag + "@example.com", "last_" + tag, "plus")}, "name": "S02 Last", "use": True})
        expect(code == 200, "codex add failed: " + raw)
        only_id = [a.get("id") for a in _codex_list(ctx)["accounts"]][0]
        code, _d, raw = _codex(ctx, {"action": "remove", "id": only_id})
        expect(code == 200, "codex remove failed: " + raw)
        expect(_codex_list(ctx)["accounts"] == [], "account list must be empty after removing the last account")
        expect(_login_get(ctx, "codex") is None, "removing the last account must clear the stale codex login")
    finally:
        _codex_cleanup(ctx, set(), None)
        _restore(ctx, snap)


def s02_a09_codex_hides_secrets(ctx):
    before = _codex_list(ctx)
    keep_ids = {a.get("id") for a in before.get("accounts", [])}
    keep_selected = before.get("selected")
    try:
        tag = uuid.uuid4().hex[:8]
        code, _d, raw = _codex(ctx, {"action": "add", "tokens": {"access_token": "sk-sec" + tag, "refresh_token": "rt-secret-" + tag, "id_token": _jwt("s02sec+" + tag + "@example.com", "sec_" + tag, "plus")}, "name": "S02 Secret"})
        expect(code == 200, "codex add failed: " + raw)
        fresh = [a for a in _codex_list(ctx)["accounts"] if a.get("id") not in keep_ids][0]
        for banned in ("refreshToken", "idToken", "refresh_token", "id_token"):
            expect(banned not in fresh, "public codex account must not leak " + banned)
        expect(fresh.get("accessToken") == "sk-sec" + tag, "public account must keep its accessToken")
        expect(fresh.get("email") == "s02sec+" + tag + "@example.com", "public account must keep its email")
    finally:
        _codex_cleanup(ctx, keep_ids, keep_selected)


def s02_a10_antigravity_sync_missing_oauth(ctx):
    code, data, raw = _agy(ctx, {"action": "sync", "catalog": "x"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "antigravity sync without oauth must be rejected with 400, got (" + str(code) + "): " + raw)


def s02_a11_antigravity_key_missing_key(ctx):
    code, data, raw = _agy(ctx, {"action": "key"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "antigravity key without apiKey must be rejected with 400, got (" + str(code) + "): " + raw)
    code, data, raw = _agy(ctx, {"action": "key", "apiKey": "   "})
    expect(code == 400, "antigravity key with a blank apiKey must be rejected, got " + str(code))


def s02_a12_antigravity_complete_guards(ctx):
    code, data, raw = _agy(ctx, {"action": "complete"})
    expect(code == 400 and isinstance(data, dict) and "error" in data, "complete without ticket/code must be rejected with 400, got (" + str(code) + "): " + raw)
    code, data, raw = _agy(ctx, {"action": "complete", "ticket": "s02-bogus", "code": "abc123"})
    expect(code == 410 and isinstance(data, dict) and "error" in data, "complete with an unknown ticket must be 410 gone, got (" + str(code) + "): " + raw)


def s02_a13_arbitrary_name_hidden(ctx):
    weird = "../s02-evil-" + uuid.uuid4().hex[:8]
    try:
        code, data, raw = _login_save(ctx, weird, "evil-value")
        expect(code == 200, "save of an arbitrary name failed (" + str(code) + "): " + raw)
        expect(_login_get(ctx, weird) == "evil-value", "arbitrary login must remain retrievable by name")
        code, data, raw = _post(ctx, "logins", {"action": "status"})
        expect(set(data.keys()) == set(KNOWN_LOGINS), "status keys must stay exactly the 15 LOGIN_NAMES, got " + str(sorted(data.keys())))
        expect(weird not in data, "arbitrary login names must never appear in status")
    finally:
        _login_remove(ctx, weird)
        expect(_login_get(ctx, weird) is None, "arbitrary login must be removable")


def s02_a14_string_object_encoding(ctx):
    snap = _snap(ctx, ["pi"])
    try:
        as_string = json.dumps({"mode": "s02", "n": 7})
        code, _d, raw = _login_save(ctx, "pi", as_string)
        expect(code == 200, "pi string save failed: " + raw)
        expect(json.loads(_login_get(ctx, "pi")) == {"mode": "s02", "n": 7}, "JSON string values must decode back to the same object")
        as_object = {"mode": "s02", "n": 7}
        code, _d, raw = _login_save(ctx, "pi", as_object)
        expect(code == 200, "pi object save failed: " + raw)
        expect(json.loads(_login_get(ctx, "pi")) == as_object, "object values must decode back to the same object")
    finally:
        _restore(ctx, snap)


def s02_a15_hostile_github_inert(ctx):
    snap = _snap(ctx, ["github"])
    thread = ctx.unique_id("s02ghinject")
    evil_login = "evil\nuser: injected"
    evil_name = "Bad\nName"
    evil_token = "tok\nINJECTED: yes"
    try:
        code, _d, raw = _login_save(ctx, "github", {"token": evil_token, "name": evil_name, "login": evil_login})
        expect(code == 200, "github save failed (" + str(code) + "): " + raw)
        expect(json.loads(_login_get(ctx, "github")).get("token") == evil_token, "get must preserve the hostile token verbatim")
        ctx.ensure_sandbox(thread, timeout=300.0)
        sandbox = ctx.sandbox_name_for_thread(thread)
        code, data, raw = _post(ctx, "sandboxes", {"action": "github", "thread": thread})
        expect(code == 200 and data.get("ok") is True, "github refresh hook failed: " + raw)
        hosts = _read_file(ctx, sandbox, "/home/cloudroom-agent/.config/gh/hosts.yml")
        expect(len(hosts.strip().splitlines()) == 7, "hosts.yml must stay a 7-line template, got " + str(len(hosts.strip().splitlines())))
        expect("INJECTED: yes" not in hosts or "oauth_token: tokINJECTED: yes" in hosts, "injected newlines must be stripped from the token")
        expect("eviluser: injected" in hosts, "injected newline in login must be stripped to one line")
        gitconfig = _read_file(ctx, sandbox, "/home/cloudroom-agent/.gitconfig")
        gitconfig_lines = gitconfig.strip().splitlines()
        expect("BadName" in gitconfig, "injected newline in display name must be stripped")
        expect(not any(ln.strip() == "Name" for ln in gitconfig_lines), "injected newline created an extra gitconfig line")
        expect(len(gitconfig_lines) == 8, "gitconfig must stay 8 lines, got " + str(len(gitconfig_lines)))
    finally:
        _restore(ctx, snap)


def s02_a16_authority_rejects_invalid(ctx):
    code, _, raw = _login(ctx, {"action": "save", "name": "nonexistent", "value": {"a": 1}})
    expect(code == 400, "unknown provider save must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _login(ctx, {"action": "get", "name": "nonexistent"})
    expect(code == 400, "unknown provider get must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _login(ctx, {"action": "save", "name": "claude", "value": {"token": "t1", "apiKey": "k1"}})
    expect(code == 400, "ambiguous claude payload must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _login(ctx, {"action": "save", "name": "cursor", "value": {"apiKey": "k1", "accessToken": "a1"}})
    expect(code == 400, "ambiguous cursor payload must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _agy(ctx, {"action": "key", "apiKey": ""})
    expect(code == 400, "empty antigravity key must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {"BAD-KEY": "ok"}})
    expect(code == 400, "invalid env key must be 400, got (" + str(code) + "): " + raw)
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {"S02_BAD_VAL": "line1\nline2"}})
    expect(code == 400, "multiline env value must be 400, got (" + str(code) + "): " + raw)


def s02_a17_fail_closed_rows(ctx):
    def expect_reducer_rejected(reducer, args, label):
        rejected = False
        try:
            ctx.stdb_call(reducer, args)
        except Exception:
            rejected = True
        expect(rejected, label + " must be rejected by " + reducer + " reducer")

    expect_reducer_rejected("set_login", ["pi", json.dumps(json.dumps({"provider": "double-encoded"}))], "double-encoded login payload")
    expect_reducer_rejected("set_login", ["bogus-provider", json.dumps({"token": "x"})], "unknown login provider")
    expect_reducer_rejected("set_login", ["claude", json.dumps({"token": "t1", "apiKey": "k1"})], "ambiguous claude login")
    expect_reducer_rejected("set_login", ["antigravity", json.dumps({"apiKey": "k1", "oauth": {"token": {"access_token": "a", "refresh_token": "r"}}})], "ambiguous antigravity login")
    expect_reducer_rejected("set_config", ["unknown-config-key", json.dumps({"x": 1})], "unknown config_entry key")
    expect_reducer_rejected("set_config", ["thread-policy.v1.thr_s02a17", "null"], "null thread-policy tombstone")
    saved_rows = ctx.stdb_sql_rows("SELECT value_json FROM config_entry WHERE key = 'settings'")
    saved_settings = saved_rows[0][0] if saved_rows else "{}"
    legacy = json.loads(saved_settings)
    legacy["codexAccounts"] = {"selected": "cdx_legacy", "accounts": [{"id": "cdx_legacy", "accessToken": "tok", "refreshToken": "rt", "idToken": "id", "error": "old error"}]}
    expect_reducer_rejected("set_config", ["settings", json.dumps(legacy)], "legacy codexAccounts schema")
    bogus_settings = json.loads(saved_settings)
    bogus_settings["unknownField"] = 123
    expect_reducer_rejected("set_config", ["settings", json.dumps(bogus_settings)], "unknown settings field")
    code, _, raw = _post(ctx, "logins", {"action": "status"})
    expect(code == 200, "logins status must stay healthy after rejected reducer writes (" + str(code) + "): " + raw)


def s02_a18_codex_managed_native_separation(ctx):
    far_exp = 4100000000
    thread = ctx.unique_id("s02cred")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "codex"}))
    code, mach_full, raw = _post(ctx, "machines", {"action": "allocate", "key": "s02-cred-mach-full"})
    expect(code == 200 and mach_full["lifecycle"] == "running", "alloc full machine failed (" + str(code) + "): " + raw)
    ctx.register_cleanup(lambda: _post(ctx, "machines", {"action": "remove", "key": "s02-cred-mach-full"}))
    native = {"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "tokens": {"id_token": _jwt("native@example.com", "acct_native", "plus"), "access_token": _jwt("native@example.com", "acct_native", "plus", {"exp": far_exp}), "refresh_token": "rt-native-1", "account_id": "acct_native"}}
    code, _, raw = _login(ctx, {"action": "save", "name": "codex", "value": native})
    expect(code == 200, "save native codex failed (" + str(code) + "): " + raw)
    code, status_map, _r = _post(ctx, "logins", {"action": "status"})
    expect(status_map["codex"] is True, "codex status must be true after native save")
    guest = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(guest["tokens"]["refresh_token"] == "rt-native-1", "native codex must reach thread sandbox: " + repr(guest))
    mach_codex = json.loads(_mach_read(ctx, "s02-cred-mach-full", "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(mach_codex["tokens"]["refresh_token"] == "rt-native-1", "native codex must reach full machine: " + repr(mach_codex))
    code, added_a, raw = _codex(ctx, {"action": "add", "use": False, "tokens": {"access_token": _jwt("a@example.com", "acct_a", "pro", {"exp": far_exp}), "refresh_token": "rt-managed-a", "id_token": _jwt("a@example.com", "acct_a", "pro")}})
    expect(code == 200 and added_a["selected"] is None and len(added_a["accounts"]) == 1, "add(use=false) must not steal selection from native (" + str(code) + "): " + raw)
    acct_a_id = added_a["accounts"][0]["id"]
    ctx.register_cleanup(lambda: _codex(ctx, {"action": "remove", "id": acct_a_id}))
    guest = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(guest["tokens"]["refresh_token"] == "rt-native-1", "add(use=false) clobbered native auth.json: " + repr(guest))
    code, used_a, raw = _codex(ctx, {"action": "use", "id": acct_a_id})
    expect(code == 200 and used_a["selected"] == acct_a_id, "use A failed (" + str(code) + "): " + raw)
    guest = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(guest["tokens"]["refresh_token"] == "", "use managed must strip refresh_token in sandbox: " + repr(guest))
    mach_codex = json.loads(_mach_read(ctx, "s02-cred-mach-full", "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(mach_codex["tokens"]["refresh_token"] == "", "use managed must strip refresh_token in machine: " + repr(mach_codex))
    code, native_slot, _r = _login(ctx, {"action": "get", "name": "codex"})
    expect("rt-native-1" in (native_slot.get("value") or ""), "managed codex overwrote native login slot: " + repr(native_slot))
    code, _, raw = _login(ctx, {"action": "save", "name": "codex", "value": {"tokens": {"access_token": _jwt("a@example.com", "acct_a", "pro", {"exp": far_exp}), "refresh_token": ""}}})
    expect(code == 400, "uploading managed-format codex as native must be 400, got (" + str(code) + "): " + raw)
    dup_rejected = False
    try:
        ctx.stdb_call("set_login", ["codex", json.dumps({"auth_mode": "chatgpt", "OPENAI_API_KEY": None, "tokens": {"id_token": _jwt("a@example.com", "acct_a", "pro"), "access_token": _jwt("a@example.com", "acct_a", "pro", {"exp": far_exp}), "refresh_token": "rt-managed-a", "account_id": "acct_a"}})])
    except Exception:
        dup_rejected = True
    expect(dup_rejected, "set_login reducer must reject duplicate native/managed codex login")
    code, back_native, raw = _codex(ctx, {"action": "use", "id": None})
    expect(code == 200 and back_native["selected"] is None, "use null failed (" + str(code) + "): " + raw)
    guest = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.codex/auth.json") or "{}")
    expect(guest["tokens"]["refresh_token"] == "rt-native-1", "switching back to native failed: " + repr(guest))
    code, _, raw = _codex(ctx, {"action": "remove", "id": acct_a_id})
    expect(code == 200, "remove managed account failed (" + str(code) + "): " + raw)
    code, _, raw = _login(ctx, {"action": "remove", "name": "codex"})
    expect(code == 200, "remove native codex failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.codex/auth.json") is None, "codex auth.json not scrubbed from sandbox on remove")
    expect(_mach_read(ctx, "s02-cred-mach-full", "/home/cloudroom-agent/.codex/auth.json") is None, "machine codex auth.json not scrubbed on remove")


def s02_a19_claude_method_switching(ctx):
    thread = ctx.unique_id("s02claude")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "claude"}))
    code, _, raw = _login(ctx, {"action": "save", "name": "claude", "value": {"token": "[REDACTED]", "plan": "max"}})
    expect(code == 200, "save claude setup-token failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-oauth-token") == "[REDACTED]\nmax\n", "claude setup-token mismatch")
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-api-key") is None, "unexpected claude-api-key")
    code, _, raw = _login(ctx, {"action": "save", "name": "claude", "value": {"apiKey": "[REDACTED]"}})
    expect(code == 200, "switch claude to apiKey failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-api-key") == "[REDACTED]\n", "claude-api-key mismatch")
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-oauth-token") is None, "stale claude-oauth-token left after method switch")
    code, _, raw = _login(ctx, {"action": "save", "name": "claude", "value": {"claudeAiOauth": {"accessToken": "claude-native-tok"}}})
    expect(code == 200, "switch claude to native failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-api-key") is None, "stale claude-api-key left after switch to native")
    creds = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.claude/.credentials.json") or "{}")
    expect(creds.get("claudeAiOauth", {}).get("accessToken") == "claude-native-tok", "claude native credentials mismatch: " + repr(creds))
    code, _, raw = _login(ctx, {"action": "remove", "name": "claude"})
    expect(code == 200, "remove claude failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.claude/.credentials.json") is None, "claude native credentials not scrubbed on remove")


def s02_a20_antigravity_lifecycle_files(ctx):
    thread = ctx.unique_id("s02agy")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    ctx.register_cleanup(lambda: _agy(ctx, {"action": "disconnect"}))
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/.cloudroom-managed") == "", "fresh sandbox missing .cloudroom-managed marker")
    code, _, raw = _agy(ctx, {"action": "key", "apiKey": "AIzaSyE2ETestKey123"})
    expect(code == 200, "antigravity key save failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/cloudroom-api-key") == "AIzaSyE2ETestKey123", "antigravity key file mismatch")
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token") is None, "unexpected antigravity oauth file")
    agy_oauth = {"token": {"access_token": "ya29.e2e", "refresh_token": "1//e2e-grant", "expiry": "2099-01-01T00:00:00Z"}, "id_token_email": "agy@example.com"}
    code, agy_res, raw = _agy(ctx, {"action": "sync", "oauth": agy_oauth, "catalog": "gemini-3\tGemini 3\thigh\thigh"})
    expect(code == 200 and agy_res["connected"] is True and agy_res["refreshDue"] is False, "antigravity oauth sync failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/cloudroom-api-key") is None, "stale antigravity api-key left after oauth switch")
    expect("1//e2e-grant" in (ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token") or ""), "antigravity oauth file missing")
    code, agy_disc, raw = _agy(ctx, {"action": "disconnect"})
    expect(code == 200 and agy_disc["connected"] is False, "antigravity disconnect failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/antigravity-oauth-token") is None, "antigravity oauth not scrubbed on disconnect")
    expect(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.gemini/antigravity-cli/.cloudroom-managed") == "", ".cloudroom-managed deleted on disconnect")


def s02_a21_mcp_oauth_stripped(ctx):
    thread = ctx.unique_id("s02mcp")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "mcp"}))
    code, _, raw = _login(ctx, {"action": "save", "name": "mcp", "value": {"mcpOAuth": {"srv": {"accessToken": "mcp-acc", "refreshToken": "mcp-ref-must-strip"}}}})
    expect(code == 200, "save mcp failed (" + str(code) + "): " + raw)
    creds = json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.claude/.credentials.json") or "{}")
    expect("refreshToken" not in creds.get("mcpOAuth", {}).get("srv", {}), "mcp refreshToken not stripped: " + repr(creds))
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-mcp-signins") is not None, "claude-mcp-signins missing")
    code, _, raw = _login(ctx, {"action": "remove", "name": "mcp"})
    expect(code == 200, "remove mcp failed (" + str(code) + "): " + raw)
    expect(ctx.sandbox_read_file(sandbox, "/var/lib/cloudroom/history/claude-mcp-signins") is None, "claude-mcp-signins not scrubbed")


def s02_a22_pi_fanout_stamp(ctx):
    thread = ctx.unique_id("s02pi")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "pi"}))
    code, mach_full, raw = _post(ctx, "machines", {"action": "allocate", "key": "s02-pi-mach-full"})
    expect(code == 200 and mach_full["lifecycle"] == "running", "alloc full machine failed (" + str(code) + "): " + raw)
    ctx.register_cleanup(lambda: _post(ctx, "machines", {"action": "remove", "key": "s02-pi-mach-full"}))
    code, _, raw = _login(ctx, {"action": "save", "name": "pi", "value": {"provider": "initial-v1"}})
    expect(code == 200, "save pi failed (" + str(code) + "): " + raw)
    expect(json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.pi/agent/auth.json") or "{}") == {"provider": "initial-v1"}, "pi missing from thread sandbox")
    expect(json.loads(_mach_read(ctx, "s02-pi-mach-full", "/home/cloudroom-agent/.pi/agent/auth.json") or "{}") == {"provider": "initial-v1"}, "pi missing from full machine")
    code, _, raw = _post(ctx, "sandboxes", {"action": "stop", "thread": thread})
    expect(code == 200, "stop thread failed (" + str(code) + "): " + raw)
    ctx.sandbox_write_file_stopped(sandbox, "/home/cloudroom-agent/.pi/agent/auth.json", json.dumps({"provider": "guest-rotated-token"}))
    code, resumed, raw = ctx.desktop_post("sandboxes", {"action": "wake", "thread": thread}, use_basic=True, timeout=90.0)
    expect(code == 200 and resumed["startup"]["source"] == "resume", "resume failed (" + str(code) + "): " + raw)
    expect(json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.pi/agent/auth.json") or "{}") == {"provider": "guest-rotated-token"}, "stamp-preserving resume clobbered guest-modified token")
    code, _, raw = _post(ctx, "sandboxes", {"action": "stop", "thread": thread})
    expect(code == 200, "second stop failed (" + str(code) + "): " + raw)
    code, _, raw = _login(ctx, {"action": "save", "name": "pi", "value": {"provider": "control-plane-v2"}})
    expect(code == 200, "update pi while stopped failed (" + str(code) + "): " + raw)
    code, resumed, raw = ctx.desktop_post("sandboxes", {"action": "wake", "thread": thread}, use_basic=True, timeout=90.0)
    expect(code == 200 and resumed["startup"]["source"] == "resume", "second resume failed (" + str(code) + "): " + raw)
    expect(json.loads(ctx.sandbox_read_file(sandbox, "/home/cloudroom-agent/.pi/agent/auth.json") or "{}") == {"provider": "control-plane-v2"}, "resume did not update credential after control plane changed")


def s02_a23_github_branches_rejects(ctx):
    for repo in ("../../etc/passwd", "..\\..\\win", "owner/repo?foo=bar", "owner/repo extra", "owner/repo" + chr(35) + "frag", "a/b/c", "owner/", "/name", "noslash", ""):
        code, _, raw = _post(ctx, "environment", {"action": "githubBranches", "repo": repo})
        expect(code == 400, "githubBranches must reject " + repr(repo) + " with 400, got " + str(code))
        expect("token" not in raw.lower(), "githubBranches error leaks token material")
    code, _, raw = _post(ctx, "environment", {"action": "githubBranches"})
    expect(code == 400, "githubBranches without repo must return 400, got " + str(code))


def s02_a24_env_ignores_nonstrings(ctx):
    tag = ctx.run_id.replace("_", "")
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {"S02N": 123, "S02B": True, "S02Z": None, "S02O": {"k": "v"}, "S02A": [1]}})
    expect(code == 200, "set with non-strings must stay 200, got " + str(code) + " " + raw[:200])
    hints = _env_vars(_env_get(ctx)[0])
    for name in ("S02N", "S02B", "S02Z", "S02O", "S02A"):
        expect(name not in hints, "non-string variable must be ignored: " + name)
    secret_name = ctx.unique_id("S02SWEEP").upper().replace("_", "")
    secret = "s02-sweep-" + ctx.run_id + "-QwEr"
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {secret_name: secret}})
    expect(code == 200, "set secret failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": secret_name}))
    repo = "s02fixture/sweep-" + tag
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "removeRepo", "repo": repo}))
    for body in ({"action": "get"}, {"action": "mcp"}, {"action": "repoSync"}, {"action": "addRepo", "repo": repo}):
        code, _, raw = _post(ctx, "environment", body)
        expect(code == 200, "probe failed: " + repr(body) + " " + str(code))
        expect(secret not in raw, "raw secret leaked via " + repr(body.get("action")))
    code, _, raw = _post(ctx, "environment", {"action": "removeRepo", "repo": repo})
    expect(code == 200, "sweep repo cleanup failed: " + str(code) + " " + raw[:200])


def s02_a25_failing_setup(ctx):
    code, _, raw = _post(ctx, "environment", {"action": "setup", "setup": "exit 3"})
    expect(code == 200, "environment setup failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "setup", "setup": ""}))
    thread = ctx.unique_id("s02a25")
    wake = ctx.ensure_sandbox(thread, timeout=300.0)
    expect(wake.get("state") == "awake", "sandbox must wake despite failing setup")
    sandbox = ctx.sandbox_name_for_thread(thread)
    deadline = time.time() + 120.0
    status = ""
    while time.time() < deadline:
        res = ctx.sandbox_exec(sandbox, ["cat", "/var/lib/cloudroom-setup/status"])
        if res.returncode == 0:
            status = res.stdout.strip()
            if status not in ("", "running"):
                break
        time.sleep(2.0)
    expect(status == "failed (exit 3)", "setup status must record clean failure, got " + repr(status))
    res = ctx.sandbox_exec(sandbox, ["cat", "/var/lib/cloudroom-setup/setup.log"])
    expect(res.returncode == 0, "setup.log must exist after failed setup")
    expect("PRIVATE KEY" not in res.stdout, "setup.log leaks key material")
    expect("root:" not in res.stdout, "setup.log leaks root credentials")


def s02_a26_traversal_login_inert(ctx):
    for body in ({"value": "x"}, {"name": "s02adv"}, {"name": "", "value": "x"}, {"name": "   ", "value": "x"}):
        code, _, raw = _login(ctx, body)
        expect(code == 400, "bad login save must return 400: " + repr(body) + " got " + str(code))
    for body in ({"action": "get"}, {"action": "remove"}):
        code, _, raw = _login(ctx, body)
        expect(code == 400, "nameless login " + body["action"] + " must return 400, got " + str(code))
    tag = ctx.run_id.replace("_", "")
    evil = "../../etc/s02pwn" + tag
    code, _, raw = _login(ctx, {"action": "save", "name": evil, "value": "pwn"})
    expect(code == 400, "traversal login name must be rejected with 400, got " + str(code) + " " + raw[:200])
    expect("s02pwn" not in _logins_status(ctx)[1], "traversal login name reflected in status")
    thread = ctx.unique_id("s02a26")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    expect(ctx.sandbox_exec(sandbox, ["test", "!", "-e", "/etc/s02pwn" + tag]).returncode == 0, "traversal login wrote outside allowlisted paths")
    res = ctx.sandbox_exec(sandbox, ["sh", "-c", "find /home/cloudroom-agent -maxdepth 3 -name '*s02pwn*' 2>/dev/null"])
    expect(res.returncode == 0 and not res.stdout.strip(), "traversal login materialized: " + res.stdout[:200])


def s02_a27_tokenless_auth_rejected(ctx):
    for body in ({"action": "add"}, {"action": "add", "tokens": {}}, {"action": "add", "tokens": {"access_token": ""}}):
        code, _, raw = _codex(ctx, body)
        expect(code == 400, "bad codex add must return 400: " + repr(body) + " got " + str(code))
    code, _, raw = _agy(ctx, {"action": "complete", "ticket": "bogus-s02", "code": "1"})
    expect(code == 410, "bogus antigravity ticket must return 410, got " + str(code) + " " + raw[:200])
    for body in ({"action": "complete"}, {"action": "complete", "ticket": "bogus-s02"}):
        code, _, raw = _agy(ctx, body)
        expect(code == 400, "incomplete antigravity complete must return 400, got " + str(code))
    code, data, raw = _agy(ctx, {"action": "cancel", "ticket": "bogus-s02"})
    expect(code == 200 and isinstance(data, dict) and data.get("cancelled") is True, "cancel of bogus ticket must stay 200 cancelled, got " + str(code) + " " + raw[:200])


def s02_a28_x11_container_local(ctx):
    thread = ctx.unique_id("s02a28")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    help_res = ctx.sandbox_exec(sandbox, ["runuser", "-u", "cloudroom-agent", "--", "/usr/local/bin/room-cli", "computer-use", "--help"])
    if help_res.returncode != 0:
        raise PlannedGap("M3.1 virtual desktop absent: cannot verify X11 isolation")
    display = ctx.sandbox_exec(sandbox, ["sh", "-c", "echo ${DISPLAY:-}"]).stdout.strip()
    expect(display.startswith(":"), "DISPLAY must be container-local, got " + repr(display))
    res = ctx.sandbox_exec(sandbox, ["sh", "-c", "ss -ltn 2>/dev/null | grep -E ':60[0-9][0-9]' || true"])
    expect(not res.stdout.strip(), "X11 TCP listener must not be exposed: " + res.stdout[:200])
    res = ctx.sandbox_exec(sandbox, ["sh", "-c", "ls /tmp/.X11-unix/ 2>/dev/null"])
    for entry in res.stdout.split():
        check = ctx.sandbox_exec(sandbox, ["test", "-S", "/tmp/.X11-unix/" + entry])
        expect(check.returncode == 0, "X11 display entry is not a local socket: " + entry)


def s02_a29_gitlab_token_never_leaks(ctx):
    tag = ctx.run_id.replace("_", "")
    token = "s02-gitlab-" + tag
    code, _, raw = _login(ctx, {"action": "save", "name": "gitlab", "value": {"token": token, "host": "gitlab.com"}})
    expect(code == 200, "logins save gitlab failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _login(ctx, {"action": "remove", "name": "gitlab"}))
    data, _ = _logins_status(ctx)
    if "gitlab" not in data:
        raise PlannedGap("M4.5 gitlab is not a known harness in logins status")
    expect(token not in _logins_status(ctx)[1], "gitlab token leaked via status")
    expect(token not in _env_get(ctx)[1], "gitlab token leaked via environment")
    code, _, raw = _login(ctx, {"action": "github"})
    expect(code == 200, "logins github failed: " + str(code) + " " + raw[:200])
    expect(token not in raw, "gitlab token leaked via github account")


def s02_a30_hot_reload_allowlist(ctx):
    tag = ctx.run_id.replace("_", "")
    allowed = ctx.unique_id("S02ALLOW").upper().replace("_", "")
    denied = "S02DENY" + tag
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {allowed: "s02-allow-1", denied: "s02-deny-1"}})
    expect(code == 200, "environment set failed: " + str(code) + " " + raw[:200])
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": allowed}))
    ctx.register_cleanup(lambda: _post(ctx, "environment", {"action": "remove", "name": denied}))
    thread = ctx.unique_id("s02a30")
    ctx.ensure_sandbox(thread, timeout=300.0)
    sandbox = ctx.sandbox_name_for_thread(thread)
    env_text = _read_file(ctx, sandbox, "/etc/cloudroom/core.env")
    expect(denied not in env_text, "restricted sandbox received an unpermitted key")
    code, _, raw = _post(ctx, "environment", {"action": "set", "variables": {allowed: "s02-allow-2"}})
    expect(code == 200, "environment update failed: " + str(code) + " " + raw[:200])
    deadline = time.time() + 45.0
    propagated = False
    while time.time() < deadline:
        res = ctx.sandbox_exec(sandbox, ["cat", "/etc/cloudroom/core.env"])
        if res.returncode == 0 and "s02-allow-2" in res.stdout:
            propagated = True
            env_text = res.stdout
            break
        time.sleep(3.0)
    if not propagated:
        raise PlannedGap("M4.5 hot-reload absent: permitted update never reached the running sandbox")
    expect(denied not in env_text, "hot-reload leaked an unpermitted key into the restricted sandbox")


def s02_a31_byok_missing_key(ctx):
    code, data, raw = _post(ctx, "decide", {"prompt": "s02 ping"})
    if code == 200 and data == {}:
        raise PlannedGap("M4.5 BYOK unimplemented: decide stub cannot fail fast on a missing key")
    expect(code in (400, 401, 402, 403), "decide without a key must fail fast, got " + str(code) + " " + raw[:300])
    expect("key" in raw.lower() or "api" in raw.lower(), "fail-fast error must name the missing key")
    expect("decision" not in raw.lower(), "missing-key decide must not return a silent fallback decision")


def get_manifest():
    return SliceManifest(
        slice_id=SLICE_ID,
        name="S02 Logins, Explicit Credential Authority, Codex/Claude/Antigravity/MCP/Pi, Cloud Environment",
        owner_file=OWNER_FILE,
        domain="Logins, explicit credential authority, Codex/Claude/Antigravity/MCP/Pi/OpenClaw/GitHub/GitLab credential lifecycles, Cloud Environment injection, in-sandbox tooling, virtual desktop, hot-reload, BYOK",
        scenarios=(
            _spec("S02-N-01", "login status shape covers all 15 login names", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "status keys equal the 15 LOGIN_NAMES with boolean values", s02_n01_status_shape),
            _spec("S02-N-02", "generic login object save get remove roundtrip", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "saved object decodes back identical and remove returns value to null", s02_n02_object_roundtrip),
            _spec("S02-N-03", "plain string login roundtrip", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "plain string values round-trip byte-identical", s02_n03_string_roundtrip),
            _spec("S02-N-04", "github save get and null account for synthetic token", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "token preserved via get and synthetic token yields null account", s02_n04_github_save_get_account),
            _spec("S02-N-05", "status reflects save then remove", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "presence flag flips true on save and false on remove", s02_n05_status_reflects_save_remove),
            _spec("S02-N-06", "codex list shape", "normal", "implemented", ("bridge_http",), CODEX_REFS, "list carries selected plus accounts with ids and accessTokens", s02_n06_codex_list_shape),
            _spec("S02-N-07", "codex add use remove lifecycle", "normal", "implemented", ("bridge_http",), CODEX_REFS, "JWT claims decoded, use switches selection, remove falls back", s02_n07_codex_lifecycle),
            _spec("S02-N-08", "codex rename and move ordering", "normal", "implemented", ("bridge_http",), CODEX_REFS, "rename persists and move up swaps one slot earlier", s02_n08_codex_rename_move),
            _spec("S02-N-09", "antigravity disconnected status shape", "normal", "implemented", ("bridge_http",), AGY_REFS, "disconnected status carries null email catalog with refreshDue", s02_n09_antigravity_disconnected),
            _spec("S02-N-10", "antigravity api key connect and disconnect", "normal", "implemented", ("bridge_http",), AGY_REFS, "key connects with null email, disconnect deletes stored login", s02_n10_antigravity_key_flow),
            _spec("S02-N-11", "antigravity oauth sync propagation", "normal", "implemented", ("bridge_http",), AGY_REFS, "sync connects and status keeps the synced email and catalog", s02_n11_antigravity_sync_flow),
            _spec("S02-N-12", "antigravity begin contract and cancel", "normal", "implemented", ("bridge_http",), AGY_REFS, "begin returns ticket plus URL or a deterministic error, cancel is idempotent", s02_n12_antigravity_begin_cancel),
            _spec("S02-N-13", "sandbox github refresh hook without live sandbox", "normal", "implemented", ("bridge_http",), INJECT_REFS, "hook answers ok true with unknown or missing thread", s02_n13_sandbox_github_hook_no_thread),
            _spec("S02-N-14", "deepapi stub contracts", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "deepapi reports disabled and consent reports unapproved", s02_n14_deepapi_stubs),
            _spec("S02-N-15", "get of unknown login returns null", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "unknown login reads 200 with null value", s02_n15_get_unknown_login),
            _spec("S02-N-16", "remove of unknown login stays idempotent", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "removing an unknown login answers ok true", s02_n16_remove_unknown_login),
            _spec("S02-N-17", "github login files land inside a live sandbox", "normal", "implemented", ("bridge_http", "lxd_server"), INJECT_REFS, "hosts.yml and gitconfig inside the sandbox carry the saved token name and email", s02_n17_github_files_land, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-18", "env secrets mask short and long values without leaking raw secrets", "normal", "implemented", ("bridge_http",), ENV_REFS, "short hint is set, long hint is ellipsis plus last 4, raw values absent", s02_n18_env_secret_masking),
            _spec("S02-N-19", "env secret remove deletes the variable", "normal", "implemented", ("bridge_http",), ENV_REFS, "removed secret is absent from a follow-up get", s02_n19_env_secret_remove),
            _spec("S02-N-20", "setup script and commit email round-trip through get", "normal", "implemented", ("bridge_http",), ENV_REFS, "get returns exactly the stored setup text and commit email", s02_n20_setup_and_commit_email),
            _spec("S02-N-21", "repos add is idempotent and remove deletes", "normal", "implemented", ("bridge_http",), ENV_REFS, "duplicate addRepo keeps one entry and removeRepo clears it", s02_n21_repos_add_remove),
            _spec("S02-N-22", "MCP servers add and remove through the mcp action", "normal", "implemented", ("bridge_http",), ENV_REFS, "added server appears in mcp keys and vanishes after remove", s02_n22_mcp_add_remove),
            _spec("S02-N-23", "repoSync entries add, update in place, and remove", "normal", "implemented", ("bridge_http",), ENV_REFS, "update flips on without losing branch and remove clears the entry", s02_n23_reposync_lifecycle),
            _spec("S02-N-24", "wake injects commit email, MCP servers, and setup script into a fresh sandbox", "normal", "implemented", ("bridge_http", "lxd_server"), ENV_REFS, "git user.email matches, .mcp.json holds the server at 0600, setup status is ok", s02_n24_wake_injects_cloud_environment, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-25", "logins save, report status, and remove across harnesses including openclaw", "normal", "implemented", ("bridge_http",), LOGIN_REFS, "status is true for codex openclaw claude github after save and false after remove", s02_n25_logins_save_status_remove),
            _spec("S02-N-26", "injected codex login lands with 0600 permissions in a woken sandbox", "normal", "implemented", ("bridge_http", "lxd_server"), INJECT_REFS, "codex auth.json exists at mode 600 and contains the saved token", s02_n26_codex_file_restricted, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-27", "codex accounts add, rename, and remove without leaking refresh tokens", "normal", "implemented", ("bridge_http",), CODEX_REFS, "account appears selected then renamed then gone, refreshToken and idToken never in responses", s02_n27_codex_accounts_no_refresh_leak),
            _spec("S02-N-28", "antigravity key connects, invalid actions stay shaped, disconnect clears", "normal", "implemented", ("bridge_http",), AGY_REFS, "status shows connected with zero raw apiKey leakage and disconnect returns to false", s02_n28_antigravity_no_leak_invalid_shaped),
            _spec("S02-N-29", "fresh sandbox ships room-cli, control sockets, skills, and a codex provider", "normal", "implemented", ("bridge_http", "lxd_server"), TOOL_REFS, "room-cli is executable, sockets exist, every SKILL.md exists, provider list contains codex", s02_n29_tooling_skills_provider, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-30", "M3.1 virtual desktop is ready: computer-use, screenshot, AT-SPI", "normal", "planned", ("bridge_http", "lxd_server"), DESKTOP_REFS, "computer-use help runs, screenshot writes a non-empty PNG, AT-SPI bus socket exists", s02_n30_virtual_desktop, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-31", "M4.5 gitlab login saves, reports status, and injects restricted credentials", "normal", "planned", ("bridge_http", "lxd_server"), GITLAB_REFS, "status reports gitlab and the injected credential file holds the token at 0600", s02_n31_gitlab_auth, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-32", "M4.5 env updates hot-reload into an already running sandbox", "normal", "planned", ("bridge_http", "lxd_server"), HOT_REFS, "updated value appears in core.env of the running sandbox without re-clone", s02_n32_hot_reload, exec_sandbox=True, timeout=420.0),
            _spec("S02-N-33", "M4.5 BYOK decide and transcribe answer with a user key and no SaaS proxy", "normal", "planned", ("bridge_http",), BYOK_REFS, "decide returns a decision and transcribe returns text with the key never echoed", s02_n33_byok_decide_transcribe),
            _spec("S02-A-01", "save without a name rejected", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "missing or blank name yields 400 with an error", s02_a01_save_missing_name),
            _spec("S02-A-02", "save without a value rejected", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "missing value yields 400 with an error", s02_a02_save_missing_value),
            _spec("S02-A-03", "get without a name rejected", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "missing name yields 400 with an error", s02_a03_get_missing_name),
            _spec("S02-A-04", "remove without a name rejected", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "missing name yields 400 with an error", s02_a04_remove_missing_name),
            _spec("S02-A-05", "codex add without tokens rejected", "adversarial", "implemented", ("bridge_http",), CODEX_REFS, "missing or non-object tokens yield 400 and mutate nothing", s02_a05_codex_add_missing_tokens),
            _spec("S02-A-06", "codex add without access token rejected", "adversarial", "implemented", ("bridge_http",), CODEX_REFS, "tokens without access_token yield 400 and mutate nothing", s02_a06_codex_add_missing_access_token),
            _spec("S02-A-07", "codex use of bogus id cannot corrupt selection", "adversarial", "implemented", ("bridge_http",), CODEX_REFS, "selection still references a live account or null and never the bogus id", s02_a07_codex_use_invalid_id),
            _spec("S02-A-08", "removing last codex account clears stale login", "adversarial", "implemented", ("bridge_http",), CODEX_REFS, "empty account list coincides with null codex login", s02_a08_remove_last_clears_login),
            _spec("S02-A-09", "codex public accounts hide refresh and id tokens", "adversarial", "implemented", ("bridge_http",), CODEX_REFS, "no account exposes refreshToken idToken variants while accessToken stays", s02_a09_codex_hides_secrets),
            _spec("S02-A-10", "antigravity sync without oauth rejected", "adversarial", "implemented", ("bridge_http",), AGY_REFS, "missing oauth yields 400 with an error", s02_a10_antigravity_sync_missing_oauth),
            _spec("S02-A-11", "antigravity key without apiKey rejected", "adversarial", "implemented", ("bridge_http",), AGY_REFS, "missing or blank apiKey yields 400 with an error", s02_a11_antigravity_key_missing_key),
            _spec("S02-A-12", "antigravity complete guards", "adversarial", "implemented", ("bridge_http",), AGY_REFS, "missing fields yield 400 and unknown ticket yields 410", s02_a12_antigravity_complete_guards),
            _spec("S02-A-13", "arbitrary login name hidden from status", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "status keys stay exactly the 15 LOGIN_NAMES while the rogue login stays addressable", s02_a13_arbitrary_name_hidden),
            _spec("S02-A-14", "JSON string versus object encoding preserved", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "string values stay byte-identical and objects decode back equal", s02_a14_string_object_encoding),
            _spec("S02-A-15", "hostile github login stays inert in sandbox files", "adversarial", "implemented", ("bridge_http", "lxd_server"), INJECT_REFS, "hosts.yml and gitconfig keep template line counts with newlines stripped", s02_a15_hostile_github_inert, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-16", "credential authority rejects unknown providers, ambiguous payloads, bad env keys", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "unknown providers, ambiguous claude and cursor, blank antigravity key, invalid env keys, and multiline env values all yield 400", s02_a16_authority_rejects_invalid),
            _spec("S02-A-17", "durable write boundary rejects invalid logins, unknown keys, and legacy settings", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "SpacetimeDB reducers reject double-encoded/ambiguous/unknown logins, unknown config keys, null policy tombstones, unknown settings fields, and legacy codexAccounts while status stays 200", s02_a17_fail_closed_rows, exec_sandbox=True, timeout=180.0),
            _spec("S02-A-18", "codex managed and native accounts stay separated across fan-out", "adversarial", "implemented", ("bridge_http", "lxd_server"), CODEX_REFS, "add without use never steals native selection, use strips refresh_token in sandbox and machine projections, native slot preserved, managed-as-native rejected, use null returns to native, remove scrubs auth.json", s02_a18_codex_managed_native_separation, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-19", "claude method switching scrubs stale files", "adversarial", "implemented", ("bridge_http", "lxd_server"), LOGIN_REFS, "setup-token to apiKey to claudeAiOauth switches delete the prior material and remove scrubs credentials", s02_a19_claude_method_switching, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-20", "antigravity key to oauth to disconnect scrubs stale files", "adversarial", "implemented", ("bridge_http", "lxd_server"), AGY_REFS, "oauth switch deletes the api-key file and disconnect scrubs oauth while keeping the managed marker", s02_a20_antigravity_lifecycle_files, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-21", "mcp mcpOAuth strips refreshToken and scrubs signins on remove", "adversarial", "implemented", ("bridge_http", "lxd_server"), LOGIN_REFS, "mcp refreshToken never reaches credentials and claude-mcp-signins is created then scrubbed", s02_a21_mcp_oauth_stripped, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-22", "pi fans out to sandbox and full machine with stamp-preserving resume", "adversarial", "implemented", ("bridge_http", "lxd_server"), INJECT_REFS, "pi reaches thread sandbox and full machine, guest-rotated token survives resume, control-plane change applies on resume", s02_a22_pi_fanout_stamp, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-23", "githubBranches rejects traversal and malformed repos with 400", "adversarial", "implemented", ("bridge_http",), ENV_REFS, "every hostile repo string returns 400 with no token material in the error", s02_a23_github_branches_rejects),
            _spec("S02-A-24", "env set ignores non-string values and no action leaks raw secrets", "adversarial", "implemented", ("bridge_http",), ENV_REFS, "typed junk never persists and the raw secret is absent from every probed response", s02_a24_env_ignores_nonstrings),
            _spec("S02-A-25", "failing setup records a clean failed status without leaking credentials", "adversarial", "implemented", ("bridge_http", "lxd_server"), ENV_REFS, "status reads failed (exit 3), setup.log exists, sandbox still wakes", s02_a25_failing_setup, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-26", "logins reject bad saves and traversal names never escape the allowlist", "adversarial", "implemented", ("bridge_http", "lxd_server"), LOGIN_REFS, "nameless saves return 400 and the traversal login creates no file anywhere", s02_a26_traversal_login_inert, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-27", "codex and antigravity reject malformed auth input with precise errors", "adversarial", "implemented", ("bridge_http",), LOGIN_REFS, "tokenless codex adds are 400, bogus antigravity tickets are 410 or 400", s02_a27_tokenless_auth_rejected),
            _spec("S02-A-28", "M3.1 X11 display stays container-local with no TCP or host socket leak", "adversarial", "planned", ("bridge_http", "lxd_server"), DESKTOP_REFS, "DISPLAY is colon-local, no 60xx TCP listener, every X11 entry is a socket", s02_a28_x11_container_local, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-29", "M4.5 gitlab token never appears in status, environment, or account responses", "adversarial", "planned", ("bridge_http",), GITLAB_REFS, "raw gitlab token is absent from every non-retrieval API response", s02_a29_gitlab_token_never_leaks),
            _spec("S02-A-30", "M4.5 hot-reload never delivers unpermitted keys to a restricted sandbox", "adversarial", "planned", ("bridge_http", "lxd_server"), HOT_REFS, "restricted core.env gains the permitted update and never the denied key", s02_a30_hot_reload_allowlist, exec_sandbox=True, timeout=420.0),
            _spec("S02-A-31", "M4.5 decide without a key fails fast and never silently falls back", "adversarial", "planned", ("bridge_http",), BYOK_REFS, "keyless decide is 4xx naming the key with no decision payload", s02_a31_byok_missing_key),
        ),
    )
