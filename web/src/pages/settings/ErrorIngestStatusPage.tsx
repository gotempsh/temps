// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Disclosure, PageHeader, Status } from '@temps-sdk/ds'
import { useEffect, useRef, useState } from 'react'
import type { ErrorIngestStatus } from '@/api/client'
import {
  getErrorIngestStatusOptions,
  getErrorIngestStatusQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { StatCard } from '@/components/settings/StatCard'
import { ForwardingStatusTable } from '@/components/error-tracking/ForwardingStatusTable'
import { IngestLimits } from '@/components/error-tracking/IngestLimits'
import {
  anyLost,
  backlogTrend,
  benchCommand,
  ingestPollMs,
  ingestVerdict,
  refusalRows,
  type BacklogSample,
} from '@/components/error-tracking/ingest-status'
import { CodeBlock } from '@/components/ui/code-block'
import { Progress } from '@/components/ui/progress'
import { ReadFailure } from '@/components/ui/read-failure'
import { RefreshButton } from '@/components/ui/refresh-button'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { isForbiddenRead } from '@/lib/read-failure'
import { queryKeyPrefix } from '@/lib/refresh'
import { formatBytesBinary } from '@/lib/server-monitoring'
import { cn } from '@/lib/utils'

/**
 * Instance-wide state of error ingest: whether events are taken, the
 * backlog waiting for the database, and everything refused or lost since
 * the server started. A dashboard, so it composes primitives rather than a
 * page template.
 */
export function ErrorIngestStatusPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Error ingest' },
    ])
  }, [setBreadcrumbs])
  usePageTitle('Error ingest')

  const status = useQuery({
    ...getErrorIngestStatusOptions(),
    refetchInterval: (query) => ingestPollMs(query.state.data),
  })
  const trend = useBacklogTrend(status.data, status.dataUpdatedAt)

  const header = (
    <PageHeader
      title="Error ingest"
      description="Counts restart when the server restarts."
      actions={
        <RefreshButton
          queryKeys={[queryKeyPrefix(getErrorIngestStatusQueryKey)]}
        />
      }
    />
  )

  if (status.isError && !status.data) {
    return (
      <div className="space-y-6">
        {header}
        <ReadFailure
          resource="Error ingest status"
          error={status.error}
          onRetry={
            isForbiddenRead(status.error)
              ? undefined
              : () => void status.refetch()
          }
          retrying={status.isFetching}
        />
      </div>
    )
  }

  const data = status.data
  return (
    <div className="space-y-6">
      {header}
      {status.isError && (
        <ReadFailure
          resource="Error ingest status"
          error={status.error}
          cached
          onRetry={() => void status.refetch()}
          retrying={status.isFetching}
        />
      )}
      <Verdict status={data} />
      <Backlog status={data} trend={trend} />
      <div className="grid grid-cols-2 gap-3 md:grid-cols-4">
        <StatCard label="Accepted" value={data?.accepted_events} />
        <StatCard label="Stored" value={data?.written_events} />
        <StatCard label="Duplicates skipped" value={data?.duplicate_events} />
        <StatCard label="Retried" value={data?.retried_events} />
      </div>
      <Refusals status={data} />
      <Forwarding pollMs={ingestPollMs(data)} />
      <IngestLimits runningBacklogBytes={data?.spool_max_bytes} />
      <Disclosure label="Measure capacity">
        <p>
          Sends synthetic events to a DSN and reports what this server took,
          refused and stored. Export an API token as <code>TEMPS_TOKEN</code>{' '}
          first; the script reads it from there.
        </p>
        <CodeBlock
          language="bash"
          code={benchCommand(window.location.origin)}
          showCopy
        />
      </Disclosure>
    </div>
  )
}

/** The backlog's direction between the last two polls. */
function useBacklogTrend(
  status: ErrorIngestStatus | undefined,
  updatedAt: number
): string | null {
  const samples = useRef<{
    previous?: BacklogSample
    current?: BacklogSample
  }>({})
  const [trend, setTrend] = useState<string | null>(null)
  useEffect(() => {
    if (!status || !updatedAt) return
    const { current } = samples.current
    if (current?.at === updatedAt) return
    samples.current = {
      previous: current,
      current: { bytes: status.spool_bytes, at: updatedAt },
    }
    setTrend(backlogTrend(samples.current.previous, samples.current.current))
  }, [status, updatedAt])
  return trend
}

function Verdict({ status }: { status: ErrorIngestStatus | undefined }) {
  if (!status) return <Skeleton className="h-6 w-48" />
  const verdict = ingestVerdict(status)
  return (
    <div className="flex flex-wrap items-center gap-2">
      <Status tone={verdict.tone} label={verdict.label} />
      <span className="text-sm text-muted-foreground">
        Since {new Date(status.started_at).toLocaleString()}
      </span>
    </div>
  )
}

function Backlog({
  status,
  trend,
}: {
  status: ErrorIngestStatus | undefined
  trend: string | null
}) {
  if (!status) return <Skeleton className="h-14 w-full" />
  const share =
    status.spool_max_bytes > 0
      ? Math.min(100, (status.spool_bytes / status.spool_max_bytes) * 100)
      : 0
  return (
    <section aria-label="Backlog" className="space-y-2 rounded-lg border p-4">
      <p className="text-sm font-medium">
        {formatBytesBinary(status.spool_bytes)} of{' '}
        {formatBytesBinary(status.spool_max_bytes)} waiting to be stored
      </p>
      <Progress value={share} aria-label="Backlog used" />
      <p className="text-xs text-muted-foreground">
        {trend ? `Backlog ${trend}` : 'Trend shows after the next poll'}
        {' · '}
        {formatBytesBinary(status.inflight_bytes)} being written
      </p>
    </section>
  )
}

function Refusals({ status }: { status: ErrorIngestStatus | undefined }) {
  if (!status) return <Skeleton className="h-24 w-full" />
  const rows = refusalRows(status)
  return (
    <section
      aria-labelledby="ingest-refused"
      className={cn(
        'space-y-3 rounded-lg border p-4',
        rows.length > 0 && 'border-amber-400',
        anyLost(status) && 'bg-amber-50 dark:bg-amber-950/30'
      )}
    >
      <h2 id="ingest-refused" className="text-base font-semibold">
        Refused and lost
      </h2>
      {rows.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          Nothing refused since the server started.
        </p>
      ) : (
        <div className="@container">
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>Reason</TableHead>
                <TableHead className="text-right">Count</TableHead>
                <TableHead className="hidden @xl:table-cell">
                  What to do
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {rows.map((row) => (
                <TableRow key={row.key}>
                  <TableCell>
                    <span className="font-medium">{row.reason}</span>
                    {row.action && (
                      <span className="block text-xs text-muted-foreground @xl:hidden">
                        {row.action}
                      </span>
                    )}
                  </TableCell>
                  <TableCell className="text-right tabular-nums">
                    {row.events.toLocaleString()}
                  </TableCell>
                  <TableCell className="hidden text-sm text-muted-foreground @xl:table-cell">
                    {row.action ?? '—'}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </div>
      )}
    </section>
  )
}

function Forwarding({ pollMs }: { pollMs: number }) {
  return (
    <section aria-labelledby="ingest-forwarding" className="space-y-2">
      <h2 id="ingest-forwarding" className="text-base font-semibold">
        Forwarding
      </h2>
      <ForwardingStatusTable refetchInterval={pollMs} />
    </section>
  )
}
