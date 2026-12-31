// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { CATEGORY_META, categorize } from './AuditLogItem-shared'

// Colour -600 on a 10% tint of itself is below the 4.5:1 WCAG 1.4.3 minimum
// for several hues (lime measured 2.85:1). Light-theme text must be -700 or
// darker; the dark theme has its own lighter text.
test('audit category badges use a text shade that meets contrast on the tint', () => {
  const weak = Object.entries(CATEGORY_META)
    .filter(([, meta]) => meta.tone.includes('/10'))
    .filter(([, meta]) =>
      /(^|\s)text-[a-z]+-(50|100|200|300|400|500|600)(\s|$)/.test(meta.tone)
    )
    .map(([category, meta]) => `${category}: ${meta.tone}`)
  expect(weak).toEqual([])
})

test('Vault management and grant operations have a dedicated audit category', () => {
  for (const operation of [
    'CREATE_ACCESS_VAULT',
    'UPDATE_ACCESS_BUNDLE',
    'CREATE_ACCESS_SESSION',
    'REVOKE_ACCESS_SESSION',
    'SANDBOX_SERVICE_GRANT_APPROVED',
  ]) {
    expect(categorize(operation)).toBe('vault')
  }
})

test.each([
  ['ADMIN_PASSWORD_RESET', 'user'],
  ['ADMIN_MFA_RESET', 'mfa'],
  ['CONTROL_PLANE_RESTORE_RUN', 'backup'],
  ['EXTERNAL_SERVICE_RESTORE_RUN', 'service'],
  ['DOMAIN_CERTIFICATE_IMPORTED', 'domain'],
  ['API_KEY_CREATED', 'platform'],
  ['GIT_CONNECTION_OWNER_CHANGED', 'platform'],
  ['STATELESS_CONTROL_PLANE_BOUND', 'platform'],
] as const)(
  '%s, written by a host command, is in the %s category',
  (operation, category) => {
    expect(categorize(operation)).toBe(category)
  }
)
