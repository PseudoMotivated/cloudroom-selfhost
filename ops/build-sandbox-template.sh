#!/usr/bin/env bash
# Build the golden Ubuntu 24.04 LXD template container ("cloudroom-sandbox")
# ready for copy-on-write cloning by crates/lxc-driver.
# Core runs as unprivileged user "cloudroom"; agents run as "cloudroom-agent" with passwordless sudo
# (the disposable LXD sandbox itself is the security boundary).
set -euo pipefail

BACKEND="lxd"
NAME="cloudroom-sandbox"
PROFILE="cloudroom-sandbox"
IMAGE="images:ubuntu/24.04"
CORE_BIN=""
CORE_VERSION=""
INSTALL_GPU=0
FORCE=0

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
CORE_INSTALL_DIR="$REPO_ROOT/core/install"

usage() {
  cat <<'EOF'
Usage: build-sandbox-template.sh [options]

Options:
  --backend lxd              Container runtime CLI (default: lxd)
  --name NAME                Golden template container name (default: cloudroom-sandbox)
  --profile NAME             LXC profile to attach (default: cloudroom-sandbox)
  --image REF                Base image reference (default: images:ubuntu/24.04)
  --core-bin PATH            Path to prebuilt cloudroom Core binary (default: release download)
  --core-version X.Y.Z       Pin Core release version when downloading from GitHub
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
    --core-version) CORE_VERSION=${2:-}; shift 2 ;;
    --gpu) INSTALL_GPU=1; shift ;;
    --force) FORCE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

[ -z "$CORE_VERSION" ] || [[ "$CORE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
  || fail "--core-version must be X.Y.Z"

if [ -n "$CORE_BIN" ] && [ ! -f "$CORE_BIN" ]; then
  fail "--core-bin not found: $CORE_BIN"
fi

detect_cli() {
  case "$BACKEND" in
    incus) command -v incus >/dev/null || fail "incus CLI not found"; echo incus ;;
    lxd)   command -v lxc >/dev/null || fail "lxc (LXD) CLI not found"; echo lxc ;;
    auto)
      if command -v incus >/dev/null; then echo incus
      elif command -v lxc >/dev/null; then echo lxc
      else fail "neither incus nor lxc (LXD) CLI found"
      fi
      ;;
    *) fail "invalid --backend: $BACKEND (expected auto, incus, or lxd)" ;;
  esac
}

CLI=$(detect_cli)

$CLI profile show "$PROFILE" >/dev/null 2>&1 \
  || fail "profile '$PROFILE' does not exist; run ops/setup-lxc-network.sh first"

if $CLI info "$NAME" >/dev/null 2>&1; then
  if [ "$FORCE" != 1 ]; then
    fail "container '$NAME' already exists; pass --force to delete and rebuild it"
  fi
  echo "Removing existing template container '$NAME'..."
  $CLI delete --force "$NAME"
fi

echo "Launching base container '$NAME' from $IMAGE (profile=$PROFILE)..."
$CLI launch "$IMAGE" "$NAME" --profile default --profile "$PROFILE"

# Wait for network and systemd readiness inside the container.
echo "Waiting for container boot and network..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  for _ in $(seq 30); do
    if systemctl is-system-running --wait >/dev/null 2>&1 || [ -d /run/systemd/system ]; then
      break
    fi
    sleep 1
  done
  for _ in $(seq 30); do
    if getent hosts archive.ubuntu.com >/dev/null 2>&1; then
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
  apt-get update -qq
  apt-get install -y -qq \
    build-essential \
    ca-certificates \
    curl \
    git \
    jq \
    openssl \
    pkg-config \
    python3 \
    ripgrep \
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

# Push local Core binary + helper scripts if provided (or found at core/target/release/cloudroom).
if [ -z "$CORE_BIN" ] && [ -x "$REPO_ROOT/core/target/release/cloudroom" ] && [ -z "$CORE_VERSION" ]; then
  CORE_BIN="$REPO_ROOT/core/target/release/cloudroom"
fi

$CLI exec "$NAME" -- install -d -m 755 /usr/local/lib/cloudroom

if [ -n "$CORE_BIN" ]; then
  echo "Installing local Cloudroom Core binary from $CORE_BIN..."
  $CLI file push "$CORE_BIN" "$NAME/usr/local/lib/cloudroom/cloudroom" --mode 0755 --uid 0 --gid 0
  for helper in configure.py previews.py sandbox-start.sh; do
    [ -f "$CORE_INSTALL_DIR/$helper" ] || fail "missing $CORE_INSTALL_DIR/$helper"
    mode=0755
    $CLI file push "$CORE_INSTALL_DIR/$helper" "$NAME/usr/local/lib/cloudroom/$helper" --mode "$mode" --uid 0 --gid 0
  done
  [ -f "$CORE_INSTALL_DIR/cloudroom.service" ] || fail "missing $CORE_INSTALL_DIR/cloudroom.service"
  $CLI file push "$CORE_INSTALL_DIR/cloudroom.service" "$NAME/etc/systemd/system/cloudroom.service" --mode 0644 --uid 0 --gid 0
