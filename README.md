# cloudroom-selfhost

Self-hosted control plane for [Cloudroom](https://github.com/davidondrej/cloudroom): **unlimited CoW LXD sandboxes**, **SpacetimeDB** as the single source of truth, a **pure-Rust HTTP bridge**, and private **Tailscale Serve** web access — with **zero Docker** and **zero `cloudroom.dev` dependency**.

![Self-Hosted Cloudroom Architecture](docs/architecture.svg)

## Why This Exists

Upstream `davidondrej/cloudroom` open-sources `gui/` and single-VPS `core/`, while its hosted multi-sandbox control plane (`cloudroom.dev`) is closed source. `cloudroom-selfhost` implements the full control-plane protocol locally on your own Linux box:

- **SpacetimeDB (`crates/stdb-module`)** — 17 tables + transactional reducers with explicit state machines (`New → Awake → Asleep → Archived`) where invalid states are unrepresentable at compile time.
- **Pure-Rust Bridge (`crates/stdb-bridge`)** — Axum server implementing `/api/desktop/*`, `/api/core/*`, `/files/*`, and `/api/stdb/*`, plus outbox retries, cross-sandbox relay, scheduled loops, and harness login injection.
- **Pure-Rust LXD Driver (`crates/lxc-driver`)** — talks directly to the local LXD Unix socket (`core.https_address` closed) to clone the golden `cloudroom-sandbox` template via copy-on-write, configure `bind=instance` callbacks, and manage container lifecycles.
- **Minimal Upstream Diff** — **0 lines changed** in `core/` and a **4-file (`+134/-4`) patch** in `patches/gui-selfhost-bootstrap.patch` for zero-click self-hosted bootstrap and headless Codex Device Code auth.
- **Official Harness Flows Only** — Antigravity runs upstream `agy acp --login --disable-telemetry`; Codex runs OpenAI's official Device Code flow (`https://auth.openai.com/codex/device`); Claude uses standard OAuth/API key injection.

## Repository Layout

- `crates/protocol/` — Shared domain types and compile-time state machines
- `crates/stdb-module/` — SpacetimeDB 2.19 WASM module (`cloudroom_stdb_module.wasm`)
- `crates/lxc-driver/` — Pure-Rust LXD Unix-socket sandbox driver
- `crates/stdb-bridge/` — Pure-Rust control-plane HTTP server (`cloudroom-stdb-bridge`)
- `plugin/` — Zero-invasive Cloudroom plugin mirroring live GUI state to SpacetimeDB
- `patches/gui-selfhost-bootstrap.patch` — Minimal upstream `gui/` bootstrap patch (auto-checked daily against `davidondrej/cloudroom`)
- `ops/` — Host & LXD network setup, golden sandbox builder, systemd units, Tailnet caller-proof proxy, consolidation, read-only multi-machine migration, and 1-command deploy
- `e2e/` — Pure blackbox LXD-to-LXD E2E suite (real containers, real `cloudroom-core`, real SpacetimeDB)
- `docs/runbook.md` — Full Ubuntu 24.04 provisioning and security verification runbook

## Quickstart

```bash
# 1. Create isolated LXD bridge (10.244.0.1/24), ACL, and sandbox profile
sudo bash ops/setup-lxc-network.sh

# 2. Build the golden Ubuntu 24.04 CoW sandbox template (downloads official upstream Core release)
sudo bash ops/build-sandbox-template.sh

# 3. Build Rust bridge + SpacetimeDB WASM module (or grab prebuilt binaries from GitHub Releases)
bash ops/build-all.sh

# 4. Provision hardened systemd units (SpacetimeDB loopback-only, bridge, GUI, Tailscale Serve)
sudo bash ops/setup-host.sh --publish-stdb
```

Upgrading a running `cloudroom-server` LXD container from a tagged GitHub Release (no local Rust toolchain required):

```bash
bash ops/deploy-server.sh --from-release latest
```

Check upstream compatibility against `davidondrej/cloudroom` at any time:

```bash
bash ops/upstream-check.sh
```

See [docs/runbook.md](docs/runbook.md) for the complete host setup, read-only thread migration from existing Cloudroom machines, and LXD blackbox E2E instructions.

## Optional Custom UI Edits (`ui-custom` Branch)

`main` intentionally contains **zero UI opinions** so anyone can adopt the self-hosted control plane on top of vanilla upstream `davidondrej/cloudroom`.

Personal interface customizations live on the optional **`ui-custom`** branch as clean, stackable git patches under `patches/ui/` managed by `ops/ui-patches.sh` (automatically verified against upstream `davidondrej/cloudroom` by CI):

```bash
git checkout ui-custom
bash ops/ui-patches.sh apply /path/to/upstream-cloudroom   # applies bootstrap + optional UI patches
bash ops/ui-patches.sh export /path/to/upstream-cloudroom my-tweak
```

## Security Invariants

- **Zero Docker** anywhere in the stack.
- **SpacetimeDB loopback-only** (`127.0.0.1:3000`, systemd `IPAddressDeny=any` + `IPAddressAllow=localhost`).
- **Unix-socket-only LXD** (`core.https_address` unset; `:8443` closed).
- **Private Tailnet only** (`tailscale serve --bg`, never `tailscale funnel`, gated by `Tailscale-User-Login` caller-proof proxy).
- **Strict sandbox ACLs** — sandboxes cannot talk to each other, RFC1918 LAN hosts, Tailscale CGNAT (`100.64.0.0/10`), or any host port other than DNS (`53`) and bridge callback (`9860`).

## License

[Apache-2.0](LICENSE) (matching upstream `davidondrej/cloudroom`).
