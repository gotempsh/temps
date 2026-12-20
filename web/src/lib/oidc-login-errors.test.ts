// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { OIDC_ERROR_MESSAGES, oidcErrorMessage } from './oidc-login-errors'

/** The codes `login_error_code_for` in `oidc_handler.rs` can send to the login page. */
async function serverCodes(): Promise<string[]> {
  const source = await Bun.file(
    new URL('../../../crates/temps-auth/src/oidc_handler.rs', import.meta.url)
  ).text()
  const start = source.indexOf('fn login_error_code_for(')
  expect(start).toBeGreaterThan(-1)
  const end = source.indexOf('\n}\n', start)
  const body = source.slice(start, end)
  return [...new Set([...body.matchAll(/=>\s*"([a-z_]+)"/g)].map((m) => m[1]))]
}

test('every SSO refusal code the server sends has a message of its own', async () => {
  const codes = await serverCodes()
  expect(codes).toContain('link_not_allowed')
  const missing = codes.filter((code) => !(code in OIDC_ERROR_MESSAGES))
  expect(missing).toEqual([])
})

test('a privileged account refused a link is told how to allow it', () => {
  expect(oidcErrorMessage('link_not_allowed')).toContain('Allow next link')
  expect(oidcErrorMessage('identity_mismatch')).toContain('reset your SSO link')
})

test('an unknown or missing code falls back to a generic message', () => {
  expect(oidcErrorMessage('something_new')).toBe('SSO sign-in failed.')
  expect(oidcErrorMessage(null)).toBe('SSO sign-in failed.')
})
