// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { QueryClient } from '@tanstack/react-query'
import {
  getAiHarnessStatusQueryKey,
  getCredentialPolicyReportQueryKey,
  listApiKeysQueryKey,
} from '@/api/client/@tanstack/react-query.gen'

/**
 * Whether a key change that failed was saved all the same: the agent proxy
 * did not confirm that an agent key's ended sessions are cut in time (503
 * with `change_saved`). The page refreshes and treats the change as made;
 * the failure toast carries the server's reason.
 */
export function keyChangeWasSaved(error: unknown): boolean {
  return (
    typeof error === 'object' &&
    error !== null &&
    (error as { change_saved?: unknown }).change_saved === true
  )
}

/**
 * Refresh every cached view derived from the caller's API keys after one is
 * created, activated, deactivated, edited or deleted: the key list, the AI
 * harness status and the report of keys outside the server's limits. The
 * harness status stops polling once it is `missing` or `connected`, so
 * without this a key change (reactivating the harness key, deleting it) left
 * the setup checklist and its banner showing a stale state. The report is on
 * the same page as the list, so it would keep a deleted key and its counts.
 */
export function invalidateApiKeyQueries(queryClient: QueryClient) {
  return Promise.all([
    queryClient.invalidateQueries({ queryKey: listApiKeysQueryKey() }),
    queryClient.invalidateQueries({ queryKey: getAiHarnessStatusQueryKey() }),
    queryClient.invalidateQueries({
      queryKey: getCredentialPolicyReportQueryKey(),
    }),
  ])
}
