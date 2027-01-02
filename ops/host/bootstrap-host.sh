#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
CONTAINER=cloudroom-server
RELEASE=latest
REPO=PseudoMotivated/cloudroom-selfhost
DRY_RUN=0
SKIP_TAILSCALE=0
TAILSCALE_AUTHKEY=${TS_AUTHKEY:-}
HOST_STORAGE_POOL=
EXTRA_VARS=()
SERVER_VARS=()

usage() {
  cat <<'HELP'
Usage: bootstrap-host.sh [options]

  --container NAME       LXD appliance name (default cloudroom-server)
  --release TAG          GitHub Release tag (default latest)
  --artifacts DIRECTORY  Use a local checksum-verified release bundle
  --dry-run              Preview outer host convergence
  --tailscale-authkey KEY Sign in to Tailscale with an auth key (or set TS_AUTHKEY)
  --skip-tailscale       Skip Tailscale sign-in and Serve setup
  -e KEY=VALUE           Outer Ansible override (repeatable)
  --server-var KEY=VALUE Server Ansible override (repeatable)
HELP
}

fail() {
  printf '%s\n' "$@" >&2
  exit 1
}

preflight() {
  local lxd_info https_address pools
  command -v lxc >/dev/null 2>&1 || fail \
    'LXD is required to create the Cloudroom appliance. Install LXD 5.21+ and select btrfs or zfs during setup.' \
    'Run: sudo snap install lxd --channel=5.21/stable && sudo lxd init'
  command -v ansible-playbook >/dev/null 2>&1 || fail \
    'Ansible Core is required to configure the Cloudroom appliance.' \
    'Run: sudo apt-get update && sudo apt-get install -y ansible-core'
  lxd_info=$(lxc query /1.0) || fail \
    'Cannot reach the LXD API. Check that the LXD daemon is running and your user can access its socket.' \
    'Check the daemon: snap services lxd' \
    'Grant socket access: sudo usermod -aG lxd "$USER" && newgrp lxd'
  https_address=$(python3 -c 'import json, sys; print(json.load(sys.stdin)["config"].get("core.https_address", ""))' <<<"$lxd_info") || fail \
    'Could not read the LXD server configuration. Check the local LXD daemon with: lxc query /1.0'
  [ -z "$https_address" ] || fail \
    'LXD core.https_address is set. Cloudroom requires LXD to listen on its local Unix socket only.' \
    'Run: lxc config unset core.https_address'
  pools=$(lxc storage list --format=csv) || fail \
    'Could not list LXD storage pools. Check the local LXD daemon with: lxc storage list'
  if ! awk -F, -v pool="$HOST_STORAGE_POOL" '
      ($2 == "btrfs" || $2 == "zfs") && (pool == "" || $1 == pool) { found = 1 }
      END { exit !found }
    ' <<<"$pools"; then
    if [ -n "$HOST_STORAGE_POOL" ]; then
      fail "LXD storage pool '$HOST_STORAGE_POOL' is missing or does not use btrfs or zfs. Cloudroom requires copy-on-write storage." \
        'Create a pool: lxc storage create cloudroom-btrfs btrfs size=40GiB' \
        'Retry with: -e host_storage_pool=cloudroom-btrfs'
    fi
    fail 'No LXD btrfs or zfs pool is available. Cloudroom requires copy-on-write storage.' \
      'Run: lxc storage create cloudroom-btrfs btrfs size=40GiB'
  fi
}

tailscale_state() {
  lxc exec "$CONTAINER" -- tailscale status --json |
    python3 -c 'import json, sys; print(json.load(sys.stdin)["BackendState"])'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --container) CONTAINER=${2:?}; shift 2 ;;
    --release) RELEASE=${2:?}; shift 2 ;;
    --artifacts) RELEASE=$(realpath "${2:?}"); shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --tailscale-authkey) TAILSCALE_AUTHKEY=${2:?Missing Tailscale auth key}; shift 2 ;;
    --skip-tailscale) SKIP_TAILSCALE=1; shift ;;
    --init-server) shift ;;
    -e)
      EXTRA_VARS+=(-e "${2:?}")
      if [[ "$2" == host_storage_pool=* ]]; then
        HOST_STORAGE_POOL=${2#host_storage_pool=}
      fi
      shift 2
      ;;
    --server-var) SERVER_VARS+=(-e "${2:?}"); shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

preflight

export ANSIBLE_CONFIG="$REPO_ROOT/infra/ansible.cfg"
if [ "$DRY_RUN" = 1 ]; then
  exec ansible-playbook -i localhost, --check --diff "$REPO_ROOT/infra/host.yml" \
    "${EXTRA_VARS[@]}" -e "server_container_name=$CONTAINER"
