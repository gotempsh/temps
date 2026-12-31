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
    // The answer belongs to the build that gave it, and a plugin is updated
    // under the same name: every visit of the page asks, and nothing is
    // kept for the next one.
    gcTime: 0,
    refetchOnMount: 'always',
    // While the page is open, only a retry the reader presses asks again.
    refetchOnWindowFocus: false,
    refetchOnReconnect: false,
    // Sent whatever the browser reports of its connection, which says
    // little of an instance on the same machine or network.
    networkMode: 'always',
  })
}
