// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { SsoRoleElevationResponse } from '@/api/client/types.gen'

/**
 * "Asked for ADMIN through Example SSO; given USER at sign-in", the line under
 * a request's name. `granted_role` is what that sign-in granted, recorded with
 * the request; an administrator may have changed the user's roles since, so
 * it is not stated as the role they hold now.
 */
export function elevationSummary(request: SsoRoleElevationResponse): string {
  return `Asked for ${request.requested_role.toUpperCase()} through ${request.provider_name}; given ${request.granted_role.toUpperCase()} at sign-in`
}
