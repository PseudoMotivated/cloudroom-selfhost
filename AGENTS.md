# cloudroom-selfhost Engineering Specification

Audience: omnimaths. State invariants, contracts, and failure modes directly; omit tutorials and filler.

**Before doing anything**: read `isnad/index/INDEX.md` and every relevant entry in `isnad/entries/` before planning, editing, or running commands.

## Architecture & Invariants

![Modularity standard: cohesive domain modules (GOOD) vs. tangled monolith (BAD)](assets/modularity-good-bad.jpg)

- **Modularity (`assets/modularity-good-bad.jpg`)**: group by domain, keep files cohesive (split before god-files form), keep dependencies acyclic (leaf storage/protocol crates, thin HTTP/CLI edges, zero single-impl trait indirection), and never bolt special-case hacks onto unrelated layers.
- **Stateless bridge (`crates/stdb-bridge`)**: zero durable local state beyond identity bootstrap. All durable control-plane state lives in SpacetimeDB (`crates/stdb-module`, bound `127.0.0.1:3000`).
- **Explicit state machines (`crates/protocol`)**: lifecycles (`SandboxLifecycle`, `DesiredSandboxState`), policies (`AutoDeletePolicy`, `ThreadAccessLevel`), reaper decisions (`ReaperAction`, `decide_reaper_action`), and self-update/template promotion (`UpdateSpec`, `TemplatePointer`, `TemplatePromotionPhase`, `TemplateRegistryState`) are closed Rust sum types with pure transitions.
- **Declarative infra + ephemeral events (`infra/`)**: Ansible (`infra/host.yml` for outer `cloudroom-server` + `cloudroom-data` volume; `infra/server.yml` for nested LXD, service users, updater, systemd units) converges durable server config with `--check --diff`; `room-*` sandboxes and canary template promotions are pure ephemeral runtime events backed by `/var/lib/cloudroom-selfupdate/template-state.json`.
- **LXD only (`crates/lxc-driver`)**: local Unix socket (`core.https_address` unset). No Docker/Incus dependencies.
- **Network boundary (`ops/sandbox/setup-lxc-network.sh`)**: isolated bridge `cloudroom-br0` (`10.244.0.1/24`, IPv6 disabled) with `security.acls=cloudroom-sandbox-acl` attached on the bridge (LXD 5.21+). Blocks RFC1918, CGNAT, link-local, and lateral container traffic; permits only gateway DNS (53), DHCP (67), control-plane callback (`9860`), and public egress.
- **No degraded fallbacks (FFmpeg, not X11 — ADR `0011`)**: fail fast and loudly on unmet preconditions. Never add `dir`-pool fallbacks, unverified legacy template fallbacks, silent invalid-env defaults, Incus/nonexistent-socket fallbacks, or implicit tool downloads (`npx --yes`). Only transactional rollback to a previously verified state is permitted.
- **Web exposure**: `tailnet-gui-proxy` (`127.0.0.1:39887 -> 127.0.0.1:39886`) via `tailscale serve --bg`. Never `tailscale funnel`.

## Identity & Metadata Anti-Leak

Invariant: every reachable commit object (author + committer) carries exactly:

- `user.name`: `PseudoMotivated`
- `user.email`: `122965701+PseudoMotivated@users.noreply.github.com`

No personal email, legal name, host identifier, local path, or credential may enter commit headers, commit messages, or tracked blobs.

Pre-push gate (both commands must return empty stdout):

```bash
git log --format="%an <%ae> | %cn <%ce>" origin/main..HEAD \
  | grep -vE '^PseudoMotivated <122965701\+PseudoMotivated@users\.noreply\.github\.com> \| PseudoMotivated <122965701\+PseudoMotivated@users\.noreply\.github\.com>$' || true
git diff --cached -U0 | grep -E '^\+[^+]' \
  | grep -Eo '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' \
  | grep -vE 'noreply\.github\.com$|example\.(com|org|net)$' || true
```

On violation, amend/rewrite before pushing; never patch forward.

## Privilege & Isolation Boundaries

