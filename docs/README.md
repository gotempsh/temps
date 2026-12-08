# Temps Documentation

These docs are rendered at [temps.sh/docs](https://temps.sh/docs).

Start with [What Temps supports](capabilities/page.mdx): platforms, server
layouts, upgrades, backups and observability on one page.

The documentation uses MDX (Markdown + JSX) and is pulled into the
[temps-landing](https://github.com/gotempsh/temps-landing-new) site at build time.

## Operational runbooks

- [Production hardening checklist](howto/production-hardening/page.mdx)
- [Troubleshooting](reference/troubleshooting/page.mdx)
- [Restore a Temps instance from S3](howto/restore-instance-from-s3/page.mdx)
- [Test multi-node over WireGuard locally](howto/test-multi-node-wireguard/page.mdx)

## Feature configuration

- [Background workers and deployment health probes](deploy/docker-containers/page.mdx#background-workers)
- [Docker Compose security exceptions](features/compose-security-policies.md)
- [Docker Compose volumes](features/compose-volumes.md)

## Architecture proposals

- [Distributed runtime health and worker uptime](adr/053-distributed-runtime-health-and-worker-uptime.md)
  (in progress; engine foundations, single-host and Docker-free control-plane design)
