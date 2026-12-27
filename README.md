# cloudroom-selfhost

Self-hosted control plane for [Cloudroom](https://github.com/davidondrej/cloudroom). Runs isolated per-thread LXD sandboxes backed by SpacetimeDB and exposes the web UI over Tailscale.

![Architecture](docs/architecture.svg)

## What's Inside

- **`crates/stdb-module`** — SpacetimeDB WebAssembly module (17 tables, scheduled loops, transactional state-machine reducers).
- **`crates/stdb-bridge`** — HTTP server implementing Cloudroom's `/api/desktop/*`, `/api/core/*`, and `/files/*` APIs, plus the loop outbox worker and harness credential injection.
- **`crates/lxc-driver`** — LXD Unix-socket client for copy-on-write sandbox cloning, loopback port proxies, and container lifecycle management.
- **`crates/protocol`** — Shared domain types and state machines used by both the SpacetimeDB module and the bridge.
- **`patches/gui-selfhost-bootstrap.patch`** — Small patch for upstream `davidondrej/cloudroom` `gui/` enabling local self-hosted bootstrap and headless Codex device-code login.
- **`plugin/`** — Optional Cloudroom plugin that mirrors local projects, threads, and events into SpacetimeDB.
- **`ops/`** — Host provisioning, LXD bridge/ACL setup, sandbox template builder, Tailscale proxy, read-only migration scripts, and release deployment.
- **`e2e/`** — End-to-end test suite across two LXD containers.

For component details, state machines, API flows, and network boundaries, see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Requirements

- Ubuntu 24.04 Linux host (or nested LXD container)
- LXD (`lxd init --minimal`, Unix socket only)
- [SpacetimeDB CLI](https://spacetimedb.com) (`spacetime`)
- Tailscale with MagicDNS and HTTPS certificates enabled
- Rust `>= 1.97` with `wasm32-unknown-unknown` (only if building from source; prebuilt binaries are attached to GitHub Releases)
- Node.js `>= 22.18` (only if hosting Cloudroom's web UI on the same machine)

## Quickstart

```bash
# 1. Configure isolated LXD bridge (10.244.0.1/24), ACL, and sandbox profile
sudo bash ops/setup-lxc-network.sh

# 2. Build the golden Ubuntu 24.04 sandbox template (fetches upstream cloudroom-core)
sudo bash ops/build-sandbox-template.sh

# 3. Build the bridge binary and SpacetimeDB WASM module
bash ops/build-all.sh

# 4. Install systemd services, publish the SpacetimeDB module, and configure Tailscale Serve
sudo bash ops/setup-host.sh --publish-stdb
```

To upgrade an existing `cloudroom-server` LXD container directly from a GitHub Release:

```bash
bash ops/deploy-server.sh --from-release latest
```

To check patch compatibility against upstream `davidondrej/cloudroom`:

```bash
bash ops/upstream-check.sh
```

See [docs/runbook.md](docs/runbook.md) for full provisioning, migration from existing Cloudroom machines, and verification steps.

## Optional UI Customizations

`main` tracks vanilla upstream `davidondrej/cloudroom` `gui/` with only the bootstrap patch. Optional interface changes live on the `ui-custom` branch as separate patches under `patches/ui/`:

```bash
git checkout ui-custom
bash ops/ui-patches.sh apply /path/to/cloudroom
bash ops/ui-patches.sh export /path/to/cloudroom 01-my-change
```

## License

[Apache-2.0](LICENSE)
