// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { describeHostOperation, hostAuditActor } from './host-audit-actor'

test('a host command record names the command that ran', () => {
  expect(
    hostAuditActor({
      actor: { kind: 'host_command', command: 'temps reset-admin-password' },
    })
  ).toEqual({ command: 'temps reset-admin-password' })
})

test.each([
  undefined,
  {},
  { actor: null },
  { actor: 'host_command' },
  { actor: [{ kind: 'host_command', command: 'temps setup' }] },
  { actor: { kind: 'host_command' } },
  { actor: { kind: 'plugin', id: '1', name: 'x', command: 'temps setup' } },
])('anything else is not a host command: %p', (data) => {
  expect(hostAuditActor(data)).toBeNull()
})

test('descriptions name the thing that changed and survive a bare payload', () => {
  expect(describeHostOperation('ADMIN_MFA_RESET', { username: 'Ada' })).toBe(
    'Removed multi-factor authentication from Ada'
  )
  expect(
    describeHostOperation('ADMIN_MFA_RESET', {
      username: 'Ada',
      had_mfa: false,
    })
  ).toBe('Reset multi-factor authentication of Ada (none was set up)')
  expect(
    describeHostOperation('DOMAIN_CERTIFICATE_IMPORTED', {
      domain: 'example.com',
      replaced: true,
    })
  ).toBe('Replaced the certificate of "example.com"')
  expect(describeHostOperation('DOMAIN_CERTIFICATE_IMPORTED')).toBe(
    'Imported a certificate for a domain'
  )
  expect(
    describeHostOperation('CONTROL_PLANE_RESTORE_RUN', {
      status: 'failed',
      backup_id: 'nightly',
    })
  ).toBe('Failed to restore the control plane from backup "nightly"')
  expect(
    describeHostOperation('CONTROL_PLANE_NETWORK_CONFIGURED', {
      overlay_ready: false,
    })
  ).toContain('setup did not finish')
  expect(describeHostOperation('LOGIN_SUCCESS')).toBeUndefined()
})
