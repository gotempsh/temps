// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  apiKeyExpiryTone,
  apiKeyRoleLabel,
  apiKeyStatusDisplay,
  permissionCountLabel,
} from './api-key-display'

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
  expect(apiKeyRoleLabel('custom')).toBe('Custom')
  expect(permissionCountLabel(1)).toBe('1 permission')
  expect(permissionCountLabel(161)).toBe('161 permissions')
})
