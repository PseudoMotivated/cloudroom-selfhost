import json
import os
import pathlib
import pwd
import sqlite3
import subprocess
import sys
import tempfile

request = json.load(sys.stdin)
files = request["files"]
home = pathlib.Path("/home/cloudroom-agent")
history = pathlib.Path("/var/lib/cloudroom/history")
os.umask(0o077)


def write(path, text):
    if text is None:
        path.unlink(missing_ok=True)
        return
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False, mode="w") as stage:
        try:
            stage.write(text)
            stage.flush()
            os.replace(stage.name, path)
        finally:
            pathlib.Path(stage.name).unlink(missing_ok=True)


def merge(path, fields):
    try:
        with path.open() as stream:
            data = json.load(stream)
    except FileNotFoundError:
        data = {}
    if not isinstance(data, dict):
        raise ValueError("Invalid managed JSON file")
    for key, value in fields.items():
        if value is None or value == {}:
            data.pop(key, None)
        else:
            data[key] = value
    write(path, json.dumps(data) if data else None)


def become(user):
    account = pwd.getpwnam(user)
    os.seteuid(0)
    os.setgroups([])
    os.setegid(account.pw_gid)
    os.seteuid(account.pw_uid)


def agent(command, data=None, env=None):
    subprocess.run(command, input=data, text=True, check=True, cwd=home, stdout=subprocess.DEVNULL,
                   stderr=subprocess.DEVNULL, env={**(env or {}), "HOME": str(home), "PATH": "/usr/local/bin:/usr/bin:/bin"})


become("cloudroom")
for name, text in files["writes"].items():
    if name.startswith("@"):
        write(history / name[1:], text)
become("cloudroom-agent")
if files["kimi"]:
    for path in (home / ".kimi-code/credentials").glob("*.json"):
        if str(path.relative_to(home)) not in files["writes"]:
            path.unlink()
for name, text in files["writes"].items():
    if not name.startswith("@"):
        write(home / name, text)
if files["fields"]:
    merge(home / ".claude/.credentials.json", files["fields"])
if request["servers"] is not None:
    for name in [".claude.json", ".mcp.json"]:
        path = home / name
        existing = json.loads(path.read_text()).get("mcpServers") if path.exists() else None
        current = dict(existing) if isinstance(existing, dict) else {}
        for key in request["remove"]:
            current.pop(key, None)
        current.update(request["servers"])
        merge(path, {"mcpServers": current})
if request["resetOmp"]:
    db = home / ".omp/agent/agent.db"
    if db.is_file():
        with sqlite3.connect(db) as connection:
            if connection.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='auth_credentials'").fetchone():
                connection.execute("DELETE FROM auth_credentials")
if files["omp"] is not None:
    agent(["/usr/local/bin/omp", "auth", "import", "-"], json.dumps(files["omp"]))
if request["email"]:
    agent(["git", "config", "--global", "user.email", request["email"]])
if request["setup"]:
    agent(["/bin/bash", "-euo", "pipefail", "-s"], request["setup"], request["environment"])
