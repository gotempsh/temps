// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { EmailStatusResponse } from '@/api/client/types.gen'

/**
 * Whether the server could not tell if account emails can be sent (it failed
 * to read the providers). That is not "nothing is set up": show a retryable
 * error, never setup advice.
 */
export function accountEmailCheckFailed(
  status: EmailStatusResponse | undefined
): boolean {
  return status?.account_email?.status === 'check_failed'
}

/**
 * Whether to offer "Forgot password?": when reset works, and when it could
 * not be checked, so the reset page can explain and let the user retry.
 */
export function offerPasswordReset(
  status: EmailStatusResponse | undefined
): boolean {
  return (
    Boolean(status?.password_reset_available) || accountEmailCheckFailed(status)
  )
}
