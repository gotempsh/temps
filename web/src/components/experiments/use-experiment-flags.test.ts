// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { allFlags } from './use-experiment-flags'
import { flag } from './fixtures.test-data'

test('a flag past the first page can be picked', async () => {
  const asked: number[] = []
  const flags = await allFlags(async (page) => {
    asked.push(page)
    return {
      flags: [flag({ key: `flag-${page}` })],
      total_pages: 3,
    }
  })
  expect(asked).toEqual([1, 2, 3])
  expect(flags.map((f) => f.key)).toEqual(['flag-1', 'flag-2', 'flag-3'])
})

test('a runaway page count stops at ten thousand flags', async () => {
  let asked = 0
  await allFlags(async () => {
    asked += 1
    return { flags: [], total_pages: 1_000_000 }
  })
  expect(asked).toBe(100)
})
