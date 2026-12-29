#!/usr/bin/env bash
set -euo pipefail
export PATH="/snap/bin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:${PATH:-}"

BACKEND="lxd"
NAME="cloudroom-sandbox"
PROFILE="cloudroom-sandbox"
IMAGE="ubuntu:24.04"
CORE_BIN=""
CORE_VERSION=""
CORE_ARCHIVE_SHA256=""
REQUEST_ID=""
CORE_INSTALL_DIR=""
BUILDER_SHA=""
META_OUT=""
ACP_MANIFEST=""
INSTALL_GPU=0
FORCE=0

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)

usage() {
  cat <<'EOF'
Usage: build-sandbox-template.sh [options]

Options:
  --backend lxd              Container runtime CLI (default: lxd)
  --name NAME                Target template container name (default: cloudroom-sandbox)
  --profile NAME             LXC profile to attach (default: cloudroom-sandbox)
  --image REF                Base image reference (default: ubuntu:24.04)
  --core-bin PATH            Path to prebuilt cloudroom Core binary (default: release download)
  --core-install-dir PATH    Directory containing configure.py/previews.py/cloudroom.service (with --core-bin)
  --request-id ID           Mark an updater-owned candidate for interrupted build cleanup
  --core-archive-sha256 HEX  Expected SHA-256 of the downloaded Core release archive
  --core-version X.Y.Z       Pin Core release version when downloading from GitHub (or label local --core-bin)
  --builder-sha SHA40        Pin 40-hex builder revision stamped in container metadata
  --meta-out PATH            Write resolved JSON provenance metadata to PATH
  --acp-manifest PATH        Install agents declared in PATH
  --gpu                      Install CUDA userspace libraries (NVIDIA GPU passthrough)
  --force                    Delete and rebuild existing template container of the same name
  -h, --help                 Show this help
EOF
}

fail() { echo "build-sandbox-template failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --backend) BACKEND=${2:-}; shift 2 ;;
    --name) NAME=${2:-}; shift 2 ;;
    --profile) PROFILE=${2:-}; shift 2 ;;
    --image) IMAGE=${2:-}; shift 2 ;;
    --core-bin) CORE_BIN=${2:-}; shift 2 ;;
    --core-install-dir) CORE_INSTALL_DIR=${2:-}; shift 2 ;;
    --request-id) REQUEST_ID=${2:?}; shift 2 ;;
    --core-archive-sha256) CORE_ARCHIVE_SHA256=${2:?}; shift 2 ;;
    --core-version) CORE_VERSION=${2:-}; shift 2 ;;
    --builder-sha) BUILDER_SHA=${2:-}; shift 2 ;;
    --meta-out) META_OUT=${2:-}; shift 2 ;;
    --acp-manifest)
      [ -n "${2:-}" ] && [ -f "$2" ] || fail "--acp-manifest requires an existing file: ${2:-}"
      ACP_MANIFEST=$2
      shift 2
      ;;
    --gpu) INSTALL_GPU=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

[ -n "$CORE_INSTALL_DIR" ] || CORE_INSTALL_DIR="$REPO_ROOT/core/install"

[ -z "$CORE_ARCHIVE_SHA256" ] || [[ "$CORE_ARCHIVE_SHA256" =~ ^[a-f0-9]{64}$ ]] || fail "invalid Core archive digest"
[ -z "$CORE_VERSION" ] || [[ "$CORE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
  || fail "--core-version must be X.Y.Z"

if [ -z "$BUILDER_SHA" ] && command -v git >/dev/null 2>&1 && git -C "$REPO_ROOT" rev-parse HEAD >/dev/null 2>&1; then
  BUILDER_SHA=$(git -C "$REPO_ROOT" rev-parse HEAD)
fi
if [ -n "$BUILDER_SHA" ]; then
  BUILDER_SHA=$(echo "$BUILDER_SHA" | tr '[:upper:]' '[:lower:]')
  [[ "$BUILDER_SHA" =~ ^[0-9a-f]{40}$ ]] || fail "--builder-sha must be a 40-char hex SHA"
fi

if [ -n "$CORE_BIN" ] && [ ! -f "$CORE_BIN" ]; then
  fail "--core-bin not found: $CORE_BIN"
fi

detect_cli() {
  case "$BACKEND" in
    lxd) command -v lxc >/dev/null || fail "lxc (LXD) CLI not found"; echo lxc ;;
    *) fail "invalid --backend: $BACKEND (only lxd is supported)" ;;
  esac
}

