# cloudroom-selfhost

Run [Cloudroom](https://github.com/davidondrej/cloudroom) on your own Ubuntu host. Give each agent thread an isolated LXD sandbox, keep thread history in SpacetimeDB, and open the Cloudroom web UI over your private Tailscale network.

[Install](#install) · [Run agents](#run-agents) · [Update and recover](#update-and-recover) · [Architecture](#architecture) · [Contribute](#contribute)

## Install

Use an Ubuntu 24.04 x86-64 host with Ansible Core and LXD 5.21 or newer. LXD needs a `btrfs` or `zfs` storage pool and local Unix socket access for your account. Leave `core.https_address` unset.

Clone the repo and preview the host changes.

```bash
git clone https://github.com/PseudoMotivated/cloudroom-selfhost.git
cd cloudroom-selfhost
bash ops/host/bootstrap-host.sh --dry-run
```

Install the [latest release](https://github.com/PseudoMotivated/cloudroom-selfhost/releases/latest) after reviewing the preview.

```bash
bash ops/host/bootstrap-host.sh --release latest
```

The installer creates the `cloudroom-server` appliance, attaches the persistent `cloudroom-data` volume, and builds the initial sandbox template. To pin an installation, pass a tag from [GitHub Releases](https://github.com/PseudoMotivated/cloudroom-selfhost/releases) to `--release`.

### Open Cloudroom

Enable MagicDNS and HTTPS on your tailnet, then sign in to Tailscale from the appliance.

```bash
lxc exec cloudroom-server -- tailscale up
lxc exec cloudroom-server -- systemctl enable --now cloudroom-tailscale-serve.service
lxc exec cloudroom-server -- tailscale serve status
```

Open the HTTPS URL shown by `tailscale serve status` from a device on your tailnet.

## Run agents

In Cloudroom, select **LXD Sandbox** when choosing where to run a thread. Cloudroom clones a sandbox from the active template using copy-on-write storage. Idle sandboxes can stop to free capacity. When the retention policy deletes a sandbox, its filesystem is discarded and its thread history stays in SpacetimeDB.

<details>
<summary>Install custom ACP agents</summary>

1. In the appliance, declare agents under `cloudroom_acp_agents` in `/etc/cloudroom-selfhost/local.yml`. Use the [ACP agent recipe](ops/sandbox/acp-recipes/muse.json) as a starting point.
2. Run `cloudroom-self-update --apply` to render `/etc/cloudroom-selfhost/acp-agents.json` and register the agents in Cloudroom.
3. Set `ACP_AGENTS_MANIFEST="/etc/cloudroom-selfhost/acp-agents.json"` in `/etc/cloudroom-selfhost/self-update.conf`.
4. Run `cloudroom-self-update --template main` to build and verify a template containing those agents. Choose the agent and **LXD Sandbox** in Cloudroom.

</details>

## Update and recover

Run `cloudroom-self-update` inside the appliance as `cloudroom-ctrl`. Preview the server changes and inspect the Ansible diff in the status log.

```bash
cloudroom-self-update --plan
cloudroom-self-update --status
```

After reviewing the diff, apply the update and check the active template and last update result.

```bash
cloudroom-self-update --apply
cloudroom-self-update --status
```

`--apply` converges the services and promotes the release template. To pin an update, pass the same release tag to `--plan` and `--apply`.

<details>
<summary>Update individual components or roll back a template</summary>

- `cloudroom-self-update --release` installs the bridge and SpacetimeDB module from the latest GitHub release. Pass a release tag to pin it.
- `cloudroom-self-update --ci main` installs the bridge and module from the latest passing CI build on `main`.
- `cloudroom-self-update --gui ui-custom` builds and installs the GUI from the `ui-custom` branch.
- `cloudroom-self-update --template main` stages a sandbox template and promotes it only after the canary passes.
- `cloudroom-self-update --template-rollback` restores the previous template as active.

</details>

### Back up and restore

Back up `cloudroom-data` from the outer LXD host. The volume holds SpacetimeDB data and publishing identity, Cloudroom data, configuration, and Tailscale identity. Set `POOL` to the LXD storage pool that holds the volume. Stopping the appliance pauses Cloudroom while the export runs.

```bash
lxc stop cloudroom-server --timeout 120
lxc storage volume export "$POOL" cloudroom-data cloudroom-data.tar.gz --volume-only
lxc start cloudroom-server
```

Keep the archive off-host. On the replacement host, set `POOL` to the destination pool and `RELEASE` to the release tag you want to restore. Import the volume before provisioning the appliance.

```bash
lxc storage volume import "$POOL" cloudroom-data.tar.gz cloudroom-data
bash ops/host/bootstrap-host.sh --release "$RELEASE" -e "host_storage_pool=$POOL"
```

<details>
<summary>Import history from an existing Cloudroom installation</summary>

The [migration tools](ops/migrate/) read from existing Cloudroom data, merge into a destination SQLite database, and then import into SpacetimeDB. Run the first command on the machine with the existing Cloudroom Connect credentials. Copy the staging database and your local SQLite backup to the appliance before running the merge and import there.

```bash
node ops/migrate/migrate-pull-remote.mjs --db ~/.gui-cloudroom/cloudroom.db --out ./migrate-staging
```

```bash
python3 ops/migrate/migrate-merge-sqlite.py \
  /var/lib/cloudroom-gui/cloudroom.db ./local-backup.db ./migrate-staging/remote-staging.db
cloudroom-consolidate --db /var/lib/cloudroom-gui/cloudroom.db --batch-size 50 --limit-events 500
```

</details>

## Architecture

Ansible provisions a persistent Cloudroom appliance on the outer LXD host. Inside the appliance, a stateless bridge implements Cloudroom's APIs, SpacetimeDB stores control-plane state, and nested LXD runs disposable agent sandboxes.

- **Browser access.** Tailscale Serve provides HTTPS on the tailnet. SpacetimeDB listens only on loopback, and LXD uses its local Unix socket.
- **Sandbox isolation.** Unprivileged containers use an isolated bridge that blocks lateral traffic and private networks. Agent sandboxes reach the Cloudroom APIs through a per-machine authenticated gate.
- **Host privileges.** Cloudroom runs as an unprivileged service. A dedicated systemd updater validates and applies privileged update requests.

Report vulnerabilities through [GitHub Security Advisories](https://github.com/PseudoMotivated/cloudroom-selfhost/security/advisories/new).

<details>
<summary>Browse the source and architecture decisions</summary>

- [SpacetimeDB module](crates/stdb-module/) stores durable control-plane state and applies transactional reducers. The [HTTP bridge](crates/stdb-bridge/) serves Cloudroom APIs and coordinates sandbox lifecycle and updates.
- [Protocol types](crates/protocol/) define lifecycle and update transitions shared by the module and bridge. The [LXD driver](crates/lxc-driver/) handles Unix-socket calls, sandbox cloning, and container lifecycle.
- [Ansible playbooks](infra/) provision the appliance and its services. [Host tooling](ops/host/), [sandbox tooling](ops/sandbox/), and [release tooling](ops/release/) handle bootstrap, templates, packaging, and upstream verification.
- The [Cloudroom plugin](plugin/) mirrors projects, threads, and events into SpacetimeDB and registers the LXD providers. The [GUI bootstrap patch](patches/gui-selfhost-bootstrap.patch) adds self-hosted startup and headless Codex device-code login.
- The [architecture decision register](isnad/index/INDEX.md) records the project's architectural and operational decisions.

![Diagram comparing cohesive domain modules with a monolith that mixes responsibilities](assets/modularity-good-bad.jpg)

</details>

## Contribute

<details>
<summary>Verify changes</summary>

Run the [black-box suites](e2e/) on real LXD instances. For the appliance suite, stage the release files in `./dist` and set `POOL` to the outer LXD storage pool name.

```bash
bash e2e/run-lxd-blackbox-e2e.sh
bash e2e/run-appliance-blackbox-e2e.sh ./dist "$POOL"
bash ops/release/upstream-check.sh
python3 ops/release/comment-lint.py --check
python3 isnad/scripts/reglint check --dir isnad/entries --strict --format human
```

</details>

<details>
<summary>Customize the upstream GUI</summary>

Upstream Cloudroom Core is used as shipped. The GUI on `main` carries the [self-host bootstrap patch](patches/gui-selfhost-bootstrap.patch). Additional UI patches live on the [ui-custom branch](https://github.com/PseudoMotivated/cloudroom-selfhost/tree/ui-custom) under `patches/ui/`.

```bash
git switch ui-custom
bash ops/release/ui-patches.sh apply /path/to/cloudroom
bash ops/release/ui-patches.sh export /path/to/cloudroom 01-my-change
```

</details>

## License

[Apache-2.0](LICENSE)
