#!/usr/bin/env bash
# Install the CLI adapters from Cloudroom's public core and desktop sources.
# Run during the image build, before granting the disposable agent account sudo.
set -euo pipefail

agent_home=$(getent passwd cloudroom-agent | cut -d: -f6)
agent_bin=$agent_home/.local/bin
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

download() {
  local url=$1 digest=$2 destination=$3
  curl -fsSL --proto '=https' --proto-redir '=https' --retry 3 --max-time 180 "$url" -o "$destination"
  if [ "${#digest}" -eq 128 ]; then
    printf '%s  %s\n' "$digest" "$destination" | sha512sum -c
  else
    printf '%s  %s\n' "$digest" "$destination" | sha256sum -c
  fi
}

as_agent() (
  cd "$agent_home"
  runuser -u cloudroom-agent -- env HOME="$agent_home" PATH="$agent_bin:/usr/local/bin:/usr/bin:/bin" "$@"
)

vendor_setup() {
  local name=$1 url=$2 digest=$3
  shift 3
  download "$url" "$digest" "$stage/$name"
  install -m 755 "$stage/$name" "$agent_bin/.install-$name"
  as_agent "$@" "$agent_bin/.install-$name" </dev/null
  rm -- "$agent_bin/.install-$name"
}

case $(uname -m) in
  x86_64)
    arch=x86_64 npm_arch=x64 agy_arch=x64 agy_platform=x64
    agy_sha=ec5844c3130cd78b9ccdb10ec9bf6f6ec960933b4cc3efe7c23c6a80b4635591d2a4b3cc9d8e25c5afe0b60adddca3452cbea67112bade42f09240ad5e1d3272
    cursor_sha=a3e30342107d18925ec8f0caaddfdaea187ea05b7d8498259c34e3bbb5635094
    fx_sha=60aed37d851e524c262187e4b7a3403ed6a85581f0dbf735a1f71b01467a22b1
    droid_sha=0569455d2a6b0a9f163f6f56d770860fa1187b2407c44d02f13695c80f64710c
    devin_sha=1edcb419fd3b1327624c2458d7d08db653a7619a6b57831076a7fe6c89f3589d
    kimi_sha=a676204f7804ed5dae87652a9d66f578e0718d5026c9cb1bfa32b9a5eace4208
    omp_sha=22128f20eaf1b28b6970877548485120ce33061d40ef842622f4d532785d0b4e
    uv_sha=f68d291c75783122dad58ab77def0e13f3233f358731db5d6d7e8715603b928f
    ;;
  aarch64)
    arch=aarch64 npm_arch=arm64 agy_arch=arm64 agy_platform=arm
    agy_sha=4ccca64dd7eb8aafcc0513350f4d7f3b46c71c2a71751eca329a0c492b4c59fe627d9e741786dcba0fb02c70143747392eb1380573ce0629690868afee409265
    cursor_sha=9e4036633c7f34754a335156876a5bd257c97387e8f2de39277205ecbaaa004d
    fx_sha=4577b9ee7bdd052a4ff77301b7205ddf39fad1ad7060a1535e9a9b18ef015bfa
    droid_sha=429b07a924c6d05b56c03c921d11474415c64dfed84b5dd2a374f6088607f48b
    devin_sha=b21fd1d1fb0f00bdc05adb81cd9e0ef535e96ae35ca8a3f7ade008b7391b400f
    kimi_sha=9e06eea96273600aed485b1f0bedda95b7084db4f22cf28614fe20138933507a
    omp_sha=e5138fbdd53e5c2a2111fe041ee80d3ab764aa31f79322c5c3f5caf97c2cc933
    uv_sha=4bb69cf95ed13f23713bb7bc09f241896ea0c75b7c557e615a20604b82f9c403
    ;;
  *) echo "Unsupported harness architecture: $(uname -m)" >&2; exit 1 ;;
esac

install -d -m 700 -o cloudroom-agent -g cloudroom-agent \
  "$agent_home/.local" "$agent_home/.local/share" "$agent_bin" "$agent_home/.config"
opencode_package=opencode-linux-$npm_arch
if [ "$arch" = x86_64 ] && ! grep -qi avx2 /proc/cpuinfo; then
  opencode_package+=-baseline
fi
npm install --global --prefix /usr/local --registry=https://registry.npmjs.org \
  --cache "$stage/npm" --ignore-scripts --no-audit --no-fund \
  @openai/codex@0.180.0 @earendil-works/pi-coding-agent@1.0.0 \
  "@anthropic-ai/claude-code-linux-$npm_arch@2.1.281" \
  "$opencode_package@1.18.34" @deepseek-ai/dsh@0.4.0-rc.1
ln -sfn "/usr/local/lib/node_modules/@anthropic-ai/claude-code-linux-$npm_arch/claude" /usr/local/bin/claude
ln -sfn "/usr/local/lib/node_modules/$opencode_package/bin/opencode" /usr/local/bin/opencode
rm -rf -- "$stage/npm"
as_agent npm install --global --prefix "$agent_home/.local" --registry=https://registry.npmjs.org \
  --no-audit --no-fund openclaw@2026.10.3
rm -rf -- "$agent_home/.npm"

cursor=/usr/local/lib/cloudroom/cursor
install -d "$cursor"
download "https://downloads.cursor.com/lab/2026.12.23-045d656/linux/$npm_arch/agent-cli-package.tar.gz" "$cursor_sha" "$stage/cursor.tgz"
tar --no-same-owner --strip-components=1 -xzf "$stage/cursor.tgz" -C "$cursor"
ln -sfn "$cursor/cursor-agent" /usr/local/bin/cursor-agent

