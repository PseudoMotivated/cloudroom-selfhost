# cloudroom-selfhost

Self-hosted control plane for [Cloudroom](https://github.com/davidondrej/cloudroom). Runs isolated per-thread LXD sandboxes backed by SpacetimeDB and exposes the web UI over Tailscale.

## Architecture

![Modularity standard: cohesive domain modules on the left, tangled monolith on the right](assets/modularity-good-bad.jpg)

Each crate, directory, and module owns one boundary with explicit types and no cross-layer shortcuts:

- **`crates/stdb-module`** — SpacetimeDB WebAssembly module (18 tables, scheduled loops, transactional state-machine reducers).
- **`crates/stdb-bridge`** — Stateless HTTP server implementing Cloudroom's `/api/desktop/*`, `/api/core/*`, `/files/*`, and `/api/stdb/*` APIs, fail-closed sandbox machine gate (`127.0.0.1:39889`), outbox/reaper/spare workers, and typed self-update state CLI.
- **`crates/lxc-driver`** — LXD Unix-socket client for copy-on-write sandbox cloning, loopback port proxies, and container lifecycle management.
- **`crates/protocol`** — Shared domain types and closed state machines compiled into both the WASM module and the bridge.
- **`infra/`** — Declarative Ansible playbooks (`host.yml`, `server.yml`, `release-manifest.yml`), systemd units, and templates for the outer `cloudroom-server` appliance, persistent `cloudroom-data` volume, and day-2 convergence.
- **`ops/`** — Lifecycle-grouped tooling: `ops/host/` (host bootstrap, self-update CLI/shim, Tailscale caller-proof proxy, action graph), `ops/sandbox/` (LXD bridge/ACL setup, template builder, harness installer), `ops/release/` (builds, release packaging/staging, upstream drift check, comment lint), and `ops/migrate/` (read-only SQLite migration and consolidation).
- **`patches/gui-selfhost-bootstrap.patch`** — Three-file patch for upstream `davidondrej/cloudroom` `gui/` enabling self-hosted bootstrap and headless Codex device-code login (`core/` has zero diff).
- **`plugin/`** — Cloudroom plugin mirroring local projects, threads, and events into SpacetimeDB and registering the native `lxd-sandbox` machine and server-access providers for running any built-in or custom ACP agent inside isolated LXD containers.
- **`isnad/`** — Append-only architecture decision register (`isnad/entries/`) and living index ([isnad/index/INDEX.md](isnad/index/INDEX.md)).
- **`e2e/`** — Black-box end-to-end test suites across real LXD containers.

## Install

Requires Ubuntu 24.04 x86-64 with Ansible Core and LXD 5.21+ initialized with a `btrfs` or `zfs` pool (`core.https_address` unset).

```bash
bash ops/host/bootstrap-host.sh --dry-run
bash ops/host/bootstrap-host.sh --release vX.Y.Z
```

Sign in to Tailscale inside the appliance once after install (with MagicDNS and HTTPS enabled on your tailnet):

```bash
lxc exec cloudroom-server -- tailscale up
lxc exec cloudroom-server -- systemctl enable --now cloudroom-tailscale-serve.service
```

## Day-2 Upgrades & Templates

Run inside `cloudroom-server` as the unprivileged service user (no `sudo` required):

```bash
cloudroom-self-update --plan vX.Y.Z          # preview Ansible drift (--check --diff)
cloudroom-self-update --apply vX.Y.Z         # converge services and promote release template
cloudroom-self-update --template main        # stage, canary-verify, and atomically promote template
cloudroom-self-update --template-rollback    # instant N-1 template pointer rollback
cloudroom-self-update --status               # inspect active template, last result, and log
```

Local installation overrides live in `/etc/cloudroom-selfhost/local.yml`.

## Custom ACP Agents & LXD Sandbox Machines

Any ACP-compatible CLI can run inside isolated LXD sandboxes without modifying upstream Cloudroom:

1. Declare agents under `cloudroom_acp_agents` in `/etc/cloudroom-selfhost/local.yml` (see `ops/sandbox/acp-recipes/muse.json` for the manifest schema supporting `npm`, `binary`, `tarball`, and `manifest` SHA-256-verified installers).
2. Converge the server (`infra/server.yml`) to render `/etc/cloudroom-selfhost/acp-agents.json` and merge entries into Cloudroom's `provider-acp` `customAgents` setting via `ops/host/sync-acp-agents.mjs` without overwriting user entries.
3. Point `ACP_AGENTS_MANIFEST="/etc/cloudroom-selfhost/acp-agents.json"` in `/etc/cloudroom-selfhost/self-update.conf` and run `cloudroom-self-update --template main` to bake declared ACP agents into immutable template generations.
4. Select the **LXD Sandbox** machine or environment provider (registered by `plugin/`). Each sandbox connects back exclusively through the per-machine bridge gate (`127.0.0.1:39889`, attached via an LXD `bind=instance` proxy device) with constant-time SHA-256 token verification and upstream `x-room-gate-auth: machine` isolation.

## Backup, Restore & Migration

`cloudroom-data` stores SpacetimeDB data and publishing identity, Cloudroom/GUI data, configuration, and Tailscale identity.

```bash
# Export durable volume off-host
lxc stop cloudroom-server --timeout 120
lxc storage volume export "$POOL" cloudroom-data cloudroom-data.tar.gz --volume-only
lxc start cloudroom-server

# Restore onto a replacement host
lxc storage volume import "$POOL" cloudroom-data.tar.gz
bash ops/host/bootstrap-host.sh --release vX.Y.Z -e "host_storage_pool=$POOL"
```

Read-only migration from existing Cloudroom machines:

```bash
node ops/migrate/migrate-pull-remote.mjs --db ~/.gui-cloudroom/cloudroom.db --out ./migrate-staging
python3 ops/migrate/migrate-merge-sqlite.py /var/lib/cloudroom-gui/cloudroom.db ./local-backup.db ./migrate-staging/remote-staging.db
bash ops/migrate/consolidate-to-stdb.sh --db /var/lib/cloudroom-gui/cloudroom.db --batch-size 50 --limit-events 500
```

## Security

- **SpacetimeDB**: loopback-only (`127.0.0.1:3000`, `IPAddressDeny=any`, `IPAddressAllow=localhost`).
- **LXD**: local Unix socket only (`core.https_address` unset).
- **Web exposure**: private tailnet HTTPS via `tailnet-gui-proxy` + `tailscale serve` (never `tailscale funnel`).
- **Privileged updates**: allowlisted `cloudroom-selfupdate.path -> cloudroom-selfupdate.service` reading validated requests from `/var/lib/cloudroom-selfupdate/inbox/spec.json`.
- **Sandboxes**: unprivileged LXD containers behind `cloudroom-sandbox-acl` blocking lateral traffic, RFC1918, link-local, and Tailscale CGNAT.

Report security vulnerabilities privately via [GitHub Security Advisories](https://github.com/PseudoMotivated/cloudroom-selfhost/security/advisories/new) instead of opening a public issue.

## Testing & Verification

**All tests except E2E black-box tests are banned.** Do not add unit tests, mock-driver tests, or smoke tests.

Verify changes using the real LXD black-box E2E suites and static checks:

```bash
bash e2e/run-lxd-blackbox-e2e.sh
bash e2e/run-appliance-blackbox-e2e.sh ./dist <outer-lxd-pool>
bash ops/release/upstream-check.sh
python3 ops/release/comment-lint.py --check
python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human
```

## Optional UI Customizations

`main` tracks vanilla upstream `davidondrej/cloudroom` `gui/` with only `patches/gui-selfhost-bootstrap.patch`. Optional UI patches live on the `ui-custom` branch under `patches/ui/`:

```bash
git checkout ui-custom
bash ops/release/ui-patches.sh apply /path/to/cloudroom
bash ops/release/ui-patches.sh export /path/to/cloudroom 01-my-change
```

## Architecture Decisions

All architecture decision records live in the append-only `isnad` register: see [isnad/index/INDEX.md](isnad/index/INDEX.md).

## License

[Apache-2.0](LICENSE)