CLI=$(detect_cli)

$CLI profile show "$PROFILE" >/dev/null 2>&1 \
  || fail "profile '$PROFILE' does not exist; run ops/sandbox/setup-lxc-network.sh first"

if $CLI info "$NAME" >/dev/null 2>&1; then
  if [ "$FORCE" != 1 ]; then
    fail "container '$NAME' already exists; pass --force to delete and rebuild it"
  fi
  echo "Removing existing template container '$NAME'..."
  $CLI delete --force "$NAME"
fi

CREATED_CONTAINER=0
BUILD_COMPLETE=0
cleanup_partial() {
  local rc=$?
  if [ "$rc" != 0 ] && [ "$CREATED_CONTAINER" = 1 ] && [ "$BUILD_COMPLETE" = 0 ]; then
    echo "Cleaning up partial template container '$NAME' after failure..." >&2
    $CLI delete --force "$NAME" >/dev/null 2>&1 || true
  fi
  exit "$rc"
}
trap cleanup_partial EXIT

echo "Launching base container '$NAME' from $IMAGE (profile=$PROFILE)..."
CREATED_CONTAINER=1
LAUNCH_ARGS=(--profile default)
[ "$PROFILE" = "default" ] || LAUNCH_ARGS+=(--profile "$PROFILE")
[ -z "$REQUEST_ID" ] || LAUNCH_ARGS+=(-c "user.cloudroom.template.request=$REQUEST_ID")
$CLI launch "$IMAGE" "$NAME" "${LAUNCH_ARGS[@]}" </dev/null

echo "Waiting for container boot and network..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  for _ in $(seq 30); do
    if [ -d /run/systemd/system ] && systemctl list-units --type=service --no-pager >/dev/null 2>&1; then
      break
    fi
    sleep 1
  done
  for _ in $(seq 30); do
    if getent ahostsv4 archive.ubuntu.com >/dev/null 2>&1 || getent hosts archive.ubuntu.com >/dev/null 2>&1; then
      exit 0
    fi
    sleep 1
  done
  echo "Container network/DNS did not come up in time" >&2
  exit 1
'

