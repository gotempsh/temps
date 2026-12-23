<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-128: A DNS provider can be limited to part of its zones

**Status:** Accepted
**Date:** 2026-12-08

Related: ADR-031 (managed DNS records and Cloudflare's proxied mode), ADR-069 (make it reachable).

## Context

An operator with `example.com` at Cloudflare wants Temps to publish apps as `<name>.apps.example.com`, and wants a guarantee that Temps never adds, changes or removes any other record in `example.com`, even though the Cloudflare token can edit the whole zone.

Temps had no way to say that. A managed domain must be a zone apex: verifying `apps.example.com` fails with "the provider hosts it in zone 'example.com'; manage 'example.com' instead", because record names are computed relative to the managed domain and a sub-zone origin would make them wrong. Managing `example.com` then lets every writer (deployment and generated hostnames, reachability, tunnels, ACME DNS-01, email DNS, domain delivery, the record editor) touch any name in it.

## Decision

### D1. The scope is a column on the provider

`dns_providers.record_scope` (`text[]`, nullable) lists the domains the provider may touch; each admits itself and every name under it. NULL, the default for every existing provider, keeps whole zones. It is set when a provider is added or edited, in the console and through `POST`/`PUT /dns-providers`, and the audit log records the value it was set to.

It is on the provider, not on the managed domain, because the provider (its token) is what can write: one rule per credential holds for every zone that credential reaches, including zones added later. The managed domain stays the real zone (`example.com`), so zone lookups, record names and ACME challenge names are unchanged.

### D2. Enforced where provider clients are made

`DnsProviderService::create_provider_instance` wraps the client of a scoped provider in `ScopedDnsProvider`. Every DNS read and write Temps makes through a configured provider goes through a client made there, so no caller can forget the check.

One call does not: the reachability token check (`reachability/token_check.rs`) asks Cloudflare directly, with the token being checked and before any provider row exists, whether it may edit DNS. It posts `temps-permission-check.<zone> A not-an-address`, which Cloudflare refuses as invalid content, so nothing is created; if Cloudflare ever accepted it, the check deletes the record it got back at once. It has no provider, and so no scope, to apply.

A scope needs a provider that writes one record at a time. Namecheap's only write API replaces every host in the zone, so a change to an in-scope name would also rewrite the names outside it: saving a scope on a Namecheap provider fails with `DnsError::RecordScopeNeedsPerRecordWrites`, and `ScopedDnsProvider` refuses every write through such a provider as a second line of defence. A manual provider writes nothing, so it has nothing to scope.

- A create, update, upsert, delete or remove of a record whose name is not in the scope fails with `DnsError::OutsideRecordScope`, naming the operation, the record, the zone, the provider and the scope, before the provider is called. An update or delete by record ID reads the record first, so a record outside the scope cannot be changed or moved through its ID.
- "Under" is by whole labels, ASCII case-insensitive and ignoring a trailing dot: `apps.example.com` admits `apps.example.com`, `*.apps.example.com` and `_acme-challenge.myapp.apps.example.com`, and refuses `example.com`, `evilapps.example.com` and `apps.example.com.attacker.test`.
- Ownership registry records (`_temps-owned-a.<name>`) sit under the name they mark, so an in-scope record's marker is in scope too.

### D3. Records outside the scope are not read either

Listing a zone returns only the records in the scope, and asking for one record by a name outside it fails like a write does. Temps then never shows, compares against or decides from records it may not manage: the record editor lists the scope only, and a planner never reports "a record someone else created is already there" for a name it could not change anyway.

### D4. The planner offers what the scope allows

- An address in the scope is in the zone: "Straight to …" writes its record (DNS-01 certificate), and a new tunnel publishes its CNAME. Suggested addresses are `<project>.<scope entry>`.
- An address in the zone but outside the scope counts as unmanaged: only "a DNS record you add" is offered, with a warning saying which provider limits it and to what. When that option is not available either, the plan is blocked with the same reason.
- "Straight to …" asks whether the record is proxied when the zone's provider can proxy it, defaulting to the zone's setting. Cloudflare's free certificate covers one level below the zone only and ADR-031 refuses a deeper proxied record, so for `myapp.apps.example.com` the record is DNS only and the plan says why. Proxying such names needs Advanced Certificate Manager, which Temps does not detect.

### D5. The HTTP-01 address record goes through the same path

The domain page's HTTP-01 card offers to create the record the challenge needs (`app.example.com A <this server>`) with the provider that manages the zone (`GET`/`POST /domains/{domain_id}/address-record`). It writes through `ManagedDnsRecordService::set_managed_record` like every routing record (ADR-031), so an A, AAAA or CNAME record Temps does not own is never overwritten, and the conflict names the record and its current value. The value is the server's own detected public address, never one the client sends. A name outside the provider's scope is refused with `OutsideRecordScope` before any provider call, and the card offers the manual record with that reason. A provider that cannot write one record on its own (Namecheap rewrites the whole zone, a manual provider has no API) is reported as `provider_cannot_write`, naming the provider and record, instead of offering a create that would fail. The record is DNS only unless the operator turns the proxy on: HTTP-01 is checked over plain HTTP, which only passes a proxy that forwards `/.well-known/acme-challenge/` to this server without redirecting to HTTPS first.

## Consequences

- Writers outside the scope now fail loudly instead of writing: a preview domain or generated hostnames configured outside the scope report the refusal on their sync. The operator moves them under the scope or widens it.
- An update or delete by ID costs one extra zone listing on a scoped provider; the control plane does these rarely.
- Rolling back to a binary without the column ignores the scope (writes anywhere in the zone again); the column stays and applies again after upgrading.
- A full rollback that restores a database backup taken before the upgrade, or runs the down migration (which drops the column), loses every scope. After upgrading again the providers manage whole zones until each scope is set again, so note them before rolling back.
