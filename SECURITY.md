# Security Policy

## Supported Versions

Security fixes are applied to `main` and released on the latest `v0.1.x` tag.

## Trust Boundaries

- **SpacetimeDB** listens on `127.0.0.1:3000` only and is restricted to loopback via systemd (`IPAddressDeny=any`, `IPAddressAllow=localhost`).
- **LXD** is accessed over its local Unix socket only (`core.https_address` must remain unset).
- **Web UI exposure** runs through `tailnet-gui-proxy` and `tailscale serve` (private tailnet only, never `tailscale funnel`).
- **Privileged host updates** run solely through the allowlisted `cloudroom-selfupdate.path` / `cloudroom-selfupdate.service` watcher reading validated requests from `/var/lib/cloudroom-selfupdate/inbox/spec.json`.
- **Sandboxes** run as unprivileged LXD containers (`security.privileged=false`) behind `cloudroom-sandbox-acl`, blocking lateral container traffic, RFC1918 ranges, link-local, and Tailscale CGNAT while permitting DNS, DHCP, control-plane callbacks (`9860`), and public egress.

## Reporting a Vulnerability

Do not open a public issue for security vulnerabilities.

Report vulnerabilities privately through GitHub Security Advisories for this repository (`Security` -> `Advisories` -> `New draft security advisory`). Include:

- Affected component and version/commit
- Steps to reproduce or proof of concept
- Impact assessment and any suggested mitigation
