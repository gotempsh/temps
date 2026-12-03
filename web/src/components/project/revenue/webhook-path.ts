// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Path of a revenue webhook below the public ingress URL. The provider calls
 * from its own servers, so `PublicCallbackUrl` joins this to the ingress URL
 * the API reports rather than to the address being browsed, which may be a
 * console restricted to an allowlist.
 */
export function revenueWebhookPath(relativePath: string): string {
  return `/api${relativePath}`
}