download "https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.4-4620199824064512/linux-$agy_platform/cli_linux_$agy_arch.tar.gz" "$agy_sha" "$stage/agy.tgz"
tar -xzf "$stage/agy.tgz" -C "$stage" antigravity
install -m 755 "$stage/antigravity" /usr/local/bin/agy

download "https://releases.fx.sh/v0.0.21/fx-linux-$arch.tar.gz" "$fx_sha" "$stage/fx.tgz"
tar -xzf "$stage/fx.tgz" -C "$stage" fx
install -m 755 "$stage/fx" /usr/local/bin/fx

if [ "$arch" = x86_64 ] && ! grep -qi avx2 /proc/cpuinfo; then
  download https://downloads.factory.ai/factory-cli/releases/1.42.0/linux/x64-baseline/droid \
    73ad2e4eede34ac07c00be9f1b57d8aab29b629aa30ff49caaa85f6ca0d3e0e8 "$stage/droid"
else
  download "https://downloads.factory.ai/factory-cli/releases/1.42.0/droid-linux-$arch.tar.gz" "$droid_sha" "$stage/droid.tgz"
  tar -xzf "$stage/droid.tgz" -C "$stage" droid
fi
install -m 755 "$stage/droid" /usr/local/bin/droid

download "https://github.com/MoonshotAI/kimi-cli/releases/download/1.52.0/kimi-1.52.0-$arch-unknown-linux-gnu.tar.gz" "$kimi_sha" "$stage/kimi.tgz"
mkdir "$stage/kimi"
tar --no-same-owner -xzf "$stage/kimi.tgz" -C "$stage/kimi"
kimi=$(find "$stage/kimi" -type f -name kimi -print -quit)
test -n "$kimi"
install -m 755 "$kimi" /usr/local/bin/kimi

download "https://github.com/can1357/oh-my-pi/releases/download/v19.8.15/omp-linux-$npm_arch" "$omp_sha" "$stage/omp"
install -m 755 "$stage/omp" /usr/local/bin/omp

devin=/usr/local/lib/cloudroom/devin
install -d "$devin"
download "https://static.devin.ai/cli/3000.18.13/devin-3000.18.13-$arch-unknown-linux.tar.gz" "$devin_sha" "$stage/devin.tgz"
tar --no-same-owner -xzf "$stage/devin.tgz" -C "$devin"
ln -sfn "$devin/bin/devin" /usr/local/bin/devin

download "https://github.com/astral-sh/uv/releases/download/0.13.5/uv-$arch-unknown-linux-gnu.tar.gz" "$uv_sha" "$stage/uv.tgz"
tar --no-same-owner --strip-components=1 -xzf "$stage/uv.tgz" -C "$stage" --wildcards '*/uv'
install -m 755 "$stage/uv" /usr/local/bin/uv

hermes_commit=a6d60eda2aa6d0bf59189a79647ca8e35600a141
download "https://raw.githubusercontent.com/NousResearch/hermes-agent/$hermes_commit/scripts/install.sh" \
  8d965a522cc93defb2690c3928591fb0a2a8b85e8ed727efe385cf868a89068a "$stage/hermes"
install -m 755 "$stage/hermes" "$agent_bin/.install-hermes"
as_agent bash "$agent_bin/.install-hermes" --non-interactive --skip-browser --skip-computer-use --commit "$hermes_commit" </dev/null
rm -- "$agent_bin/.install-hermes"

a0_base=https://raw.githubusercontent.com/agent0ai/a0-connector/v2.17
vendor_setup a0 "$a0_base/install.sh" 017f4a9c3867409898561699526d8047a4255f32ebf21217bf24bf18160f1ea6 \
  env "A0_PACKAGE_SPEC=a0 @ https://github.com/agent0ai/a0-connector/archive/refs/tags/v2.17.zip" \
  "A0_RUNTIME_CONSTRAINTS=$a0_base/constraints/a0-runtime.txt" "A0_BUILD_CONSTRAINTS=$a0_base/constraints/a0-build.txt" sh
vendor_setup a0lite https://raw.githubusercontent.com/agent0ai/a0lite/v0.21.0/install.sh \
  1b7012d600eb0277227c421ebb3ad9ef3a113d5facb8a831bcfb89e3385bb56a env A0LITE_VERSION=0.21.0 sh
rm -rf -- "$agent_home/.cache/uv"

# These paths and homes are the discovery contract in upstream core/src/config.rs.
while read -r executable home; do
  as_agent sh -c 'command -v "$1" >/dev/null' sh "$executable" ||
    { echo "Harness binary is missing: $executable" >&2; exit 1; }
  install -d -m 700 -o cloudroom-agent -g cloudroom-agent "$agent_home/$home"
done <<'HARNESSES'
codex .codex
pi .pi/agent
claude .claude
cursor-agent .cursor
fx .fx
opencode .local/share/opencode
hermes .hermes
devin .local/share/devin
droid .factory
kimi .kimi-code
agy .gemini/antigravity-cli
openclaw .openclaw
a0 .agent-zero
omp .omp/agent
dsh .dsh
a0lite .a0lite
HARNESSES

cat > /etc/cloudroom/harnesses.env <<ENV
CLOUDROOM_CODEX_BINARY=/usr/local/bin/codex
CLOUDROOM_CODEX_HOME=$agent_home/.codex
CLOUDROOM_CODEX_MODEL=gpt-5.4
CLOUDROOM_PI_BINARY=/usr/local/bin/pi
CLOUDROOM_PI_HOME=$agent_home/.pi/agent
CLOUDROOM_PI_MODEL=gpt-6-astra
CLOUDROOM_PI_PROVIDER=openai-codex
ENV
chown root:cloudroom /etc/cloudroom/harnesses.env
chmod 640 /etc/cloudroom/harnesses.env
