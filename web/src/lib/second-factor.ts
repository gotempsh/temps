// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { RouteUserWithRoles } from '@/api/client/types.gen'

/** Active people without a second factor, and how many of them are admins. */
export function countWithoutSecondFactor(entries: RouteUserWithRoles[]): {
  everybody: number
  administrators: number
} {
  const without = entries.filter(
    ({ user }) => !user.deleted_at && !user.mfa_enabled
  )
  return {
    everybody: without.length,
    administrators: without.filter(({ roles }) =>
      roles.some((role) => role.name.toLowerCase() === 'admin')
    ).length,
  }
}

/** "2 people have no second factor", or null when nobody is missing one. */
export function describeWithoutSecondFactor(
  count: number,
  singular: string,
  plural: string
): string | null {
  if (count === 0) return null
  return count === 1
    ? `1 ${singular} has no second factor`
    : `${count} ${plural} have no second factor`
}
