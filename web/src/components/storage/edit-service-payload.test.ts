// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import {
  isSavedButNotApplied,
  rolledBackParameters,
  buildUpdateParameters,
  envOverridesUnavailableReason,
  formatParameterValue,
  refreshParameterInputs,
} from './edit-service-payload'

const POSTGRES_FIELDS = [
  { name: 'port', type: 'number' },
  { name: 'max_connections', type: 'number' },
  { name: 'docker_image', type: 'string' },
  { name: 'password', type: 'string' },
]
const LOADED = {
  port: '5432',
  max_connections: '100',
  docker_image: 'postgres:18',
  password: '***',
}

test('object values render as JSON, never [object Object]', () => {
  expect(formatParameterValue({ TZ: 'Europe/Madrid' })).toBe(
    '{"TZ":"Europe/Madrid"}'
  )
  expect(formatParameterValue({})).toBe('{}')
  expect(formatParameterValue(['a', 'b'])).toBe('["a","b"]')
  expect(formatParameterValue(5432)).toBe('5432')
  expect(formatParameterValue('postgres:18')).toBe('postgres:18')
  expect(formatParameterValue(null)).toBe('')
  expect(formatParameterValue(undefined)).toBe('')
})

test('a cluster cannot take env overrides, and says why', () => {
  expect(envOverridesUnavailableReason({ topology: 'cluster' })).toContain(
    "aren't available for PostgreSQL clusters yet"
  )
  expect(envOverridesUnavailableReason({ backend: 'minio' })).toContain('MinIO')
  expect(
    envOverridesUnavailableReason({ topology: 'standalone' })
  ).toBeUndefined()
})

test('a cluster edit never sends env, even with a stored or edited one', () => {
  // The form passes no env editor for a service whose env is unavailable.
  const parameters = buildUpdateParameters({
    parameters: [...POSTGRES_FIELDS, { name: 'env', type: 'string' }],
    values: { ...LOADED, max_connections: '200', env: '[object Object]' },
    loaded: { ...LOADED, env: '{}' },
  })
  expect(parameters).toEqual({ max_connections: 200 })
  expect('env' in parameters).toBe(false)
})

test('an untouched env is not sent for a single-node service', () => {
  const parameters = buildUpdateParameters({
    parameters: POSTGRES_FIELDS,
    values: { ...LOADED, docker_image: 'postgres:18.1' },
    loaded: LOADED,
    env: { text: 'TZ=Europe/Madrid', baseline: { TZ: 'Europe/Madrid' } },
  })
  expect(parameters).toEqual({ docker_image: 'postgres:18.1' })
})

test('an edited env is sent as the patch of what changed', () => {
  const parameters = buildUpdateParameters({
    parameters: POSTGRES_FIELDS,
    values: LOADED,
    loaded: LOADED,
    env: {
      text: 'TZ=UTC\nLOG_LEVEL=debug',
      baseline: { TZ: 'Europe/Madrid', OLD: '1' },
    },
  })
  expect(parameters).toEqual({
    env: { TZ: 'UTC', LOG_LEVEL: 'debug', OLD: null },
  })
})

test('only changed fields are sent; blank and masked secrets are kept', () => {
  expect(
    buildUpdateParameters({
      parameters: POSTGRES_FIELDS,
      values: LOADED,
      loaded: LOADED,
    })
  ).toEqual({})
  expect(
    buildUpdateParameters({
      parameters: POSTGRES_FIELDS,
      values: { ...LOADED, password: '', port: '6543' },
      loaded: LOADED,
    })
  ).toEqual({ port: 6543 })
  expect(
    buildUpdateParameters({
      parameters: POSTGRES_FIELDS,
      values: { ...LOADED, password: 'n3w-secret' },
      loaded: LOADED,
    })
  ).toEqual({ password: 'n3w-secret' })
})

test('an env editor with invalid text sends no env', () => {
  expect(
    buildUpdateParameters({
      parameters: [],
      values: {},
      loaded: {},
      env: { text: 'not a pair', baseline: {} },
    })
  ).toEqual({})
})

// CodeRabbit on #2267: the page polls a running cluster, and a parameter
// saved in another session reloaded the whole form, erasing an unsaved edit.
test('a refetch refreshes untouched fields and keeps edited ones', () => {
  const refreshed = refreshParameterInputs(
    { ...LOADED, max_connections: '100', port: '5433' },
    { ...LOADED, max_connections: '250' },
    (name) => name === 'max_connections'
  )
  expect(refreshed).toEqual({ ...LOADED, max_connections: '250', port: '5433' })
})

test('a field edited but not yet held by the form takes the loaded value', () => {
  expect(refreshParameterInputs({ port: '5432' }, {}, () => true)).toEqual({
    port: '5432',
  })
})

test('a 409 that stored the edit is told apart from one that did not', () => {
  const problem = (title: string, status = 409) => ({
    type: 'about:blank',
    title,
    status,
    detail: 'synthetic',
  })
  expect(isSavedButNotApplied(problem('Host Port Not Applied'))).toBe(true)
  expect(
    isSavedButNotApplied(problem('Environment Overrides Not Applied'))
  ).toBe(true)
  // Refused before anything was saved, or not a 409 at all.
  expect(isSavedButNotApplied(problem('Change Would Lose Data'))).toBe(false)
  expect(isSavedButNotApplied(problem('Host Port Not Applied', 500))).toBe(
    false
  )
  expect(isSavedButNotApplied(undefined)).toBe(false)
  expect(isSavedButNotApplied('Host Port Not Applied')).toBe(false)
})

// Review of #2555: a port the server put back after a failed apply was
// answered like a saved edit, so the form took the port it sent for the
// stored one and a retry sent nothing.
test('a rolled-back port is told apart from a saved one, with its stored value', () => {
  const rolledBack = {
    type: 'about:blank',
    title: 'Port Change Rolled Back',
    status: 409,
    detail: 'synthetic',
    restored_ports: { port: '5432', admin_port: 3903 },
  }
  expect(isSavedButNotApplied(rolledBack)).toBe(true)
  expect(rolledBackParameters(rolledBack)).toEqual({
    port: '5432',
    admin_port: '3903',
  })
  expect(
    rolledBackParameters({ ...rolledBack, title: 'Host Port Not Applied' })
  ).toBeNull()
  expect(rolledBackParameters({ ...rolledBack, status: 500 })).toBeNull()
  expect(rolledBackParameters(undefined)).toBeNull()
})

// Review of #2555: a port and image edit that was rolled back stored both as
// they were, but only the ports were read back, so the form kept the image
// it sent as saved. The image named in `restored_parameters` is read too.
test('an image rolled back with the port is read back with it', () => {
  expect(
    rolledBackParameters({
      title: 'Port Change Rolled Back',
      status: 409,
      restored_ports: { port: '3306' },
      restored_parameters: { port: '3306', docker_image: 'mariadb:11.4' },
    })
  ).toEqual({ port: '3306', docker_image: 'mariadb:11.4' })
})
