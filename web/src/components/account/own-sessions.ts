// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { QueryClient } from '@tanstack/react-query'
import { listOwnSessionsQueryKey } from '@/api/client/@tanstack/react-query.gen'

/**
 * Re-read the caller's session list, every page of it. Called after anything
 * that can end sessions: signing one out, signing out the others, or a
 * password change that signs out the other sessions.
 */
export function refreshOwnSessions(queryClient: QueryClient): Promise<void> {
  return queryClient.invalidateQueries({ queryKey: listOwnSessionsQueryKey() })
}
