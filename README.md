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
- **`infra/`** — Declarative Ansible playbooks (`host.yml`, `server.yml`, `release-manifest.yml`) for outer `cloudroom-server` container + persistent volume bootstrap and day-2 server convergence.
- **`ops/`** — Host bootstrap wrapper, LXD bridge/ACL setup, sandbox template builder, atomic self-update (`--template`, `--plan`, `--apply`), Tailscale proxy, read-only migration scripts, and release packaging.
- **`e2e/`** — End-to-end test suite across two LXD containers.

For component details, state machines, API flows, and network boundaries, see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Install

Use an Ubuntu 24.04 x86-64 host with Ansible Core and LXD 5.21 or newer. Initialize LXD with a btrfs or ZFS pool. The release includes the bridge, SpacetimeDB, and patched GUI.

```bash
bash ops/bootstrap-host.sh --dry-run
bash ops/bootstrap-host.sh --release vX.Y.Z
```

On the server, use `cloudroom-self-update --plan vX.Y.Z` to preview a release and `cloudroom-self-update --apply vX.Y.Z` to install it. See the runbook for Tailnet sign-in and volume recovery.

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

## Contributing & Security

See [CONTRIBUTING.md](CONTRIBUTING.md) for local verification and pull request guidelines, and [SECURITY.md](SECURITY.md) for trust boundaries and vulnerability reporting.

## License

[Apache-2.0](LICENSE)
