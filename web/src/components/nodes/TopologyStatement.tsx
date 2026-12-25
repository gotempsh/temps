// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { ExternalLink } from 'lucide-react'
import { getTopologyOptions } from '@/api/client/@tanstack/react-query.gen'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import { refetchUnlessRefused } from '@/lib/query-retry'
import { isForbiddenRead } from '@/lib/read-failure'

/**
 * How often the statement is read again while it is on screen. Whether a
 * worker can take work depends on how recent its heartbeat is, and so does
 * which separate proxies are reporting: both change as time passes, with no
 * change in the roster the page could react to.
 */
export const TOPOLOGY_REFRESH_MS = 30_000

/**
 * Says where applications and builds are placed relative to the machine that
 * holds the database credentials and the installation key, with a link to the
 * documented layouts. The wording is the server's (`summary`), so the
 * console and the CLI say the same thing. It is a statement, not a warning: a
 * single host is the default and a supported way to run Temps.
 *
 * It is read again every `refreshMs`, so a worker whose heartbeat became
 * recent (after a console restart) or went quiet is counted correctly
 * without a manual refresh. A refused read is not repeated.
 */
export function TopologyStatement({
  refreshMs = TOPOLOGY_REFRESH_MS,
}: {
  refreshMs?: number
}) {
  const query = useQuery({
    ...getTopologyOptions(),
    refetchInterval: refetchUnlessRefused(refreshMs),
    meta: { errorTitle: 'Could not load where each role runs' },
  })

  return (
    <div
      className="flex flex-wrap items-baseline gap-x-2 gap-y-1 text-sm"
      role="status"
      aria-live="polite"
    >
      <span className="shrink-0 text-muted-foreground">Where roles run</span>
      {query.isPending ? (
        <Skeleton className="h-5 w-72 max-w-full self-center" />
      ) : query.isError ? (
        <span className="min-w-0 text-muted-foreground">
          {isForbiddenRead(query.error)
            ? 'You do not have permission to read where each role runs.'
            : problemDetail(
                query.error,
                'Where each role runs could not be read.'
              )}
        </span>
      ) : (
        <>
          <span className="min-w-0">{query.data.summary}</span>
          <a
            href={query.data.docs_url}
            target="_blank"
            rel="noopener noreferrer"
            className="inline-flex shrink-0 items-center gap-1 text-muted-foreground underline underline-offset-4 hover:text-foreground"
          >
            {query.data.control_plane_workloads === 'placed_here'
              ? 'Hardened layout'
              : 'What this protects'}
            <ExternalLink className="h-3 w-3" aria-hidden="true" />
          </a>
        </>
      )}
    </div>
  )
}
