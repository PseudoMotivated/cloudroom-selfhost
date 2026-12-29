#!/usr/bin/env bash
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "Usage: install-acp-agents.sh <manifest.json>" >&2
  exit 1
fi

exec python3 - "$1" <<'PY'
import json
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path
from urllib.parse import urlsplit

bin_dir = Path("/usr/local/bin")
npm_dir = Path("/usr/local/lib/node_modules")
acp_dir = Path("/usr/local/lib/cloudroom/acp")
agent_home = Path("/home/cloudroom-agent")
architectures = ("x86_64", "aarch64")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate JSON key {key!r}")
        result[key] = value
    return result


def invalid_constant(value):
    raise ValueError(f"invalid JSON constant {value}")


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_object,
                      parse_constant=invalid_constant)


def string(value):
    return isinstance(value, str) and "\0" not in value


def relative_path(value):
    return string(value) and bool(value) and all(
        part not in ("", ".", "..") for part in value.split("/")
    )


def https_url(value):
    return string(value) and value.startswith("https://") and bool(urlsplit(value).hostname)


def digest(value):
    return string(value) and bool(re.fullmatch(r"[a-fA-F0-9]{64}", value))


def dotted_path(value):
    return string(value) and all(value.split("."))


def validate_install(spec):
    require(isinstance(spec, dict), "install must be an object")
    kind = spec.get("kind")
    if kind == "npm":
        package = spec.get("package")
        require(string(package) and re.fullmatch(
            r"(?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*@"
            r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?",
            package,
        ), "npm package must include an exact version")
        if "symlinkFrom" in spec:
            require(relative_path(spec["symlinkFrom"]), "invalid npm symlinkFrom")
        return

    require(kind in ("binary", "tarball", "manifest"), f"unknown install.kind {kind!r}")
    if kind == "manifest":
        require(https_url(spec.get("manifestUrl")), "manifestUrl must be HTTPS")
        require(dotted_path(spec.get("versionPath")), "invalid versionPath")
        for field in ("urlsPath", "sha256Path"):
            paths = spec.get(field)
            require(isinstance(paths, dict) and "x86_64" in paths and all(
                arch in architectures and dotted_path(path) for arch, path in paths.items()
            ), f"invalid {field}")
        require(spec["urlsPath"].keys() == spec["sha256Path"].keys(),
                "artifact URL and SHA-256 paths must cover the same architectures")
    else:
        urls = spec.get("urls")
        require(isinstance(urls, dict) and "x86_64" in urls, "missing x86_64 artifact")
        for arch, artifact in urls.items():
            require(arch in architectures and isinstance(artifact, dict), "invalid artifact")
            require(https_url(artifact.get("url")), f"{arch} artifact URL must be HTTPS")
            require(digest(artifact.get("sha256")), f"missing or invalid {arch} SHA-256")

    if kind in ("tarball", "manifest"):
        require(relative_path(spec.get("binRelPath")), "invalid binRelPath")
        strip = spec.get("stripComponents", 0)
        require(type(strip) is int and strip >= 0, "invalid stripComponents")


def validate_agents(manifest):
    require(isinstance(manifest, dict) and type(manifest.get("schemaVersion")) is int
            and manifest["schemaVersion"] == 1, "unsupported schemaVersion (expected 1)")
    agents = manifest.get("agents")
    require(isinstance(agents, list), "agents must be an array")
    ids = set()
    environment = {}
    for agent in agents:
        require(isinstance(agent, dict), "each agent must be an object")
        agent_id = agent.get("id")
        require(string(agent_id) and re.fullmatch(r"[a-z0-9][a-z0-9-]*", agent_id)
                and agent_id != "cursor" and agent_id not in ids, f"invalid or duplicate id {agent_id!r}")
        ids.add(agent_id)
        try:
            command = agent.get("command")
            require(string(command) and re.fullmatch(r"[A-Za-z0-9_][A-Za-z0-9_.+-]*", command),
                    "invalid command")
            require(string(agent.get("displayName")) and agent["displayName"].strip(), "invalid displayName")
            require(isinstance(agent.get("args"), list) and all(map(string, agent["args"])), "invalid args")
            require(isinstance(agent.get("env"), dict), "env must be an object")
            for key, value in agent["env"].items():
                require(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", key) and string(value),
                        f"invalid environment entry {key!r}")
                require(key not in environment or environment[key] == value, f"conflicting env value for {key}")
                environment[key] = value
            state_dirs = agent.get("stateDirs", [])
            require(isinstance(state_dirs, list) and all(map(relative_path, state_dirs)), "invalid stateDirs")
            for field in ("cwd", "dialect"):
                require(field not in agent or string(agent[field]), f"invalid {field}")
            require("supportsManualCompaction" not in agent or
                    type(agent["supportsManualCompaction"]) is bool, "invalid supportsManualCompaction")
            if "install" in agent:
                validate_install(agent["install"])
        except ValueError as error:
            raise ValueError(f"{agent_id}: {error}") from error
    return agents, environment


def download(url, destination):
    subprocess.run(["curl", "--disable", "--fail", "--silent", "--show-error", "--location",
                    "--proto", "=https", "--proto-redir", "=https", "--tlsv1.2",
                    "--retry", "3", "--output", destination, "--", url], check=True)


def get_path(document, path):
    for part in path.split("."):
        require(isinstance(document, dict) and part in document, f"missing channel JSON path {path!r}")
        document = document[part]
    return document


def executable(root, path):
    target = (root / path).resolve(strict=True)
    require(target.is_relative_to(root.resolve()) and target.is_file() and target.stat().st_mode & 0o111,
            f"missing executable under {root}: {path}")
    return target


