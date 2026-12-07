// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getMyProjectAccessQueryKey,
  listProjectAccessQueryKey,
  listProjectPeopleQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import type { MyProjectAccessResponse, TeamRole } from '@/api/client/types.gen'
import type { QueryClient } from '@tanstack/react-query'

/** An email is looked up by email, anything else by exact name. */
export function lookupQueryFor(who: string): { email?: string; name?: string } {
  const value = who.trim()
  return value.includes('@') ? { email: value } : { name: value }
}

/**
 * Refreshes everything a change to a project's access can alter: every page
 * of its people (the key carries no page, so it matches them all), your own
 * role and permissions, and its team grants. Sharing with a person or
 * granting a team both restrict an open project, so either changes all three.
 */
export function invalidateProjectAccess(
  queryClient: QueryClient,
  projectId: number
): Promise<void[]> {
  const path = { project_id: projectId }
  return Promise.all([
    queryClient.invalidateQueries({
      queryKey: listProjectPeopleQueryKey({ path }),
    }),
    queryClient.invalidateQueries({
      queryKey: getMyProjectAccessQueryKey({ path }),
    }),
    queryClient.invalidateQueries({
      queryKey: listProjectAccessQueryKey({ path }),
    }),
  ])
}

const ROLES_BY_RANK: TeamRole[] = ['owner', 'admin', 'deployer', 'viewer']

/**
 * The roles you may give or take away on a project: up to your own (an
 * owner any, an admin up to admin), every one for an instance administrator,
 * none if you may not manage its access. The server enforces the same rule.
 */
export function assignableRoles(
  access: MyProjectAccessResponse | undefined
): TeamRole[] {
  if (!access?.can_manage_access) return []
  if (access.is_instance_admin) return ROLES_BY_RANK
  const own = access.role ? ROLES_BY_RANK.indexOf(access.role) : -1
  return own < 0 ? [] : ROLES_BY_RANK.slice(own)
}

/** The last page that exists for `total` rows, at least 1. */
export function lastPage(total: number, pageSize: number): number {
  return Math.max(1, Math.ceil(total / pageSize))
}
