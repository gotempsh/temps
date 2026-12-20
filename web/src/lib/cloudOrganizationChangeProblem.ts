// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProblemDetails } from '@/api/client'

const ORGANIZATION_CHANGE = 'CLOUD_LINKED_TO_DIFFERENT_ORGANIZATION'

type OrganizationChangeProblem = ProblemDetails & {
  // Compatibility with clients that represented extension members as a nested map.
  extensions?: Record<string, unknown>
  error_code?: string
  linked_organization_id?: string | null
  requested_organization_id?: string
}

/** What the console shows when an enrollment code belongs to another organization. */
export type CloudOrganizationChange = {
  detail: string
  linkedOrganizationId: string | null
  requestedOrganizationId: string | null
}

function member(problem: OrganizationChangeProblem, key: string): unknown {
  const flat = (problem as Record<string, unknown>)[key]
  return flat !== undefined ? flat : problem.extensions?.[key]
}

/**
 * The enroll endpoint's 409 for a linked instance given another organization's
 * code: the operator has to disconnect first. `null` for every other error.
 */
export function cloudOrganizationChange(
  error: unknown
): CloudOrganizationChange | null {
  if (!error || typeof error !== 'object') return null
  const problem = error as OrganizationChangeProblem
  if (member(problem, 'error_code') !== ORGANIZATION_CHANGE) return null
  const text = (key: string) => {
    const value = member(problem, key)
    return typeof value === 'string' ? value : null
  }
  return {
    detail:
      text('detail') ??
      'This instance is linked to another Temps Cloud organization. Disconnect from Cloud first, then enroll for the new organization.',
    linkedOrganizationId: text('linked_organization_id'),
    requestedOrganizationId: text('requested_organization_id'),
  }
}
