// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getPluginAiTools } from '@/api/client/sdk.gen'
import { queryOptions } from '@tanstack/react-query'

/** How long the read may take. A page waits for it before it offers a choice. */
const READ_TIMEOUT_MS = 10_000

/**
 * A plugin's AI tools and whether they are allowed. Administrators only.
 * A read that gets no answer in time fails like any other, so whoever
 * waits for it is told and can ask again.
 */
export function pluginAiToolsOptions(
  name: string,
  timeoutMs = READ_TIMEOUT_MS
) {
  return queryOptions({
    queryKey: ['plugin-ai-tools', name],
    queryFn: async ({ signal }) =>
      (
        await getPluginAiTools({
          path: { name },
          signal: AbortSignal.any([signal, AbortSignal.timeout(timeoutMs)]),
          throwOnError: true,
        })
      ).data,
    retry: false,
    // A browser that reports no connection would hold the read back until
    // it reports one, and whoever waits for it with it. The instance is
    // often on the same machine or network and answers regardless, so the
    // read is sent: one that cannot arrive fails like any other.
    networkMode: 'always',
    // Sending it regardless would otherwise also stop reading it again when
    // the connection returns: what someone else changed meanwhile is read
    // then, as it was before.
    refetchOnReconnect: true,
  })
}
