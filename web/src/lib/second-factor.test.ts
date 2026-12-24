// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { RouteUserWithRoles } from '@/api/client/types.gen'
import {
  countWithoutSecondFactor,
  describeWithoutSecondFactor,
} from './second-factor'

function person(
  mfa: boolean,
  roles: string[],
  deleted = false
): RouteUserWithRoles {
  return {
    user: { mfa_enabled: mfa, deleted_at: deleted ? '2026-01-01' : null },
    roles: roles.map((name) => ({ name })),
  } as RouteUserWithRoles
}

describe('people without a second factor', () => {
  test('counts active people only, and administrators apart', () => {
    expect(
      countWithoutSecondFactor([
        person(false, ['admin']),
        person(false, ['user']),
        person(true, ['admin']),
        person(false, ['admin'], true),
      ])
    ).toEqual({ everybody: 2, administrators: 1 })
  })

  test('says nothing when nobody is missing one', () => {
    expect(describeWithoutSecondFactor(0, 'person', 'people')).toBeNull()
    expect(describeWithoutSecondFactor(1, 'person', 'people')).toBe(
      '1 person has no second factor'
    )
    expect(describeWithoutSecondFactor(3, 'person', 'people')).toBe(
      '3 people have no second factor'
    )
  })
})
