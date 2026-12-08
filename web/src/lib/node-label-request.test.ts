// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import { hasLabelRequest, labelChanges } from './node-label-request'

test('a request names what is added, removed and changed, and nothing else', () => {
  expect(
    labelChanges(
      { region: 'eu', 'temps.sh/role': 'dedicated', zone: 'a' },
      { region: 'us', gpu: 'true', zone: 'a' }
    )
  ).toEqual([
    { key: 'gpu', from: null, to: 'true' },
    { key: 'region', from: 'eu', to: 'us' },
    { key: 'temps.sh/role', from: 'dedicated', to: null },
  ])
})

test('a label that only changes type is shown as a change', () => {
  expect(labelChanges({ gpu: true }, { gpu: 'true' })).toEqual([
    { key: 'gpu', from: 'true', to: '"true"' },
  ])
})

test('labels that are not an object count as none', () => {
  expect(labelChanges(null, ['x'])).toEqual([])
  expect(labelChanges('x', { toString: 'a' })).toEqual([
    { key: 'toString', from: null, to: 'a' },
  ])
})

test('asking for no labels at all is a request', () => {
  expect(hasLabelRequest({ reported_labels: {} })).toBe(true)
  expect(hasLabelRequest({ reported_labels: null })).toBe(false)
  expect(hasLabelRequest({})).toBe(false)
})
