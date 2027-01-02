# Isnad Decision Register Index

Living map of the append-only architecture decision register in [`../entries/`](../entries/). Never edit or delete committed `NNNN.md` entries; compose new entries with:

```bash
python3 isnad/scripts/reglint compose --dir isnad/entries --parents <none|IDs> --source "<locator>" --matn-file -
python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human
```

## Entries

- [0001.md](../entries/0001.md) — Control-plane split: stateless bridge, loopback SpacetimeDB (`127.0.0.1:3000`, Wasmtime JIT exception), LXD Unix socket, SATS-JSON decoding.
- [0002.md](../entries/0002.md) — Sandbox network isolation (`cloudroom-br0`, IPv6 off, LXD 5.21+ bridge-level ACL, `GW_IP/32` CIDR complement rules).
- [0003.md](../entries/0003.md) — Disposable sandbox privilege boundary (agent passwordless `sudo`, primary-group constraint, `CapabilityBoundingSet=~`, non-blocking boot wait, masked `udisks2.service`).
- [0004.md](../entries/0004.md) — Privileged self-update inbox (`O_NOFOLLOW | O_NONBLOCK`), typed allowlisted operations, template directory `flock`, crash-recovery idempotency, and N-1 atomic template promotion.
- [0005.md](../entries/0005.md) — CoW storage (`btrfs`/`zfs`), booted credential-free spare sandbox (`room-spare-*`), pre-clone `core.env` validation, and best-effort exec log cleanup.
- [0006.md](../entries/0006.md) — Sandbox wake, `Provisioning` persistence before Core readiness probe, drain-before-stop reaper, and graceful-stop timeout fallback.
- [0007.md](../entries/0007.md) — Upstream Cloudroom protocol contracts (zero-diff `core/`, 3-file bootstrap patch, verbatim relay errors, native Cloud VPS flag, Antigravity PTY login, 16-harness discovery contract).
- [0008.md](../entries/0008.md) — Tailscale Serve caller-proof proxy (`tailnet-gui-proxy.mjs`) and constant-time typed auth proofs (`DesktopPrincipal`, `VerifiedCoreSandbox`).
- [0009.md](../entries/0009.md) — Engineering hygiene: single `README.md`, black-box E2E-only testing ban, and zero-comment ratchet with `/delete-comment`.
- [0010.md](../entries/0010.md) — Modular decomposition (`desktop/`, `stdb_client/`), Rust privileged updater (`self_update/` + allowlisted `conf.rs`), complete non-E2E test removal, and lifecycle-grouped `ops/{host,sandbox,release,migrate}/` (refines `0004`, `0009`).
- [0011.md](../entries/0011.md) — No fallbacks that leave a degraded install (FFmpeg, not X11).
- [0012.md](../entries/0012.md) — General ACP sandbox infrastructure and framework (not Muse-only).
- [0013.md](../entries/0013.md) — Privilege-plane binary split (`crates/self-update`), shared leaf crates (`crates/host-state`, `crates/protocol/{constants,encoding,time}`), acyclic bridge layers, shared `gui-caller-proof.mjs`, and modular E2E suite (refines `0010`).
- [0014.md](../entries/0014.md) — Explicit credential authority (`credentials/`), unified workload activation (`activation/`), `parent_session` forwarding, strict `thread_id`/`launch_key` validation, and host Antigravity CLI provisioning (refines `0013`).
- [0015.md](../entries/0015.md) — Damnatio memoria for legacy clutter and backwards-compatibility shims (user verbatim directive, extends `0014`).
- [0016.md](../entries/0016.md) — Unrepresentable invalid durable state at the SpacetimeDB write boundary: closed `ConfigKey`, 15-provider `login_entry` validation, canonical sandbox/machine/loop/event reducers, `delete_config`, and dead-seed removal (extends `0015`).
- [0017.md](../entries/0017.md) — Automatic release updates via `cloudroom-auto-update.timer` (`check-release`), atomic `auto-update-state.json`, sticky inbox consumption, journaled `TransactionKind::Infra` rollback, and `SANDBOX_PROFILE_NAME` cleanup (refines `0013`).
