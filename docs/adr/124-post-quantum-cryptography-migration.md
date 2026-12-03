<!--
SPDX-FileCopyrightText: 2024-2026 Temps Contributors
SPDX-License-Identifier: MIT OR Apache-2.0
-->

# ADR-124: Post-quantum cryptography migration

**Status:** Proposed — D1 implemented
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
| Public certificate leaf keys (ACME) | P-256 (`rcgen`'s default) | Per renewal |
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
key exchange groups X25519MLKEM768, X25519, P-256, P-384, in that order. The
order comes from the `prefer-post-quantum` rustls feature, now declared in the
workspace manifest instead of arriving through feature unification. A
`clippy.toml` `disallowed-methods` entry stops new code from naming `ring`.

What this moves to the hybrid, when the peer supports it: control plane to
node agent, node to node API, an edge node's public listener, PostgreSQL
data sources, uptime probes, and the outbound clients that are on rustls:
SMTP, WebSocket, gRPC, ACME, Docker over TLS and the reqwest clients built
with `use_rustls_tls()`. A default reqwest client is not on rustls and does
not move; D8 says where it stands.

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
relay, a monitored endpoint) could start failing. Webhook receivers and
provider APIs are reached through the default reqwest client, which on Linux
already sent the larger hello. There is no switch to turn the hybrid off for
one target; if reports show the need, it belongs on the row that names the
target (the monitor, the mail server), not in an environment variable.

The public listeners on Pingora were already hybrid. That is now measured
rather than inferred: a test starts a real Pingora listener from the same
settings function the server uses and asserts X25519MLKEM768 with a client
that offers it, X25519 with one that does not.

Not covered by D1, see D8: clients whose provider is fixed at compile time by
a dependency's feature flags, and servers Temps manages that do not offer the
hybrid.

### D2. A preshared key on every WireGuard tunnel

WireGuard mixes an optional 256-bit preshared key into the handshake. With
one set, recorded mesh traffic stays confidential if Curve25519 falls, as
long as the key itself was delivered over something that does not. D1
provides that: the node API runs over TLS that is now hybrid.

Design:

- The control plane generates one random 32-byte key per pair of peers, keeps
  it encrypted with `EncryptionService` next to the pair, and returns it to
  each of the two nodes in its peer list (`/network/peers`), in a field older
  agents ignore.
- `WireGuardPeer` gains the key; `add_peer` sets
  `defguard_wireguard_rs::peer::Peer::preshared_key`, which the library
  already has. The Mac worker path (`temps-wireguard/src/vm.rs`) passes it to
  `wg` the same way. The key is never logged; `vm.rs` already redacts it.
- A pair's key is rotated by writing a new one with the same procedure.

Compatibility. WireGuard has no negotiation: both ends must hold the same
key or the handshake fails, and the node API itself is reached through the
mesh. So a key is activated in two steps. A node reports in its heartbeat
which pair keys it holds. The control plane marks a pair active only when
both ends have reported the same key generation, and each end applies the key
when it sees the pair active. An established session keeps its transport keys
until the next rekey (at most three minutes), which is the window both ends
have to apply it. A pair with a node that does not report keys stays without
one, and the console shows which pairs are unprotected.

To settle before implementing, on a microVM cluster: that the userspace
implementation, like the kernel one, keeps the current session when only the
preshared key changes; and what a node does when the window is missed. It must
not fall back to no key on its own, because an attacker who can drop packets
could then force the fallback. The proposed answer is that the node retries
with the key and the operator has the existing re-join path.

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

Leaf keys. `providers.rs` builds the CSR itself with `KeyPair::generate()`,
so switching to P-384 is one call. It is not shipped with D1 for three
reasons. It puts a signature that is about five times slower on the proxy's
per-handshake path, which matters on the 1 vCPU target and has to be measured
on OpenSSL, not assumed from the table above. A custom ACME directory may not
issue for P-384 keys, and a hard-coded switch would fail its renewals with no
way back. And both point at the same answer: the leaf key algorithm is a
setting, on the row that already configures certificate issuance, with P-384
as the default for new orders, P-256 selectable, and a fallback to P-256 with
a visible warning when a directory rejects the key. Keys change at the next
renewal, so nothing is reissued early.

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
- **Default reqwest clients** use native-tls, because the workspace enables
  reqwest's `rustls-tls` feature next to its default features and reqwest
  then keeps native-tls as the default backend; only a client built with
  `use_rustls_tls()` or a prepared rustls configuration is on rustls. On
  Linux native-tls is the OpenSSL compiled into the binary, the one Pingora
  uses, and such a client offers X25519MLKEM768 first; a Linux-only test
  holds that. On macOS it is the system library and offers P-256, P-384 and
  P-521 only. Moving every client to rustls would close the macOS gap and
  leave one TLS stack for outbound HTTPS, but reqwest's `rustls-tls` feature
  trusts the bundled Mozilla roots instead of the system store, so an
  installation that reaches a Git server, registry or webhook behind a
  private CA installed on the host would stop connecting. That change needs
  `rustls-tls-native-roots` and a test for a host-installed CA, and is not
  made here.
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
2. D8's feature flags and the PostgreSQL 18 setting: small, no format change.
3. D2, the preshared key. It closes the mesh, and it depends only on D1.
4. D3, the hybrid envelope. It closes the last classical layer around
   deployment secrets.
5. D4 and D5 together: the algorithm setting is only useful with a rotation
   that can apply it to a running cluster.
6. D6 leaf keys; the account key when upstream allows it.
7. D7.

Items 1 to 4 are the key-exchange half: after them, nothing recorded between
Temps components can be opened by breaking a 256-bit curve alone.

## What was measured, and what was not

| Claim | Basis |
|---|---|
| Two Temps peers negotiate X25519MLKEM768; a `ring` peer still connects on X25519 in either direction | Tests, on the real client and server configurations of the node API, the node agent, and an edge node's public listener |
| The Pingora listeners negotiate X25519MLKEM768 and still serve a classical-only client | Tests against a real Pingora listener for `temps-proxy` and `temps-edge` |
| Libraries that take the process default offer the hybrid first | A test that reads the client hello of a reqwest client on rustls. The other libraries were read, not run |
| A default reqwest client offers the hybrid first on Linux and not on macOS | A Linux-only test that reads its client hello; on macOS the same client was run once and offered P-256, P-384 and P-521 |
| `aws-lc-rs` accepts everything `ring` does | Compared the two providers' cipher suites, signature algorithms and key loaders in the rustls source |
| D4's support table and timings | A scratch program against the pinned versions; not part of the repository |
| PostgreSQL defaults | The sample configuration in the official 17 and 18 images |
| D2's session-survives-a-key-change behaviour | Not measured; listed as a precondition |
| P-384 signing cost on the proxy's OpenSSL | Not measured; a precondition of D6 |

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

## Open questions

- Whether a public listener should be able to refuse classical-only visitors.
  Nothing enforces the hybrid today and nothing in this ADR does. If wanted,
  it is a per-domain setting, and it needs numbers on which clients it would
  cut off.
- Which ML-DSA parameter set for D4 and D7. This ADR assumes ML-DSA-65.
- Whether D3 should adopt HPKE with a post-quantum KEM once one is
  standardized, instead of a second hand-specified envelope.
