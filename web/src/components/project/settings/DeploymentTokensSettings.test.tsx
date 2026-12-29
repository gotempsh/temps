// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  activeChangeNotice,
  activeToggleTitle,
  canToggleActive,
  DEPLOYMENT_TOKEN_PERMISSIONS,
  deploymentTokenDeleteConsequences,
  deploymentTokenStatus,
  deploymentTokenErrorMessage,
  injectedTokenNote,
  injectedTokenTitle,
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
    'source_maps:write',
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

test('says which token deploys inject, and that an inactive or expired one stops it', () => {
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
  expect(
    injectedTokenNote({ auto_injected: true, is_active: false }, now)
  ).toBe('Temps injects no TEMPS_API_TOKEN into deploys while this is inactive')
  for (const is_active of [true, false]) {
    expect(
      injectedTokenNote(
        { auto_injected: true, is_active, expires_at: '2026-12-01T00:00:00Z' },
        now
      )
    ).toBe('Expired: Temps injects no TEMPS_API_TOKEN into deploys')
  }
})

test('says what the telemetry token is for, and what deactivating it stops', () => {
  const telemetry = { auto_injected: false, managed_purpose: 'telemetry' }
  expect(injectedTokenNote({ ...telemetry, is_active: true })).toContain(
    'nothing else'
  )
  expect(injectedTokenNote({ ...telemetry, is_active: false })).toContain(
    'not accepted'
  )
  const replaced = { ...telemetry, managed_purpose: 'telemetry_replaced' }
  expect(injectedTokenNote({ ...replaced, is_active: true })).toContain(
    'Replaced'
  )
  // Neither is the API token, and no text about them says so.
  for (const token of [telemetry, replaced]) {
    const active = { ...token, is_active: true }
    expect(injectedTokenTitle(active)).toContain('only send telemetry')
    expect(injectedTokenTitle(active)).not.toContain('TEMPS_API_TOKEN')
    expect(deploymentTokenDeleteConsequences(active)).not.toContain(
      'API access'
    )
  }
})

test('says that a replaced API token is still in use, and what deleting it stops', () => {
  const replaced = {
    auto_injected: false,
    managed_purpose: 'api_replaced',
    is_active: true,
  }
  expect(injectedTokenNote(replaced)).toContain('TEMPS_API_TOKEN')
  expect(injectedTokenTitle(replaced)).not.toContain('telemetry')
  const deleted = deploymentTokenDeleteConsequences(replaced)
  expect(deleted).toContain('lose API access')
  expect(deleted).not.toContain('telemetry')
})

test('a deleted token is followed by a new one only where the project allows access', () => {
  const token = { auto_injected: true, is_active: true }
  expect(deploymentTokenDeleteConsequences(token)).toContain(
    'or none if it allows no access'
  )
  expect(injectedTokenTitle(token)).toContain(
    'If it allows no access, none is minted'
  )
})

test('says that deploys get no token while Temps cannot read the stored one', () => {
  const token = { auto_injected: true, is_active: true, unreadable: true }
  expect(injectedTokenNote(token)).toBe(
    'Stored with another encryption key: deploys get no TEMPS_API_TOKEN until one of them replaces it'
  )
  expect(injectedTokenTitle(token)).toContain(
    'the next deploy that would inject it replaces it'
  )
  // It expired after the list was read: it does not work any more.
  const now = Date.parse('2026-12-10T12:00:00Z')
  const expired = { ...token, expires_at: '2026-12-10T11:59:00Z' }
  expect(injectedTokenTitle(expired, [], true, now)).not.toContain(
    'still works'
  )
  expect(injectedTokenNote(expired, now)).toContain('Expired')
  // Its owner stopped it: that is why deploys get none.
  expect(injectedTokenNote({ ...token, is_active: false })).toContain(
    'while this is inactive'
  )
})

test('says so when the token somebody stopped is not the injected one any more', () => {
  const stopped = { is_active: false, auto_injected: true }
  expect(activeChangeNotice(stopped, true)).toEqual({
    level: 'success',
    message: 'Deployment token deactivated',
  })
  const replaced = activeChangeNotice(
    { ...stopped, auto_injected: false },
    true
  )
  expect(replaced.level).toBe('warning')
  expect(replaced.message).toContain('later deploys inject the new token')
  // An ordinary token never was the injected one.
  expect(
    activeChangeNotice({ is_active: true, auto_injected: false }, false)
  ).toEqual({ level: 'success', message: 'Deployment token activated' })
})

