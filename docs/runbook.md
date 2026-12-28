# Self-Hosted Cloudroom Runbook

Runbook for provisioning an Ubuntu 24.04 host (or dedicated unprivileged LXD server container) with SpacetimeDB, `cloudroom-stdb-bridge`, LXD (Unix socket only), and private Tailscale Serve HTTPS access.

## Architecture Overview

```text
Tailnet (HTTPS via tailscale serve)
  └── cloudroom-tailnet-proxy (127.0.0.1:39887, caller-proof HTTP/WS proxy)
        └── cloudroom-gui.service (127.0.0.1:39886, upstream Cloudroom GUI)
              └── cloudroom-control-plane.service (/usr/local/bin/cloudroom-stdb-bridge)
                    ├── SpacetimeDB (127.0.0.1:3000, db=cloudroom, loopback only)
                    ├── LXD Unix socket (core.https_address unset)
                    └── CoW Sandboxes on cloudroom-br0 (10.244.0.1/24, ACL-isolated)
                          └── Core callbacks -> http://127.0.0.1:9860/api/core (via LXD bind=instance proxy)
```

## Security Boundaries

- **SpacetimeDB loopback-only**: `spacetimedb.service` binds to `127.0.0.1:3000` with `IPAddressDeny=any` / `IPAddressAllow=localhost`. Do not expose `:3000` on LAN, WAN, tailnet, or `cloudroom-br0`.
- **Unix-socket-only LXD**: keep `core.https_address` unset so LXD is not exposed over TCP.
- **Private tailnet access**: use `tailscale serve --bg` (not `tailscale funnel`).
- **Sandbox isolation**: `cloudroom-br0` (`10.244.0.1/24`) + `cloudroom-sandbox-acl` block container-to-container traffic, RFC1918 LAN ranges, link-local, Tailscale CGNAT (`100.64.0.0/10`), and every host gateway port except DNS (`53`) and control-plane callbacks (`9860`).
- **Telemetry off**: `CLOUDROOM_TELEMETRY=false`, `ROOM_TELEMETRY=false`, `DO_NOT_TRACK=1`.

---

## Appliance install

The outer host needs LXD 5.21 or newer, subordinate UID/GID mappings, and a btrfs or ZFS pool. Install Ansible Core on the outer host. The bootstrap stages a verified release bundle, creates an unprivileged nested LXD instance, and attaches `cloudroom-data` before starting it.

```bash
bash ops/bootstrap-host.sh --dry-run
bash ops/bootstrap-host.sh --release vX.Y.Z
```

Inside the appliance, Ansible configures nested LXD, the sandbox ACL and profile, service accounts, and systemd. It starts SpacetimeDB, publishes the WASM module, verifies the bridge and GUI, then the updater promotes a template through a fresh canary.

Sign in to Tailscale once after installation. Enable MagicDNS and HTTPS for the tailnet.

```bash
lxc exec cloudroom-server -- tailscale up
lxc exec cloudroom-server -- systemctl enable --now cloudroom-tailscale-serve.service
```

## Day-2 releases and templates

Run these commands inside the appliance as the Cloudroom service account or an administrator.

```bash
cloudroom-self-update --plan vX.Y.Z
cloudroom-self-update --apply vX.Y.Z
cloudroom-self-update --status
```

Both release operations consume the same checksum-verified bundle as bootstrap. The plan runs Ansible in check and diff mode. Apply converges durable services, then promotes the release's pinned Core template if needed. Local overrides live in `/etc/cloudroom-selfhost/local.yml`. Release convergence preserves existing credentials.

```bash
cloudroom-self-update --template COMMIT_SHA --core-version X.Y.Z
cloudroom-self-update --template-rollback
```

The sandbox template installs the 16 native harnesses registered by upstream Core. The canary checks the complete harness set and runs Codex's model discovery before promotion. New sandboxes clone the promoted template. Existing sandboxes keep their own filesystems and installed versions.

Harnesses use their native sign-in or provider API keys. The bridge restores the portable file-based logins sent by the desktop app. OpenClaw's hosted credential database import and Oh My Pi's hosted credential export import are outside the self-hosted bridge. Use native sign-in or Cloud environment keys for those adapters.

Template promotion requires an active Core systemd service, a ready Core `/v1/health`, a working bridge callback, and passwordless sandbox agent sudo. The updater deletes the canary before publishing the new pointer. A failed candidate leaves the active generation in service. Rollback swaps the two recorded generations. Running sandboxes retain their workspaces.

## Replacement and off-host backup

