// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

const RETRYABLE_CLIENT_STATUSES = new Set([408, 425, 429])

/**
 * Whether the server refused a read for good (no permission, not found), so
 * asking again is pointless. A server error, a rate limit or no answer at all
 * (`undefined`) may pass.
 */
export function isRefusedStatus(status: number | undefined): boolean {
  return status !== undefined && status >= 400 && status < 500 && !RETRYABLE_CLIENT_STATUSES.has(status)
}
