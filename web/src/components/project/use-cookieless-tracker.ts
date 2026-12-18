// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getAnalyticsIdentitySettingsOptions } from '@/api/client/@tanstack/react-query.gen'
import { useQuery } from '@tanstack/react-query'

import { trackerIsCookieless } from './analytics-tracker-snippets'

/**
 * Whether the project's tracker snippets and prompts must tell the tracker
 * to store nothing on the device. New projects start cookieless, and a mode
 * not yet read counts as cookieless (see `trackerIsCookieless`). With
 * `enabled` false the mode is not read and the answer is `false`, for a
 * caller whose signal does not depend on it.
 */
export function useCookielessTracker(
  projectId: number,
  enabled = true
): boolean {
  const identity = useQuery({
    ...getAnalyticsIdentitySettingsOptions({ path: { project_id: projectId } }),
    enabled,
  })
  return enabled && trackerIsCookieless(identity.data?.mode)
}
