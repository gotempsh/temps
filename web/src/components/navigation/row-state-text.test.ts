// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { englishText } from '@/test/text'
import { rowStateText, translateState } from './row-state-text'

const t = englishText('shell')

const source = (name: string) =>
  Bun.file(new URL(`../../lib/${name}`, import.meta.url)).text()

test('every state the tree can show has a text to translate', async () => {
  const tree = await source('entity-tree.ts')
  const reach = await source('reach-summary.ts')
  const labels = [
    ...[...tree.matchAll(/state\(\s*'\w+',\s*'([^']+)'/g)].map((m) => m[1]),
    ...[...reach.matchAll(/(?:return|label:|\?|:)\s*'([A-Z][^']+)'/g)].map(
      (m) => m[1]
    ),
  ]
  expect(labels).toContain('Degraded')
  expect(labels).toContain('Partly reachable')
  // Shorter words, and explanations, for other places than the tree.
  const elsewhere = ['On your network', 'On this computer', 'Server only']
  const unknown = labels.filter(
    (label) =>
      !elsewhere.includes(label) &&
      !label.endsWith('.') &&
      !translateState(t, label)
  )
  expect([...new Set(unknown)]).toEqual([])
})

test('counts are said with the state they count', () => {
  expect(translateState(t, '2 of 3 reachable')).toBe('2 of 3 reachable')
  expect(translateState(t, '1 of 2 reachable on your network')).toBe(
    '1 of 2 reachable on your network'
  )
  expect(translateState(t, '3 Down')).toBe('3 Down')
  expect(translateState(t, 'Something new')).toBeUndefined()
})

test('English says the state as the tree does', () => {
  expect(
    rowStateText(t, {
      tone: 'ok',
      label: 'Up',
      reach: { tone: 'warn', label: '1 of 2 reachable' },
    })
  ).toBe('Up · 1 of 2 reachable')
})
