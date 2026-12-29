#!/usr/bin/env bash
# Provision the outer LXD appliance and converge the selected release inside it.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
CONTAINER=cloudroom-server
RELEASE=latest
REPO=PseudoMotivated/cloudroom-selfhost
DRY_RUN=0
EXTRA_VARS=()
SERVER_VARS=()

usage() {
  cat <<'HELP'
Usage: bootstrap-host.sh [options]

  --container NAME       LXD appliance name (default cloudroom-server)
  --release TAG          GitHub Release tag (default latest)
  --artifacts DIRECTORY  Use a local checksum-verified release bundle
  --dry-run              Preview outer host convergence
  -e KEY=VALUE           Outer Ansible override (repeatable)
  --server-var KEY=VALUE Server Ansible override (repeatable)
HELP
}

while [ $# -gt 0 ]; do
  case "$1" in
    --container) CONTAINER=${2:?}; shift 2 ;;
    --release) RELEASE=${2:?}; shift 2 ;;
    --artifacts) RELEASE=$(realpath "${2:?}"); shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    --init-server) shift ;;
    -e) EXTRA_VARS+=(-e "${2:?}"); shift 2 ;;
    --server-var) SERVER_VARS+=(-e "${2:?}"); shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done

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

bash "$REPO_ROOT/ops/stage-release.sh" "$REPO" "$RELEASE" "$stage"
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

    # First boot and replacement have no registered generation. The same
    # updater event used on day two builds and verifies the initial generation.
    if [ ! -e /var/lib/cloudroom-selfupdate/template-state.json ]; then
      bridge=/opt/cloudroom/cloudroom-stdb-bridge
      request_file="$CLOUDROOM_RELEASE_STAGE/initial-template.json"
      "$bridge" state write-spec --file "$request_file" --id "bootstrap-$(date +%s)" \
        --source template --repo PseudoMotivated/cloudroom-selfhost --ref "$CLOUDROOM_RELEASE_SHA"
      CLOUDROOM_TRUSTED_SOURCE="$release_source" CLOUDROOM_TRUSTED_SPEC="$request_file" \
        /usr/local/lib/cloudroom-selfhost/apply-update.sh
    fi
  ' bash "${SERVER_VARS[@]}"