test('says what deleting the injected token leads to on the next deploy', () => {
  const projectWide = {
    auto_injected: true,
    is_active: true,
    environment_id: null,
  }
  const environments = {
    auto_injected: true,
    is_active: true,
    environment_id: 4,
  }
  expect(
    deploymentTokenDeleteConsequences({ auto_injected: false, is_active: true })
  ).not.toContain('next deploy')
  expect(deploymentTokenDeleteConsequences(null)).not.toContain('next deploy')
  expect(
    deploymentTokenDeleteConsequences(environments, [environments])
  ).toContain('The next deploy mints a new TEMPS_API_TOKEN')
  expect(
    deploymentTokenDeleteConsequences(environments, [environments, projectWide])
  ).toContain('use the project-wide injected token instead')
  expect(
    deploymentTokenDeleteConsequences(projectWide, [environments, projectWide])
  ).toContain('The next deploy mints a new TEMPS_API_TOKEN')
  expect(
    injectedTokenTitle(environments, [environments, projectWide])
  ).toContain('deploys of its environment use the project-wide injected token')
  expect(injectedTokenTitle(projectWide, [projectWide])).toContain(
    'minted on the next deploy'
  )
  // Crons authenticate with a secret of each deployment's own, not this token.
  expect(injectedTokenTitle(projectWide, [projectWide])).not.toContain(
    'CRON_SECRET'
  )
})

test('promises neither outcome when the project-wide token may be beyond the loaded page', () => {
  const projectWide = {
    auto_injected: true,
    is_active: true,
    environment_id: null,
  }
  const environments = {
    auto_injected: true,
    is_active: true,
    environment_id: 4,
  }
  const unknown = 'use the project-wide injected token if the project has one'
  expect(
    deploymentTokenDeleteConsequences(environments, [environments], false)
  ).toContain(unknown)
  expect(injectedTokenTitle(environments, [environments], false)).toContain(
    'project-wide injected token if the project has one'
  )
  // One on the page settles it, and a project-wide token has no fallback.
  expect(
    deploymentTokenDeleteConsequences(
      environments,
      [environments, projectWide],
      false
    )
  ).toContain('use the project-wide injected token instead')
  expect(
    deploymentTokenDeleteConsequences(projectWide, [projectWide], false)
  ).toContain('The next deploy mints a new TEMPS_API_TOKEN')
})

test('the activate toggle says what it does to deploys, and is not offered for an expired token', () => {
  const now = Date.parse('2026-12-17T12:00:00Z')
  const expired = '2026-12-01T00:00:00Z'
  expect(
    activeToggleTitle({ auto_injected: true, is_active: true }, now)
  ).toContain('Temps injects no TEMPS_API_TOKEN into later deploys')
  expect(
    activeToggleTitle({ auto_injected: true, is_active: false }, now)
  ).toContain('later deploys inject it again')
  expect(
    activeToggleTitle({ auto_injected: false, is_active: true }, now)
  ).not.toContain('TEMPS_API_TOKEN')
  expect(
    activeToggleTitle(
      { auto_injected: true, is_active: false, expires_at: expired },
      now
    )
  ).toContain('would not make it work again')
  expect(canToggleActive({ is_active: false, expires_at: expired }, now)).toBe(
    false
  )
  expect(canToggleActive({ is_active: true, expires_at: expired }, now)).toBe(
    true
  )
  expect(canToggleActive({ is_active: false }, now)).toBe(true)
})

test('an expired token shows as Expired whatever is_active says', () => {
  const now = Date.parse('2026-12-17T12:00:00Z')
  expect(deploymentTokenStatus({ is_active: true }, now).label).toBe('Active')
  expect(deploymentTokenStatus({ is_active: false }, now).label).toBe(
    'Inactive'
  )
  for (const is_active of [true, false]) {
    expect(
      deploymentTokenStatus(
        { is_active, expires_at: '2026-12-01T00:00:00Z' },
        now
      ).label
    ).toBe('Expired')
  }
  expect(
    deploymentTokenStatus(
      { is_active: true, expires_at: '2027-01-01T00:00:00Z' },
      now
    ).label
  ).toBe('Active')
})
