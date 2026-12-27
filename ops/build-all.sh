#!/usr/bin/env bash
# Build self-hosted Cloudroom artifacts:
#   - target/release/cloudroom-stdb-bridge
#   - target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm
#   - Optional: --upstream-dir PATH with --with-core and/or --with-gui
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
UPSTREAM_DIR=""
WITH_CORE=0
WITH_GUI=0
RUST_TOOLCHAIN=""

usage() {
  cat <<'EOF'
Usage: build-all.sh [options]

Options:
  --upstream-dir PATH        Path to davidondrej/cloudroom checkout (for --with-core / --with-gui)
  --with-core                Also build <upstream-dir>/core/target/release/cloudroom
  --with-gui                 Also build headless Linux <upstream-dir>/gui/apps/{server,app} (no Electron)
  --rust-toolchain NAME      Force rustup toolchain (auto-selects >= 1.97 if installed)
  -h, --help                 Show this help
EOF
}

fail() { echo "build-all failed: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --upstream-dir) UPSTREAM_DIR=${2:-}; shift 2 ;;
    --with-core) WITH_CORE=1; shift ;;
    --with-gui) WITH_GUI=1; shift ;;
    --rust-toolchain) RUST_TOOLCHAIN=${2:-}; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
done

# Optional command wrapper (e.g. nice/ionice/systemd-run) via BUILD_WRAPPER env var.
run_build() {
  if [ -n "${BUILD_WRAPPER:-}" ]; then
    # shellcheck disable=SC2086
    $BUILD_WRAPPER "$@"
  else
    "$@"
  fi
}

pick_cargo() {
  if [ -n "$RUST_TOOLCHAIN" ]; then
    echo "rustup run $RUST_TOOLCHAIN cargo"
    return 0
  fi
  local cur_minor
  cur_minor=$(rustc --version 2>/dev/null | sed -n 's/^rustc 1\.\([0-9]*\)\..*/\1/p' || echo 0)
  if [ "${cur_minor:-0}" -ge 97 ]; then
    echo "cargo"
    return 0
  fi
  if command -v rustup >/dev/null 2>&1; then
    local tc
    tc=$(rustup toolchain list | awk '{print $1}' | grep -E '^1\.(9[7-9]|[1-9][0-9]{2})\.' | sort -V | tail -n 1 || true)
    if [ -n "$tc" ]; then
      echo "rustup run $tc cargo"
      return 0
    fi
  fi
  fail "spacetimedb 2.19 requires rustc >= 1.97 (install via rustup or pass --rust-toolchain)"
}

read -r -a CARGO_CMD <<< "$(pick_cargo)"
echo "Using Cargo command: ${CARGO_CMD[*]}"

echo "=== 1/2 Building cloudroom-stdb-bridge (release) ==="
(cd "$REPO_ROOT" && run_build "${CARGO_CMD[@]}" build --locked --release -p cloudroom-stdb-bridge --bin cloudroom-stdb-bridge)

echo "=== 2/2 Building cloudroom-stdb-module (wasm32-unknown-unknown release) ==="
(cd "$REPO_ROOT" && run_build "${CARGO_CMD[@]}" build --locked --release -p cloudroom-stdb-module --target wasm32-unknown-unknown)

if [ "$WITH_CORE" = 1 ]; then
  [ -n "$UPSTREAM_DIR" ] && [ -d "$UPSTREAM_DIR/core" ] || fail "--with-core requires --upstream-dir pointing to davidondrej/cloudroom"
  echo "=== Building upstream core/ (release) ==="
  (cd "$UPSTREAM_DIR/core" && run_build "${CARGO_CMD[@]}" build --locked --release --jobs 2)
fi

if [ "$WITH_GUI" = 1 ]; then
  [ -n "$UPSTREAM_DIR" ] && [ -d "$UPSTREAM_DIR/gui" ] || fail "--with-gui requires --upstream-dir pointing to davidondrej/cloudroom"
  command -v pnpm >/dev/null 2>&1 || fail "pnpm is required for --with-gui"
  echo "=== Building headless upstream GUI server + web app (no Electron) ==="
  (
    cd "$UPSTREAM_DIR/gui"
    run_build pnpm install --frozen-lockfile
    run_build pnpm exec turbo run build \
      --filter=@cloudroom/bundled-plugins \
      --filter=@cloudroom/plugin-sdk \
      --filter=@cloudroom/app \
      --filter=@cloudroom/server \
      --filter=@cloudroom/host-daemon \
      --concurrency=2
  )
fi

echo ""
echo "Build artifacts ready:"
ls -lh \
  "$REPO_ROOT/target/release/cloudroom-stdb-bridge" \
  "$REPO_ROOT/target/wasm32-unknown-unknown/release/cloudroom_stdb_module.wasm"
