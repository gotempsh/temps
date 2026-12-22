// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  apiKeyExpiryTone,
  apiKeyNotes,
  apiKeyCanActivate,
  apiKeyCanDeactivate,
  apiKeyRoleLabel,
  apiKeyStatusDisplay,
  msUntilApiKeyExpiry,
  permissionCountLabel,
} from './api-key-display'
import type { ApiKeyStatus } from '@/api/client'

test('the status badge follows the server status, not is_active', () => {
  expect(apiKeyStatusDisplay({ status: 'expired' })).toEqual({
    tone: 'error',
    label: 'Expired',
  })
  expect(apiKeyStatusDisplay({ status: 'active' })).toEqual({
    tone: 'ok',
    label: 'Active',
  })
  expect(apiKeyStatusDisplay({ status: 'inactive' })).toEqual({
    tone: 'idle',
    label: 'Inactive',
  })
})

test('a response without a status (an older server) reads Unknown', () => {
  expect(
    apiKeyStatusDisplay({ status: undefined as unknown as ApiKeyStatus })
  ).toEqual({ tone: 'idle', label: 'Unknown' })
})

test('the status is refetched at expiry only when time can change it', () => {
  const now = Date.parse('2026-06-01T00:00:00Z')
  const at = (iso: string | null, status: ApiKeyStatus = 'active') =>
    msUntilApiKeyExpiry({ status, expires_at: iso }, now)
  expect(at('2026-06-01T00:01:00Z')).toBe(60_000)
  expect(at('2026-06-01T00:01:00Z', 'inactive')).toBe(60_000)
  // Already past but still reported active: refetch right away.
  expect(at('2026-05-31T00:00:00Z')).toBe(0)
  expect(at('2026-05-31T00:00:00Z', 'expired')).toBeNull()
  expect(at(null)).toBeNull()
  expect(at('not a date')).toBeNull()
  // Further than a timer can wait.
  expect(at('2027-06-01T00:00:00Z')).toBeNull()
})

test('expired outranks expiring soon, and only flagged keys are highlighted', () => {
  expect(apiKeyExpiryTone({ status: 'expired', expiring_soon: false })).toBe(
    'expired'
  )
  expect(apiKeyExpiryTone({ status: 'active', expiring_soon: true })).toBe(
    'expiring-soon'
  )
  expect(apiKeyExpiryTone({ status: 'active', expiring_soon: false })).toBe(
    'normal'
  )
})

test('role and permission labels read as words', () => {
  expect(apiKeyRoleLabel('admin')).toBe('Admin')
  expect(apiKeyRoleLabel('platform_admin')).toBe('Platform admin')
  expect(apiKeyRoleLabel('vault_launcher')).toBe('Agent vault access')
  expect(apiKeyRoleLabel('custom')).toBe('Custom')
  expect(permissionCountLabel(1)).toBe('1 permission')
  expect(permissionCountLabel(161)).toBe('161 permissions')
})

test('a revoked agent key is not offered for reactivation', () => {
  expect(apiKeyCanActivate({ is_active: false, role_type: 'custom' })).toBe(
    true
  )
  expect(
    apiKeyCanActivate({ is_active: false, role_type: 'vault_launcher' })
  ).toBe(false)
  expect(apiKeyCanActivate({ is_active: true, role_type: 'custom' })).toBe(
    false
  )
})

test('an agent key is never offered a reversible deactivation', () => {
  expect(apiKeyCanDeactivate({ is_active: true, role_type: 'custom' })).toBe(
    true
  )
  expect(
    apiKeyCanDeactivate({ is_active: true, role_type: 'vault_launcher' })
  ).toBe(false)
  expect(apiKeyCanDeactivate({ is_active: false, role_type: 'custom' })).toBe(
    false
  )
})

describe('apiKeyNotes', () => {
  const key = { outside_policy: false, unused: false, expires_at: null }

  test('says nothing about a key within the policy', () => {
    expect(apiKeyNotes(key)).toEqual([])
  })

  test('says why a key is outside the policy', () => {
    expect(apiKeyNotes({ ...key, outside_policy: true })).toEqual([
      'Never expires',
    ])
    expect(
      apiKeyNotes({
        ...key,
        outside_policy: true,
        expires_at: '2030-01-01T00:00:00Z',
      })
    ).toEqual(['Lives longer than allowed now'])
  })

  test('says how long a key has gone unused', () => {
    expect(apiKeyNotes({ ...key, unused: true }, 90)).toEqual([
      'Not used for 90 days',
    ])
    expect(apiKeyNotes({ ...key, unused: true })).toEqual([
      'Not used for a long time',
    ])
  })
})
