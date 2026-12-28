# Agent & Contributor Guidelines

Internal engineering rules for working on `cloudroom-selfhost`. Keep these constraints here and in code structure — do not bleed them into user-facing copy, READMEs, or UI strings.

## Testing

- **Blackbox E2E only.** Verify changes with `bash e2e/run-lxd-blackbox-e2e.sh` across LXD containers (`cr-e2e-server` and `cr-e2e-client`).
- Do not add mock-based unit tests or smoke tests.

## Runtime & Security Boundaries

- **Public FOSS hygiene.** Never commit personal IPs, tailnet hostnames, emails, tokens, thread/account IDs, or host-specific environment notes to tracked files or commit messages.
- **LXD only.** Use LXD (`lxc` CLI and the local LXD Unix socket). Do not add Docker or Incus dependencies or docs.
- Keep SpacetimeDB bound to loopback (`127.0.0.1:3000`).
- Keep LXD on its local Unix socket (`core.https_address` unset).
- Expose the web UI privately over Tailscale via `tailnet-gui-proxy` (`127.0.0.1:39887` -> `127.0.0.1:39886`) and `tailscale serve --bg`, never `tailscale funnel`.
- Run sandboxes unprivileged (`security.privileged=false`, `cloudroom-agent` without `sudo`) behind `cloudroom-sandbox-acl` (`cloudroom-br0`, `10.244.0.1/24`), with `security.acls` attached on the managed bridge.

## Identity & Metadata Anti-Leak

Invariant: every reachable commit object (author + committer) carries exactly:

- `user.name`: `PseudoMotivated`
- `user.email`: `122965701+PseudoMotivated@users.noreply.github.com`

No personal email, legal name, host identifier, local path, or credential may enter commit headers, commit messages, or tracked blobs.

`gh` is transport/API only; Git writes commit metadata from local config. Server-side rejection requires enabling **Keep my email addresses private** and **Block command line pushes that expose my email** in GitHub account settings.

Pre-push gate (both commands must return empty stdout):

```bash
git log --format="%an <%ae> | %cn <%ce>" origin/main..HEAD \
  | grep -vE '^PseudoMotivated <122965701\+PseudoMotivated@users\.noreply\.github\.com> \| PseudoMotivated <122965701\+PseudoMotivated@users\.noreply\.github\.com>$' || true
git diff --cached -U0 | grep -E '^\+[^+]' \
  | grep -Eo '[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}' \
  | grep -vE 'noreply\.github\.com$|example\.(com|org|net)$' || true
```

On violation, amend/rewrite before pushing; do not patch forward with a second commit.

## Upstream Fidelity & Auth

- **No custom OAuth flows** for GitHub or third-party agent harnesses (Antigravity, Codex, Claude). Mirror upstream Cloudroom's native login flows (`gh` / `/api/desktop/logins`, `agy acp --login --disable-telemetry` + `agy models`, OpenAI Device Code flow for Codex, standard OAuth/API key files for Claude).
- Keep upstream `core/` unmodified.
- Keep upstream `gui/` changes on `main` limited to `patches/gui-selfhost-bootstrap.patch`.
- Put optional UI tweaks on the `ui-custom` branch under `patches/ui/` using `ops/ui-patches.sh`, and keep `ui-custom` merged with `main`.
- Run `bash ops/upstream-check.sh` after changing any patch file.

## Domain Modeling

- Model control-plane lifecycles, policies, and delivery states as explicit Rust sum types with checked transitions in `crates/protocol`.
- Keep `cloudroom-stdb-bridge` stateless; store durable state in SpacetimeDB (`crates/stdb-module`).

## CI Builds & Self-Update Deployment

- Prefer GitHub Actions (`gh workflow run ci.yml --ref <branch> && gh run watch <run-id>`) over compiling heavy Rust/WASM release targets inside resource-capped sandbox containers.
- On servers configured with `ops/systemd/cloudroom-selfupdate.path`, `/usr/local/bin/cloudroom-self-update` runs on the control-plane host (e.g., from a Local thread or host shell — not from inside nested Cloud sandboxes). After a green CI run or release tag, deploy atomically with automatic `/health` rollback:

```bash
cloudroom-self-update --ci main       # latest passing ci.yml artifact on branch
cloudroom-self-update --release       # latest GitHub Release (verifies SHA256SUMS.txt)
cloudroom-self-update --status        # inspect last update result and log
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
