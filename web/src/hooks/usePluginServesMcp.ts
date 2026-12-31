// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { pluginServesMcp } from '@/lib/plugin-mcp-probe'
import { queryOptions } from '@tanstack/react-query'

/** Whether a plugin serves MCP itself. Asked of the plugin, as its reader. */
export function pluginServesMcpOptions(name: string) {
  return queryOptions({
    queryKey: ['plugin-serves-mcp', name],
    queryFn: ({ signal }) => pluginServesMcp(name, signal),
    retry: false,
    // A choice is offered from the answer, so it is not asked again behind
    // the reader's back: only a retry they press asks again.
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
  })
}
