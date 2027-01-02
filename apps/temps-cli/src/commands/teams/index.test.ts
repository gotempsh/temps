// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  buildTeamUpdateBody,
  parseRole,
  personQuery,
  resolveProjectId,
  resolveTeamId,
  resolveUserId,
  ROLE_ENFORCEMENT_NOTE,
  roleChoices,
  slugify,
} from './index.js'

describe('slugify', () => {
  test('lowercases and replaces non-alphanumeric runs with a single dash', () => {
    expect(slugify('My Team!')).toBe('my-team')
    expect(slugify('Platform  &  Infra')).toBe('platform-infra')
  })

  test('strips leading and trailing dashes', () => {
    expect(slugify('--Ops--')).toBe('ops')
  })

  test('truncates to 64 characters', () => {
    const long = 'a'.repeat(100)
    expect(slugify(long).length).toBe(64)
  })
})

describe('buildTeamUpdateBody', () => {
  test('a rename leaves the description out, so the stored one is kept', () => {
    expect(buildTeamUpdateBody({ name: 'Platform' })).toEqual({ name: 'Platform' })
  })

  test('an explicit description is sent, and an empty one clears it', () => {
    expect(buildTeamUpdateBody({ description: 'Runs the platform' })).toEqual({
      description: 'Runs the platform',
    })
    expect(buildTeamUpdateBody({ description: '' })).toEqual({ description: '' })
  })
})

describe('roleChoices', () => {
  const hint = (role: string) => roleChoices().find((choice) => choice.value === role)?.name

  test('says what a deployer can and cannot do with environments and secrets', () => {
    expect(hint('deployer')).toBe(
      'deployer — deploy, and create or change environments, env vars and secrets; ' +
        'cannot delete them, or change settings or domains'
    )
  })

  test('says that a viewer changes none of them', () => {
    expect(hint('viewer')).toBe(
      'viewer — cannot deploy, or change environments, env vars, secrets, settings or domains'
    )
  })

  test('the note names environments and secrets among what roles restrict', () => {
    expect(ROLE_ENFORCEMENT_NOTE).toContain(
      'changes to environments, their variables and secrets'
    )
  })
})

describe('parseRole', () => {
  test('lowercases a valid role', () => {
    expect(parseRole('ADMIN')).toBe('admin')
    expect(parseRole('viewer')).toBe('viewer')
  })

  test('rejects a role outside the known set, naming the value and the choices', () => {
    // A silently-accepted bad role would grant/deny the wrong permissions.
    expect(() => parseRole('root')).toThrow(
      "Invalid role 'root'. Expected one of: owner, admin, deployer, viewer",
    )
  })
})

describe('resolveTeamId / resolveUserId / resolveProjectId numeric fast path', () => {
  test('a purely numeric team ref resolves without hitting the API', async () => {
    // No credentials/client mocking is set up here — if this ever fell
    // through to the slug-lookup branch it would throw, proving the fast
    // path is what actually ran.
    expect(await resolveTeamId('42')).toBe(42)
  })

  test('a purely numeric user ref resolves without hitting the API', async () => {
    expect(await resolveUserId('7')).toBe(7)
  })

  test('a numeric --project flag resolves without hitting the API', async () => {
    expect(await resolveProjectId('123')).toBe(123)
  })
})

describe('personQuery', () => {
  test('a numeric person is a user id, used without a lookup', () => {
    expect(personQuery(' 42 ')).toEqual({ user_id: 42 })
  })

  test('an email is looked up by email, anything else by exact name', () => {
    expect(personQuery('ana@example.com')).toEqual({ email: 'ana@example.com' })
    expect(personQuery('Ana Ruiz')).toEqual({ name: 'Ana Ruiz' })
  })
})
