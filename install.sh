#!/usr/bin/env bash
set -euo pipefail

main() {
  local repo_root repo ref
  repo_root=$(dirname "${BASH_SOURCE[0]:-}")
  if [ -f "$repo_root/ops/host/bootstrap-host.sh" ]; then
    exec bash "$repo_root/ops/host/bootstrap-host.sh" "$@"
  fi

  if ! command -v curl >/dev/null 2>&1; then
    printf '%s\n' 'Cannot fetch the Cloudroom source without curl. Run: sudo apt-get update && sudo apt-get install -y curl' >&2
    exit 1
  fi
  if ! command -v tar >/dev/null 2>&1; then
    printf '%s\n' 'Cannot extract the Cloudroom source without tar. Run: sudo apt-get update && sudo apt-get install -y tar' >&2
    exit 1
  fi

  repo=${CLOUDROOM_SELFHOST_REPO:-PseudoMotivated/cloudroom-selfhost}
  ref=${CLOUDROOM_SELFHOST_REF:-main}
  stage=$(mktemp -d)
  trap 'rm -rf -- "$stage"' EXIT
  mkdir "$stage/repo"
  if ! curl -fsSL "https://github.com/${repo}/archive/refs/heads/${ref}.tar.gz" |
    tar -xz --no-same-owner --strip-components=1 -C "$stage/repo"; then
    printf 'Could not download and extract %s (%s). Check the repository and branch, then retry.\n' "$repo" "$ref" >&2
    exit 1
  fi
  bash "$stage/repo/ops/host/bootstrap-host.sh" "$@"
}

main "$@"
