// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { EmailStatusResponse } from '@/api/client/types.gen'
import {
  accountEmailCheckFailed,
  offerPasswordReset,
} from './account-email-status'

function status(
  accountEmail: EmailStatusResponse['account_email']
): EmailStatusResponse {
  return {
    email_configured: true,
    password_reset_available: accountEmail.configured,
    account_email: accountEmail,
    oidc_providers: [],
  }
}

const configured = status({ configured: true, status: 'configured' })
const notConfigured = status({
  configured: false,
  status: 'not_configured',
  reason: 'No provider is set for account emails',
  setup_path: '/settings/notifications',
})
const checkFailed = status({
  configured: false,
  status: 'check_failed',
  reason: 'Could not check whether a provider is set for account emails.',
})

test('a failed check is told apart from a missing setup', () => {
  expect(accountEmailCheckFailed(checkFailed)).toBe(true)
  expect(accountEmailCheckFailed(notConfigured)).toBe(false)
  expect(accountEmailCheckFailed(configured)).toBe(false)
  expect(accountEmailCheckFailed(undefined)).toBe(false)
})

test('password reset is offered when it works or could not be checked', () => {
  expect(offerPasswordReset(configured)).toBe(true)
  expect(offerPasswordReset(checkFailed)).toBe(true)
  expect(offerPasswordReset(notConfigured)).toBe(false)
  expect(offerPasswordReset(undefined)).toBe(false)
})