else
  echo "Downloading Cloudroom Core release (version=${CORE_VERSION:-latest})..."
  $CLI exec "$NAME" -- env CORE_VERSION="$CORE_VERSION" bash -euo pipefail -c '
    REPO=davidondrej/cloudroom
    LIB=/usr/local/lib/cloudroom
    stage=$(mktemp -d)
    trap "rm -rf \"$stage\"" EXIT
    url=$(python3 - "$REPO" "$(uname -m)" "$CORE_VERSION" <<PY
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
        expected = "cloudroom-core-" + tag[6:] + "-linux-" + arch + ".tar.gz"
        for asset in release["assets"]:
            if asset["name"] == expected:
                print(asset["browser_download_url"])
                sys.exit(0)
except urllib.error.HTTPError as error:
    if error.code != 404:
        raise
label = version or "release"
sys.exit("No cloudroom-core " + label + " build for " + arch + ".")
PY
)
    curl --fail --silent --show-error --location --proto "=https" --tlsv1.2 --retry 3 -o "$stage/release.tar.gz" "$url"
    tar -xzf "$stage/release.tar.gz" -C "$stage" --no-same-owner
    sum=$(python3 - "$stage/update-manifest.json" <<PY
import json, sys
print(json.load(open(sys.argv[1]))["sha256"])
PY
)
    echo "$sum  $stage/cloudroom" | sha256sum --check --status
    install -m 755 "$stage/cloudroom" "$LIB/cloudroom"
    install -m 755 "$stage/install/configure.py" "$LIB/configure.py"
    install -m 755 "$stage/install/previews.py" "$LIB/previews.py"
    [ ! -f "$stage/install/sandbox-start.sh" ] || install -m 755 "$stage/install/sandbox-start.sh" "$LIB/sandbox-start.sh"
    install -m 644 "$stage/install/cloudroom.service" /etc/systemd/system/cloudroom.service
  '
fi

echo "Configuring cloudroom and cloudroom-agent accounts (passwordless sudo inside sandbox)..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  id cloudroom >/dev/null 2>&1 ||
    useradd --system --user-group --create-home --home-dir /var/lib/cloudroom --shell /usr/sbin/nologin cloudroom
  id cloudroom-agent >/dev/null 2>&1 ||
    useradd --create-home --user-group --shell /bin/bash cloudroom-agent

  # Keep cloudroom-agent in ONLY its primary group (required by configure.py); grant sudo via sudoers.d.
  usermod -G "" cloudroom-agent
  cat > /etc/sudoers.d/cloudroom-agent <<EOF
cloudroom-agent ALL=(ALL) NOPASSWD:ALL
EOF
  chmod 0440 /etc/sudoers.d/cloudroom-agent
  visudo -cf /etc/sudoers.d/cloudroom-agent >/dev/null
  agent_home=$(getent passwd cloudroom-agent | cut -d: -f6)
  chmod 700 /var/lib/cloudroom "$agent_home"
  install -d -m 700 -o cloudroom -g cloudroom /var/lib/cloudroom/history
  install -d -m 750 -o root -g cloudroom /etc/cloudroom
  install -d -m 700 -o cloudroom-agent -g cloudroom-agent /code

  rm -f /etc/cloudroom/core.env
  cat > /etc/cloudroom/core.env.template <<EOF
# Populated per cloned sandbox by crates/lxc-driver before starting cloudroom.service.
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

  # Gate systemd unit on per-sandbox core.env and allow agent sudo inside the disposable container.
  install -d -m 755 /etc/systemd/system/cloudroom.service.d
  cat > /etc/systemd/system/cloudroom.service.d/template-guard.conf <<EOF
[Unit]
ConditionPathExists=/etc/cloudroom/core.env

[Service]
NoNewPrivileges=no
CapabilityBoundingSet=
EOF
  systemctl daemon-reload
  systemctl enable cloudroom.service
'

if [ "$INSTALL_GPU" = 1 ]; then
  echo "Installing CUDA userspace libraries (no host kernel driver) (--gpu)..."
  $CLI exec "$NAME" -- bash -euo pipefail -c '
    export DEBIAN_FRONTEND=noninteractive
    # Install NVIDIA CUDA keyring and toolkit userspace only; host kernel driver is passed in by Incus/LXD.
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

echo "Cleaning template state and stopping '$NAME' for CoW cloning..."
$CLI exec "$NAME" -- bash -euo pipefail -c '
  rm -f /etc/cloudroom/core.env
  rm -rf /var/lib/cloudroom/history/* /tmp/* /var/tmp/*
  apt-get clean
  rm -rf /var/lib/apt/lists/*
  truncate -s 0 /etc/machine-id
  rm -f /var/lib/dbus/machine-id
'

$CLI stop "$NAME"
echo "Golden template '$NAME' is built and stopped, ready for CoW cloning."
