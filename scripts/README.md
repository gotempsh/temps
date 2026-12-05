# Scripts

Helper scripts for Temps development and operations.

## Release Script

`release.sh` - Automates the release process.

### Usage

```bash
# Interactive mode (prompts for version)
./scripts/release.sh

# With version argument
./scripts/release.sh 1.0.0

# Libraries-only release: publish the SDKs and the CLI, build no server
./scripts/release.sh --libraries

# Both modes and their steps
./scripts/release.sh --help
```

A libraries-only release tags `libraries/vX.Y.Z-beta.N`, reserving that server
beta number; `./scripts/release.sh --libraries --help` lists its steps.

### What it does

1. ✅ Checks you're on the main branch
2. ✅ Verifies no uncommitted changes
3. ✅ Runs tests (`cargo test --workspace`)
4. ✅ Runs clippy (`cargo clippy --workspace`)
5. ✅ Builds web UI to verify it works
6. ✅ Updates version in Cargo.toml files
7. ✅ Creates/updates CHANGELOG.md
8. ✅ Commits version bump
9. ✅ Creates git tag
10. ✅ Optionally pushes to GitHub

### Example

```bash
$ ./scripts/release.sh 1.0.0

Creating release for version v1.0.0
Running tests...
    Finished test [unoptimized + debuginfo] target(s) in 2.34s
Running clippy...
    Finished dev [unoptimized + debuginfo] target(s) in 0.12s
Checking web build...
✓ Build completed successfully
Updating version in Cargo.toml files...
Version updated in:
  - Cargo.toml
  - crates/temps-cli/Cargo.toml

Please review CHANGELOG.md and update it for this release
Press Enter when ready to continue...

Committing version bump...
Creating tag v1.0.0...
════════════════════════════════════════
Release v1.0.0 prepared!
════════════════════════════════════════

Next steps:
  1. Review the changes:
     git show HEAD

  2. Push to GitHub:
     git push origin main
     git push origin v1.0.0

  3. Monitor the release workflow:
     https://github.com/gotempsh/temps/actions

Push now? (y/N)
```

## Testcontainer Cleanup

`cleanup-testcontainers.sh` - Removes orphaned `testcontainers`-managed
Docker containers left over from interrupted `cargo test` runs (the
companion "Ryuk" reaper testcontainers-rs relies on for guaranteed
cleanup doesn't reliably register on every machine, notably Docker
Desktop for Mac). Left running, these accumulate DB connections until
Postgres hits `max_connections` and refuses new connections entirely.

Scoped to the `org.testcontainers.managed-by=testcontainers` label, so
it only ever touches test infrastructure, never a real container.

### Usage

```bash
scripts/cleanup-testcontainers.sh            # remove orphaned testcontainers
scripts/cleanup-testcontainers.sh --dry-run  # list without removing
```

Run this whenever `docker ps` looks cluttered with old Postgres/Timescale
containers after a round of local integration testing, or if Postgres
itself starts refusing connections.

## Worker Agent Service

`install-agent-service.sh` installs a joined Temps worker agent as a
restartable systemd service. Run `temps join` first so `agent.json` and the
node's mTLS certificates exist, then install the service:

```bash
sudo ./scripts/install-agent-service.sh install
./scripts/install-agent-service.sh status
./scripts/install-agent-service.sh logs
```

For foreground debugging, use `sudo ./scripts/install-agent-service.sh run`;
press Ctrl-C to stop it.

The installer discovers `/root/.temps/agent.json` by default. Use
`--data-dir` when the node was joined elsewhere and `--binary` when the Temps
binary is not in `PATH`. Without `--binary`, a `temps` found outside the
system bin directories (such as `~/.temps/bin`) is copied to
`/usr/local/bin/temps` and the old path becomes a link to it: systemd may not
execute programs in a home directory (on SELinux hosts such as Rocky, Alma,
RHEL and Fedora they are labelled `admin_home_t`, and the unit fails with
`status=203/EXEC`), and the link keeps `temps upgrade` replacing the binary
the service runs. After starting the unit the installer checks that it stays
up, and exits non-zero with its last log lines if it does not. Preview the
exact unit without changing the machine:

```bash
./scripts/install-agent-service.sh install --dry-run \
  --binary /usr/local/bin/temps \
  --data-dir /root/.temps
```

To remove only the service while preserving the joined identity and
certificates:

```bash
sudo ./scripts/install-agent-service.sh uninstall
```

## Managed S3 End-to-End Check

`test-managed-s3-e2e.sh` exercises the managed S3 backends (RustFS and Garage)
against a running `temps serve`: per-environment credentials and bucket
isolation, stop/start, migration in both directions with checksums,
backup/restore and unlink revocation. It needs Docker, `curl`, `python3` and an
admin API key, and cleans up what it creates (except the backup source, which
Temps keeps while a backup record references it - use a scratch instance).

```bash
TEMPS_E2E_API=http://127.0.0.1:3001/api TEMPS_E2E_API_KEY=tk_... \
  ./scripts/test-managed-s3-e2e.sh
```

## Adding More Scripts

When adding new scripts:

1. Make them executable: `chmod +x scripts/your-script.sh`
2. Add shebang: `#!/bin/bash`
3. Use `set -e` to exit on errors
4. Document them in this README
