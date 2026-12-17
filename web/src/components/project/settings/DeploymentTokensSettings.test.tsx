// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  activeToggleTitle,
  DEPLOYMENT_TOKEN_PERMISSIONS,
  deploymentTokenDeleteConsequences,
  deploymentTokenErrorMessage,
  injectedTokenNote,
  validateDeploymentTokenInput,
} from './deployment-token-form'

test('requires a name and at least one explicit deployment-token permission', () => {
  expect(validateDeploymentTokenInput('   ', '', ['kv:read'])).toBe(
    'Name is required.'
  )
  expect(validateDeploymentTokenInput('Worker', '', [])).toBe(
    'Select at least one permission.'
  )
  expect(validateDeploymentTokenInput('Worker', '', ['kv:read'])).toBeNull()
})

test('safely extracts deployment-token API errors', () => {
  expect(deploymentTokenErrorMessage({ detail: 'Permission denied' })).toBe(
    'Permission denied'
  )
  expect(deploymentTokenErrorMessage(new Error('Network unavailable'))).toBe(
    'Network unavailable'
  )
  expect(deploymentTokenErrorMessage(null)).toBe(
    'Failed to create deployment token.'
  )
})

test('rejects expired credentials before calling the API', () => {
  expect(
    validateDeploymentTokenInput('Worker', '2000-01-01T00:00', ['kv:read'])
  ).toBe('Expiration must be in the future.')
  expect(validateDeploymentTokenInput('Worker', 'invalid', ['kv:read'])).toBe(
    'Expiration must be in the future.'
  )
})

test('offers every permission accepted by the deployment-token service', () => {
  expect(DEPLOYMENT_TOKEN_PERMISSIONS.map(({ value }) => value)).toEqual([
    '*',
    'analytics:read',
    'events:write',
    'visitors:enrich',
    'emails:send',
    'errors:read',
    'ai_gateway:execute',
    'flags:read',
    'blob:read',
    'blob:write',
    'blob:delete',
    'kv:read',
    'kv:write',
    'kv:delete',
  ])
})

test('says which token deploys inject, and that an inactive one stops it', () => {
  const now = Date.parse('2026-12-17T12:00:00Z')
  expect(
    injectedTokenNote({ auto_injected: false, is_active: true }, now)
  ).toBeNull()
  expect(injectedTokenNote({ auto_injected: true, is_active: true }, now)).toBe(
    'Injected into deploys as TEMPS_API_TOKEN'
  )
  expect(
    injectedTokenNote(
      {
        auto_injected: true,
        is_active: true,
        expires_at: '2027-01-01T00:00:00Z',
      },
      now
    )
  ).toBe('Injected into deploys as TEMPS_API_TOKEN')
  for (const state of [
    { auto_injected: true, is_active: false },
    {
      auto_injected: true,
      is_active: true,
      expires_at: '2026-12-01T00:00:00Z',
    },
  ]) {
    expect(injectedTokenNote(state, now)).toBe(
      'Deploys get no TEMPS_API_TOKEN while this is inactive'
    )
  }
})

test('warns that deleting the injected token mints a new one on the next deploy', () => {
  expect(
    deploymentTokenDeleteConsequences({ auto_injected: false })
  ).not.toContain('next deploy')
  expect(deploymentTokenDeleteConsequences(null)).not.toContain('next deploy')
  expect(deploymentTokenDeleteConsequences({ auto_injected: true })).toContain(
    'The next deploy mints a new full-access TEMPS_API_TOKEN'
  )
})

test('the activate toggle says what it does to deploys for the injected token', () => {
  expect(activeToggleTitle({ auto_injected: true, is_active: true })).toContain(
    'later deploys get no TEMPS_API_TOKEN'
  )
  expect(
    activeToggleTitle({ auto_injected: true, is_active: false })
  ).toContain('later deploys inject it again')
  expect(
    activeToggleTitle({ auto_injected: false, is_active: true })
  ).not.toContain('TEMPS_API_TOKEN')
})
