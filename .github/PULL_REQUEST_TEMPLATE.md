## Summary

<!-- Short description of what changed and why. Link issues with "Closes #N". -->

## Verification

- [ ] `cargo clippy --locked --workspace --exclude cloudroom-stdb-module --all-targets -- -D warnings`
- [ ] `cargo build --locked --release -p cloudroom-stdb-bridge --bin cloudroom-stdb-bridge`
- [ ] `cargo build --locked --release -p cloudroom-self-update --bin cloudroom-self-update-apply`
- [ ] `cargo build --locked --release -p cloudroom-stdb-module --target wasm32-unknown-unknown`
- [ ] `python3 ops/release/comment-lint.py --check`
- [ ] `python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human`
- [ ] `bash ops/release/upstream-check.sh` (if touching `patches/` or SpacetimeDB schema)
- [ ] `ANSIBLE_CONFIG=infra/ansible.cfg ansible-playbook -i localhost, --syntax-check infra/host.yml infra/server.yml` (if touching `infra/` or `ops/`)
- [ ] Black-box E2E verified (`bash e2e/run-lxd-blackbox-e2e.sh`); no non-E2E tests added
