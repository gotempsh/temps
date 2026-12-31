<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-129: Post-quantum cryptography migration

**Status:** Proposed — D1 and the leaf keys of D6 implemented
**Date:** 2026-12-03

## Context

On 1 December 2026 the NSA published a cybersecurity advisory urging
immediate action toward post-quantum cryptography. One public reading of it
([Valsorda, "What to Make of the NSA Advisory"](https://words.filippo.io/nsa-advisory/))
is that 256-bit elliptic curves (P-256, X25519, Ed25519) may be weaker than
believed, and it recommends, in order:

1. stop relying on 256-bit ECC key exchange, by moving to ML-KEM hybrids such
   as X25519MLKEM768;
2. prepare authentication to move to ML-DSA, with P-384 or RSA 3072 as a
   stopgap;
3. plan for the full move.

The two halves differ in urgency. Key exchange protects confidentiality, and
traffic recorded today can be decrypted whenever the key exchange falls, so
every day of delay adds exposed data. Authentication is only attackable from
the moment a forgery is possible, but a trust anchor that lives for years (a
CA, a compiled-in root) has to be replaced before that moment, and replacing
it takes a migration.

Symmetric encryption (AES-256-GCM) and hashes (SHA-256, HMAC, Argon2) are
not in question: data at rest, password storage and hash chains are
unaffected.

### What the code did before this ADR

Checked in the code at the time of writing.

| Path | Mechanism | Key exchange |
|---|---|---|
| Visitor to the proxy (`temps-proxy`, `temps-edge`) | Pingora on the vendored OpenSSL 3.6; no group list is set | X25519MLKEM768 by OpenSSL's default list. Inferred, never measured. |
| Visitor to an edge node's public listener (`temps-node-agent`, ADR-119) | rustls, process-default provider | Classical only |
| Control plane to node agent, node to the control plane's node API | rustls, `ring` named at the call site | Classical only |
| Outbound HTTPS through a default reqwest client, which is most outbound HTTPS (webhooks, provider APIs, integrations) | Not rustls: reqwest's default backend is native-tls, the OpenSSL compiled into the binary on Linux and the system library on macOS | Linux: X25519MLKEM768 by OpenSSL's default list, never measured. macOS: P-256, P-384 and P-521 only |
| reqwest clients built with `use_rustls_tls()` (node client, remote service client, plugin catalog, Kubernetes import), SMTP, WebSocket, gRPC, Docker over TLS, ACME (lettre, tungstenite, tonic, bollard, instant-acme) | rustls, process-default provider | Classical only |
| PostgreSQL data sources (`tokio-postgres`) and uptime probes | rustls, `ring` | Classical only |
| The control plane's own database (sqlx) | native-tls, because `temps-database` enables it and sqlx prefers it over rustls when both are compiled in: OpenSSL on Linux, Secure Transport on macOS | Decided by the server, see D8 |
| S3, Sigstore, OTLP over HTTP | rustls with `aws-lc-rs` | Hybrid where the server supports it |
| SSH to nodes | russh | `mlkem768x25519-sha256` with OpenSSH 9.9 or newer |
| Sealed requests and edge certificate bundles (`temps_core::ecies`, `sealed_request`) | X25519 + HKDF-SHA256 + AES-256-GCM to the node's static X25519 key | Classical only |
| WireGuard mesh | Curve25519, no preshared key (finding `wg-2` of the ADR-020 audit) | Classical only |

A deployment's secrets travel inside WireGuard, inside TLS, inside a sealed
request, and all three rested on the same curve class.

| Key Temps creates | Algorithm | Lifetime |
|---|---|---|
| Public certificate leaf keys (ACME) | P-256 (`rcgen`'s default); P-384 since D6 | Per renewal |
| ACME account key | P-256, fixed inside `instant-acme` | Long-lived |
| Cluster CA, node leaves, node API leaf (`node_pki`) | P-256 | No expiry set, so `rcgen`'s default end date: the year 4096 |
| Managed-service CA and server certificates (`managed_service_pki`) | P-256 | CA 10 years, server certificate 1 year |
| Workload TLS (`temps-service-access-runtime`) | P-256 | CA 2 days, leaf 1 day |
| Gate tokens, workflow tokens, service-access authority | Ed25519 | Rotatable |
| Plugin registry roots | Three Ed25519 keys compiled in, two required | Until a release replaces them |
| Node SSH keys | Ed25519 | Long-lived |

The `ring` provider was not chosen for a property it has. rustls is compiled
with both `ring` and `aws-lc-rs` (reqwest 0.12 enables the first, the AWS SDK
and instant-acme the second), and in that state rustls refuses to pick one, so
a provider must be installed or named. `ring` was the one named when that was
first needed, and about 35 call sites copied it. Nothing depends on it:
`aws-lc-rs` accepts every key exchange group, cipher suite, signature scheme
and key encoding `ring` does, in the same order, and adds to them.

## Decision

Eight decisions. D1 is implemented with this ADR; the rest are designs to
implement one pull request at a time, in the order under
[Order of work](#order-of-work).

Two rules hold for all of them:

- **Preferred, not required.** Nothing in this ADR refuses a classical-only
  peer by default. Requiring a post-quantum mechanism is always a setting an
  operator turns on, stored on the row it configures.
- **A cluster runs mixed versions during an upgrade.** Anything that changes
  what goes on the wire or what is persisted is negotiated from what the
  other side has registered, and the previous format keeps working until
  every node has moved.

### D1. rustls on `aws-lc-rs`, X25519MLKEM768 preferred (implemented)

Every rustls configuration Temps builds takes its provider from
`temps_core::tls_provider`: `crypto_provider()` to name it,
`install_default()` to make it the process default. It is `aws-lc-rs` with
key exchange groups X25519MLKEM768, X25519, P-256, P-384, in that order,
named in `tls_provider::KX_GROUPS` rather than taken from rustls' defaults,
which change between patch releases (0.23.48 moved P-384 ahead of X25519,
which would have moved classical-only peers off X25519). A
`clippy.toml` `disallowed-methods` entry stops new code from naming `ring`.

What this moves to the hybrid, when the peer supports it: control plane to
node agent, node to node API, an edge node's public listener, PostgreSQL
data sources, uptime probes, and the outbound clients that are on rustls:
SMTP, WebSocket, gRPC, ACME, Docker over TLS and every reqwest client, which
covers webhooks, provider APIs and integrations. The workspace builds reqwest
on rustls only, so a client built without `use_rustls_tls()` takes the
process default too; a test holds its client hello to `KX_GROUPS` (D8).

Compatibility. A client on this provider sends key shares for the hybrid and
for X25519 in its first flight, so a `ring` server picks X25519 with no extra
round trip; a `ring` client offers X25519, which this provider still accepts.
A peer with a single NIST curve gets a hello retry, as it did before. No wire
format, envelope, key or certificate changes. Tests hold each direction
against a `ring` peer, the stand-in for a release from before the switch.

Side effects, both from `aws-lc-rs` accepting more than `ring`:

- A certificate with a P-521 key is now accepted where the provider judges
  uploaded certificates (`temps-traefik-discovery`), and an edge node loads
  it, where before it was refused.
- A peer may verify ECDSA with SHA-512 and ML-DSA signatures. Temps issues
  neither today.

One risk to watch: the hybrid key share makes the first flight about 1.2 kB
larger, so it no longer fits one TCP segment. Servers and middleboxes that
cannot read a client hello split across segments fail the handshake. Browsers
have sent the same hello by default since 2024, so such endpoints already fail
for them, but an outbound target that only ever saw smaller clients (an SMTP
relay, a monitored endpoint, a webhook receiver or provider API) could start
failing. Webhook receivers and provider APIs are included: they are reached
through reqwest, which is on rustls and sent the classical hello before this
change. On Linux they had seen the larger hello earlier, while reqwest still
used the bundled OpenSSL, but a target first reached since then, or reached
from macOS, has not. There is no switch to turn the hybrid off for
one target; if reports show the need, it belongs on the row that names the
target (the monitor, the mail server), not in an environment variable.

The public listeners on Pingora were already hybrid. That is now measured
rather than inferred: a test starts a real Pingora listener from the same
settings function the server uses and asserts X25519MLKEM768 with a client
that offers it, X25519 with one that does not.

Not covered by D1, see D8: clients whose provider is fixed at compile time by
a dependency's feature flags, and servers Temps manages that do not offer the
hybrid.

### D2. A post-quantum pair key on every WireGuard tunnel

WireGuard mixes an optional 256-bit preshared key into its handshake. With
one set, recording a tunnel and later breaking Curve25519 is not enough: the
attacker also needs that key. It is the only post-quantum mechanism stock
WireGuard has, and the mesh runs on the kernel's WireGuard on every platform
(in-process on Linux, in the Docker VM on macOS, ADR-090), so it is the one to
use. A handshake that carries ML-KEM itself is a different protocol, which
the kernel does not speak; see [Alternatives](#alternatives-considered).

Where the key comes from decides how much it is worth. This design has four
properties:

1. **Harvest now, decrypt later is closed.** Opening a recorded tunnel takes
   a break of Curve25519 and of ML-KEM-768.
2. **The control plane holds no pair key.** It relays public values only, so
   its database, its backups and its logs contain nothing that opens recorded
   traffic, and reading them, then or later, gains an attacker nothing. What
   a control plane that actively interferes can do is under
   [What this does not cover](#what-this-does-not-cover).
3. **Past traffic does not hang on one long-lived secret.** The ML-KEM private
   key exists in one agent's memory for one exchange. Pair keys are replaced
   on a schedule and the replaced key is wiped from the node, so a key that
   leaks opens the traffic recorded while it was in use, not the history.
   That is one rotation period when exchanges complete on time. A stalled
   rotation and copies of a node's disk are the limits of that; see
   [Rotation](#rotation).
4. **A pair never returns to no key by itself**, and an operator can require
   a key on every pair.

#### Agreement

For each pair one end is the *leader*: the control plane when it is one of
the two, otherwise the member with the lower WireGuard public key, the order
`mesh_links` already uses. The other end is the *follower*.

1. The follower generates an ML-KEM-768 key pair in memory and publishes the
   encapsulation key (1,184 bytes) with its mesh registration
   (`POST …/network/wireguard`).
2. The leader reads it in its peer list, encapsulates, and posts the
   ciphertext (1,088 bytes) for the pair, with a tag (see Confirmation,
   below). The control plane stores it on the pair's row under a generation
   number one above the pair's last.
3. The follower reads the ciphertext in its peer list and decapsulates. Both
   ends derive two keys from the same input:

   ```text
   input   = secret ‖ previous pair key
   context = leader public key ‖ follower public key ‖ generation
                 ‖ SHA-256(encapsulation key) ‖ SHA-256(ciphertext)

   pair key         = HKDF-SHA256(input, "temps-mesh-pair-key-v1" ‖ context)
   confirmation key = HKDF-SHA256(input, "temps-mesh-pair-tag-v1" ‖ context)
   ```

Nothing the control plane relays is secret: all of it could be published.
ML-KEM is `aws-lc-rs`'s `kem::ML_KEM_768`, already linked into `temps`, which
is also the agent. Mixing in the previous key gives continuity: whoever did
not hold generation *n* cannot take part in generation *n+1*. The one way
around it is a reset, which has its own rule under [Activation](#activation).

**Confirmation.** Deriving a key is not agreeing on one. Each end derives
from the values that reached it, and ML-KEM does not refuse a ciphertext that
was altered on the way: decapsulation returns a different secret and no
error. A relay that changes one byte, or reports a step that never happened,
would otherwise leave the two ends holding different keys with neither aware
of it. So every step after the first carries a *tag*,
`HMAC-SHA256(confirmation key, step)` with the step's name (`offer`, `ready`
or `applied`), and the end that receives it checks it against its own
derivation before it acts. A tag that matches proves its sender derived the
same pair key from the same exchange. A tag says nothing about the pair key,
so the control plane can relay and store it, and computing one takes the
previous pair key, which the control plane never had. A pair's first exchange
has no previous key: there the tags catch an altered or invented message, not
a control plane that runs the whole exchange itself (see
[What this does not cover](#what-this-does-not-cover)).

Each end keeps its pair keys in a `0600` file beside its WireGuard private
key and writes a key there before telling anyone it holds it. The private key
they complement lives there under the same rule, generated on the node and
never leaving it. A column on the control plane, even an encrypted one, would
put every pair's key into every database backup, which gives property 2
away. The control plane's own pairs follow the same rule as a node's.

#### Activation

WireGuard holds one preshared key per peer and negotiates nothing: a
handshake completes only when both ends hold the same key. Three facts about
the kernel implementation, measured for this ADR, make a switch safe:

- Changing a peer's key does not touch the session in progress. It carried
  traffic for its full 180 seconds with the two ends on different keys.
- While the ends disagree no handshake completes and neither end's
  last-handshake time moves. A tunnel that keeps completing handshakes
  therefore has both ends on one key.
- Once they agree, a handshake completes within seconds. With one end
  switched 30 seconds after the other, across the two-minute rekey, not one
  probe in 92 was lost.

The rules:

- The follower acts on a ciphertext only when its *offer* tag matches what
  the follower derived from it. It then writes the key to disk as a
  candidate, wipes the ML-KEM private key, and reports *ready* with its tag.
  A candidate replaces an earlier one that was never applied.
- The leader holds one derivation at a time, in memory, and encapsulating
  again discards the earlier one. It applies a key only after a *ready* whose
  tag matches that derivation. It then wipes the previous key and reports
  *applied* with its tag, which it keeps beside the key so that it can repeat
  it after a restart. It never goes back from a key it applied.
- The follower applies its candidate and wipes the previous key when it sees
  an *applied* whose tag matches (it polls every few seconds while an
  exchange is open). If the tunnel has completed no handshake for longer than
  a session lives, the follower does not wait for the relay: it tries the
  keys it holds in turn, newest first, 90 seconds each, and stays on the one
  a handshake completes under. A handshake does not wipe the previous key,
  because one begun before a switch can complete just after it. Only the tag
  does.

A tag that does not match is ignored, the node that checked it logs it, and
the pair shows that its exchange did not complete. An exchange that is not
confirmed by the next period is dropped and starts again with a fresh
encapsulation key.

Together the rules keep one thing true: the leader is never on a key the
follower does not hold. A *ready* tag that matches can only come from a
follower that has that key on disk. The follower gives a candidate up only
for one whose *offer* tag matches, which the leader derived later, having
discarded the earlier derivation. So a relay that loses, delays, repeats,
alters or invents messages can keep a pair on the key it has, and can do no
more than that.

No message has to arrive in time for these to converge:

| What goes wrong | What happens |
|---|---|
| A relayed message is lost or late | Its sender repeats it at the next poll. Either nothing was applied yet, or the old session is still carrying traffic |
| A relayed value is altered, or a step is reported that did not happen | Its tag does not match, so the end that checks it does nothing. Both ends stay on the key they have and the exchange is repeated |
| The follower stops between *ready* and applying, or never sees *applied* | The leader is on the new key and the old session ends within 180 seconds. The follower finds the new key by trying it |
| The leader never sees *ready* | Both ends stay on the previous key and the exchange is repeated |
| The path between the two is down throughout | Nothing changes until it is back. The leader's key is fixed, and the follower finds it within two tries |
| An agent restarts, or the host reboots | Keys are read from the file and set before the interface comes up |
| A node loses its key file or is restored from an older disk image | The pair needs a reset, below |

**Resets.** An end that lost a pair's key cannot mix it in, so that pair
needs an exchange that starts from nothing, and such an exchange is what
continuity exists to prevent. It is therefore not the control plane's to
order. The end that still holds the key accepts a reset only when its own
interface shows the tunnel dead for longer than the rules above take to
revive it: no handshake with that peer for six minutes, which is a session's
life and then a 90-second try of each of the two keys a follower can hold. A
control plane that reports the two ends on different generations while the
tunnel is completing handshakes under the key this end holds is refused, and
the node logs the refusal. A reset that does happen is logged by both nodes,
written to the control plane's audit log and shown on the pair.

That rule narrows what a reset can be used for. It does not close it.
Relaying alone does not get there, because no relayed message leaves a pair
without a key both ends hold. A control plane compromised later that can also
cut the path between two nodes for six minutes can force a reset and then
answer each end itself. From then on it knows that pair's key, which leaves
the pair's new traffic resting on Curve25519, as all of it does today.
Traffic recorded before the reset stays closed: the keys that protected it
were never the control plane's to see. Closing this takes a reset authorized
by something the control plane cannot forge, which is post-quantum
authentication between nodes, D4 and D5.

A reset works whenever both ends reach the control plane by a path other
than the broken tunnel. A node whose only path to the control plane is that
tunnel runs `temps join` again, as it does when it loses its WireGuard
private key.

#### Rotation

Every pair repeats the exchange on a period,
`network_config.mesh_pair_key_rotation_secs`, one hour by default, with an
offset per pair so that pairs do not all rotate together. An exchange opens
only when both ends report the same generation, so both mix in the same
previous key; if they did not, the tags would not match and nothing would
change. The leader wipes the previous key when it applies the new one, the
follower when the leader's *applied* tag confirms it. In between, a follower
holds two keys: the one in use and its candidate. That lasts a few polls
when the relay works, and until the tag arrives when it does not.
Compromising a node therefore exposes the recorded traffic of the generation
in use, or of two consecutive generations when it is a follower in that
interval, not the history. The period has a floor of ten minutes: one
exchange takes up to four, three relayed steps at the agents' poll interval
and then WireGuard's own rekey.

The period is how often an exchange starts, not how long a key lives. A key
is in use from the moment it is applied until the next one is, so an exchange
that fails or is delayed leaves the current key carrying traffic past the
period, for as long as the pair goes without a completed exchange. The mesh
page shows each pair's key age for that reason, and a key older than the
period is the sign that the pair's rotation is not completing.

Wiping reaches the node's disk, not copies of it. A snapshot or backup of a
node's disk holds the pair keys that were in the file when it was taken,
beside the WireGuard private key: for each pair the key in use, and on a
follower with an exchange open the candidate too. Whoever obtains that copy
and later breaks Curve25519 can open what those pairs carried under those
keys, each from when it was applied to when the next one was. When every
exchange completes on time, the default period makes that an hour of traffic
per pair and copy, and two hours for a pair the copy caught with both keys. A
copy taken from a pair whose rotation was failing or late holds a key that
covers the whole of that longer stretch. Nothing after those keys, because
every later key also needs an ML-KEM secret the copy does not contain. A copy
that includes the node's memory can catch the next key on either end, which
is the same bound of two. Two requirements on D2 follow:

- The pair-key file stays out of everything Temps itself copies off a node,
  backups and diagnostics included, and a test holds that.
- The operator documentation says what a host-level snapshot captures, the
  two-key interval included, so the period can be shortened where nodes are
  imaged often.

Keeping pair keys in memory only would take them out of disk images
altogether. It would also turn every reboot into a reset, the one exchange
continuity does not cover, so the file is the smaller exposure.

#### New pairs, and joining

- Two nodes that both support this agree their first key before either adds
  the other as a WireGuard peer. The exchange needs the control plane, not
  the tunnel, so the tunnel never exists without a key.
- A node that joins with a token sends its encapsulation key in the join
  request and gets the ciphertext in the response. Its tunnel to the control
  plane is keyed from the first packet.
- A node paired from the control plane over the mesh port (ADR-048 D2b)
  exchanges public keys in single small datagrams. It brings the tunnel up
  without a key and upgrades it at its first poll.
- An existing cluster upgrades each pair the same way, in place.

#### Compatibility

Every new field is optional and ignored by a release that does not know it.
A pair gets a key only when both ends publish support. Any other pair stays
as it is today, and the mesh page says which node holds it back. An older
control plane relays nothing, so nothing changes under it.

Rolling a node back to a release without pair keys is the case to handle on
purpose. The older agent leaves the kernel's key in place (reconfiguring a
peer without naming a key keeps it) but will not set it again after a reboot
or an interface rebuild, and its peers refuse it without. The node page
therefore offers "Turn pair keys off for this node", an audit-logged write
that takes each of its pairs to no key in the same three steps, tagged under
the key being retired, and the
upgrade notes say to use it before rolling back. It is the only way a pair
returns to no key.

#### Requiring it, and seeing it

`network_config.mesh_require_pair_keys`, off by default. When on, the control
plane gives a node only the peers it shares a key with, refuses a join that
cannot produce a keyed tunnel and says why, and refuses "Turn pair keys off".
It can be turned on once the mesh page shows every pair keyed.

The mesh page lists every pair with its state: keyed (generation and age,
and whether its last exchange failed to confirm), agreeing, not keyed and
why, or keys disagree. Each end's generation rides in
the handshake report it already sends, and a typed capability endpoint backs
the page.

#### Hub routing

ADR-048 D4 moves a pair onto the hub when neither end has completed a
handshake for 150 seconds, and never moves it back on a timer. Two ends that
disagree on a key look exactly like that. The hub decision therefore skips a
pair whose ends report different generations: that pair has a key problem,
which the rules above resolve, not a path problem. A pair routed through the
hub has no tunnel of its own to key. Its traffic is protected on each leg and
readable at the hub, as today.

#### What this does not cover

- **`temps join --relay`.** The flag still builds a userspace WireGuard
  tunnel to the control plane, with no pair key, but relay joining is not in
  use. D2 does not extend it. The code that builds that tunnel is removed
  with D2, so that no path is left that brings a tunnel up outside these
  rules.
- **An actively malicious control plane.** One that interferes from a pair's
  first exchange can run the exchange with each end separately and know the
  key: with no previous key mixed in, it can compute the tags as well. That
  leaves the pair where every pair is today. Later it has to force a reset
  first, which also takes cutting the path between the two nodes (see Resets
  under [Activation](#activation)), or order a node's pair keys off (see
  [Compatibility](#compatibility)), which leaves the pair with no key rather
  than with one it knows. It learns nothing from what it stores.
  Authentication is D4 and D5.

#### Cost

Per pair and period: one ML-KEM key generation, one encapsulation and one
decapsulation, each well under a millisecond, about 3 kB through the control
plane, and three small writes to the pair's row. A full mesh of 50 nodes is
1,225 pairs, so at the default period the control plane sees one exchange
every three seconds. A peer list carries an encapsulation key or a
ciphertext only for a pair with an exchange open.

#### Tests it ships with

- The three rules as a pure state machine, enumerating every interleaving of
  lost, repeated, reordered, altered and invented messages and of stops at
  each step. It asserts that the leader is never on a key the follower does
  not hold, and that both ends finish on the same key once messages get
  through.
- The kernel behaviours above, beside the existing kernel tests in
  `temps-network/tests/it_kernel.rs`.
- A pair with one end that does not support pair keys stays without one and
  keeps working.

### D3. A hybrid sealed-request envelope

Sealed requests exist so that a deployment's variables stay unreadable to
someone who can read the TLS around them. That holds only if the envelope
does not rest on the same assumption as the TLS, so it gets its own
post-quantum component.

Design:

- A node generates an ML-KEM-768 key pair next to its X25519 key and
  registers the public key (1,184 bytes) in a new nullable column,
  `nodes.edge_kem_public_key`.
- Envelope version 2 adds one field, the ML-KEM ciphertext (1,088 bytes). The
  AES-256-GCM key is derived from both shared secrets:
  `HKDF-SHA256(ikm = ss_mlkem || ss_x25519, info = "temps-agent-request-v2\n" || path || ephemeral X25519 key || ML-KEM ciphertext || both recipient public keys)`.
  Binding the ciphertext and public keys into the derivation is what makes
  the combination as strong as the stronger of its parts; the exact
  combiner should follow X-Wing (`draft-connolly-cfrg-xwing-kem`) rather than
  be invented here.
- It is sent under its own content type,
  `application/vnd.temps.sealed-request.v2`. Edge certificate bundles get the
  same second version under their own label.
- Implementation of ML-KEM: `aws-lc-rs` (`kem::ML_KEM_768`). It is already
  linked into every binary that has rustls and is the implementation TLS
  uses, so the binary carries one ML-KEM, not two. The `ml-kem` crate is in
  the lockfile only through `russh`; using it directly would add a second
  implementation and a new direct dependency.

Compatibility. The sender decides from what the node registered: a node with
a KEM key on record is sent version 2 and never version 1; a node without one
is sent version 1, as today. A node accepts both, since accepting an older
envelope reveals nothing. An upgraded node under a control plane on the
previous release registers a key the control plane ignores, and keeps
receiving version 1. Nothing is re-encrypted and no existing key changes.
`settings` gains `require_hybrid_sealed_requests` (default off) for an
operator who wants a node without a KEM key refused instead of served
version 1, with the same error path a node without any key has today.

The sender cannot be downgraded by a network attacker, because the choice
comes from the database row, written through the mTLS-authenticated
registration.

### D4. Selectable algorithms for the PKI Temps runs

What the libraries support today, measured with `rcgen` 0.14.10 and rustls
0.23.46 on `aws-lc-rs` 1.18.0:

| Chain (CA and leaf) | `rcgen` issues it | Handshake, both ends on `aws-lc-rs` | Handshake, one end on `ring` (previous release) |
|---|---|---|---|
| P-256 | yes | yes | yes |
| P-384 | yes | yes | yes |
| P-521 | with its `aws_lc_rs` feature | yes | not checked; `ring` has no P-521 |
| ML-DSA-44 / 65 / 87 | with its `aws_lc_rs` feature | yes, TLS 1.3 | no: no signature scheme in common as a client, cannot load the key as a server |

So ML-DSA certificates can be issued and verified now, which was an open
question. Two conditions apply. `rcgen` only has the `aws_lc_rs` feature in
a build where another dependency turns it on (instant-acme does, in the
`temps` binary), so the workspace must declare it. And every node that has to
verify an ML-DSA chain must run a release with D1.

Sizes and cost, one core of an Apple arm64 laptop, `aws-lc-rs`:

| | Leaf certificate | Signature | Signing |
|---|---|---|---|
| P-256 | 353 bytes | 70 bytes | about 46 µs |
| P-384 | 415 bytes | 103 bytes | about 228 µs |
| ML-DSA-65 | 5,479 bytes | 3,309 bytes | about 176 µs |

Design:

- One enum, `PkiKeyAlgorithm { EcdsaP256, EcdsaP384, MlDsa65 }`, in
  `temps-core`, taken by `generate_cluster_ca`, `generate_node_keypair_csr`,
  the managed-service PKI and workload TLS instead of `KeyPair::generate()`.
- The choice is a column on the row that owns the CA: `settings` for the
  cluster CA, the managed service's row for its CA. It applies to CAs and
  leaves **created from then on**. An existing CA keeps its key until it is
  rotated (D5); nothing is reissued by an upgrade.
- The default for newly created CAs and leaves becomes P-384. It verifies on
  a previous-release node, costs 62 bytes per certificate and about 180 µs
  per signature on connections that are few and long-lived.
- `MlDsa65` is selectable once every node in the cluster reports a release
  with D1, which the control plane checks before accepting the setting, and
  is refused with the list of nodes that block it otherwise.

P-384 is a stopgap, not post-quantum: it helps only if the weakness is
specific to 256-bit curves. ML-DSA is the destination for the CAs Temps
controls both ends of.

### D5. A finite lifetime and an overlapping rotation for the cluster CA

Today the cluster CA and every leaf under it are valid until 4096, and the
only rotation (`rotate_cluster_ca`) is a recovery tool: it replaces the root
at once, existing worker certificates stop authenticating, and every worker
is re-enrolled. Moving a running cluster to a new algorithm (D4) needs a
rotation that does not take it down.

Design:

- New cluster CAs are valid for 5 years and new leaves for 90 days. A node
  renews its leaf by sending a new CSR over its current mTLS identity, at two
  thirds of the lifetime. Existing certificates keep their dates.
- `settings` holds a second, optional CA: the next one. While it is set the
  control plane distributes both roots, and nodes write both to their CA
  file. Both readers already accept several roots (`build_tls_server_config`
  on the agent, `client_config_for_roots` for the node API).
- A rotation then runs in steps, each observable and each reversible until
  the last: publish the next root and wait until every node reports holding
  it; issue leaves from the next CA as nodes renew, and reissue the control
  plane's own; when no leaf from the old CA remains in use, drop the old
  root. A node that was offline through the whole rotation falls back to the
  existing re-join path.
- The console shows the CA's algorithm, its expiry, the rotation step and the
  nodes holding it up. An expiry inside 180 days raises an alarm.

The enrollment token carries the CA fingerprint a joining node pins. During a
rotation it carries both.

### D6. Public certificates: P-384 leaf keys, and the ACME account key

Leaf keys (implemented). `letsencrypt.key_algorithm` names the key of every
certificate ordered from Let's Encrypt: `ecdsa-p384`, the default, or
`ecdsa-p256`. An instance whose settings predate it gets the default. Keys
change at the next renewal, so nothing is reissued early, and certificates
somebody imported keep the key they came with.

It is a setting and not a constant because a P-384 signature costs the proxy
more on every full handshake: about 9 times a P-256 one on OpenSSL 3.6 on an
Apple arm64 laptop (8,900 against 78,800 a second on one core), and still a
quarter of an RSA-2048 one (2,400 a second), which many servers use. x86 has
not been measured. An operator whose proxy is short of CPU can go back to
P-256, which browsers still accept for a site's own key.

There is no automatic fallback to P-256. Let's Encrypt is the only directory
an operator can choose and it issues for P-384; the directory override exists
for the test harness.

This is separate from the browsers' decision to stop trusting P-256
**certificate authorities** on 15 March 2027, which does not look at the leaf
key. Let's Encrypt signs with P-384 and RSA authorities only, so it concerns
certificates somebody imports. Temps reads the chain of every certificate it
stores and of every site it watches (`temps_core::certificate_trust`). One
that leads to a root browsers ship, through an authority with a P-256 key,
and expires after that day counts as valid until that day: it is renewed or
alerted about by it, and the console, the API and the import commands say
why. A private authority is never reported, because browsers do not decide
about it.

Listeners. `temps-proxy` and `temps-edge` set TLS 1.2 as the oldest version
they serve. The preset Pingora starts from already refused TLS 1.0 and 1.1;
stating it, with a test against a real listener, keeps a new Pingora or
OpenSSL from changing it.

Account key. `instant-acme` 0.8.5 generates and loads P-256 keys only
(`ECDSA_P256_SHA256_FIXED_SIGNING` in `Key::generate_pkcs8` and
`Key::from_pkcs8_der`), and its `Signer` trait is private, so no other key can
be supplied from outside. A P-384 account key needs an upstream change that
adds ES384 beside ES256, then a key rollover (RFC 8555 section 7.3.5) for
existing accounts. What a forged account signature buys is issuance and
revocation for names the account currently holds authorizations for, not
decryption of anything, so this ranks below D2 to D5. ACME has no ML-DSA
signature algorithm yet.

### D7. Tokens and the plugin registry roots

Both are Ed25519 signatures. The size of a post-quantum signature decides
what each can move to.

- **Gate tokens** travel in a cookie, and an ML-DSA-65 signature alone is
  4,412 characters in base64, over the 4,096-byte cookie limit. They are
  verified only by Temps' own proxy and edge nodes. The stopgap is ECDSA
  P-384 (a 96-byte signature) under a new prefix, `temps-gate-v2`, next to
  `temps-gate-v1`: verifiers accept the versions whose keys they hold, the
  signer moves to v2 once every edge reports a release that verifies it, and
  the existing key rotation retires the v1 key.
- **Workflow tokens and the service-access authority** travel in headers and
  request bodies, where 3.3 kB is acceptable. They get an `alg` beside the
  key id they already carry, with ML-DSA-65 as the target. Workflow tokens
  are verified by SDKs outside this repository, so the SDKs gain the verifier
  first and the server switches after a deprecation window.
- **Plugin registry roots** are compiled in, so changing them needs a release
  whatever the algorithm. The keyset gains a second set of roots on ML-DSA-65
  and a rule that a keyset is valid only with a threshold of signatures from
  **each** set: forging one then requires breaking both algorithms. An older
  binary skips signatures from roots it does not know, so the same keyset
  serves both, within the existing limit of eight signatures.
- **Node SSH keys** follow OpenSSH, which has no post-quantum signature key
  type yet. **Release verification** follows Sigstore.

### D8. Servers Temps manages, and clients fixed at compile time

A client that offers the hybrid gains nothing from a server that does not.

- **PostgreSQL** does not offer it by default even on an OpenSSL that has it:
  the stock configuration is `ssl_ecdh_curve = 'prime256v1'` on 17 and
  `ssl_groups = 'X25519:prime256v1'` on 18, read from the official images.
  For clusters Temps manages on PostgreSQL 18, set
  `ssl_groups = 'X25519MLKEM768:X25519:prime256v1'`. Version 17 and older
  take one curve and cannot. The same check is owed for the other managed
  engines.
- **The control plane's own database connection** goes through sqlx on
  native-tls, not rustls, and so is outside D1. On Linux that is the vendored
  OpenSSL, which offers the hybrid; on macOS it is Secure Transport, which
  does not. Moving sqlx to rustls on `aws-lc-rs` is a feature change in
  three manifests, to be made with a test that reads the client hello.
- **Default reqwest clients** were on native-tls when this ADR was written:
  the OpenSSL compiled into the binary on Linux, which offers
  X25519MLKEM768 first, and the system library on macOS, which offers
  P-256, P-384 and P-521 only. The workspace has since turned reqwest's
  default features off and builds it on rustls with
  `rustls-tls-native-roots`, so every reqwest client, built with
  `use_rustls_tls()` or not, takes the process-default provider and is
  covered by D1 on every platform. A test reads the client hello of a
  default client and holds it to `KX_GROUPS`. A binary that installs no
  provider gets reqwest's `ring` fallback (see "Binaries that do not
  link `aws-lc-rs`" below).
- **Dependencies with a compile-time provider**: `mongodb` (`rustls-tls`
  selects `ring`; `rustls-tls-aws-lc` exists) and `clickhouse` in
  `temps-cloud-client` (`rustls-tls-ring`; `rustls-tls-aws-lc` exists). Each
  is a one-word change, to be made with the same kind of test.
- **Binaries that do not link `aws-lc-rs`**: `temps-git-credential` (the
  in-sandbox git credential helper, through reqwest) and `temps-netpol-probe`
  (through bollard) install no provider, so their libraries fall back to
  `ring`. Giving them the hybrid adds a C library build to each, which is a
  decision per binary. External plugins are separate processes with their own
  dependencies and are in the same position. The static musl guest agents
  (`temps-vm-agent`, `temps-pty-agent`) link no TLS at all.

## Order of work

1. D1 (this ADR's pull request).
2. D2, the pair key. The mesh carries everything nodes say to each other,
   workload traffic included, and after D1 it is the largest thing still
   resting on a 256-bit curve alone. It depends on nothing else here: the
   exchange needs an authentic channel, which nodes already have.
3. D8's feature flags and the PostgreSQL 18 setting: small, no format change.
4. D3, the hybrid envelope. It closes the last classical layer around
   deployment secrets.
5. D4 and D5 together: the algorithm setting is only useful with a rotation
   that can apply it to a running cluster.
6. D6: the leaf keys are done; the account key when upstream allows it.
7. D7.

Items 1 to 4 are the key-exchange half: after them, nothing recorded between
Temps components can be opened by breaking a 256-bit curve alone.

## What was measured, and what was not

| Claim | Basis |
|---|---|
| Two Temps peers negotiate X25519MLKEM768; a `ring` peer still connects on X25519 in either direction | Tests, on the real client and server configurations of the node API, the node agent, and an edge node's public listener |
| The Pingora listeners negotiate X25519MLKEM768 and still serve a classical-only client | Tests against a real Pingora listener for `temps-proxy` and `temps-edge` |
| Libraries that take the process default offer the hybrid first | A test that reads the client hello of a reqwest client on rustls. The other libraries were read, not run |
| A default reqwest client, now on rustls, offers the same groups in the same order as one built with `use_rustls_tls()` | A test that reads its client hello, on every platform. On native-tls, before the workspace moved reqwest to rustls, the same client offered the hybrid first on Linux and P-256, P-384 and P-521 on macOS |
| `aws-lc-rs` accepts everything `ring` does | Compared the two providers' cipher suites, signature algorithms and key loaders in the rustls source |
| D4's support table and timings | A scratch program against the pinned versions; not part of the repository |
| PostgreSQL defaults | The sample configuration in the official 17 and 18 images |
| A WireGuard session survives a key change on one end: traffic flowed for the session's full 180 seconds, and no handshake completed while the ends disagreed | Two interfaces on the Linux 6.8 kernel implementation, probed once a second; not part of the repository. D2 ships it as a kernel test |
| Once both ends hold the same key a handshake completes within seconds, and the last-handshake time moves on both ends | Same setup: 5 and 6 seconds after a mismatch that outlived the session, 1 second with no session |
| A key switched on one end 30 seconds before the other, across the rekey at 120 seconds, loses nothing | Same setup: 92 probes, none lost |
| An end that holds a key refuses a peer without one, and reconfiguring a peer without naming a key keeps the key | Same setup |
| D2's activation rules converge under every loss and stop | Argued in D2, not run; D2 ships the state machine with an exhaustive test |
| D2 on the macOS worker path | Not run. It is the same kernel implementation, driven through `wg` in the Docker VM |
| P-384 signing cost on OpenSSL 3.6 (D6) | `openssl speed` on one Apple arm64 laptop. Not measured on x86 or on the vendored build |
| The public listeners refuse TLS 1.0 and 1.1 | Tests against a real Pingora listener for `temps-proxy` and `temps-edge`, with an OpenSSL client that speaks only that version |

## Alternatives considered

**Keep `ring` and wait for it to gain ML-KEM.** There is no date for that,
and both providers are already linked, so the switch adds no code to the
binary.

**Remove `ring` from the build.** reqwest 0.12's `rustls-tls` feature enables
it regardless, and the mixed-version tests need a peer on it. It stays
compiled and unused, behind a lint.

**Require the hybrid on cluster connections now.** An upgraded control plane
would refuse every node still on the previous release. It becomes possible
as a setting once a cluster reports every node on a release with D1.

**Pure ML-KEM instead of a hybrid.** A hybrid is at least as strong as X25519
if ML-KEM turns out to have a flaw, and it is what browsers, OpenSSL and Go
deploy, so it is what peers support.

**P-384 everywhere, immediately.** It changes persisted keys and, for public
certificates, the proxy's handshake cost, and it is not post-quantum. As a
default for newly created keys behind a setting (D4, D6) it gets the same
result without touching what exists.

**Change the WireGuard handshake to carry ML-KEM.** A vendor that ships its
own WireGuard on both ends can do this, and Tailscale 1.106.3 (December 2026)
[does](https://tailscale.com/changelog). The mesh here runs on the kernel's
WireGuard, chosen because the interface outlives the agent and because the
userspace backend is far slower for data-plane traffic. A changed handshake
means giving that up for a userspace fork on every node and maintaining a
protocol of our own. Against an attacker who records traffic, D2's pair key
gives the same result. What it gives up is freshness per handshake, every two
minutes, for freshness per rotation period.

**A pair key generated by the control plane and delivered over TLS.** The
first draft of D2. The control plane then holds every pair's key, at rest and
in every backup, and delivery leans on the confidentiality of TLS. The
activation rules are needed either way, so it saves little.

**Rosenpass beside WireGuard.** It does this job for stock WireGuard and
rotates every two minutes. It is a second daemon on every node, with its own
UDP port and its own long-term keys to distribute, on nodes some of which
accept no inbound connection at all (ADR-055). D2 reuses the channel and the
identities nodes already have.

## Open questions

- Whether pairing from the control plane (ADR-048 D2b) should carry D2's
  exchange, so that tunnel is keyed from its first packet too. Its HELLO
  would grow from 160 bytes to about 1,350, close to what one datagram
  carries on every path, and `mesh_require_pair_keys` cannot admit a node
  paired that way until it does.

- Whether a public listener should be able to refuse classical-only visitors.
  Nothing enforces the hybrid today and nothing in this ADR does. If wanted,
  it is a per-domain setting, and it needs numbers on which clients it would
  cut off.
- Which ML-DSA parameter set for D4 and D7. This ADR assumes ML-DSA-65.
- Whether D3 should adopt HPKE with a post-quantum KEM once one is
  standardized, instead of a second hand-specified envelope.
