// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import {
  projectConnectionFlag,
  scopeChanges,
  scopeLabel,
  sharingWarning,
  type ScopedConnection,
} from './connection-scope'

function connection(
  overrides: Partial<ScopedConnection> = {}
): ScopedConnection {
  return {
    scope: 'personal',
    access: { read: true, write: true },
    owner_name: 'Ana',
    installation_id: null,
    user_id: 1,
    ...overrides,
  }
}

describe('scopeLabel', () => {
  it('names who may use the connection', () => {
    expect(scopeLabel('team')).toBe('Everyone')
    expect(scopeLabel('personal')).toBe('Only its owner')
  })
})

describe('sharingWarning', () => {
  it('warns that teammates act with the owner’s token', () => {
    const warning = sharingWarning(connection())
    expect(warning).toContain("Ana's token")
  })

  it('does not warn for a GitHub App installation', () => {
    expect(sharingWarning(connection({ installation_id: '4242' }))).toBeNull()
  })
})

describe('projectConnectionFlag', () => {
  it('flags a project on someone else’s personal token', () => {
    const flag = projectConnectionFlag(
      connection({ access: { read: false, write: false } })
    )
    expect(flag).toBe(
      "Deploys with Ana's token. Ask Ana to share it, or switch the project to a connection of yours."
    )
  })

  it('says connection for an App installation', () => {
    const flag = projectConnectionFlag(
      connection({
        installation_id: '4242',
        access: { read: false, write: false },
      })
    )
    expect(flag).toContain("Ana's connection")
  })

  it('does not flag a connection the viewer may use or a shared one', () => {
    expect(projectConnectionFlag(connection())).toBeNull()
    expect(
      projectConnectionFlag(
        connection({ scope: 'team', access: { read: false, write: false } })
      )
    ).toBeNull()
    expect(projectConnectionFlag(undefined)).toBeNull()
  })

  it('does not flag the viewer’s own connection', () => {
    expect(
      projectConnectionFlag(
        connection({ access: { read: false, write: false } }),
        1
      )
    ).toBeNull()
  })

  it('does not name an owner it does not know', () => {
    const flag = projectConnectionFlag(
      connection({ owner_name: null, access: { read: false, write: false } })
    )
    expect(flag).toContain('another person')
    expect(flag).toContain('Ask its owner')
  })
})

describe('scopeChanges', () => {
  it('lets the owner share and take back', () => {
    expect(
      scopeChanges(connection(), { userId: 1, isAdmin: false, canWrite: true })
    ).toEqual({
      canShare: true,
      canMakePersonal: false,
    })
    expect(
      scopeChanges(connection({ scope: 'team' }), {
        userId: 1,
        isAdmin: false,
        canWrite: true,
      })
    ).toEqual({ canShare: false, canMakePersonal: true })
  })

  it('lets an admin only take someone else’s connection back', () => {
    expect(
      scopeChanges(connection(), { userId: 2, isAdmin: true, canWrite: true })
    ).toEqual({
      canShare: false,
      canMakePersonal: false,
    })
    expect(
      scopeChanges(connection({ scope: 'team' }), {
        userId: 2,
        isAdmin: true,
        canWrite: true,
      })
    ).toEqual({ canShare: false, canMakePersonal: true })
  })

  it('never makes an ownerless connection personal', () => {
    expect(
      scopeChanges(connection({ scope: 'team', user_id: null }), {
        userId: 2,
        isAdmin: true,
        canWrite: true,
      })
    ).toEqual({ canShare: false, canMakePersonal: false })
  })

  it('gives a teammate nothing to change', () => {
    expect(
      scopeChanges(connection({ scope: 'team' }), {
        userId: 2,
        isAdmin: false,
        canWrite: true,
      })
    ).toEqual({ canShare: false, canMakePersonal: false })
  })
})
