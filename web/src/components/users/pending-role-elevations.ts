// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { SsoRoleElevationResponse } from '@/api/client/types.gen'

/** "Asked for ADMIN through Example SSO", the line under a request's name. */
export function elevationSummary(request: SsoRoleElevationResponse): string {
  return `Asked for ${request.requested_role.toUpperCase()} through ${request.provider_name}; holds ${request.granted_role.toUpperCase()} until confirmed`
}
