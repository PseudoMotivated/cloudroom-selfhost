# Contributor & Agent Guidelines

## Branching & Upstream Compatibility

- `main` tracks vanilla upstream `davidondrej/cloudroom` `gui/` with only `patches/gui-selfhost-bootstrap.patch`. Keep `main` free of custom UI tweaks.
- Put optional interface customizations on the `ui-custom` branch under `patches/ui/` using `ops/ui-patches.sh`.
- Run `bash ops/upstream-check.sh` after changing any patch file.

## UI, Copy, & Documentation Rules

Every visual choice, label, and doc sentence must orient the user, communicate state, or reduce friction. If it only exists to show off how something was built, cut it.

1. **No context leakage.** Never bleed internal prompt constraints, build tools, test methodology, or database field names into user-facing copy, READMEs, or code comments (no "Zero Docker", "Real services, no mocks", "100% Client-Side", "Built with X", or raw schema terms like `relation: known`).
2. **No monospace eyebrows or tactical furniture.** Do not stamp uppercase tracking-spaced labels (`01 // OVERVIEW — ACTIVE`) above headers or cards. Let the heading speak for itself.
3. **No fake telemetry or static badges.** Only show status pills or indicators for exceptional or changing states (`DISCONNECTED`, `ERROR`, `SYNCING`). Never animate static states.
4. **Restrained color and layout.** Avoid generic purple/indigo neon gradients, glowing backdrop blurs, and identical rounded cards nested inside cards. Use whitespace, divider rules, type scale, and high-contrast neutrals with a single deliberate accent color.
5. **No decorative emojis.** Do not prefix headers, buttons, or navigation items with emojis. Use a single consistent icon set only where an icon adds clarity.
6. **Literal, plain copy.** Avoid startup-landing-page filler (*elevate, supercharge, unleash, seamless, intuitive, empower*) and sentences that repeat the button label next to them. Write direct nouns and verbs.
7. **Match the domain.** Avoid both generic purple SaaS templates and the second-order "oatmeal paper + editorial serif + terracotta + `//` headings" template. Fit the interface to a developer workspace.
