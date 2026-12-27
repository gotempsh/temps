// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type {
  EncryptionStatusResponse,
  StartBackupResponse,
} from '@/api/client/types.gen'
import {
  backupKeptUntil,
  connectionLabel,
  giveUpQuestion,
  neededConfirmations,
  problemDetail,
  refreshInterval,
  storedSecretsSummary,
  unreadableRows,
  valuesLabel,
} from './stored-secrets'

const status = (
  over: Partial<EncryptionStatusResponse>
): EncryptionStatusResponse => ({
  key_provider: 'local',
  key_ref: 'local:0a1b2c3d',
  state: 'encryption_key',
  ...over,
})

const reencrypting = (pass: number, columns: number, columnsDone: number) =>
  status({
    state: 'reencrypting',
    reencryption: {
      pass,
      columns,
      columns_done: columnsDone,
      rows: 10,
      rows_done: 5,
      reencrypted: 5,
      unreadable: [],
      unregistered: [],
      accepted: 0,
    },
  })

describe('storedSecretsSummary', () => {
  test('says what data keys are for before they are used', () => {
    const summary = storedSecretsSummary(status({}))
    expect(summary.detail).toContain('Vault')
    expect(summary.percent).toBeUndefined()
  })

  test('has progress only while secrets are encrypted again', () => {
    expect(storedSecretsSummary(reencrypting(1, 80, 20)).percent).toBe(25)
    expect(storedSecretsSummary(reencrypting(1, 0, 0)).percent).toBe(0)
    expect(
      storedSecretsSummary(status({ state: 'reencrypting' })).percent
    ).toBe(0)
    expect(
      storedSecretsSummary(status({ state: 'data_keys' })).percent
    ).toBeUndefined()
  })

  test('a later pass is called a check', () => {
    expect(storedSecretsSummary(reencrypting(2, 80, 0)).title).toContain(
      'once more'
    )
  })

  test('keys that are gone say what to do', () => {
    const summary = storedSecretsSummary(status({ state: 'keys_gone' }))
    expect(summary.title).toContain('cannot be saved')
    expect(summary.detail).toContain('restart Temps')
  })

  test('a key that was deleted is put back before a restart', () => {
    const summary = storedSecretsSummary(status({ state: 'keys_damaged' }))
    expect(summary.title).toContain('cannot be saved')
    expect(summary.detail).toContain('encryption_data_key_wraps')
    expect(summary.detail).toContain('Do not restart Temps')
  })

  test('work with exceptions is not called done', () => {
    const summary = storedSecretsSummary(status({ state: 'incomplete' }))
    expect(summary.title).toContain('exceptions')
    expect(summary.percent).toBeUndefined()
  })
})

test('the page looks again only while something changes', () => {
  expect(refreshInterval(undefined)).toBe(false)
  expect(refreshInterval(status({}))).toBe(false)
  expect(refreshInterval(status({ state: 'starting' }))).toBe(10_000)
  expect(refreshInterval(status({ state: 'backing_up' }))).toBe(3_000)
  expect(refreshInterval(reencrypting(1, 1, 0))).toBe(10_000)
  expect(refreshInterval(status({ state: 'data_keys' }))).toBe(false)
})

test('unreadable values are counted over all columns', () => {
  const entry = { table: 'secrets', column: 'value', rows: 1, row_ids: ['4'] }
  expect(unreadableRows([entry])).toBe('1 secret')
  expect(unreadableRows([entry, { ...entry, rows: 2 }])).toBe('3 secrets')
})

test('rows are named, and the ones beyond the named are counted', () => {
  const entry = { table: 'secrets', column: 'value', rows: 3 }
  expect(valuesLabel({ ...entry, row_ids: ['1', '2'] })).toBe(
    'secrets.value: 1, 2 and 1 more'
  )
  expect(valuesLabel({ ...entry, rows: 1, row_ids: ['1'] })).toBe(
    'secrets.value: 1'
  )
  expect(valuesLabel({ ...entry, row_ids: [] })).toBe('secrets.value: 3 more')
})

test('a connection without a name says so', () => {
  expect(
    connectionLabel({
      pid: 42,
      application_name: '',
      client_address: '192.0.2.7',
    })
  ).toBe('unnamed from 192.0.2.7 (process 42)')
  expect(connectionLabel({ pid: 1, application_name: 'pgadmin' })).toBe(
    'pgadmin (process 1)'
  )
})

test('a backup is confirmed only where Temps makes none, and everything found by name', () => {
  const clean = {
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
  expect(neededConfirmations(clean)).toEqual([])
  expect(
    neededConfirmations({
      ...clean,
      backup: { automatic: false, fits: false },
      every_value_opens: false,
      unregistered: ['outside_table.token'],
      other_connections: [{ pid: 42, application_name: '' }],
    })
  ).toEqual([
    'backup_taken',
    'accept_unreadable',
    'accept_unregistered',
    'accept_other_connections',
  ])
})

test('a problem without a readable detail has none', () => {
  expect(problemDetail({ detail: 'why' })).toBe('why')
  for (const error of [undefined, 'text', {}, { detail: 5 }]) {
    expect(problemDetail(error)).toBeUndefined()
  }
})

test('a backup says how long it is kept', () => {
  const backup: StartBackupResponse = {
    state: 'kept',
    started_at: '2026-01-01T00:00:00Z',
    host: 'server-1',
    path: '/data/backups/data-keys/a.dump',
  }
  expect(backupKeptUntil(backup)).toContain('a week after')
  expect(backupKeptUntil(backup)).toContain('server-1')
  const at = '2026-01-09T12:00:00Z'
  expect(backupKeptUntil({ ...backup, deleted_after: at })).toContain(
    new Date(at).toLocaleDateString()
  )
  expect(backupKeptUntil({ ...backup, state: 'deleted' })).toContain('Deleted')
})

test('giving up names the column, and deleting says what goes', () => {
  const values = {
    table: 'analytics_identity_salts',
    column: 'salt',
    rows: 2,
    row_ids: ['a', 'b'],
    deletable: 'of past days',
  }
  const remove = giveUpQuestion({ values, action: 'delete' })
  expect(remove.description).toContain(
    'analytics_identity_salts.salt of past days'
  )
  expect(remove.confirmLabel).toBe('Delete')
  expect(giveUpQuestion({ values, action: 'accept' }).description).toContain(
    '2 secrets in analytics_identity_salts.salt'
  )
})
