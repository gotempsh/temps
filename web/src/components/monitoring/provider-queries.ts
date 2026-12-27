// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { queryOptions, type QueryClient } from '@tanstack/react-query'
import {
  emailStatusQueryKey,
  getAccountEmailSetupQueryKey,
  getNotificationProviderQueryKey,
  listNotificationProvidersQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { listNotificationProviders } from '@/api/client/sdk.gen'
import type { NotificationProviderResponse } from '@/api/client/types.gen'

/**
 * Refreshes every read a notification provider write can change: the
 * provider list, the provider itself, the account email setup and the email
 * status. Creating, changing, enabling, disabling or deleting an email
 * provider can decide whether password reset is sent, which the admin banner
 * and the sign-in pages read from the email status.
 *
 * Use it after every provider write, on every page, so none of them leaves
 * the email status stale.
 */
export async function refreshProviderReads(
  queryClient: QueryClient,
  providerId?: number
): Promise<void> {
  const queryKeys = [
    listNotificationProvidersQueryKey(),
    emailStatusQueryKey(),
    getAccountEmailSetupQueryKey(),
    ...(providerId === undefined
      ? []
      : [getNotificationProviderQueryKey({ path: { id: providerId } })]),
  ]
  // A read still in flight began before the write. Invalidating does not
  // replace it while the query has no data yet (the pending fetch is reused),
  // and its old answer would then clear the invalidation. Cancel it first so
  // the read that follows starts after the write.
  await Promise.all(
    queryKeys.map((queryKey) => queryClient.cancelQueries({ queryKey }))
  )
  await Promise.all(
    queryKeys.map((queryKey) => queryClient.invalidateQueries({ queryKey }))
  )
}

/** Rows per request when reading every provider: the endpoint's maximum. */
export const PROVIDER_PAGE_SIZE = 100
/**
 * Pages read at most. A bound on the work one visit can cause, far above
 * any real instance (5,000 providers).
 */
export const MAX_PROVIDER_PAGES = 50

/**
 * Every notification provider, read page by page until a short page. The
 * list endpoint returns at most 100 rows a request and no total, so the
 * providers page reads them all instead of showing only the first page:
 * a provider beyond it must stay reachable.
 *
 * The key extends the list's key, so `refreshProviderReads` refreshes it.
 */
export function allNotificationProvidersOptions() {
  const [base] = listNotificationProvidersQueryKey()
  return queryOptions({
    queryKey: [{ ...base, tags: ['all-pages'] }],
    queryFn: async ({ signal }) => {
      const rows: NotificationProviderResponse[] = []
      for (let page = 1; page <= MAX_PROVIDER_PAGES; page += 1) {
        const { data } = await listNotificationProviders({
          query: { page, page_size: PROVIDER_PAGE_SIZE },
          signal,
          throwOnError: true,
        })
        rows.push(...data)
        if (data.length < PROVIDER_PAGE_SIZE) break
      }
      return rows
    },
  })
}