echo "Installing base packages and Node.js 24..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  export DEBIAN_FRONTEND=noninteractive
  export NEEDRESTART_MODE=l
  apt-get update -qq
  apt-get install -y -qq --no-install-recommends \
    build-essential \
    ca-certificates \
    curl \
    git \
    jq \
    libatomic1 \
    openssl \
    pkg-config \
    python3 \
    python3-venv \
    ripgrep \
    rsync \
    sudo \
    unzip \
    xz-utils >/dev/null

  if ! [ -x /usr/local/bin/node ] && ! [ -x /usr/bin/node ]; then
    case $(uname -m) in
      x86_64) node_arch=x64 ;;
      aarch64) node_arch=arm64 ;;
      *) echo "Unsupported arch: $(uname -m)" >&2; exit 1 ;;
    esac
    stage=$(mktemp -d)
    trap "rm -rf \"$stage\"" EXIT
    node_dist=https://nodejs.org/dist/latest-v24.x
    node_sum=$(curl --fail --silent --show-error --proto "=https" --tlsv1.2 --retry 3 "$node_dist/SHASUMS256.txt" \
      | grep -E " node-v24\.[0-9.]+-linux-$node_arch\.tar\.gz$")
    curl --fail --silent --show-error --proto "=https" --tlsv1.2 --retry 3 -o "$stage/node.tar.gz" "$node_dist/${node_sum##* }"
    echo "${node_sum%% *}  $stage/node.tar.gz" | sha256sum --check --status
    tar -xzf "$stage/node.tar.gz" -C /usr/local --strip-components=1 --no-same-owner --wildcards "*/bin/*" "*/include/*" "*/lib/*" "*/share/*"
  fi
  node --version

  if ! [ -x /usr/local/bin/gh ] && ! [ -x /usr/bin/gh ]; then
    case $(uname -m) in
      x86_64) gh_arch=amd64 ;;
      aarch64) gh_arch=arm64 ;;
      *) echo "Unsupported arch for gh: $(uname -m)" >&2; exit 1 ;;
    esac
    gh_stage=$(mktemp -d)
    gh_ver=$(curl --fail --silent --show-error --proto "=https" --tlsv1.2 --retry 3 \
      https://api.github.com/repos/cli/cli/releases/latest \
      | python3 -c "import json,sys; print(json.load(sys.stdin)[\"tag_name\"].lstrip(\"v\"))")
    gh_tar="gh_${gh_ver}_linux_${gh_arch}.tar.gz"
    curl --fail --silent --show-error --location --proto "=https" --tlsv1.2 --retry 3 \
      -o "$gh_stage/$gh_tar" "https://github.com/cli/cli/releases/download/v${gh_ver}/${gh_tar}"
    curl --fail --silent --show-error --location --proto "=https" --tlsv1.2 --retry 3 \
      -o "$gh_stage/checksums.txt" "https://github.com/cli/cli/releases/download/v${gh_ver}/gh_${gh_ver}_checksums.txt"
    (cd "$gh_stage" && grep "  ${gh_tar}$" checksums.txt | sha256sum --check --status)
    tar -xzf "$gh_stage/$gh_tar" -C "$gh_stage"
    install -m 755 "$gh_stage/gh_${gh_ver}_linux_${gh_arch}/bin/gh" /usr/local/bin/gh
    rm -rf "$gh_stage"
  fi
  gh --version | head -n 1
'

if [ -z "$CORE_BIN" ] && [ -x "$REPO_ROOT/core/target/release/cloudroom" ] && [ -z "$CORE_VERSION" ]; then
  CORE_BIN="$REPO_ROOT/core/target/release/cloudroom"
fi

$CLI exec "$NAME" -- install -d -m 755 /usr/local/lib/cloudroom

RESOLVED_CORE_VERSION=""
RESOLVED_CORE_SHA256=""

if [ -n "$CORE_BIN" ]; then
  echo "Installing local Cloudroom Core binary from $CORE_BIN..."
  RESOLVED_CORE_SHA256=$(sha256sum "$CORE_BIN" | awk '{print tolower($1)}')
  RESOLVED_CORE_VERSION="${CORE_VERSION:-0.0.0}"
  $CLI file push "$CORE_BIN" "$NAME/usr/local/lib/cloudroom/cloudroom" --mode 0755 --uid 0 --gid 0
  for helper in configure.py previews.py; do
    [ -f "$CORE_INSTALL_DIR/$helper" ] || fail "missing $CORE_INSTALL_DIR/$helper"
    $CLI file push "$CORE_INSTALL_DIR/$helper" "$NAME/usr/local/lib/cloudroom/$helper" --mode 0755 --uid 0 --gid 0
  done
  if [ -f "$CORE_INSTALL_DIR/sandbox-start.sh" ]; then
    $CLI file push "$CORE_INSTALL_DIR/sandbox-start.sh" "$NAME/usr/local/lib/cloudroom/sandbox-start.sh" --mode 0755 --uid 0 --gid 0
  fi
  [ -f "$CORE_INSTALL_DIR/cloudroom.service" ] || fail "missing $CORE_INSTALL_DIR/cloudroom.service"
  $CLI file push "$CORE_INSTALL_DIR/cloudroom.service" "$NAME/etc/systemd/system/cloudroom.service" --mode 0644 --uid 0 --gid 0
