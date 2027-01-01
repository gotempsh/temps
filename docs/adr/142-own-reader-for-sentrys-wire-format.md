<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-142: Our own reader for Sentry's wire format

**Status:** Accepted
**Date:** 2026-12-29
**Related:** [ADR-111](./111-error-tracking-gaps-against-sentry.md) (error tracking)

## Context

Temps accepts what Sentry's SDKs send. To read events, sessions and browser reports it
linked `relay-event-schema` and `relay-protocol`, two crates of Sentry's Relay, from a git
dependency pinned to Relay 25.9.0.

Relay is published under the Functional Source License (FSL-1.1-Apache-2.0). Each release
becomes available under Apache-2.0 two years after it was published; until then the FSL
applies, which is not an open-source licence. Temps is MIT OR Apache-2.0, and
`cargo deny` allowed eight crates in its binary through exceptions to the licence list.
Upgrading Relay would not have ended that: every newer version starts its own two years.

Temps used little of it: some thirty fields of an event, two session types and the CSP
report. For that `Cargo.lock` held eight Relay crates and 25 others nothing else needs, one
of them an empty stand-in for a crate that brought in a vulnerable library nothing called.

## Decision

`crates/temps-sentry-protocol` reads the parts of the format Temps ingests, and no Relay
crate is a dependency.

- It starts from **Relay 24.12.1**, released on 21 December 2024 and so available under
  Apache-2.0 since 21 December 2026. What the format gained since then comes from Sentry's
  public documentation, from MIT-licensed SDKs and from payloads captured from those SDKs.
  Relay releases less than two years old are not a source.
- The crate is **Apache-2.0**, not MIT OR Apache-2.0, because part of it is adapted. The
  adapted files keep Sentry's copyright notice and say they were changed.
  `scripts/source_attribution.py` checks the headers.
- [`PROVENANCE.md`](../../crates/temps-sentry-protocol/PROVENANCE.md) records, per file, what
  was adapted, what is new, and which sources may be used. It also lists the parts of the
  format Temps does not support.
- A test in the crate fails if a Relay crate returns to `Cargo.lock`. `deny.toml` has no
  exception for the FSL any more, so `cargo deny` fails too.

Stored events, grouping fingerprints and the HTTP API stay as they were, apart from the
reader's own size limits and a few malformed or unsupported inputs. What Temps made of
some 400 inputs, real SDK envelopes among them, was recorded with the previous parser and
is compared in `temps-error-tracking`'s tests.

## Consequences

- Error tracking no longer needs an exception to the licence list.
- 33 packages leave `Cargo.lock`, and with them the patched `opentelemetry-proto`.
- Changes to the format are ours to follow. SDKs keep old servers working and Temps stores
  events as they were sent, so a new field is kept before anything here reads it.
- Someone who takes Temps under MIT gets this crate under Apache-2.0, as with other
  Apache-2.0 dependencies.

## Alternatives considered

- **Stay on Relay 25.9.0.** It becomes Apache-2.0 two years after its release. Until then
  the exceptions stay, and any upgrade starts the wait again.
- **Depend on Relay 24.12.1.** Apache-2.0 today, but a frozen git dependency that
  brings crates of its own, for the same few fields.
- **Copy Relay's crates into this repository.** All of their code to maintain, most of it
  for features Temps does not have (normalization, data scrubbing, Relay's own metadata).
- **Use the `sentry-types` crate** (MIT). It is made for SDKs, which write the format. It
  rejects a whole event for one field of the wrong type, and a server has to keep the rest.
- **Write it without looking at Relay.** Possible, but the exact handling of malformed
  fields decides how events are grouped, and 24.12.1 may be used for it.
