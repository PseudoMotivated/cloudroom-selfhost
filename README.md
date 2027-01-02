# cloudroom-selfhost

Run [Cloudroom](https://github.com/davidondrej/cloudroom) on your own Ubuntu server. Each agent thread can run in its own sandbox, with thread history stored on your server and browser access through your private Tailscale network.

## Install

Run the installer on your Ubuntu host.

```bash
curl -fsSL https://raw.githubusercontent.com/PseudoMotivated/cloudroom-selfhost/main/install.sh | bash
```

### What your host needs

- **Ubuntu 24.04 on x86-64** is the supported host for the appliance and its release builds.
- **LXD 5.21 or newer**, with local socket access for your account, supplies the network controls that isolate threads. A **`btrfs` or `zfs` storage pool** lets LXD start threads from fast, space-efficient copies of the sandbox template.
- **Ansible Core** applies the host and appliance configuration so it can be reapplied consistently.
- **A Tailscale network with MagicDNS and HTTPS enabled** gives Cloudroom a named, encrypted address you can open from devices on that network.

The installer checks LXD, storage, and Ansible Core before provisioning. If one is missing or unsupported, it stops and prints commands you can copy to fix it. Rerun the install command after applying the fix.

### What happens during setup

The installer creates the `cloudroom-server` appliance and attaches the persistent `cloudroom-data` volume. It deploys the Cloudroom web app, SpacetimeDB for thread history, and the bridge that connects Cloudroom to the database and sandboxes. It builds the first sandbox template and checks it by starting a trial sandbox before making the template available.

When the installer prompts you to sign in to Tailscale, open the sign-in link and approve the appliance on your network. Setup then enables HTTPS through Tailscale Serve and prints your private `https://<host>.<tailnet>.ts.net` URL. If no URL appears, check that MagicDNS and HTTPS are enabled and run `lxc exec cloudroom-server -- tailscale serve status` to see whether Cloudroom is being served.

<details>
<summary>Preview the install, pin a release, or set up Tailscale without a prompt</summary>

Clone the repository to inspect the script and preview the host changes.

```bash
git clone https://github.com/PseudoMotivated/cloudroom-selfhost.git && cd cloudroom-selfhost
./install.sh --dry-run
```

Run `./install.sh` from the checkout when you're ready. The default uses the latest release. To pin it, replace `vX.Y.Z` in `./install.sh --release vX.Y.Z` with a tag from [GitHub Releases](https://github.com/PseudoMotivated/cloudroom-selfhost/releases).

For unattended setup, supply a Tailscale auth key through the `TS_AUTHKEY` environment variable or pass it as `--tailscale-authkey KEY`. If you manage access separately, pass `--skip-tailscale` to skip Tailscale setup and the private HTTPS URL.

</details>

## Open Cloudroom and run a thread

1. Open the URL printed by the installer from a device signed in to the same Tailscale network. When the Cloudroom app loads, you're ready to set up a thread.
2. Open or create a project, start a thread, and choose an agent. If the provider asks you to sign in, complete its sign-in flow in Cloudroom.
3. Choose **LXD Sandbox** as the machine and send a prompt. Cloudroom starts an isolated container in seconds using copy-on-write storage, which shares the template's files and saves each sandbox's changes separately. When the agent replies, you've verified your first thread works.

Idle sandboxes can stop to free capacity. If your retention settings delete a sandbox, its files are discarded and the thread history stays available in Cloudroom.

<details>
<summary>Add custom agents with ACP</summary>

1. In the appliance, create or edit `/etc/cloudroom-selfhost/local.yml` and declare your agents as a YAML list under `cloudroom_acp_agents`. Use the fields from the `agents` list in the [example ACP recipe](ops/sandbox/acp-recipes/muse.json).
2. Apply the configuration from the Ubuntu host.

   ```bash
   lxc exec cloudroom-server -- cloudroom-self-update --apply
   ```

   The update renders `/etc/cloudroom-selfhost/acp-agents.json`, syncs the agents to the `provider-acp` plugin's `customAgents` setting, and sets `ACP_AGENTS_MANIFEST` in `/etc/cloudroom-selfhost/self-update.conf`. It builds a template and promotes it after a trial sandbox passes. Then choose your custom agent and **LXD Sandbox** in a new thread.

</details>

## Update and back up

New GitHub Releases are applied automatically. A systemd timer (`cloudroom-auto-update.timer`) checks every 15 minutes for a newer published release, queues an atomic release update through `cloudroom-selfupdate.service`, rolls back automatically if convergence or health checks fail, and skips retrying a failed release tag until a newer release is published. To disable automatic updates or change the interval, set `auto_update_enabled: false` or `auto_update_interval` in `/etc/cloudroom-selfhost/local.yml` and apply.

From the Ubuntu host, you can also apply the latest release immediately with one command.

```bash
lxc exec cloudroom-server -- cloudroom-self-update --apply
```

The updater switches to the appliance's service account automatically, applies the release configuration, and verifies the new sandbox template before making it active.

To review what would change before applying, run `--plan`. Use `--status` to read the plan and, after applying, check the last update result, logs, and active template.

```bash
lxc exec cloudroom-server -- cloudroom-self-update --plan
lxc exec cloudroom-server -- cloudroom-self-update --status
```

To pin an update, append the same release tag to `--plan` and `--apply`. If a template causes trouble, switch back to the previous verified template immediately.

```bash
lxc exec cloudroom-server -- cloudroom-self-update --template-rollback
```

<details>
<summary>Update the web app, database module, or sandbox template separately</summary>

- Install the bridge and database module from the latest GitHub release. Append a tag to pin it.

  `lxc exec cloudroom-server -- cloudroom-self-update --release`
- Install those same components from the latest passing CI build on `main`.

  `lxc exec cloudroom-server -- cloudroom-self-update --ci main`
- Build and install the web app from `ui-custom`.

  `lxc exec cloudroom-server -- cloudroom-self-update --gui ui-custom`
- Build and verify a new sandbox template before making it active.

  `lxc exec cloudroom-server -- cloudroom-self-update --template main`

</details>

<details>
<summary>Back up or restore Cloudroom data</summary>

Back up `cloudroom-data` from the Ubuntu host. This volume contains your thread history, Cloudroom configuration, and the identities used by SpacetimeDB and Tailscale. Set `POOL` to the LXD storage pool that holds the volume. Cloudroom pauses while the appliance is stopped for the export.

```bash
if lxc stop cloudroom-server --timeout 120; then
  lxc storage volume export "$POOL" cloudroom-data cloudroom-data.tar.gz --volume-only
  lxc start cloudroom-server
fi
```

Once the export succeeds, keep the archive on a separate machine or backup service. To restore, stop the original appliance before reusing its Tailscale identity. From a repository checkout on the replacement host, set `POOL` to the destination pool and `RELEASE` to the release tag you want to restore. Import the volume before provisioning the appliance.

```bash
lxc storage volume import "$POOL" cloudroom-data.tar.gz cloudroom-data &&
  bash ops/host/bootstrap-host.sh --release "$RELEASE" -e "host_storage_pool=$POOL"
```

Open Cloudroom on the replacement host and check that your projects and thread history are present.

</details>

<details>
<summary>Import history from an existing Cloudroom installation</summary>

Back up the appliance before importing. From a repository checkout on the machine with your existing Cloudroom Connect credentials, download your remote history into a staging database.

```bash
node ops/migrate/migrate-pull-remote.mjs --db ~/.gui-cloudroom/cloudroom.db --out ./migrate-staging
```

On the Ubuntu host, put your existing SQLite backup at `./local-backup.db` and copy the staging directory into the repository checkout. The [migration tools](ops/migrate/) merge both copies of your history into the appliance's database and then import records into SpacetimeDB.

```bash
lxc file push --mode 0600 ./local-backup.db cloudroom-server/root/local-backup.db
lxc file push --mode 0600 ./migrate-staging/remote-staging.db cloudroom-server/root/remote-staging.db
lxc exec cloudroom-server -- python3 - /var/lib/cloudroom-gui/cloudroom.db \
  /root/local-backup.db /root/remote-staging.db < ops/migrate/migrate-merge-sqlite.py &&
  lxc exec cloudroom-server -- cloudroom-consolidate --db /var/lib/cloudroom-gui/cloudroom.db \
    --batch-size 50 --limit-events 500
```

Open Cloudroom and check for the imported threads.

</details>

## Architecture

![Modularity standard: cohesive domain modules on the left, tangled monolith on the right](assets/modularity-good-bad.jpg)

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

</details>

## Contribute

All tests except E2E black-box tests are banned.

<details>
<summary>Run end-to-end checks on LXD</summary>

Run the [black-box suites](e2e/) on real LXD instances. For the appliance suite, stage the release files in `./dist` and set `POOL` to the outer LXD storage pool name.

```bash
bash e2e/run-lxd-blackbox-e2e.sh
bash e2e/run-appliance-blackbox-e2e.sh ./dist "$POOL"
bash ops/release/upstream-check.sh
python3 ops/release/comment-lint.py --check --strict-ratchet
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
