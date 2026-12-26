// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { EncryptionStatusResponse } from '@/api/client/types.gen'
import {
  problemDetail,
  refreshInterval,
  storedSecretsSummary,
  unreadableRows,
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
})

test('the page looks again only while something changes', () => {
  expect(refreshInterval(undefined)).toBe(false)
  expect(refreshInterval(status({}))).toBe(false)
  expect(refreshInterval(status({ state: 'starting' }))).toBe(10_000)
  expect(refreshInterval(reencrypting(1, 1, 0))).toBe(10_000)
  expect(refreshInterval(status({ state: 'data_keys' }))).toBe(false)
})

test('unreadable values are counted over all columns', () => {
  const entry = { table: 'secrets', column: 'value', rows: 1 }
  expect(unreadableRows([entry])).toBe('1 secret')
  expect(unreadableRows([entry, { ...entry, rows: 2 }])).toBe('3 secrets')
})

test('a problem without a readable detail has none', () => {
  expect(problemDetail({ detail: 'why' })).toBe('why')
  for (const error of [undefined, 'text', {}, { detail: 5 }]) {
    expect(problemDetail(error)).toBeUndefined()
  }
})
