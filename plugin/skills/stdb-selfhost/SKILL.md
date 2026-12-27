---
name: stdb-selfhost
description: Inspect and sync the self-hosted SpacetimeDB control plane and LXC sandboxes via `room-cli stdb`.
---

# Self-Hosted SpacetimeDB Control Plane

Use `room-cli stdb` to inspect or reconcile the local SpacetimeDB + Incus/LXD control plane (`cloudroom-stdb-bridge`):

```sh
room-cli stdb status --json     # bridge, SpacetimeDB, and Incus/LXD health + counts
room-cli stdb sync --json       # force full project, thread, and event mirror to SpacetimeDB
room-cli stdb sandboxes --json  # list LXC sandboxes tracked in SpacetimeDB
room-cli stdb loops --json      # list SpacetimeDB-scheduled loops
```

SpacetimeDB stays bound strictly to `127.0.0.1:3000`; this plugin communicates only through `cloudroom-stdb-bridge` (`127.0.0.1:9860`) using the configured desktop token.
