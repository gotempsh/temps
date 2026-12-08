// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Heading of a renewal-history entry, by `renewal_attempts.stage`. */
export function renewalAttemptStageLabel(stage: string): string {
  switch (stage) {
    case 'request_challenge':
      return 'Order creation'
    case 'dns_automation':
      return 'DNS provider records'
    default:
      return 'Challenge completion'
  }
}

/**
 * How an entry reads: `manual` means Temps left the DNS records to the
 * operator (no provider for the zone, the policy refused) — something to act
 * on, not a failure.
 */
export function renewalAttemptTone(
  outcome: string
): 'success' | 'manual' | 'failed' {
  if (outcome === 'success') return 'success'
  if (outcome === 'manual') return 'manual'
  return 'failed'
}

/** Outcome of an entry in words, so it never relies on colour alone. */
export function renewalAttemptOutcomeLabel(outcome: string): string {
  switch (renewalAttemptTone(outcome)) {
    case 'success':
      return 'Succeeded'
    case 'manual':
      return 'Manual action needed'
    default:
      return 'Failed'
  }
}

/** Badge variant of an entry's outcome. */
export function renewalAttemptOutcomeVariant(
  outcome: string
): 'success-subtle' | 'warning-subtle' | 'destructive-subtle' {
  switch (renewalAttemptTone(outcome)) {
    case 'success':
      return 'success-subtle'
    case 'manual':
      return 'warning-subtle'
    default:
      return 'destructive-subtle'
  }
}
