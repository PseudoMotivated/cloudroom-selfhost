# Optional UI Patches (`ui-custom` branch)

This branch stacks optional Cloudroom UI customizations on top of `main` without polluting the upstream-compatible self-hosted control plane.

## Workflow

1. Edit UI files in a checkout of `davidondrej/cloudroom` (on top of `patches/gui-selfhost-bootstrap.patch`).
2. Export your UI changes into a clean, named patch (automatically excludes the 4 core bootstrap files):
   ```bash
   bash ops/ui-patches.sh export /path/to/cloudroom 01-my-ui-tweak
   ```
3. Commit the patch on `ui-custom` and push — GitHub Actions (`ci.yml` + daily `upstream-drift.yml`) automatically verifies that every `patches/ui/*.patch` applies cleanly to upstream `davidondrej/cloudroom`.
4. Anyone who wants your UI edits runs:
   ```bash
   bash ops/ui-patches.sh apply /path/to/cloudroom
   ```
