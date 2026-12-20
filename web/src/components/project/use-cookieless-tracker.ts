// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getAnalyticsIdentitySettingsOptions } from '@/api/client/@tanstack/react-query.gen'
import { useQuery } from '@tanstack/react-query'

import { trackerIsCookieless } from './analytics-tracker-snippets'

export type CookielessTracker = {
  /**
   * Whether the project's tracker snippets must tell the tracker to store
   * nothing on the device. New projects start cookieless, and a mode not yet
   * read counts as cookieless (see `trackerIsCookieless`), so a snippet
   * copied early stores nothing.
   */
  cookieless: boolean
  /**
   * Whether the saved mode has been read and is current: not while a read is
   * in flight or after one failed. Text that states what the project can do
   * (a prompt saying replay is unavailable) waits for it instead of assuming
   * the cookieless default or a cached mode.
   */
  known: boolean
  /** The last read of the mode failed, even if an older one is cached. */
  failed: boolean
  retry: () => void
}

/**
 * The project's identity mode as the tracker snippets and prompts need it.
 * With `enabled` false the mode is not read and the answer is a known
 * `false`, for a caller whose output does not depend on it.
 */
export function useCookielessTracker(
  projectId: number,
  enabled = true
): CookielessTracker {
  const identity = useQuery({
    ...getAnalyticsIdentitySettingsOptions({ path: { project_id: projectId } }),
    enabled,
  })
  if (!enabled) {
    return { cookieless: false, known: true, failed: false, retry: () => {} }
  }
  // Cached data counts as the saved mode only while nothing says it may be
  // out of date: a refetch in flight (after an invalidation, or on mount)
  // waits for its answer, and a failed read reports the failure instead of
  // the last mode it had, which may be the one the project left.
  const settled = !identity.isFetching && !identity.isError
  return {
    cookieless: trackerIsCookieless(identity.data?.mode),
    known: identity.data !== undefined && settled,
    failed: identity.isError && !identity.isFetching,
    retry: () => void identity.refetch(),
  }
}