- **Control-plane host (`cloudroom-server`)**: `cloudroom-gui.service` runs unprivileged (`User=cloudroom-ctrl`). Agents on the host never get `sudo`; root mutations happen solely through `cloudroom-selfupdate.path -> cloudroom-selfupdate.service` (`ops/host/self-update-apply.sh` -> `cloudroom-stdb-bridge self-update-apply`) reading validated requests from `/var/lib/cloudroom-selfupdate/inbox/spec.json`.
- **Disposable sandboxes (`cloudroom-sandbox`)**: unprivileged LXD containers (`security.privileged=false`) behind `cloudroom-sandbox-acl`. The container is the security boundary, so `cloudroom-agent` gets passwordless `sudo` via `/etc/sudoers.d/cloudroom-agent` (retaining primary group only for `configure.py`), `/etc/cloudroom/storage.json` sets `"agent_sudo": true` (disabling Core's `PR_SET_NO_NEW_PRIVS`), and `cloudroom.service.d/template-guard.conf` sets `NoNewPrivileges=no` + `CapabilityBoundingSet=~`.

## Ephemeral Sandbox Storage & Lifecycle

- **CoW storage**: use `btrfs` or `zfs` (`ops/sandbox/setup-lxc-network.sh --cow-pool cloudroom-btrfs --root-size 20GiB`) so `lxc copy` is an O(1) subvolume clone storing only dirty deltas. `dir` pools duplicate the full rootfs per thread and lack quotas.
- **Reaper (`crates/stdb-bridge/src/reaper/`)**: background loop (`CLOUDROOM_SANDBOX_REAPER_INTERVAL_SECS`, default `60`) + wake-time LRU eviction (`CLOUDROOM_SANDBOX_MAX_RUNNING`, default `6`):
  1. `Running -> Stopped`: after `CLOUDROOM_SANDBOX_IDLE_SLEEP_SECS` (default `1800`; `0` disables) or LRU eviction. Always calls Core `POST /v1/drain {"hold": true}` first; skips and refreshes `updated_at_ms` if `drained: false` (active turn/report).
  2. `* -> Deleted`: when `idle_ms >= autoDeleteDays * 86_400_000` (from SpacetimeDB `settings.autoDeleteDays`). Drains if running, deletes LXD instance and `sandbox` row; SpacetimeDB `history_chunk` / `thread_event` remain intact for replay/re-clone.

## Upstream Fidelity & Patching

- Keep upstream `core/` unmodified.
- On `main`, keep upstream `gui/` diff strictly in `patches/gui-selfhost-bootstrap.patch`.
- On `ui-custom`, place modular UI patches in `patches/ui/*.patch` via `ops/release/ui-patches.sh`; keep `ui-custom` merged with `main`. Verify patches with `bash ops/release/upstream-check.sh`.
- **No custom OAuth**: mirror upstream auth (`gh` / `/api/desktop/logins`, `agy acp --login --disable-telemetry`, OpenAI Device Code for Codex, standard Claude token/key files).

## Documentation, ADRs, & Code Comments

- **Single doc file**: `README.md` is the only documentation file in the repository (do not add `docs/`, `CONTRIBUTING.md`, `SECURITY.md`, or standalone markdown guides).
- **Isnad ADR register (`isnad/`, `.agents/skills/isnad/SKILL.md`)**: record architecture and operational decisions as append-only entries in `isnad/entries/NNNN.md` using `python3 isnad/scripts/reglint compose --dir isnad/entries ...`, quoting user decisions verbatim without paraphrasing or *idraj*, map them in `isnad/index/INDEX.md`, and validate with `python3 isnad/scripts/reglint check --dir isnad/entries --strict`.
- **Zero-comment ratchet (`ops/release/comment-lint.py`)**: code comments are banned and enforced in CI against `.comment-ratchet.json`. Use `/delete-comment` (`.agents/skills/delete-comment/SKILL.md`) to audit and delete comments: delete tautologies and stale comments, delete excuses and file a GitHub issue to fix the hack, and move decision records into `isnad/entries/`.

## Build, Deploy, & Verification

- **Testing**: **all tests except E2E black-box tests are banned.** Verify via real LXD black-box E2E (`bash e2e/run-lxd-blackbox-e2e.sh` on `cr-e2e-server`/`cr-e2e-client`, and `bash e2e/run-appliance-blackbox-e2e.sh`). Never add unit, mock, or smoke tests.
- **CI**: `gh workflow run ci.yml --ref <branch> && gh run watch <run-id>` for Rust/WASM release artifacts.
- **Atomic self-update** (from `cloudroom-server`, no `sudo`, automatic rollback on health-check failure):

```bash
cloudroom-self-update --ci main                  # swap bridge + SpacetimeDB WASM from passing CI
cloudroom-self-update --release                  # swap bridge + WASM from GitHub Release (SHA256 verified)
cloudroom-self-update --gui ui-custom            # on-server upstream + patch build -> swap /opt/cloudroom-gui
cloudroom-self-update --template main            # stage candidate template + canary gate -> atomic pointer flip
cloudroom-self-update --template-rollback        # swap active template pointer back to previous generation
cloudroom-self-update --plan vX.Y.Z                # preview Ansible server drift (--check --diff)
cloudroom-self-update --apply vX.Y.Z               # converge durable server config via Ansible
cloudroom-self-update --status                   # inspect template-state.json, result.json, and status.log
```

## UI & Copy Anti-Smells

Reference: [LLM UI Smells & How to Avoid Them](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb).

Every UI element and doc sentence must orient, convey state, or cut friction; delete anything that merely announces implementation.
1. No context leakage (internal rules, host details, test methodology, DB column names) in user-facing copy, READMEs, or headers.
2. No monospace eyebrows or tactical furniture (`01 // OVERVIEW — ACTIVE`).
3. No static status badges or decorative animations; reserve indicators for exceptional/changing states (`ERROR`, `DISCONNECTED`, `SYNCING`).
4. Restrained palette/layout: whitespace, hairline rules, type scale, high-contrast neutrals, single accent; no purple/indigo gradients, glow blur, or nested cards.
5. No decorative emojis in headers, buttons, or nav.
6. Plain literal copy: zero startup filler (*elevate, supercharge, unleash, seamless, intuitive, empower*) and no redundant button-label descriptions.
7. Match the domain: neither generic SaaS purple nor "warm oatmeal + editorial serif + terracotta + `//` headings".
8. Banned vocabulary: never use the word `canonical` in code, docs, ADRs, commit messages, or replies.
