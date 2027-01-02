// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Build the absolute URL for a sandbox API path.
 *
 * The route is `/v1/sandboxes` — plural. The singular form predates a
 * rename and matches nothing on any current server, so every command in
 * this group was returning 404 against a real instance. The Rust CLI's
 * `sandbox_url` already carried both the fix and the warning; this one
 * did not. Covered by a test in `shell.test.ts` so it can't drift back.
 *
 * In a file of its own because `shell.ts`, and through it most command
 * groups, need it without the rest of `temps sandbox`.
 */
export function sandboxUrl(baseUrl: string, path: string): string {
  return `${baseUrl.replace(/\/+$/, '')}/v1/sandboxes${path}`
}
