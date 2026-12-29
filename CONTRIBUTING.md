# Contributing

## Prerequisites

- Rust 1.97+ with `wasm32-unknown-unknown`, `clippy`, and `rustfmt`
- Node.js 24+ and pnpm 10+ (for plugin tests and GUI release packaging)
- Ansible Core and LXD 5.21+ on Ubuntu 24.04 x86-64 (for infra checks and E2E)

## Local Verification

```bash
# Rust lint, tests, and WASM module build
cargo clippy --locked --workspace --exclude cloudroom-stdb-module --all-targets -- -D warnings
cargo test --locked --workspace --exclude cloudroom-stdb-module
cargo build --locked --release -p cloudroom-stdb-module --target wasm32-unknown-unknown

# Scripts, Ansible playbooks, and upstream patch compatibility
for f in ops/*.sh e2e/*.sh; do bash -n "$f"; done
ANSIBLE_CONFIG=infra/ansible.cfg ansible-playbook -i localhost, --syntax-check infra/host.yml infra/server.yml
bash ops/upstream-check.sh

# Plugin tests
(cd plugin && node --experimental-strip-types --test test/sync.test.ts)
```

For end-to-end verification across real LXD containers:

```bash
bash e2e/run-lxd-blackbox-e2e.sh
bash e2e/run-appliance-blackbox-e2e.sh ./dist <outer-lxd-pool>
```

## Upstream Patch Boundary

- Keep upstream `davidondrej/cloudroom` `core/` unmodified.
- On `main`, keep upstream `gui/` changes strictly inside `patches/gui-selfhost-bootstrap.patch`.
- Optional UI changes belong on `ui-custom` as separate patches under `patches/ui/`.

## Pull Requests

- Open an issue first for architectural changes or new deployment surfaces.
- Keep each pull request scoped to one change and link the relevant issue (`Closes #N`).
- Run the local verification commands above before requesting review.
- Do not include secrets, credentials, or environment-specific paths in commits or fixtures.
