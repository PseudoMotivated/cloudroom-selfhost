#!/usr/bin/env bash
# Stage the same checksum-verified bundle for first boot and upgrades.
set -euo pipefail

[ "$#" -eq 3 ] || { echo "Usage: stage-release.sh OWNER/REPO TAG_OR_DIRECTORY DEST" >&2; exit 2; }
repo=$1
release=$2
dest=$3
assets=(
  SOURCE_REVISION
  cloudroom-selfhost-ops.tar.gz
  cloudroom-stdb-bridge-linux-x86_64
  cloudroom_stdb_module.wasm
  spacetime-x86_64-unknown-linux-gnu.tar.gz
  cloudroom-gui-linux-x86_64.tar.gz
)
mkdir -p "$dest"
if [[ "$release" = /* ]] && [ -d "$release" ]; then
  for asset in SHA256SUMS.txt "${assets[@]}"; do
    cp -- "$release/$asset" "$dest/$asset"
  done
elif command -v gh >/dev/null && gh auth status --hostname github.com >/dev/null 2>&1; then
  filters=()
  for asset in SHA256SUMS.txt "${assets[@]}"; do filters+=(--pattern "$asset"); done
  if [ "$release" = latest ]; then
    release=$(gh release view --repo "$repo" --json tagName --jq .tagName)
  fi
  gh release download --repo "$repo" --dir "$dest" "${filters[@]}" -- "$release"
else
  python3 - "$repo" "$release" "$dest" SHA256SUMS.txt "${assets[@]}" <<'PYTHON'
import json
import pathlib
import re
import shutil
import sys
import urllib.parse
import urllib.request

repo, release, destination, *names = sys.argv[1:]
if not re.fullmatch(r"[a-zA-Z0-9._-]+/[a-zA-Z0-9._-]+", repo):
    sys.exit("invalid GitHub repository")
endpoint = "latest" if release == "latest" else "tags/" + urllib.parse.quote(release, safe="")
with urllib.request.urlopen(f"https://api.github.com/repos/{repo}/releases/{endpoint}", timeout=30) as response:
    assets = {asset["name"]: asset["browser_download_url"] for asset in json.load(response)["assets"]}
for name in names:
    url = assets.get(name, "")
    if not url.startswith(f"https://github.com/{repo}/releases/download/"):
        sys.exit(f"release asset missing: {name}")
    with urllib.request.urlopen(url, timeout=60) as response:
        with (pathlib.Path(destination) / name).open("wb") as file:
            shutil.copyfileobj(response, file)
PYTHON
fi

for asset in "${assets[@]}"; do
  digest=$(awk -v file="$asset" '$2 == file && NF == 2 {print $1}' "$dest/SHA256SUMS.txt")
  [[ "$digest" =~ ^[a-fA-F0-9]{64}$ ]] || { echo "Missing or ambiguous checksum for $asset" >&2; exit 1; }
  (cd "$dest" && printf '%s  %s\n' "$digest" "$asset" | sha256sum --check)
done
revision=$(cat "$dest/SOURCE_REVISION")
[[ "$revision" =~ ^[a-f0-9]{40}$ ]] || { echo "Invalid SOURCE_REVISION" >&2; exit 1; }
mkdir "$dest/source"
tar --extract --gzip --file "$dest/cloudroom-selfhost-ops.tar.gz" --directory "$dest/source" --no-same-owner