fi

stage=$(mktemp -d)
remote_stage=
cleanup() {
  rm -rf "$stage"
  if [ -n "$remote_stage" ]; then
    lxc exec "$CONTAINER" -- rm -rf -- "$remote_stage"
  fi
}
trap cleanup EXIT

bash "$REPO_ROOT/ops/release/stage-release.sh" "$REPO" "$RELEASE" "$stage"
revision=$(cat "$stage/SOURCE_REVISION")
ANSIBLE_CONFIG="$stage/source/infra/ansible.cfg" \
  ansible-playbook -i localhost, --diff "$stage/source/infra/host.yml" \
  "${EXTRA_VARS[@]}" -e "server_container_name=$CONTAINER"

remote_stage=$(lxc exec "$CONTAINER" -- mktemp -d /var/tmp/cloudroom-release.XXXXXX)
tar -C "$stage" -cf - . | lxc exec "$CONTAINER" -- tar --no-same-owner -C "$remote_stage" -xf -
lxc exec "$CONTAINER" -- env CLOUDROOM_RELEASE_STAGE="$remote_stage" CLOUDROOM_RELEASE_SHA="$revision" \
  bash -euo pipefail -c '
    if ! command -v ansible-playbook >/dev/null 2>&1; then
      export DEBIAN_FRONTEND=noninteractive
      apt-get update -qq
      apt-get install -y -qq ansible-core
    fi
    release_source="$CLOUDROOM_RELEASE_STAGE/source"
    ANSIBLE_CONFIG="$release_source/infra/ansible.cfg" \
      ansible-playbook -i localhost, -c local --diff "$release_source/infra/server.yml" "$@" \
        -e "cloudroom_artifacts=$CLOUDROOM_RELEASE_STAGE" -e "cloudroom_builder_sha=$CLOUDROOM_RELEASE_SHA" \
        -e "{\"cloudroom_require_data_mount\":true}"

    if [ ! -e /var/lib/cloudroom-selfupdate/template-state.json ]; then
      updater=/opt/cloudroom/cloudroom-self-update-apply
      request_file="$CLOUDROOM_RELEASE_STAGE/initial-template.json"
      "$updater" state write-spec --file "$request_file" --id "bootstrap-$(date +%s)" \
        --source template --repo PseudoMotivated/cloudroom-selfhost --ref "$CLOUDROOM_RELEASE_SHA"
      CLOUDROOM_TRUSTED_SOURCE="$release_source" CLOUDROOM_TRUSTED_SPEC="$request_file" \
        /usr/local/lib/cloudroom-selfhost/apply-update.sh
    fi
  ' bash "${SERVER_VARS[@]}"

if [ "$SKIP_TAILSCALE" = 1 ]; then
  exit 0
fi

if lxc exec "$CONTAINER" -- bash -c 'command -v tailscale >/dev/null || exit 127'; then
  state=$(tailscale_state)
else
  status=$?
  [ "$status" -eq 127 ] && exit 0
  exit "$status"
fi

if [ "$state" != Running ]; then
  if [ -n "$TAILSCALE_AUTHKEY" ]; then
    lxc exec "$CONTAINER" -- env TS_AUTHKEY="$TAILSCALE_AUTHKEY" bash -c 'tailscale up --authkey="$TS_AUTHKEY"'
  elif [ -t 0 ]; then
    lxc exec "$CONTAINER" -- tailscale up
  elif (exec </dev/tty >/dev/tty) 2>/dev/null; then
    lxc exec "$CONTAINER" -- tailscale up </dev/tty >/dev/tty
  else
    printf 'lxc exec %q -- tailscale up\nlxc exec %q -- systemctl enable --now cloudroom-tailscale-serve.service\n' \
      "$CONTAINER" "$CONTAINER"
    exit 0
  fi
fi

state=$(tailscale_state)
[ "$state" = Running ] || fail "Tailscale is in state '$state'. Finish sign-in with: lxc exec $CONTAINER -- tailscale up"
lxc exec "$CONTAINER" -- systemctl enable --now cloudroom-tailscale-serve.service
url=$(lxc exec "$CONTAINER" -- bash -c '
  path=/var/lib/cloudroom-selfhost/tailnet-url.txt
  if [ -f "$path" ]; then
    cat "$path"
  fi
')
if [ -n "$url" ]; then
  printf 'Cloudroom is ready: %s\n' "$url"
else
  printf 'Cloudroom is ready.\n'
fi
printf 'Update with: lxc exec %q -- cloudroom-self-update --apply\n' "$CONTAINER"
