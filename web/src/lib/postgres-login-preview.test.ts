// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { previewDetails, previewNeedsAttention } from './postgres-login-preview'

const database = { reasons: [], objects: 0, administrator_extensions: [] }

test('says how many objects change owner only when the switch would work', () => {
  expect(previewDetails({ ...database, outcome: 'ready', objects: 1 })).toEqual(
    ['1 object changes owner']
  )
  expect(
    previewDetails({ ...database, outcome: 'ready', objects: 12 })
  ).toEqual(['12 objects change owner'])
  expect(
    previewDetails({
      ...database,
      outcome: 'blocked',
      objects: 12,
      reasons: ['The database is also linked to another project'],
    })
  ).toEqual(['The database is also linked to another project'])
})

test('names the extensions the app can no longer update', () => {
  expect(
    previewDetails({
      ...database,
      outcome: 'ready',
      administrator_extensions: ['postgis', 'vector'],
    })
  ).toEqual([
    '0 objects change owner',
    'Only an administrator can update: postgis, vector',
  ])
})

test('an unread database needs attention, an unsupported one does not', () => {
  expect(previewNeedsAttention('unknown')).toBe(true)
  expect(previewNeedsAttention('blocked')).toBe(true)
  expect(previewNeedsAttention('unsupported')).toBe(false)
  expect(previewNeedsAttention('ready')).toBe(false)
})
