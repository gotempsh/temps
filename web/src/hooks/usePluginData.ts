// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { environmentVolumesQueryKey } from '@/lib/environment-workload'
import {
  keepPluginData,
  pluginDataQueryKey,
  readPluginData,
} from '@/lib/plugin-data'

/**
 * Whether the files a plugin writes in its data directory outlive its
 * container. Asked only for an administrator: nobody else may read an
 * environment's volumes.
 */
export function usePluginData(
  environmentId: number | null | undefined,
  enabled: boolean
) {
  return useQuery({
    queryKey: pluginDataQueryKey(environmentId ?? -1),
    queryFn: () => readPluginData(environmentId as number),
    enabled: enabled && typeof environmentId === 'number',
    retry: false,
  })
}

/**
 * Give a plugin's environment a volume at the plugin's data directory. The
 * state is read again whether it worked or not: a refused step is undone,
 * and what could not be undone has to be seen.
 */
export function useKeepPluginData(environmentId: number | null | undefined) {
  const queryClient = useQueryClient()
  return useMutation({
    mutationFn: () => {
      if (typeof environmentId !== 'number')
        throw new Error('The plugin has no environment.')
      return keepPluginData(environmentId)
    },
    retry: false,
    onSettled: async () => {
      if (typeof environmentId !== 'number') return
      await queryClient.invalidateQueries({
        queryKey: environmentVolumesQueryKey(environmentId),
      })
    },
  })
}
