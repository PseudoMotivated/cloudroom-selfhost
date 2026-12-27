# Self-Hosted Cloudroom Runbook (Zero Docker, SpacetimeDB + Rust Bridge + LXD)

Runbook for provisioning an Ubuntu 24.04 host (or dedicated unprivileged LXD server container) with **SpacetimeDB**, the pure-Rust **`cloudroom-stdb-bridge`** control plane, **LXD** (Unix socket only), and private **Tailscale Serve** HTTPS access.

## Architecture Overview

```text
Tailnet (HTTPS via tailscale serve)
  └── cloudroom-tailnet-proxy (127.0.0.1:39887, caller-proof HTTP/WS proxy)
        └── cloudroom-gui.service (127.0.0.1:39886, upstream Cloudroom GUI)
              └── cloudroom-control-plane.service (/usr/local/bin/cloudroom-stdb-bridge, pure Rust)
                    ├── SpacetimeDB (127.0.0.1:3000, db=cloudroom, loopback only)
                    ├── LXD Unix socket (core.https_address unset, :8443 closed)
                    └── CoW Sandboxes on cloudroom-br0 (10.244.0.1/24, ACL-isolated)
                          └── Core callbacks -> http://127.0.0.1:9860/api/core (via LXD bind=instance proxy)
```

**Zero Docker. Zero Node.js required for the control plane.**

## Security Invariants

- **Zero Docker** anywhere in the stack.
- **SpacetimeDB loopback-only**: `spacetimedb.service` binds strictly to `127.0.0.1:3000` with `IPAddressDeny=any` / `IPAddressAllow=localhost`. Never expose `:3000` on LAN, WAN, tailnet, or `cloudroom-br0`.
- **Unix-socket-only LXD**: `core.https_address` must remain unset so port `:8443` is never exposed.
- **No `tailscale funnel`**: use `tailscale serve --bg` so access stays private to your tailnet.
- **Sandbox isolation**: `cloudroom-br0` (`10.244.0.1/24`) + `cloudroom-sandbox-acl` block container-to-container traffic, RFC1918 LAN ranges, link-local, Tailscale CGNAT (`100.64.0.0/10`), and every host gateway port except DNS (`53`) and control-plane callback (`9860`).
- **Official harness logins only**: Antigravity uses upstream `agy acp --login --disable-telemetry`; Codex uses OpenAI's official Device Code flow (`https://auth.openai.com/codex/device`); Claude uses standard OAuth/API key injection.
- **Telemetry off**: `CLOUDROOM_TELEMETRY=false`, `ROOM_TELEMETRY=false`, `DO_NOT_TRACK=1`.

---

## Prerequisites (Ubuntu 24.04)

1. Install **LXD**, **Tailscale**, **SpacetimeDB CLI**, and `python3` (plus **Node.js 24** if hosting the web GUI on the same box):
   - `sudo lxd init --minimal` (use a local `zfs`, `btrfs`, or `dir` storage pool; keep network listening disabled).
   - Confirm `lxc config get core.https_address` is empty.
   - Install SpacetimeDB: `curl -sSf https://install.spacetimedb.com | sh`
2. Join Tailscale and enable MagicDNS + HTTPS certs in the Tailscale admin console (`sudo tailscale up`).

---

## Provisioning Steps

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

## Blackbox E2E Verification (LXD Only)

Pure blackbox E2E across two real LXD containers (`cr-e2e-server` and `cr-e2e-client`):

```bash
bash e2e/run-lxd-blackbox-e2e.sh
```

Covers bootstrap auth, CoW LXD sandbox wake/resume/archive/delete, real `cloudroom-core` session execution, cross-sandbox relay, SpacetimeDB scheduled loops, Phase-2A SQLite consolidation, and in-place WASM republish + restart durability.
