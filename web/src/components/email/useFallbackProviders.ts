// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { listFallbackProviders } from '@/api/client'
import { useQuery } from '@tanstack/react-query'
import { problemMessage } from './sharedUtils'

export const fallbackProvidersKey = (domainId: number | undefined) => [
  'email-domain-fallbacks',
  domainId,
]

/** The fallback providers of a sending domain, in the order they are tried. */
export function useFallbackProviders(domainId: number | undefined) {
  return useQuery({
    queryKey: fallbackProvidersKey(domainId),
    queryFn: async () => {
      const response = await listFallbackProviders({
        path: { id: domainId as number },
      })
      if (response.error) {
        throw new Error(
          problemMessage(response.error, 'Failed to fetch fallback providers')
        )
      }
      return response.data ?? []
    },
    enabled: domainId !== undefined,
  })
}
