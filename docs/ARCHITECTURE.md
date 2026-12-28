# Architecture

`cloudroom-selfhost` implements the Cloudroom control-plane HTTP APIs on a single Linux host using SpacetimeDB for state and LXD for per-thread sandboxes.

![System architecture](architecture.svg)

## Design Summary

Cloudroom separates its user interface (`gui/`) and per-sandbox execution daemon (`core/`) from a central control plane that manages accounts, sandbox lifecycles, session history chunks, cross-sandbox relays, credentials, and scheduled loops.

This project splits that control plane into two processes:

1. **SpacetimeDB (`crates/stdb-module`)** holds all durable state and enforces state-machine transitions inside transactional reducers.
2. **`cloudroom-stdb-bridge` (`crates/stdb-bridge`)** is a stateless HTTP server that speaks Cloudroom's `/api/desktop/*` and `/api/core/*` protocols, drives LXD over its local Unix socket (`crates/lxc-driver`), and executes side effects queued by SpacetimeDB.

Both processes share `crates/protocol`, which defines the domain types and state transitions compiled into both the WebAssembly database module and the native bridge binary.

---

## Deployment

The outer LXD instance mounts a persistent `cloudroom-data` volume. Ansible converges the instance and its durable services from one release bundle. SpacetimeDB state, its publishing identity, credentials, and GUI data live on the mounted volume. A replacement appliance rebuilds its sandbox template and resumes from the volume.

A template update clones an ephemeral canary and verifies Core, its callback route, and agent sudo before committing the template registry with an atomic rename. The updater retains the active and previous generation. New sandbox creation holds a shared registry lock through the LXD copy, so pruning cannot delete a template in use.

## Components

### `crates/protocol`

Shared Rust library (with an optional `stdb` feature enabling `SpacetimeType` derives) defining validated primitives and explicit state machines:

- **`SandboxPort`** — restricts allocated host loopback ports to `20000..=29999`.
- **`DesiredSandboxState`** — `Running`, `Stopped`, `Archived`.
- **`SandboxLifecycle`** — `Provisioning`, `Running(Option<String>)`, `Stopped(Option<String>)`, `Missing`. `Provisioning` and `Missing` cannot carry an attached `session_id`; `Missing` cannot transition directly to `Stopped`.
- **`RelayAction`** & **`RelayDeliveryState`** — `Pending` → `Delivered | Failed(String) | TargetGone(String)`. Terminal states reject further transitions, and failure states require a non-empty reason.
- **`LoopMode`** — `Active { interval_secs: NonZeroU64 }` or `Paused { interval_secs }`. An active loop with a zero interval cannot be constructed.
- **`LoopRunState`** — `Pending` → `Dispatched(DispatchedLoopRun) | Skipped(String) | Failed(String)`; `Dispatched` → `Done | Failed(String)`.
- **`EnvironmentLifecycle`**, **`QueuedMessageState`**, **`InteractionState`**, **`CloudCommandState`**, **`ThreadLifecycleState`** — typed domain states used for consolidated workspace tables.
- **`UpdateSpec`**, **`TemplatePointer`**, **`TemplatePromotionPhase`**, **`TemplateRegistryState`**, **`UpdateResult`** (`crates/protocol/src/update.rs`) — closed algebraic types governing self-update requests, immutable template generations (`Managed | Legacy`), `N-1` retention, and stage-checked canary promotion (`Idle → Building → VerifyingCanary → CanaryVerified → Promoted, with failure transitions`).

### `crates/stdb-module`

SpacetimeDB WebAssembly module (`wasm32-unknown-unknown`) defining 17 public tables and 23 reducers:

