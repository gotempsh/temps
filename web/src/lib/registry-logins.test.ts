// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { RegistryLoginResponse } from '@/api/client/types.gen'
import {
  createBody,
  rebasedValues,
  registryLoginSchema,
  registryLoginState,
  registryLoginValues,
  updateBody,
} from './registry-logins'

const LOGIN: RegistryLoginResponse = {
  id: 7,
  name: 'CI robot',
  registry: 'registry.example.com',
  plain_http: false,
  username: 'robot',
  has_password: true,
  enabled: true,
  project_ids: [4],
  from_settings: false,
  expires_at: '2030-01-31T10:00:00Z',
  status: 'working',
  revision: 3,
  created_at: '2026-01-01T00:00:00Z',
  updated_at: '2026-01-01T00:00:00Z',
}
const BEFORE = Date.parse('2030-01-01T00:00:00Z')

describe('what is sent', () => {
  test('an edit sends what changed, and the revision it is based on', () => {
    const values = registryLoginValues(LOGIN)
    expect(JSON.parse(JSON.stringify(updateBody(LOGIN, values)))).toEqual({
      expected_revision: 3,
    })
    const changed = {
      ...values,
      projectIds: null,
      expires: '',
      password: 'new',
    }
    expect(JSON.parse(JSON.stringify(updateBody(LOGIN, changed)))).toEqual({
      project_ids: null,
      expires_at: null,
      password: 'new',
      expected_revision: 3,
    })
  })

  test('a new login without a limit or date leaves both out', () => {
    const values = {
      ...registryLoginValues(null),
      registry: 'ghcr.io',
      username: 'me',
      password: 'secret',
    }
    expect(JSON.parse(JSON.stringify(createBody(values)))).toEqual({
      registry: 'ghcr.io',
      username: 'me',
      password: 'secret',
    })
  })
})

describe('what is refused before sending', () => {
  const problems = (
    login: RegistryLoginResponse | null,
    change: object
  ): PropertyKey[] => {
    const result = registryLoginSchema(login).safeParse({
      ...registryLoginValues(login),
      ...change,
    })
    return result.success ? [] : result.error.issues.map((i) => i.path[0])
  }

  test('the stored password is enough only for the registry it is for', () => {
    expect(problems(LOGIN, { username: 'other' })).toEqual([])
    expect(problems(LOGIN, { registry: 'ghcr.io' })).toEqual(['password'])
    expect(problems(null, { registry: 'ghcr.io', username: 'me' })).toEqual([
      'password',
    ])
  })

  test('a limit names at least one service', () => {
    expect(problems(LOGIN, { projectIds: [] })).toEqual(['projectIds'])
  })

  test('a login whose services are gone can still be edited', () => {
    const orphan = { ...LOGIN, project_ids: [] }
    expect(problems(orphan, { username: 'other' })).toEqual([])
    const values = { ...registryLoginValues(orphan), username: 'other' }
    expect(JSON.parse(JSON.stringify(updateBody(orphan, values)))).toEqual({
      username: 'other',
      expected_revision: 3,
    })
  })
})

test('a draft moved to a newer login keeps only what was changed in it', () => {
  const newer = {
    ...LOGIN,
    username: 'theirs',
    name: 'Renamed',
    project_ids: [5],
    revision: 4,
  }
  const draft = {
    ...registryLoginValues(LOGIN),
    name: 'Mine',
    password: 'typed',
  }
  const moved = rebasedValues(LOGIN, newer, draft)
  expect(moved).toEqual({
    ...registryLoginValues(newer),
    name: 'Mine',
    password: 'typed',
  })
  expect(JSON.parse(JSON.stringify(updateBody(newer, moved)))).toEqual({
    name: 'Mine',
    password: 'typed',
    expected_revision: 4,
  })
})

test('the most pressing problem is the one shown', () => {
  const label = (change: Partial<RegistryLoginResponse>, now = BEFORE) =>
    registryLoginState({ ...LOGIN, ...change }, now).label
  expect(label({})).toBe('Working')
  expect(label({}, Date.parse('2030-01-25T00:00:00Z'))).toBe('Expires soon')
  expect(label({}, Date.parse('2030-02-01T00:00:00Z'))).toBe('Expired')
  expect(label({ status: 'rejected' })).toBe('Rejected')
  expect(label({ status: 'rejected', enabled: false })).toBe('Off')
  expect(label({ status: 'unreachable' })).toBe('Not reachable')
})
