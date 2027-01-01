<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: Apache-2.0
-->

# Where this crate comes from

This crate is licensed under Apache-2.0 (the text is in [`LICENSE`](../../LICENSE)
at the root of the repository). Part of it is adapted from Sentry's Relay; the rest
is written for Temps. Update this file with every change that brings in something new.

## The Relay version used

Relay **24.12.1**, commit `a0baec224b407fc12aef3e57250f535a6f6d6a57`, released on
21 December 2024. Its `LICENSE.md` is the Functional Source License
FSL-1.1-Apache-2.0, "Copyright 2018-2024 Functional Software, Inc. dba Sentry",
which also grants the Apache License 2.0 from the second anniversary of the release:
21 December 2026. It was used from a checkout of that one commit after that date.
Relay ships no `NOTICE` file.

## What may be used here

| Source | Licence | For |
|---|---|---|
| Relay 24.12.1 or older | Apache-2.0 since the second anniversary of each release | Code, with Sentry's notice kept |
| Sentry's documentation (develop.sentry.dev, docs.sentry.io) | FSL | Facts about the format; never its text or examples |
| `getsentry/sentry-data-schemas`, the `sentry-types` crate, Sentry SDKs whose own `LICENSE` is MIT | MIT | Reference; check the licence of each before use |
| Payloads captured from those SDKs | | Test fixtures |
| W3C specifications and MDN | | Facts about browser reports |

Not the source, changelog, commits or issues of any Relay release less than two years
old, whether read directly, on docs.rs or from memory. That holds for reviewing this crate
too. If it is unclear whether a source may be used, do not use it.

## File by file

| File | Adapted from Relay 24.12.1 | New |
|---|---|---|
| `src/envelope.rs` | The wording of six framing errors, from `relay-server/src/envelope.rs` | The parser, the header types, the limits and the DSN peek. Item type names are from Sentry's documentation |
| `src/event.rs` | The rules: which fields and older names exist, and how each reads a value of the wrong type. From `relay-event-schema/src/protocol/` (`event.rs`, `exception.rs`, `stacktrace.rs`, `thread.rs`, `types.rs`, `user.rs`) and `relay-protocol/src/impls.rs` | All code: it reads borrowed JSON when asked, where Relay builds annotated copies |
| `src/session.rs` | The fields, defaults and counting rules of `relay-event-schema/src/protocol/session.rs` | The row limit, saturating sums and the `unhandled` status, from the [sessions specification](https://develop.sentry.dev/sdk/telemetry/sessions/) 1.6.0 |
| `src/security.rs` | The CSP part of `relay-event-schema/src/protocol/security_report.rs`: field aliases, messages, culprit, tags and address handling | The structure, the size limits and the output as plain JSON; `webrtc` from [CSP Level 3](https://www.w3.org/TR/CSP3/), `fenced-frame-src` from [MDN](https://developer.mozilla.org/en-US/docs/Web/HTTP/Reference/Headers/Content-Security-Policy/fenced-frame-src); the `blocked-host` tag, see below |
| `src/lib.rs`, `src/hostile_tests.rs`, every `mod tests` | | All |

Temps previously linked Relay 25.9.0. That build was run as a black box to record what
Temps stores for a set of inputs (`crates/temps-error-tracking/testdata/sentry/expected`),
and the new reader is compared with the recordings. Its source was not used. One rule here
comes only from the recordings: reports that block an `http` or `https` address have a
`blocked-host` tag with its host, without the port, and other addresses have none.

The fixtures in `crates/temps-error-tracking/testdata/sentry` are envelopes captured from
small programs using the MIT-licensed SDKs for Node.js and browsers 11.29.0, Python 3.1.0
and 2.x, Go and Rust 0.49.6, with paths, hosts and identifiers replaced, and tables of
input written for Temps.

## Compared with Sentry's current format

Relay 24.12.1 is from December 2024. What Sentry's public documentation describes beyond
it, as of December 2026:

| New in the format | In Temps |
|---|---|
| Session status and count `unhandled` | Read here, counted as an errored session, not as a crash |
| `log`, `trace_metric` and streamed `span` items | Item types read here, payloads by `temps-error-tracking` |
| Trace attachments; attachment placeholders | Recognised, and reported as unsupported instead of stored as a file of the event |
| CSP directives `webrtc` and `fenced-frame-src` | Read here |
| Contexts such as `flags`, `page` and `unity`; the frame's `source_link` | Kept: Temps stores the event as it was sent |
| Uploading attachments separately | Not supported: Temps has no such upload endpoint, and SDKs use it only when the server offers it |
| `profile` and `profile_chunk` items, `event.flamegraph` | Not supported: Temps has no profiling |
| `replay_video` items | Not supported: Temps plays browser replays only |
| `unreal_report` and `form_data` items, minidumps | Not supported: Temps does not process native crash dumps |
| `metric_buckets` items | Not supported: SDKs do not send them, only Relay does |
| `sdk.settings.infer_ip` | Not read for events. Temps does not add the sender's address to an event, but it does locate the event by it |
| Expect-CT, Expect-Staple and HPKP reports | Not supported: browsers no longer send them |

An unsupported item is counted and reported as such; it never rejects the envelope.