else
  echo "Downloading Cloudroom Core release (version=${CORE_VERSION:-latest})..."
  CORE_INFO=$($CLI exec "$NAME" -- env CORE_VERSION="$CORE_VERSION" CORE_ARCHIVE_SHA256="$CORE_ARCHIVE_SHA256" bash -euo pipefail -c '
    REPO=davidondrej/cloudroom
    LIB=/usr/local/lib/cloudroom
    stage=$(mktemp -d)
    trap "rm -rf \"$stage\"" EXIT
    IFS="|" read -r resolved_ver url < <(python3 - "$REPO" "$(uname -m)" "$CORE_VERSION" <<PY
import json, sys, urllib.error, urllib.request
repo, arch, version = sys.argv[1:]
def get(path):
    with urllib.request.urlopen("https://api.github.com/repos/" + repo + "/" + path, timeout=30) as response:
        return json.load(response)
try:
    releases = [get("releases/tags/core-v" + version)] if version else (r for page in range(1, 6) for r in get("releases?per_page=100&page=" + str(page)))
    for release in releases:
        tag = release["tag_name"]
        if not tag.startswith("core-v"):
            continue
        ver = tag[6:]
        expected = "cloudroom-core-" + ver + "-linux-" + arch + ".tar.gz"
        for asset in release["assets"]:
            if asset["name"] == expected:
                print(ver + "|" + asset["browser_download_url"])
                sys.exit(0)
except urllib.error.HTTPError as error:
    if error.code != 404:
        raise
label = version or "release"
sys.exit("No cloudroom-core " + label + " build for " + arch + ".")
PY
)
    curl --fail --silent --show-error --location --proto "=https" --tlsv1.2 --retry 3 -o "$stage/release.tar.gz" "$url"
    if [ -n "$CORE_ARCHIVE_SHA256" ]; then
      echo "$CORE_ARCHIVE_SHA256  $stage/release.tar.gz" | sha256sum --check --status
    fi
    tar -xzf "$stage/release.tar.gz" -C "$stage" --no-same-owner
    sum=$(python3 - "$stage/update-manifest.json" <<PY
import json, sys
print(json.load(open(sys.argv[1]))["sha256"].strip().lower())
PY
)
    echo "$sum  $stage/cloudroom" | sha256sum --check --status
    install -m 755 "$stage/cloudroom" "$LIB/cloudroom"
    install -m 755 "$stage/install/configure.py" "$LIB/configure.py"
    install -m 755 "$stage/install/previews.py" "$LIB/previews.py"
    [ ! -f "$stage/install/sandbox-start.sh" ] || install -m 755 "$stage/install/sandbox-start.sh" "$LIB/sandbox-start.sh"
    install -m 644 "$stage/install/cloudroom.service" /etc/systemd/system/cloudroom.service
    echo "${resolved_ver}|${sum}"
  ')
  IFS='|' read -r RESOLVED_CORE_VERSION RESOLVED_CORE_SHA256 <<<"$(echo "$CORE_INFO" | tail -n 1)"
fi

[[ "$RESOLVED_CORE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
  || fail "resolved Core version is invalid: '$RESOLVED_CORE_VERSION'"
[[ "$RESOLVED_CORE_SHA256" =~ ^[0-9a-f]{64}$ ]] \
  || fail "resolved Core SHA-256 is invalid: '$RESOLVED_CORE_SHA256'"

echo "Preparing the Core and agent accounts..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  id cloudroom >/dev/null 2>&1 ||
    useradd --system --user-group --create-home --home-dir /var/lib/cloudroom --shell /usr/sbin/nologin cloudroom
  id cloudroom-agent >/dev/null 2>&1 ||
    useradd --create-home --user-group --shell /bin/bash cloudroom-agent

  usermod -G "" cloudroom-agent
  agent_home=$(getent passwd cloudroom-agent | cut -d: -f6)
  chmod 700 /var/lib/cloudroom "$agent_home"
  install -d -m 700 -o cloudroom -g cloudroom /var/lib/cloudroom/history
  install -d -m 750 -o root -g cloudroom /etc/cloudroom
  install -d -m 700 -o cloudroom-agent -g cloudroom-agent \
    /code \
    "$agent_home/.config/gh" \
    "$agent_home/.cloudroom-machines"
'

echo "Installing Cloudroom harnesses..."
$CLI file push "$REPO_ROOT/ops/sandbox/install-sandbox-harnesses.sh" "$NAME/tmp/install-sandbox-harnesses.sh" --mode 0755 --uid 0 --gid 0
$CLI exec "$NAME" -- /tmp/install-sandbox-harnesses.sh

if [ -n "$ACP_MANIFEST" ]; then
  echo "Installing ACP agents..."
  $CLI file push "$REPO_ROOT/ops/sandbox/install-acp-agents.sh" "$NAME/tmp/install-acp-agents.sh" --mode 0755 --uid 0 --gid 0
  $CLI file push "$ACP_MANIFEST" "$NAME/tmp/acp-agents.json" --mode 0600 --uid 0 --gid 0
  $CLI exec "$NAME" -- /tmp/install-acp-agents.sh /tmp/acp-agents.json
fi

echo "Configuring Core and in-sandbox agent sudo..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  cat > /etc/sudoers.d/cloudroom-agent <<EOF
cloudroom-agent ALL=(ALL) NOPASSWD:ALL
EOF
  chmod 0440 /etc/sudoers.d/cloudroom-agent
  visudo -cf /etc/sudoers.d/cloudroom-agent >/dev/null

  rm -f /etc/cloudroom/core.env
  cat > /etc/cloudroom/core.env.template <<EOF
CLOUDROOM_TOKEN=REPLACE_WITH_64_HEX_TOKEN
CLOUDROOM_LISTEN=127.0.0.1:9840
CLOUDROOM_STORE=REPLACE_WITH_STORE_ID
CLOUDROOM_STATE_DIR=/var/lib/cloudroom/history
CLOUDROOM_ACCOUNT_HOME=/home/cloudroom-agent
CLOUDROOM_API_URL=http://10.244.0.1:9860/api/core
CLOUDROOM_LOCAL_HISTORY=1
EOF
  chown root:cloudroom /etc/cloudroom/core.env.template
  chmod 640 /etc/cloudroom/core.env.template

  python3 /usr/local/lib/cloudroom/configure.py --storage-only /etc/cloudroom
  python3 - <<PY
import json, pathlib
p = pathlib.Path("/etc/cloudroom/storage.json")
data = json.loads(p.read_text(encoding="utf-8"))
data["agent_sudo"] = True
p.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY

  install -d -m 755 /etc/systemd/system/cloudroom.service.d
  cat > /etc/systemd/system/cloudroom.service.d/template-guard.conf <<EOF
[Unit]
ConditionPathExists=/etc/cloudroom/core.env

[Service]
EnvironmentFile=
EnvironmentFile=-/etc/cloudroom/harnesses.env
EnvironmentFile=-/etc/cloudroom/acp-agents.env
EnvironmentFile=/etc/cloudroom/core.env
NoNewPrivileges=no
CapabilityBoundingSet=~
EOF
  systemctl daemon-reload
  systemctl enable cloudroom.service
  systemctl mask udisks2.service >/dev/null 2>&1 || true
'

if [ "$INSTALL_GPU" = 1 ]; then
  echo "Installing CUDA userspace libraries (no host kernel driver) (--gpu)..."
  $CLI exec "$NAME" -- bash -euo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive
    stage=$(mktemp -d)
    trap "rm -rf \"$stage\"" EXIT
    curl --fail --silent --show-error --location --proto "=https" --tlsv1.2 --retry 3 \
      -o "$stage/cuda-keyring.deb" \
      https://developer.download.nvidia.com/compute/cuda/repos/ubuntu2404/x86_64/cuda-keyring_1.1-1_all.deb
    dpkg -i "$stage/cuda-keyring.deb" >/dev/null
    apt-get update -qq
    apt-get install -y -qq cuda-toolkit-12-6 >/dev/null
    cat > /etc/profile.d/cuda.sh <<EOF
export PATH=/usr/local/cuda/bin:\$PATH
export LD_LIBRARY_PATH=/usr/local/cuda/lib64\${LD_LIBRARY_PATH:+:\$LD_LIBRARY_PATH}
EOF
    chmod 644 /etc/profile.d/cuda.sh
  '
fi

BUILT_AT=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
GPU_BOOL=$([ "$INSTALL_GPU" = 1 ] && echo "true" || echo "false")

echo "Stamping provenance metadata and cleaning template state before stop..."
$CLI exec "$NAME" -- env \
  TPL_NAME="$NAME" \
  TPL_BUILDER_SHA="${BUILDER_SHA:-}" \
  TPL_CORE_VER="$RESOLVED_CORE_VERSION" \
  TPL_CORE_SHA="$RESOLVED_CORE_SHA256" \
  TPL_GPU="$GPU_BOOL" \
  TPL_BUILT_AT="$BUILT_AT" \
  bash -euo pipefail -c '
  python3 - <<PY
import json, os, pathlib
try:
    acp_agents = json.loads(pathlib.Path("/etc/cloudroom/acp-agents-meta.json").read_text(encoding="utf-8"))
except FileNotFoundError:
    acp_agents = []
meta = {
    "name": os.environ["TPL_NAME"],
    "builderSha": os.environ["TPL_BUILDER_SHA"] or None,
    "coreVersion": os.environ["TPL_CORE_VER"],
    "coreSha256": os.environ["TPL_CORE_SHA"],
    "gpu": os.environ["TPL_GPU"] == "true",
    "builtAt": os.environ["TPL_BUILT_AT"],
    "acpAgents": acp_agents,
}
pathlib.Path("/etc/cloudroom/template-meta.json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
PY
  chmod 644 /etc/cloudroom/template-meta.json
  rm -f /etc/cloudroom/core.env
  rm -rf /var/lib/cloudroom/history/* /tmp/* /var/tmp/*
  python3 /usr/local/lib/cloudroom/previews.py --tunnel /var/lib/cloudroom/history --binary /usr/local/lib/cloudroom/cloudroom
  if ! [ -L /usr/local/bin/room-cli ] || ! [ -x /usr/local/bin/room-cli ]; then
    echo "/usr/local/bin/room-cli is not a valid executable symlink" >&2
    exit 1
  fi
  if ! [ -f /var/lib/cloudroom/history/previews/setup.json ]; then
    echo "/var/lib/cloudroom/history/previews/setup.json is missing" >&2
    exit 1
  fi
  if ! [ -f /home/cloudroom-agent/.agents/skills/room-cli/SKILL.md ]; then
    echo "/home/cloudroom-agent/.agents/skills/room-cli/SKILL.md is missing" >&2
    exit 1
  fi
  apt-get clean
  rm -rf /var/lib/apt/lists/*
  truncate -s 0 /etc/machine-id
  rm -f /var/lib/dbus/machine-id
'

if [ -n "$META_OUT" ]; then
  TEMPLATE_META=$($CLI exec "$NAME" -- cat /etc/cloudroom/template-meta.json)
fi

$CLI stop "$NAME"

META_CFG=(
  "user.cloudroom.template.core_version=${RESOLVED_CORE_VERSION}"
  "user.cloudroom.template.core_sha256=${RESOLVED_CORE_SHA256}"
  "user.cloudroom.template.gpu=${GPU_BOOL}"
  "user.cloudroom.template.built_at=${BUILT_AT}"
)
[ -n "$BUILDER_SHA" ] && META_CFG+=("user.cloudroom.template.builder_sha=${BUILDER_SHA}")
$CLI config set "$NAME" "${META_CFG[@]}"

if [ -n "$META_OUT" ]; then
  python3 -c '
import json, os, sys
out = sys.argv[1]
metadata = json.load(sys.stdin)
tmp = out + ".tmp"
with open(tmp, "w", encoding="utf-8") as f:
    json.dump(metadata, f, indent=2)
    f.write("\n")
os.replace(tmp, out)
' "$META_OUT" <<< "$TEMPLATE_META"
fi

BUILD_COMPLETE=1
echo "Golden template '$NAME' is built and stopped (core=${RESOLVED_CORE_VERSION}, sha256=${RESOLVED_CORE_SHA256:0:12}, builder=${BUILDER_SHA:0:12})."
