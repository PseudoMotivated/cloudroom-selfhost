# Agent & Contributor Guidelines

Internal engineering rules for working on `cloudroom-selfhost`. Keep these constraints here and in code structure — do not bleed them into user-facing copy, READMEs, or UI strings.

## Testing

- **Blackbox E2E only.** Verify changes with `bash e2e/run-lxd-blackbox-e2e.sh` across LXD containers (`cr-e2e-server` and `cr-e2e-client`).
- Do not add mock-based unit tests or smoke tests.

## Runtime & Security Boundaries

- **LXD only.** Use LXD (`lxc` CLI and the local LXD Unix socket). Do not add Docker or Incus dependencies or docs.
- Keep SpacetimeDB bound to loopback (`127.0.0.1:3000`).
- Keep LXD on its local Unix socket (`core.https_address` unset).
- Expose the web UI privately over Tailscale via `tailnet-gui-proxy` (`127.0.0.1:39887` -> `127.0.0.1:39886`) and `tailscale serve --bg`, never `tailscale funnel`.
- Run sandboxes unprivileged (`security.privileged=false`, `cloudroom-agent` without `sudo`) behind `cloudroom-sandbox-acl` (`cloudroom-br0`, `10.244.0.1/24`).

## Upstream Fidelity & Auth

- **No custom OAuth flows** for third-party agent harnesses (Antigravity, Codex, Claude). Always invoke upstream Cloudroom's official CLI login flows (`agy acp --login --disable-telemetry`, OpenAI Device Code flow for Codex, standard OAuth/API key files for Claude).
- Keep upstream `core/` unmodified.
- Keep upstream `gui/` changes on `main` limited to `patches/gui-selfhost-bootstrap.patch`.
- Put optional UI tweaks on the `ui-custom` branch under `patches/ui/` using `ops/ui-patches.sh`.
- Run `bash ops/upstream-check.sh` after changing any patch file.

## Domain Modeling

- Model control-plane lifecycles, policies, and delivery states as explicit Rust sum types with checked transitions in `crates/protocol`.
- Keep `cloudroom-stdb-bridge` stateless; store durable state in SpacetimeDB (`crates/stdb-module`).

## Self-Update Helper (Optional)

On servers configured with `ops/systemd/cloudroom-selfupdate.path`, push changes to GitHub so `ci.yml` builds artifacts, then deploy with:

```bash
cloudroom-self-update --ci main       # or --release latest / --status
```

## UI, Copy, & Documentation Rules

Reference: [LLM UI Smells & How to Avoid Them](https://gist.github.com/birep/bb865b2799d3f86d55fde62d7911afbb) (public domain).

Every visual choice, label, and doc sentence must orient the user, communicate state, or reduce friction. If a design choice only exists to announce how something was built, delete it.

1. **No context leakage.** Never bleed internal prompt constraints, personal environment details, test methodology, build tools, or database field names into user-facing copy, READMEs, or code headers.
2. **No monospace eyebrows or tactical furniture.** Do not stamp uppercase tracking-spaced labels (`01 // OVERVIEW — ACTIVE`) above headers or cards.
3. **No fake telemetry or static badges.** Show status pills or dots only for exceptional or changing states (`DISCONNECTED`, `ERROR`, `SYNCING`). Never animate static states.
4. **Restrained color and layout.** Avoid purple/indigo neon gradients, glowing backdrop blurs, and identical rounded cards nested inside cards. Use whitespace, divider rules, type scale, and high-contrast neutrals with one deliberate accent color.
5. **No decorative emojis.** Do not prefix headers, buttons, or navigation items with emojis.
6. **Literal, plain copy.** Avoid startup filler (*elevate, supercharge, unleash, seamless, intuitive, empower*) and sentences that repeat the button label next to them.
7. **Match the domain.** Avoid both generic purple SaaS templates and the second-order "warm oatmeal + editorial serif + terracotta + `//` headings" template.