- **Configuration & credentials:** `config_entry`, `env_secret`, `login_entry`
- **Sandbox registry:** `sandbox` (primary key `thread_id`, unique `sandbox_name` and `store_id`)
- **History & diagnostics:** `history_chunk` (primary key `<store_id>/<session_id>/<first:020>-<last:020>.jsonl.gz`), `diagnostic_log`
- **Cross-sandbox relay:** `relay_message`
- **Scheduled loops:** `automation_loop`, `loop_schedule` (SpacetimeDB `ScheduleAt` scheduled table calling `run_scheduled_loop`), `loop_run_outbox`
- **Consolidated workspace tables:** `project`, `environment_row`, `thread_row`, `thread_event`, `queued_message`, `pending_interaction`, `cloud_command`

When `loop_schedule` fires, `run_scheduled_loop` appends a `Pending` row to `loop_run_outbox` and schedules the next tick if the loop is `Active`. SpacetimeDB modules do not perform network I/O directly; the bridge's outbox worker reads pending rows and performs container wake and HTTP delivery.

### `crates/lxc-driver`

HTTP/1.1 client over the local LXD Unix domain socket (`/var/snap/lxd/common/lxd/unix.socket` or `CLOUDROOM_LXC_SOCKET`). It implements the `SandboxDriver` trait:

- `create` — clones the active stopped sandbox template (resolved atomically from `/var/lib/cloudroom-selfupdate/template-state.json`, using `CLOUDROOM_SANDBOX_TEMPLATE` before the first promotion) via copy-on-write, sets mandatory container limits (`security.privileged=false`, `security.nesting=true`, CPU/memory/PID caps), attaches two proxy devices (`core-api` forwarding host `127.0.0.1:<port>` to container `127.0.0.1:9840`, and `ctrl-api` with `bind=instance` forwarding container `127.0.0.1:9860` to host `127.0.0.1:9860`), writes `/etc/cloudroom/core.env` (mode `0640`), and starts the container. If setup fails after cloning, it deletes the partial container before returning the error.
- `start` / `stop` / `delete` / `status` / `list` — lifecycle management with asynchronous LXD operation polling (`/1.0/operations/<id>/wait`).
- `push_file` / `pull_file` / `exec` — file injection (credentials, environment) and command execution with stdout/stderr log cleanup.
- `allocate_port` — picks an unused TCP port in `20000..=29999` on `127.0.0.1`.

### `crates/stdb-bridge`

Axum HTTP server listening on `127.0.0.1:9860` (reachable by sandboxes through the `bind=instance` proxy and by the GUI on loopback):

- **`/api/desktop/*`** — handles GUI/desktop control-plane requests (`handoff`, `sandboxes`, `automations`, `vps`, `logins`, `codex-accounts`, `antigravity`, `environment`, `thread-access`, `auto-delete`, `usage`, `sign-out`, `connect`, and compatibility stubs for SaaS-only endpoints). Authenticated via constant-time comparison against `Basic <accountId:desktopToken>` or `Bearer <desktopToken>`.
- **`/api/core/*`** — handles sandbox Core callbacks (`uploads`, `records`, `diagnostics`, `report`, `thread`, `relay`, `automation`, `children`, `push`). Authenticated by matching the `Authorization: Bearer <core_token>` and `X-Cloudroom-Store` headers against the calling sandbox's record in SpacetimeDB.
- **`/files/{store}/{session}/{file}`** — accepts gzipped JSONL chunk uploads (`PUT`, no Bearer header, validated against known `store_id` and sanitized path segments). Returns `412 Precondition Failed` on `If-None-Match: *` when a chunk already exists, triggering Core's built-in idempotency check via `GET /api/core/records`.
- **`/api/stdb/*`** — internal endpoints for live plugin mirroring (`/api/stdb/sync/*`), batch SQLite consolidation (`/api/stdb/consolidate/batch`), and read snapshots (`/api/stdb/snapshot`).
- **Outbox worker (`outbox.rs`)** — polls `loop_run_outbox` every 2 seconds, wakes stopped target sandboxes if needed, posts the loop prompt to the target Core session, and records the outcome via `ack_loop_run`.

### `ops/tailnet-gui-proxy.mjs`

