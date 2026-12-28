// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getHostFactsOptions } from '@/api/client/@tanstack/react-query.gen'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useSettings, useUpdateSettings } from '@/hooks/useSettings'
import {
  networkAddress,
  networkScope,
  type NetworkAddress,
} from '@/lib/app-network-address'
import { isLocalOnlyAddress, isOnServerComputer } from '@/lib/reach-summary'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'

/**
 * Whether this instance's apps are named for the server's own computer while
 * the user sits at another one, and the address that would fix it. Only an
 * instance administrator can read or change it: for anyone else `address`
 * stays `null` and nothing is requested.
 */
export function useNetworkAddress(): {
  /** Still reading the settings the answer depends on. */
  isPending: boolean
  isAdmin: boolean
  address: NetworkAddress | null
  /** Why the settings could not be read: whether there is an address is unknown. */
  readError: unknown
  /** Read the settings again. */
  retryRead: () => void
  isRetryingRead: boolean
  /** Name every app under the address; resolves once it is saved. */
  apply: () => Promise<void>
  isApplying: boolean
} {
  const isAdmin = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const elsewhere = !isOnServerComputer()
  const settings = useSettings({ enabled: elsewhere })
  // The address is worked out from these settings, so it is saved over them
  // only: a change someone else made since is refused, not reverted.
  const updateSettings = useUpdateSettings({
    baseRevision: settings.data?.revision,
  })
  const browserHost = window.location.hostname
  const previewDomain = settings.data?.preview_domain
  // What the server says of itself matters only when the browser's own
  // address does not name an IP.
  const needsHostFacts =
    isAdmin &&
    elsewhere &&
    !!previewDomain &&
    isLocalOnlyAddress(previewDomain) &&
    networkScope(browserHost) === null
  const host = useQuery({
    ...getHostFactsOptions(),
    staleTime: 60_000,
    enabled: needsHostFacts,
  })
  // Settings an administrator read earlier in this tab may still be cached.
  const address =
    isAdmin && elsewhere
      ? networkAddress({
          previewDomain,
          browserHost,
          lanIp: host.data?.lan_ip,
        })
      : null

  const apply = useMutation({
    mutationFn: async (next: NetworkAddress) => {
      await updateSettings.mutateAsync({ preview_domain: next.domain })
      // Every app's address changed, on whatever page is showing one.
      await queryClient.invalidateQueries()
    },
    // `useUpdateSettings` already said what went wrong.
    onError: () => undefined,
  })

  return {
    isPending:
      isAdmin &&
      elsewhere &&
      (settings.isPending || (needsHostFacts && host.isPending)),
    isAdmin,
    readError: isAdmin && elsewhere && !settings.data ? settings.error : null,
    retryRead: () => void settings.refetch(),
    isRetryingRead: settings.isRefetching,
    // Kept while it is applied, until every page reads the new addresses.
    address: apply.isPending ? apply.variables : address,
    apply: async () => {
      if (address) await apply.mutateAsync(address)
    },
    isApplying: apply.isPending,
  }
}
