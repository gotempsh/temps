// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import type { EncryptionStatusResponse, StoredSecretsCheckResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'
import { registerSettingsCommands } from './index.js'
import { describeBackup, describeConnection, describeState, describeValues } from './stored-secrets.js'

const before: EncryptionStatusResponse = { key_provider: 'local', key_ref: 'local:0a1b2c3d', state: 'encryption_key' }
const during: EncryptionStatusResponse = {
  ...before,
  state: 'reencrypting',
  sealing_from: '2026-01-01T00:00:00Z',
  reencryption: {
    pass: 1,
    columns: 70,
    columns_done: 12,
    rows: 400,
    rows_done: 90,
    reencrypted: 80,
    unreadable: [{ table: 'dns_providers', column: 'credentials', rows: 1, row_ids: ['7'] }],
    unregistered: ['outside_table.token'],
    accepted: 4,
  },
  backup: {
    state: 'kept',
    started_at: '2026-01-01T00:00:00Z',
    host: 'server-1',
    path: '/data/backups/data-keys/a.dump',
  },
}
const clean: StoredSecretsCheckResponse = {
  every_value_opens: true,
  columns: 70,
  rows: 400,
  unreadable: [],
  old_format: [],
  undecided: [],
  unregistered: [],
  other_connections: [],
  accepted: 0,
  backup: { automatic: true, fits: true },
}
const routes = {
  'GET /settings/encryption': during,
  'GET /settings/encryption/check': clean,
}

afterEach(() => {
  process.exitCode = 0
})

describe('temps settings stored-secrets', () => {
  test('shows the state and what cannot be read, and changes nothing', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets'], routes)
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /settings/encryption'])
    expect(run.stdout).toContain('12 of 70 kinds of secrets')
    expect(run.stdout).toContain('local:0a1b2c3d')
    expect(run.stdout).toContain('dns_providers.credentials: 7')
    expect(run.stdout).toContain('outside_table.token')
    expect(run.stdout).toContain('/data/backups/data-keys/a.dump on server-1')
    expect(run.stdout).toContain('4 secrets cannot be read and were accepted')
  })

  test('says where the switch to data keys is, while there is one to make', async () => {
    const waiting = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets'], { 'GET /settings/encryption': before })
    expect(waiting.stdout).toContain('Settings > Security')
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets'], routes)
    expect(run.stdout).not.toContain('Settings > Security')
  })

  test('shows what turned up in the old format after the work was done', async () => {
    const found = { found_at: '2026-02-01T00:00:00Z', values: [{ table: 'secrets', column: 'value', rows: 1, row_ids: ['3'] }] }
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets'], {
      'GET /settings/encryption': { ...during, reencryption: { ...during.reencryption, old_format_found: found } },
    })
    expect(run.stderr).toContain('2026-02-01T00:00:00Z')
    expect(run.stdout).toContain('secrets.value: 3')
  })

  test('--check opens every secret and changes nothing', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets', '--check'], routes)
    expect(run.requests).toEqual(['GET /settings/encryption/check'])
    expect(run.stdout).toContain('400 rows in 70 columns')
    expect(run.exitCode).toBe(0)
  })

  test('--check names what does not open, and ends with an error code', async () => {
    const run = await runWithApi(registerSettingsCommands, ['settings', 'stored-secrets', '--check'], {
      ...routes,
      'GET /settings/encryption/check': {
        ...clean,
        every_value_opens: false,
        unreadable: [{ table: 'secrets', column: 'value', rows: 2, row_ids: ['3', '9'] }],
        old_format: [{ table: 'webhooks', column: 'secret', rows: 1, row_ids: ['8'] }],
        undecided: [{ table: 'env_vars', column: 'value', rows: 1, row_ids: ['5'] }],
        unregistered: ['outside_table.token'],
        other_connections: [{ pid: 42, application_name: '', user_name: 'temps', client_address: '192.0.2.7' }],
      },
    })
    expect(run.exitCode).toBe(1)
    for (const named of ['secrets.value: 3, 9', 'env_vars.value: 5', 'webhooks.secret: 8', 'outside_table.token', 'unnamed from 192.0.2.7 (process 42)']) {
      expect(run.stdout).toContain(named)
    }
    expect(run.stdout).not.toContain('Every known stored secret opens')
  })
})

test('keys that are gone are not described as in order', () => {
  expect(describeState({ ...before, state: 'keys_gone' })).toContain('restart Temps')
  expect(describeState({ ...before, state: 'keys_damaged' })).toContain('do not restart Temps')
})

test('unfinished work is not described as done', () => {
  expect(describeState({ ...before, state: 'incomplete' })).toContain('except')
})

test('a backup says where it is, why it failed, or that it is gone', () => {
  const backup = during.backup!
  expect(describeBackup({ ...backup, state: 'running' })).toContain('being made')
  expect(describeBackup({ ...backup, state: 'failed', problem: 'the disk is full' })).toContain('nothing was changed: the disk is full')
  expect(describeBackup({ ...backup, deleted_after: '2026-01-09T00:00:00Z' })).toContain('after 2026-01-09')
  expect(describeBackup({ ...backup, state: 'deleted' })).toContain('deleted')
  expect(describeState({ ...before, state: 'backing_up' })).toContain('backed up')
})

test('rows beyond the named ones are counted', () => {
  const values = { table: 'secrets', column: 'value', rows: 3 }
  expect(describeValues({ ...values, row_ids: ['1', '2'] })).toBe('secrets.value: 1, 2 and 1 more')
  expect(describeValues({ ...values, row_ids: [] })).toBe('secrets.value: 3 more')
})

test('a named connection keeps its name', () => {
  expect(describeConnection({ pid: 1, application_name: 'pgadmin' })).toBe('pgadmin (process 1)')
})