Lightweight HTTP and WebSocket reverse proxy placed between `tailscale serve` and Cloudroom GUI (`127.0.0.1:39887` → `127.0.0.1:39886`). It verifies that `Tailscale-User-Login` is present on incoming requests and attaches the local caller-proof headers expected by Cloudroom's server for remote browser sessions.

### `plugin/`

Optional Cloudroom plugin that subscribes to local GUI project/thread/event changes and forwards them to `/api/stdb/sync/*`, exposing `room-cli stdb {status,sync,sandboxes,loops}`.

### `patches/gui-selfhost-bootstrap.patch`

Four-file patch applied to upstream `davidondrej/cloudroom` `gui/`:

- `account-auth.ts` — adds startup bootstrap (`CLOUDROOM_SELFHOST_BOOTSTRAP=1`) against `GET ${CLOUDROOM_WEBSITE_URL}/api/desktop/handoff`, and switches Codex sign-in to OpenAI's Device Code flow when running headlessly on a remote server.
- `delivery.ts` — invokes bootstrap once at startup when no account credentials are stored.
- `commands.ts` — exposes bootstrap on the Cloudroom service facade.
- `account.ts` — uses `configuredWebsite()` instead of a hardcoded website URL in callback links.

---

## Core Flows

### 1. GUI Bootstrap

On first start with `CLOUDROOM_SELFHOST_BOOTSTRAP=1` and `CLOUDROOM_WEBSITE_URL=http://127.0.0.1:9860`, the GUI calls `GET /api/desktop/handoff` with `X-Cloudroom-Bootstrap: 1` (and optional `Authorization: Bearer <CLOUDROOM_SELFHOST_BOOTSTRAP_TOKEN>`). The bridge returns the persisted `account.id`, `account.email`, and 64-hex `sandboxes.token`. The GUI stores them locally and uses that token for all subsequent `/api/desktop/*` calls.

### 2. Sandbox Wake & Lifecycle

When the GUI posts `{ "action": "wake", "thread": "<id>" }` to `/api/desktop/sandboxes`:

1. Concurrent wake calls for the same `thread_id` are deduplicated in memory.
2. The bridge checks SpacetimeDB and LXD:
   - **Running container exists:** returns its `origin` (`http://127.0.0.1:<port>`) and `core_token`.
   - **Stopped container exists:** refreshes injected credentials/env, starts the container, waits for Core to listen, updates SpacetimeDB to `Running`, and returns `origin` + `core_token`.
   - **No container exists:** allocates a loopback port (`20000..=29999`), mints a 64-hex `core_token` and `store_id`, clones the active sandbox template (resolved from `template-state.json` or `CLOUDROOM_SANDBOX_TEMPLATE`), pushes `core.env` and saved harness logins, starts the container, writes the `sandbox` row, and returns `origin` + `core_token`.
3. `stop` / `archive` stops the LXD container and updates `desired_state` and `lifecycle` in SpacetimeDB. `delete` force-stops and removes the container and deletes the row.

### 3. History Persistence

1. Core posts chunk metadata to `POST /api/core/uploads`.
2. The bridge returns a presigned upload URL pointing to `/files/<store>/<session>/<first>-<last>.jsonl.gz`.
3. Core sends `PUT /files/...` with `If-None-Match: *` and `Content-Type: application/gzip`.
4. The bridge stores the gzipped chunk in SpacetimeDB (`put_history_chunk`). If the key already exists, it returns `412`; Core reconciles via `GET /api/core/records?session=...&after=...&limit=1000`, which decompresses, deduplicates by `sequence`, sorts ascending, and paginates chunks.

### 4. Cross-Sandbox Relay

When a child or peer sandbox posts to `POST /api/core/relay`:

1. The bridge authenticates the sender via `Bearer <core_token>` + `X-Cloudroom-Store`.
2. It resolves the target sandbox by explicit `thread` ID or `sender.parent_thread_id`. If the target is missing or lives on a local desktop rather than in a sandbox, it returns `410 Gone`.
3. If the target sandbox is stopped (and the action is not `pin`), the bridge starts it first.
4. It strips control-plane routing fields (`thread`, `label`, `parent`, `background`) so the forwarded body matches Core's strict `#[serde(deny_unknown_fields)]` schema, sets `x-cloudroom-sender`, and posts to `<target.core_url>/v1/sessions/<session>/relay`.

