<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-124: A hosted control plane takes its address from Temps Cloud

**Status:** Proposed — implemented
**Date:** 2026-12-02
**Related:** [ADR-045](./045-console-access-through-cloud.md) (the
Cloud-managed sign-in of a hosted plane),
[ADR-051](./051-public-ingress-surface.md) (public ingress URL)

## Context

Temps Cloud runs control planes and serves each one's console at
`https://<client id>.<console domain>`. The plane does not know that address:
`external_url` starts unset, so links in emails, OAuth redirects, webhook URLs
and the API address given to deployed apps are all `http://localho.st`. Nobody
who signs up for a hosted plane can be expected to find and set that setting.

## Decision

1. **The plane asks.** With `Capability::HostedDefaults` negotiated, it sends
   `hosted_defaults_request` on the management channel after every connection
   (so after a start and after linking), and again when a `heartbeat_ack`
   carries a `defaults_revision` it has not dealt with. The backend answers
   `hosted_defaults { revision, external_url }`, without an address for an
   instance it does not host. An answer nobody asked for is ignored.
2. **The plane checks.** The address must be a bare `https` origin whose first
   label is the client id of the Cloud-managed sign-in provider, under a domain
   of at least two labels. The plane got that client id from its bootstrap
   file, not over this channel. An instance without that provider is not hosted
   and takes nothing.
3. **The operator's value stands.** `external_url` is written only while it is
   unset, or still what Cloud supplied (`cloud.supplied_external_url`). Setting
   another value keeps it for good; clearing it hands it back on the next
   answer. Writes are audited (`CLOUD_EXTERNAL_URL_SUPPLIED`), and Settings
   says where the value came from.
4. **`public_ingress_url` is left unset.** Unset, it falls back to
   `external_url`, so callbacks already go to the console host. Set to the
   console host, it would become a public-only hostname the day the operator
   changed `external_url`, and lock them out of the console at the address
   Temps Cloud opens.

Applying is best effort and off every request path. A failure is logged and
asked for again after the next heartbeat; a refusal is logged once per
revision. While Cloud is down, what was applied keeps working.

## Consequences

- A hosted plane has a working address without setup, existing ones after their
  next connection.
- Self-hosted instances, linked or not, are unchanged.
- A compromised Cloud answer can at most point a plane at its own label under
  another domain, and only where the operator chose no address.
