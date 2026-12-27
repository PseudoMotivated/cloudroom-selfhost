# Agent & Contributor Guidelines

Internal engineering rules for working on `cloudroom-selfhost`. Keep these constraints here and in code structure — do not leak them into user-facing copy, READMEs, or UI strings.

## Testing

- **Blackbox E2E only.** Verify changes with real end-to-end runs (`bash e2e/run-lxd-blackbox-e2e.sh` across `cr-e2e-server` and `cr-e2e-client` LXD containers).
- Do not add unit tests, smoke tests, or mock/fake-server harnesses.

## Runtime & Infrastructure

- **LXD only.** Use LXD (`lxc` CLI and the LXD Unix socket). Do not introduce Docker or Incus dependencies, scripts, or docs.
- **No `sudo` escalation or host firewall edits** from automation or container workflows; keep services isolated inside unprivileged LXD containers.
- **SpacetimeDB (`127.0.0.1:3000`)** must remain loopback-only (`IPAddressDeny=any`, `IPAddressAllow=localhost`).
- **LXD daemon** must remain Unix-socket-only (`core.https_address` unset; TCP `:8443` closed).
- **Private Tailnet access only.** Expose the GUI through `tailnet-gui-proxy` (`127.0.0.1:39887` -> `127.0.0.1:39886`) via `tailscale serve --bg`; never use `tailscale funnel`.
- **Unprivileged sandboxes.** Sandboxes run `security.privileged=false`, `cloudroom-agent` with no `sudo`, behind `cloudroom-sandbox-acl` (`cloudroom-br0`, `10.244.0.1/24`).

## Upstream Fidelity & Harness Auth

- **Never implement custom OAuth flows** for third-party agent providers (Antigravity, Codex, Claude). Always port and invoke upstream Cloudroom's official CLI authentication flows (`agy acp --login --disable-telemetry`, OpenAI Device Code flow for Codex, standard OAuth/API key injection for Claude).
- **Zero diff in upstream `core/`.** Run the unmodified upstream `cloudroom-core` binary inside sandboxes.
- **Minimal diff in upstream `gui/`.** On `main`, keep upstream `gui/` changes strictly inside `patches/gui-selfhost-bootstrap.patch`.
- **Optional UI edits live on `ui-custom`.** Keep `main` free of personal UI tweaks; manage optional interface patches on the `ui-custom` branch under `patches/ui/` via `ops/ui-patches.sh`.
- Run `bash ops/upstream-check.sh` after changing any patch file.

## Deploying Updates From Inside `cloudroom-server`

- Develop on a branch or `main`, push to GitHub so `ci.yml` compiles `cloudroom-stdb-bridge` and `cloudroom_stdb_module.wasm` on GitHub Actions (keeps builds off the host during quiet hours).
- Deploy the latest passing CI build or GitHub Release without `sudo`:
  - `cloudroom-self-update --ci main` (or `--ci ui-custom`)
  - `cloudroom-self-update --release latest` (or a specific tag `v*`)
  - `cloudroom-self-update --status`
- The updater verifies artifacts against `ALLOWED_REPOS` in `/etc/cloudroom-selfhost/self-update.conf`, republishes the SpacetimeDB WASM module, restarts `cloudroom-bridge.service`, checks `/health`, and rolls back automatically on failure.

## Domain Modeling & State Machines

- Model all control-plane lifecycles, policies, and delivery states as explicit sum types with checked transitions in `crates/protocol` so invalid states cannot be constructed at compile or reducer time.
- Keep `cloudroom-stdb-bridge` stateless; durable state belongs in SpacetimeDB (`crates/stdb-module`).

## UI, Copy, & Documentation Rules

Reference: [LLM UI Smells & How to Avoid Them](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb) (public domain).

Every visual choice, label, and doc sentence must orient the user, communicate state, or reduce friction. If a design choice only exists to announce how something was built, delete it.

1. **No context leakage.** Never bleed internal prompt constraints, test methodology, build tools, or database field names into user-facing copy, READMEs, or test/code headers (no "Zero Docker", "Real services, no mocks", "100% Client-Side", "Built with X", or raw schema terms turned into UI labels).
2. **No monospace eyebrows or tactical furniture.** Do not stamp uppercase tracking-spaced labels (`01 // OVERVIEW — ACTIVE`) above headers or cards. Let the heading speak for itself.
3. **No fake telemetry or static badges.** Only show status pills or dots for exceptional or changing states (`DISCONNECTED`, `ERROR`, `SYNCING`). Never animate static states.
4. **Restrained color and layout.** Avoid generic purple/indigo neon gradients, glowing backdrop blurs, and identical rounded bordered cards nested inside cards. Use whitespace, divider rules, type scale, and high-contrast neutrals with a single deliberate accent color.
5. **No decorative emojis.** Do not prefix headers, buttons, or navigation items with emojis. Use a single consistent icon set only where an icon adds clarity.
6. **Literal, plain copy.** Avoid startup-landing-page filler (*elevate, supercharge, unleash, seamless, intuitive, empower*) and sentences that repeat the button label next to them. Write direct nouns and verbs.
7. **Match the domain.** Avoid both generic purple SaaS templates and the second-order "warm oatmeal + editorial serif + terracotta + `//` headings" template. Fit the interface to a developer workspace.
