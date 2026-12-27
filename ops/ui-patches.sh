#!/usr/bin/env bash
# Manage optional Cloudroom GUI UI patches on the `ui-custom` branch.
# Keeps custom UI edits cleanly decoupled from `patches/gui-selfhost-bootstrap.patch`
# and upstream `davidondrej/cloudroom`.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BOOTSTRAP_PATCH="$REPO_ROOT/patches/gui-selfhost-bootstrap.patch"
UI_DIR="$REPO_ROOT/patches/ui"

usage() {
  cat <<'USAGE'
Usage: ui-patches.sh <command> <upstream-cloudroom-dir> [args...]

Commands:
  apply <cloudroom-dir>                   Apply bootstrap patch + all patches/ui/*.patch (--3way)
  check <cloudroom-dir> [ref]             Dry-run verify bootstrap + all patches/ui/*.patch (default ref: HEAD)
  export <cloudroom-dir> <name> [ref]     Export gui/ diff (excluding bootstrap files) to patches/ui/<name>.patch
USAGE
}

fail() { echo "ui-patches error: $*" >&2; exit 1; }

CMD=${1:-}
UP_DIR=${2:-}
[ -n "$CMD" ] && [ -n "$UP_DIR" ] || { usage; exit 1; }
[ -d "$UP_DIR/gui" ] || fail "missing gui/ inside: $UP_DIR"
shift 2

case "$CMD" in
  apply)
    echo "Applying bootstrap patch..."
    git -C "$UP_DIR" apply --3way "$BOOTSTRAP_PATCH"
    shopt -s nullglob
    patches=("$UI_DIR"/*.patch)
    shopt -u nullglob
    if [ "${#patches[@]}" -eq 0 ]; then
      echo "No optional UI patches in $UI_DIR yet."
      exit 0
    fi
    for p in "${patches[@]}"; do
      echo "Applying UI patch $(basename "$p")..."
      git -C "$UP_DIR" apply --3way "$p"
    done
    echo "Applied ${#patches[@]} optional UI patch(es)."
    ;;

  check)
    REF=${1:-HEAD}
    exec bash "$REPO_ROOT/ops/upstream-check.sh" --upstream-dir "$UP_DIR" --ref "$REF"
    ;;

  export)
    NAME=${1:-}
    REF=${2:-HEAD}
    [ -n "$NAME" ] || fail "export requires <name> (e.g. 01-compact-sidebar)"
    mkdir -p "$UI_DIR"
    OUT="$UI_DIR/${NAME%.patch}.patch"
    # Exclude the 4 files managed by patches/gui-selfhost-bootstrap.patch
    git -C "$UP_DIR" diff "$REF" -- \
      gui/ \
      ":!gui/apps/server/src/services/cloudroom/account-auth.ts" \
      ":!gui/apps/server/src/services/cloudroom/account.ts" \
      ":!gui/apps/server/src/services/cloudroom/commands.ts" \
      ":!gui/apps/server/src/services/cloudroom/delivery.ts" \
      > "$OUT"
    if [ ! -s "$OUT" ]; then
      rm -f "$OUT"
      fail "no UI changes found in $UP_DIR/gui against $REF"
    fi
    echo "Exported $(wc -l < "$OUT") lines to $OUT"
    ;;

  *)
    usage
    fail "unknown command: $CMD"
    ;;
esac
