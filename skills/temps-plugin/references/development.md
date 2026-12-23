# Runtime and verification

## TypeScript

Use the starter's pinned SDK and lockfile. Do not copy an SDK's unbuilt workspace source
into a published dependency or bypass a protocol mismatch with ad-hoc auth patches.
Check the selected SDK types before using newer APIs; a released SDK can differ from the
source checkout's version label.

Typical entry points are `runPlugin`, `createManifest`, `handler`, `onEvent`,
`embeddedUiAssets`, and `onShutdown`. Keep `temps.name`, manifest name, versions and UI
routes aligned. Return structured errors with the failed operation and useful recovery.
Use the SDK's verified auth extraction; trusting raw `x-temps-user-*` headers allows
spoofing. Instance-wide administrative reports should remain admin-only unless the
plugin implements project/tenant authorization itself. Do not assume host proxy auth
also authorizes every action inside the plugin.

Protocol v2 bootstraps through the SDK handshake. Never hardcode an auth secret or put it
in command-line arguments or logs. Reserve stdout for protocol messages. Do not register
SDK-owned health/channel/event endpoints yourself. The Node request bridge may not be a
full `IncomingMessage`; use the API the installed SDK actually supports.

Persist plugin settings and work in `ctx.dataDir` (SQLite is appropriate), not the host's
application database. Keep work bounded, write state atomically, and distinguish an
interrupted job after restart from a completed job. Graceful shutdown cancels/drains
owned jobs before closing storage.

### Host permissions and AI

Request only permissions used by the feature, such as `events_read` for events and
`ai_generate` for host-brokered generation. Inspect current manifest/capability types for
exact names. Discover runtime permissions/configuration instead of assuming declaration
means approval. Missing AI configuration should show an explanation and settings link.
Do not require AI for deterministic checks that work without it.

For AI, use the host broker; do not expose provider credentials to the plugin or browser.
Respect configured quotas, concurrency, timeouts and output bounds. Test limits and
revocation with mocks before any separately authorized provider calls. Preserve plugin
actor attribution when using host APIs. Same-source upgrades and replacement/reinstall
identity behavior must be verified on the target host, not implemented by copying actor
IDs into plugin configuration.

### Deployment events

Subscribe to `deployment.succeeded`; relevant data includes `deployment_id`, `project_id`,
`environment_id`, `environment_name`, and optionally `url`. Validate fields and handle a
missing public URL. A success event should enqueue work, not block event delivery for a
long crawl. Record its deployment/project/environment attribution. Deduplicate deliveries,
bound queues and concurrency, and expose saturation/skipped work. Test non-production
filtering, cancellation, restart and repeated events. Crawling a mutable deployment URL
observes it at crawl time, not necessarily the original immutable release.

Networked plugins must validate destinations and each redirect, defend against private-IP
and DNS rebinding access where only public sites are supported, and bound request time,
response size, parser depth and discovered URLs. A resource-limit failure means incomplete
inspection, not proof the target is broken. Outside the platform API, the plugin can do
whatever its service's container allows (network egress included), regardless of host API
grants.

## Local simulator

First verify these subcommands with the installed CLI's `--help`. If unavailable, use an
explicitly identified compatible CLI checkout/version or a real development Temps host;
do not silently substitute a naked UI server and claim protocol coverage.

```sh
bun install --frozen-lockfile
bun run check
bun test

bunx --bun @temps-sdk/cli plugin dev --session authoring --grant events_read --exec bun -- run src/index.ts
```

`temps plugin build` compiles the TypeScript plugin into an executable that
`plugin dev <binary>` can start instead; nothing is deployed from it.

In another terminal:

```sh
bunx --bun @temps-sdk/cli plugin dev status --session authoring --json
bunx --bun @temps-sdk/cli plugin dev events
bunx --bun @temps-sdk/cli plugin dev emit deployment.succeeded --session authoring --url https://example.com --repeat 2
bunx --bun @temps-sdk/cli plugin dev grants set --session authoring --clear
bunx --bun @temps-sdk/cli plugin dev grants set --session authoring --grant events_read
bunx --bun @temps-sdk/cli plugin dev logs --session authoring --json
```

The simulator supplies `database_url: null` and `host_data_dir: null`. Plugins whose
manifest requires either capability cannot complete its handshake. Fixtures and host API
grants do not supply these launch resources, and Temps refuses such a manifest too: a
plugin service is never given the control-plane database or the instance data directory.
Keep the plugin's files in its data directory (`TEMPS_PLUGIN_DATA_DIR`, `/data` by
default) or a database linked to its service.

Use the runner's printed loopback preview URL; do not invent a port or credentials.
`--fixtures` supports host/mock-AI data; inspect its schema in the matching CLI source.
Test `--role reader` as well as admin. Read the report/state after emitting an event:
receipts only prove delivery. Stop the owned runner with Ctrl-C; retain only intended
plugin data. Keep session auth, fixture secrets and generated databases out of commits.

## Rust

Start from `plugin init --rust`, whose `src/main.rs` is the SDK example
`crates/temps-plugin-sdk/examples/service-plugin.rs`, and keep a compatible pinned
`temps-plugin-sdk` release. Implement `ExternalPlugin`; let `temps_plugin_sdk::main!` own the
runtime. Do not register duplicate SDK health routes or block a running Tokio executor
with `block_on`. Follow the SDK's async initialization pattern. Use contextual `thiserror`
errors, compile the UI before embedding, and check/test the affected crate.

Build and test the crate, then supply the resulting executable to the same local
simulator:

```sh
cargo check -p your-plugin
cargo test -p your-plugin
cargo build --release -p your-plugin
bunx --bun @temps-sdk/cli plugin dev ./target/release/your-plugin --session rust-authoring
```

Replace the package/binary names with the actual Cargo configuration (`cargo build`
writes `target/debug/<name>`). Build required UI assets first using that project's
documented build process; the `Dockerfile` must build or copy them too. Simulator
verification is local runtime evidence, not installation or publication. Do not claim
runtime verification complete based on a failed handshake.

A Rust plugin is published exactly like a TypeScript one: it runs as a Temps service from
the image its `Dockerfile` builds, `plugin add --build` tries it on an instance, and a
version tag makes the Publish image workflow publish it. See
[publishing.md](publishing.md). Keep `[package.metadata.temps]` in `Cargo.toml` aligned
with the manifest's name and permissions; the catalogue reads it. Copying or symlinking a
Rust binary into the Temps plugin directory is not an installation path.

## Evidence to retain

Record commit and SDK/CLI/host versions, commands and pass/fail results, tested platforms,
screenshots at mobile/tablet/desktop in light/dark mode, permission and update scenarios,
and observed job results. Separate local simulation, real host installation, mock external
services, and real external calls. Review networking, auth, secrets and persistence changes
before publishing the image. A multi-architecture build alone is not runtime verification.