The `cloudroom-data` volume contains SpacetimeDB data and its publishing identity, Cloudroom and GUI data, configuration, and Tailscale identity. Keep backup files private. Sandbox filesystems live in the appliance's nested LXD pool. Restore recovers durable thread history and builds a fresh template.

For a consistent backup, stop the appliance before exporting the data volume. Set `POOL` to the outer LXD storage pool.

```bash
lxc stop cloudroom-server --timeout 120
lxc storage volume export "$POOL" cloudroom-data cloudroom-data.tar.gz --volume-only
lxc start cloudroom-server
```

Copy the export off-host. On the replacement host, import it into the target pool and bootstrap the release against the restored volume.

```bash
lxc storage volume import "$POOL" cloudroom-data.tar.gz
bash ops/bootstrap-host.sh --release vX.Y.Z -e "host_storage_pool=$POOL"
```

For replacement on the same host, stop the old appliance and detach its data device before attaching the existing volume to a new container. Keep the old appliance until the replacement verifies. Run only one appliance with a restored Tailscale identity.

## Existing installations

A standalone installation can keep its current layout and run `infra/server.yml` to install the updater and converge the nested LXD configuration. Install a bridge binary from the same revision first. If you attach a volume to an existing server, stop its services and move the durable directories into the matching volume paths before bootstrapping. The playbook rejects existing paths that would hide the old data.

---

## Provisioning Steps (Manual / Standalone Host)

### 1. Create isolated LXD bridge, ACL, and profile

```bash
sudo bash ops/setup-lxc-network.sh
```

Dry-run first with `--dry-run`. Defaults:
- Bridge: `cloudroom-br0` (`10.244.0.1/24`, IPv4 NAT, IPv6 disabled)
- ACL: `cloudroom-sandbox-acl`
- Profile: `cloudroom-sandbox` (`security.privileged=false`, `security.nesting=true`, `limits.memory=8GiB`, `limits.cpu=4`, `limits.processes=8192`)

### 2. Build the golden template container

```bash
# Downloads latest upstream davidondrej/cloudroom core-v release with SHA-256 verification:
sudo bash ops/build-sandbox-template.sh

# Optional NVIDIA GPU CUDA userspace passthrough:
sudo bash ops/build-sandbox-template.sh --gpu
```

### 3. Build or download control-plane artifacts & configure host services

```bash
# Build locally (requires rustc >= 1.97 + wasm32-unknown-unknown target):
bash ops/build-all.sh

# Provision systemd services + publish SpacetimeDB module:
sudo bash ops/setup-host.sh --publish-stdb
```

To upgrade an existing `cloudroom-server` LXD container directly from a GitHub Release without compiling Rust locally:

```bash
bash ops/deploy-server.sh --from-release latest
```

### 4. Apply minimal bootstrap patch to upstream Cloudroom GUI (optional web UI)

```bash
git clone https://github.com/davidondrej/cloudroom.git /opt/cloudroom-upstream
git -C /opt/cloudroom-upstream apply /path/to/cloudroom-selfhost/patches/gui-selfhost-bootstrap.patch
```

Only 4 files (`+134/-4` lines) are touched in `gui/`; `core/` has **0 diff** against upstream.

---

## Read-Only Migration From Existing Cloudroom Machines

Copy all threads, projects, environments, and events from your existing online Cloudroom machines without modifying or deleting anything at the source:

```bash
# 1. Export all online machines read-only via Connect into ./migrate-staging/remote-staging.db
node ops/migrate-pull-remote.mjs --db ~/.gui-cloudroom/cloudroom.db --out ./migrate-staging

# 2. Take a consistent read-only SQLite backup of your local machine DB, then merge into target DB:
python3 ops/migrate-merge-sqlite.py /var/lib/cloudroom-gui/cloudroom.db ./local-backup.db ./migrate-staging/remote-staging.db

# 3. Consolidate into SpacetimeDB:
bash ops/consolidate-to-stdb.sh --db /var/lib/cloudroom-gui/cloudroom.db --batch-size 50 --limit-events 500
```

---

## End-to-End Verification

Run the LXD end-to-end test suite across two LXD containers (`cr-e2e-server` and `cr-e2e-client`):

```bash
bash e2e/run-lxd-blackbox-e2e.sh
```

Covers bootstrap auth, CoW LXD sandbox wake/resume/archive/delete, real `cloudroom-core` session execution, cross-sandbox relay, SpacetimeDB scheduled loops, Phase-2A SQLite consolidation, and in-place WASM republish + restart durability.