def link_command(target, command):
    link = bin_dir / command
    require(not link.exists() or link.is_symlink(), f"refusing to replace existing file {link}")
    with tempfile.TemporaryDirectory(dir=bin_dir) as stage:
        temporary_link = Path(stage) / command
        temporary_link.symlink_to(target)
        temporary_link.replace(link)


def extract_archive(artifact, destination, spec):
    acp_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=acp_dir) as stage:
        root = Path(stage) / "agent"
        root.mkdir(mode=0o755)
        strip = spec.get("stripComponents", 0)

        def filter_member(member, path):
            member = tarfile.data_filter(member, path)
            parts = Path(member.name).parts
            if len(parts) <= strip:
                return None
            member = member.replace(name="/".join(parts[strip:]))
            if member.islnk():
                member = member.replace(linkname="/".join(Path(member.linkname).parts[strip:]))
            return tarfile.data_filter(member, path)

        with tarfile.open(artifact) as archive:
            archive.extractall(root, filter=filter_member)
        target = executable(root, spec["binRelPath"]).relative_to(root)
        if destination.exists():
            shutil.rmtree(destination)
        root.rename(destination)
    return destination / target


def install_agent(agent):
    spec = agent.get("install")
    command = agent["command"]
    if spec is None:
        return None, None
    kind = spec["kind"]
    if kind == "npm":
        package = spec["package"]
        subprocess.run(["npm", "install", "--global", "--prefix", "/usr/local", "--ignore-scripts",
                        "--no-audit", "--no-fund", "--", package], check=True)
        if "symlinkFrom" in spec:
            link_command(executable(npm_dir, spec["symlinkFrom"]), command)
        return package.rsplit("@", 1)[1], None

    arch = platform.machine()
    version = None
    with tempfile.TemporaryDirectory() as stage:
        artifact = Path(stage) / "artifact"
        if kind == "manifest":
            require(arch in spec["urlsPath"], f"no channel artifact for {arch}")
            channel_path = Path(stage) / "channel.json"
            download(spec["manifestUrl"], channel_path)
            channel = read_json(channel_path)
            version = get_path(channel, spec["versionPath"])
            url = get_path(channel, spec["urlsPath"][arch])
            sha256 = get_path(channel, spec["sha256Path"][arch])
            require(string(version) and version.strip(), "invalid channel version")
            require(https_url(url), "channel artifact URL must be HTTPS")
            require(digest(sha256), "missing or invalid channel SHA-256")
        else:
            require(arch in spec["urls"], f"no artifact for {arch}")
            url = spec["urls"][arch]["url"]
            sha256 = spec["urls"][arch]["sha256"]
        sha256 = sha256.lower()
        download(url, artifact)
        subprocess.run(["sha256sum", "--check"], input=f"{sha256}  {artifact}\n",
                       text=True, check=True)
        if kind == "binary":
            destination = bin_dir / command
            require(not destination.is_symlink(), f"refusing to replace symlink {destination}")
            subprocess.run(["install", "-m", "755", artifact, destination], check=True)
        else:
            target = extract_archive(artifact, acp_dir / agent["id"], spec)
            link_command(target, command)
    return version, sha256


def run_as_agent(*args):
    subprocess.run(["runuser", "-u", "cloudroom-agent", "--", *args], check=True, cwd=agent_home)


def systemd_value(value):
    return '"' + re.sub(r'([\\"\`$])', r'\\\1', value) + '"'


def write_config(path, content, mode, group="root"):
    path = Path(path)
    with tempfile.TemporaryDirectory(dir=path.parent) as stage:
        temporary = Path(stage) / path.name
        temporary.write_text(content, encoding="utf-8")
        shutil.chown(temporary, user="root", group=group)
        temporary.chmod(mode)
        temporary.replace(path)


def main():
    agents, environment = validate_agents(read_json(Path(sys.argv[1])))
    metadata = []
    for agent in agents:
        agent_id = agent["id"]
        command = agent["command"]
        try:
            version, sha256 = install_agent(agent)
            for path in agent.get("stateDirs", []):
                destination = agent_home / path
                require(destination.resolve() == destination, f"symlink in state directory {path!r}")
                run_as_agent("install", "-d", "-m", "700", str(destination))
                shutil.chown(destination, user="cloudroom-agent", group="cloudroom-agent")
            run_as_agent("env", "PATH=/usr/local/bin:/usr/bin:/bin:/usr/local/sbin:/usr/sbin:/sbin",
                         "bash", "-c", 'path=$(command -v -- "$1") && [[ -f "$path" && -x "$path" ]]',
                         "verify-acp-command", command)
        except (OSError, ValueError, subprocess.SubprocessError, tarfile.TarError) as error:
            raise ValueError(f"{agent_id}: could not install or verify {command}: {error}") from error
        metadata.append(dict(id=agent_id, command=command, version=version, sha256=sha256))

    write_config("/etc/cloudroom/acp-agents.env",
                 "".join(f"{key}={systemd_value(value)}\n" for key, value in environment.items()),
                 0o640, "cloudroom")
    write_config("/etc/profile.d/cloudroom-acp.sh",
                 "".join(f"export {key}={shlex.quote(value)}\n" for key, value in environment.items()),
                 0o644)
    write_config("/etc/cloudroom/acp-agents-meta.json", json.dumps(metadata, indent=2) + "\n", 0o644)


try:
    main()
except (OSError, ValueError) as error:
    sys.exit(f"install-acp-agents: {error}")
PY
