#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
dest=$(realpath -m "${1:?Usage: package-release.sh DIRECTORY}")
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

manifest_value() {
  awk -v key="$1:" '$1 == key && NF == 2 { print $2 }' "$root/infra/release-manifest.yml"
}
stdb_version=$(manifest_value spacetimedb_release)
stdb_digest=$(manifest_value spacetimedb_archive_sha256)
node_version=$(manifest_value node_release)
node_digest=$(manifest_value node_archive_sha256)
upstream_sha=$(manifest_value gui_upstream_revision)

mkdir -p "$dest" "$stage/node"
cp "$root/target/release/cloudroom-stdb-bridge" "$dest/cloudroom-stdb-bridge-linux-x86_64"
cp "$root/target/release/cloudroom-self-update-apply" "$dest/cloudroom-self-update-apply-linux-x86_64"
cp "$root/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm" "$dest/cloudroom_stdb_module.wasm"
revision=$(git -C "$root" rev-parse HEAD)
printf '%s\n' "$revision" > "$dest/SOURCE_REVISION"
git -C "$root" archive --format=tar.gz --output "$dest/cloudroom-selfhost-ops.tar.gz" "$revision" ops infra plugin patches
(
  cd "$dest"
  asset=spacetime-x86_64-unknown-linux-gnu.tar.gz
  gh release download "v$stdb_version" --repo clockworklabs/SpacetimeDB --pattern "$asset" --clobber
  printf '%s  %s\n' "$stdb_digest" "$asset" | sha256sum --check
)
curl -fsSL --retry 3 "https://nodejs.org/dist/v$node_version/node-v$node_version-linux-x64.tar.xz" -o "$stage/node.tar.xz"
printf '%s  %s\n' "$node_digest" "$stage/node.tar.xz" | sha256sum --check
tar -xJf "$stage/node.tar.xz" -C "$stage/node" --strip-components=1
export PATH="$stage/node/bin:$PATH"

git init -q "$stage/upstream"
git -C "$stage/upstream" fetch --depth=1 https://github.com/davidondrej/cloudroom.git "$upstream_sha"
git -C "$stage/upstream" checkout --detach FETCH_HEAD
if [ -x "$root/ops/release/ui-patches.sh" ]; then
  bash "$root/ops/release/ui-patches.sh" apply "$stage/upstream"
else
  git -C "$stage/upstream" apply "$root/patches/gui-selfhost-bootstrap.patch"
fi
(
  cd "$stage/upstream/gui"
  pnpm install --frozen-lockfile
  pnpm exec turbo run build \
    --filter=@cloudroom/bundled-plugins --filter=@cloudroom/plugin-sdk \
    --filter=@cloudroom/app --filter=@cloudroom/server --filter=@cloudroom/host-daemon --concurrency=2
  pnpm --filter room-runtime run build
  pnpm --filter room-runtime deploy --legacy --prod "$stage/runtime"
)
mv "$stage/node" "$stage/runtime/node"
tar -C "$stage/runtime" -czf "$dest/cloudroom-gui-linux-x86_64.tar.gz" .
(
  cd "$dest"
  sha256sum SOURCE_REVISION cloudroom-selfhost-ops.tar.gz cloudroom-stdb-bridge-linux-x86_64 \
    cloudroom-self-update-apply-linux-x86_64 \
    cloudroom_stdb_module.wasm spacetime-x86_64-unknown-linux-gnu.tar.gz \
    cloudroom-gui-linux-x86_64.tar.gz > SHA256SUMS.txt
)
