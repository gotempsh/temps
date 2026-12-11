# AI-SDLC Review Policy for Temps

Calibration for the automated reviewers that run before a PR opens. CodeRabbit
and Greptile review again after it opens, and CI runs the deterministic checks;
this review exists to catch what blocks merges before those rounds start.

## Read first

1. [`REVIEW.md`](../REVIEW.md): the failure modes that have blocked merges
   (distilled from 800 review comments). Check the change against every section
   that applies.
2. [`AGENTS.md`](../AGENTS.md): engineering rules (errors, architecture, tests,
   configuration as columns, scalability, discoverability) and commit rules.

A finding that cites one of their rules names the file and section.

## Golden Rule

**When in doubt, approve with a suggestion; do not request changes.** The
exceptions are below: they request changes whenever the evidence is there.

## Always request changes for

- **A behavior change without a test that fails without it.** "Verified
  manually" does not count. A bug fix whose test would pass on the old code is
  not tested.
- **A read or write not scoped to the project or tenant the caller was
  authorized for**, or a permission check missing on a sibling path (handler,
  MCP/AI tool, background job) that reaches the same data.
- **A stored or reusable secret that can reach a log line, error message or
  API response.**
- **An error-to-response `match` with a `_ =>` catch-all.**
- **A migration that is not additive or cannot run twice**, or that drops,
  renames or rewrites data without a way back.
- **An unbounded read or fan-out** (no pagination, limit or concurrency cap).
- **A new backend API endpoint without a matching command in
  `apps/temps-cli`** (the `@temps-sdk/cli` client).
- **Upgrade safety**: data written by the previous release no longer loads, or
  a new field is required where it should be optional with a default.

## Review principles

1. **Evidence-first**: trace the code path or do not flag it.
2. **Deterministic-first**: defer to CI for what it checks (below).
3. **Trust boundaries**: flag only at real untrusted boundaries.
4. **Severity honesty**: no failure scenario means not critical or major.
5. **Signal over noise**: one good finding beats ten weak ones.
6. **Scope discipline**: do not flag deferred work or unchanged code.
7. **Siblings**: when a finding is a pattern, search for its twins (sync and
   async, create and update, handler and MCP tool) and list them.

## CI boundary: defer to these checks

Required on `main`: Check sign-off (DCO), Validate commits & preview changelog
(Conventional Commits on every commit), Formatting, Cargo Check, Web TypeScript
Check, OpenAPI Spec Format, Unit Tests (unit-a, unit-b, unit-integration),
Skill security gate. Also run: Clippy, integration tests, cargo-audit,
cargo-deny, unused dependencies, bun audit. Do not report what these catch.
