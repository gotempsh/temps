// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getPluginAiTools } from '@/api/client/sdk.gen'
import { queryOptions } from '@tanstack/react-query'

/** A plugin's AI tools and whether they are allowed. Administrators only. */
export function pluginAiToolsOptions(name: string) {
  return queryOptions({
    queryKey: ['plugin-ai-tools', name],
    queryFn: async () =>
      (await getPluginAiTools({ path: { name }, throwOnError: true })).data,
    retry: false,
  })
}
