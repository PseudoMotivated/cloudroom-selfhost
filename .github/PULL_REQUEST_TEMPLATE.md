## Summary

<!-- Short description of what changed and why. Link issues with "Closes #N". -->

## Verification

- [ ] `cargo clippy --locked --workspace --exclude cloudroom-stdb-module --all-targets -- -D warnings`
- [ ] `cargo test --locked --workspace --exclude cloudroom-stdb-module`
- [ ] `cargo build --locked --release -p cloudroom-stdb-module --target wasm32-unknown-unknown`
- [ ] `bash ops/upstream-check.sh` (if touching `patches/` or SpacetimeDB schema)
- [ ] `ANSIBLE_CONFIG=infra/ansible.cfg ansible-playbook -i localhost, --syntax-check infra/host.yml infra/server.yml` (if touching `infra/` or `ops/`)
