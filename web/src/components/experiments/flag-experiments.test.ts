// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { FlagResponse } from '@/api/client/types.gen'
import { experiment, flag } from './fixtures.test-data'
import { flagEditedAfterStop } from './flag-experiments'

type Environment = FlagResponse['environments'][number]

const stopped = experiment({
  status: 'stopped',
  stopped_at: '2026-12-03T10:00:00Z',
  replaced_rules: [{ environment_id: 1, rules: [] }],
})

/** Environment 1 as the stop left it, saved just after `stopped_at`. */
function written(overrides: Partial<Environment> = {}): Environment {
  return {
    environment_id: 1,
    enabled: true,
    rules: [],
    rules_valid: true,
    value: 'control',
    updated_at: '2026-12-03T10:00:00.250Z',
    ...overrides,
  }
}

test("the stop's own writes are not an edit, however late they are stamped", () => {
  expect(
    flagEditedAfterStop(flag({ environments: [written()] }), stopped)
  ).toBe(false)
})

test('an environment the stop wrote is edited when it no longer serves only the control', () => {
  const edited = (overrides: Partial<Environment>) =>
    flagEditedAfterStop(flag({ environments: [written(overrides)] }), stopped)
  expect(edited({ value: 'new-layout' })).toBe(true)
  expect(edited({ enabled: false })).toBe(true)
  expect(
    edited({
      rules: [
        {
          conditions: [],
          serve: { kind: 'variant', variant: 'new-layout' },
        } as unknown as Environment['rules'][number],
      ],
    })
  ).toBe(true)
  expect(edited({ rules_valid: false })).toBe(true)
  // Its override row was removed: it no longer serves what the stop set.
  expect(flagEditedAfterStop(flag({ environments: [] }), stopped)).toBe(true)
  // The control variant is no longer declared on the flag.
  expect(
    flagEditedAfterStop(
      flag({
        environments: [written()],
        variants: [{ key: 'new-layout', value: 'new-layout' }],
      }),
      stopped
    )
  ).toBe(true)
})

test('an environment the stop did not write is edited when saved after the stop', () => {
  const other = (updated_at: string): Environment => ({
    environment_id: 2,
    enabled: false,
    rules: [],
    rules_valid: true,
    updated_at,
  })
  expect(
    flagEditedAfterStop(
      flag({ environments: [written(), other('2026-12-01T00:00:00Z')] }),
      stopped
    )
  ).toBe(false)
  expect(
    flagEditedAfterStop(
      flag({ environments: [written(), other('2026-12-04T00:00:00Z')] }),
      stopped
    )
  ).toBe(true)
})

test('a control value that is an object is compared by content', () => {
  const objectFlag = (value: unknown) =>
    flag({
      variants: [
        { key: 'control', value: { color: 'blue', size: 2 } },
        { key: 'new-layout', value: { color: 'red', size: 2 } },
      ],
      environments: [written({ value })],
    })
  expect(
    flagEditedAfterStop(objectFlag({ size: 2, color: 'blue' }), stopped)
  ).toBe(false)
  expect(
    flagEditedAfterStop(objectFlag({ color: 'red', size: 2 }), stopped)
  ).toBe(true)
})
