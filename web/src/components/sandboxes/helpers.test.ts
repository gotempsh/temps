// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  canManageSandboxPlacement,
  canViewNodes,
  canWriteSandbox,
  hasPreviewPassword,
  isSandboxExpired,
  toSandboxView,
  type SandboxView,
} from './helpers'

const NOW = Date.parse('2026-09-03T12:00:00Z')

function sandbox(overrides: Partial<SandboxView> = {}): SandboxView {
  return {
    id: 'sbx_test',
    name: 'test',
    status: 'stopped',
    image: null,
    work_dir: '/workspace',
    created_at: '2026-09-03T10:00:00Z',
    expires_at: '2026-09-03T11:00:00Z',
    preview_url_template: '',
    preview_access: 'temps_login',
    preview_allowed_cidrs: [],
    egress_policy: { mode: 'internet', rules: [] },
    node_id: null,
    node_name: 'control-plane',
    ...overrides,
  }
}

describe('isSandboxExpired', () => {
  test('keeps an idle persistent workspace out of the expired bucket', () => {
    expect(isSandboxExpired(sandbox({ lifecycle: 'workspace' }), NOW)).toBe(
      false
    )
  })

  test('expires an ephemeral sandbox after its deadline', () => {
    expect(isSandboxExpired(sandbox({ lifecycle: 'ephemeral' }), NOW)).toBe(
      true
    )
  })

  test('keeps explicitly destroyed workspaces in the audit view', () => {
    expect(
      isSandboxExpired(
        sandbox({ lifecycle: 'workspace', status: 'destroyed' }),
        NOW
      )
    ).toBe(true)
  })
})

describe('sandbox node permissions', () => {
  test('node pages are for admins and platform admins', () => {
    expect(canViewNodes('admin')).toBe(true)
    expect(canViewNodes('platform_admin')).toBe(true)
    expect(canViewNodes('user')).toBe(false)
    expect(canViewNodes(undefined)).toBe(false)
  })

  test('placement changes and node sandbox listings are admin-only, like the API', () => {
    expect(canManageSandboxPlacement('admin')).toBe(true)
    expect(canManageSandboxPlacement('platform_admin')).toBe(false)
    expect(canManageSandboxPlacement('user')).toBe(false)
  })
})

describe('hasPreviewPassword', () => {
  test('the creator sees the password through its hint', () => {
    expect(hasPreviewPassword(sandbox({ preview_password_hint: 'abcd' }))).toBe(
      true
    )
  })

  test('a collaborator without the hint still sees the password wall', () => {
    expect(
      hasPreviewPassword(sandbox({ preview_access: 'password', shared: true }))
    ).toBe(true)
  })

  test('no hint and no password access means no password', () => {
    expect(hasPreviewPassword(sandbox())).toBe(false)
  })
})

describe('toSandboxView', () => {
  test('marks a workspace reached through a project grant as shared', () => {
    const inner = {
      id: 'sbx_test',
      name: 'test',
      status: 'running',
      createdAt: 0,
      timeout: 1000,
      cwd: '/workspace',
      preview_url_template: '',
      preview_access: 'password',
      preview_allowed_cidrs: [],
      egress_policy: { mode: 'internet', rules: [] },
      access: { shared: true, actions: ['read'] },
    } as unknown as Parameters<typeof toSandboxView>[0]
    const view = toSandboxView(inner)
    expect(view.shared).toBe(true)
    expect(hasPreviewPassword(view)).toBe(true)
    expect(toSandboxView({ ...inner, access: undefined }).shared).toBe(false)
  })

  test('keeps the actions the caller may perform', () => {
    const inner = {
      id: 'sbx_test',
      name: 'test',
      status: 'running',
      createdAt: 0,
      timeout: 1000,
      cwd: '/workspace',
      preview_url_template: '',
      preview_access: 'password',
      preview_allowed_cidrs: [],
      egress_policy: { mode: 'internet', rules: [] },
      access: { shared: true, actions: ['read'] },
    } as unknown as Parameters<typeof toSandboxView>[0]
    expect(toSandboxView(inner).actions).toEqual(['read'])
    expect(canWriteSandbox(toSandboxView(inner))).toBe(false)
  })
})

describe('canWriteSandbox', () => {
  test('a project viewer of a shared workspace cannot write', () => {
    expect(canWriteSandbox(sandbox({ shared: true, actions: ['read'] }))).toBe(
      false
    )
  })

  test('a deployer or the creator can write', () => {
    expect(
      canWriteSandbox(sandbox({ shared: true, actions: ['read', 'write'] }))
    ).toBe(true)
  })

  test('a response without actions leaves the decision to the server', () => {
    expect(canWriteSandbox(sandbox())).toBe(true)
  })
})