### 5. Harness & GitHub Login Storage & Injection

Credentials for supported agent harnesses and GitHub are stored in SpacetimeDB (`login_entry`) and pushed into each sandbox during wake and resume (creating missing parent directories before `push_file`):

- **GitHub:** `/api/desktop/logins` (`name: "github"`) stores the OAuth token and caches profile metadata (`login`, `name`, `avatarUrl`, `missingWorkflowScope`) via GitHub's `/user` API. On wake/resume (and live on save), the bridge pushes `/home/cloudroom-agent/.config/gh/hosts.yml` (`0600`) and `/home/cloudroom-agent/.gitconfig` (configuring `!/usr/local/bin/gh auth git-credential`), injects `GH_TOKEN` into `cloudroom-core` for repo cloning, and serves `githubRepos` / `githubBranches` on `/api/desktop/environment`.
- **Antigravity:** `/api/desktop/antigravity` (`begin` / `complete` / `cancel`) runs `agy acp --login --disable-telemetry` under a PTY to obtain the token, probes available models via `agy models`, stores both in `login_entry`, and pushes `/home/cloudroom-agent/.gemini/antigravity-cli/{antigravity-oauth-token,cloudroom-models}` into sandboxes.
- **Codex:** `/api/desktop/codex-accounts` manages accounts obtained via OpenAI's Device Code flow and injects `auth.json` into `/home/cloudroom-agent/.codex/`.
- **Claude Code:** OAuth tokens and API keys are written to `/var/lib/cloudroom/history/claude-oauth-token` and `/var/lib/cloudroom/history/claude-api-key` for Core's credential loader.

---

## Network & Isolation Boundaries

| Service | Bind Address | Reachable From |
| --- | --- | --- |
| SpacetimeDB | `127.0.0.1:3000` | Host loopback only (`IPAddressDeny=any`, `IPAddressAllow=localhost`) |
| `cloudroom-stdb-bridge` | `127.0.0.1:9860` (or bridge GW) | Host loopback and sandboxes via LXD `bind=instance` proxy |
| Cloudroom GUI server | `127.0.0.1:39886` | Host loopback only (`tailnet-gui-proxy`) |
| `tailnet-gui-proxy` | `127.0.0.1:39887` | Local `tailscale serve` only |
| LXD daemon | Unix socket | Service user in `lxd` group (`core.https_address` unset) |
| Sandbox Core API | `127.0.0.1:20000..29999` -> container `:9840` | Host loopback only |

Each sandbox runs unprivileged (`security.privileged=false`) with `cloudroom-core` under user `cloudroom` and agent processes under `cloudroom-agent` (primary group only, no `sudo`).

`cloudroom-sandbox-acl` attached to `cloudroom-br0` (`10.244.0.1/24`) blocks:

- Container-to-container traffic across the bridge
- RFC1918 private networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`)
- Link-local (`169.254.0.0/16`) and Tailscale CGNAT (`100.64.0.0/10`)
- All gateway ports except DNS (`53`), DHCP lease renewal (`udp/67`), and control-plane callbacks (`9860`)

Outbound internet access remains open for package installation, Git operations, and model provider APIs.

---

## Upstream Sync & Optional UI Patches

Because `core/` is used unmodified and `gui/` requires only `patches/gui-selfhost-bootstrap.patch`, upstream `davidondrej/cloudroom` releases can be tracked with `ops/upstream-check.sh` (also run daily by `.github/workflows/upstream-drift.yml`).

Optional interface customizations are kept on the separate `ui-custom` branch under `patches/ui/` via `ops/ui-patches.sh`, leaving `main` aligned with vanilla upstream `gui/`.
