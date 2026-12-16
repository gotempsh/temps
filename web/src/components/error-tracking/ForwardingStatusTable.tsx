// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Status } from '@temps-sdk/ds'
import { Forward } from 'lucide-react'
import { useState } from 'react'
import { Link } from 'react-router'
import type { ForwardingDsnResponse } from '@/api/client'
import { listForwardingStatusOptions } from '@/api/client/@tanstack/react-query.gen'
import { ServiceIcon } from '@/components/project/ServiceIcon'
import { EmptyState } from '@/components/ui/empty-state'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { forwardingRowState } from './ingest-status'

const PAGE_SIZE = 20

/**
 * Every DSN that forwards to another tracker, across the server, with what
 * it sent since its counts began. Each row opens that service's forwarding
 * setting, where it is changed.
 */
export function ForwardingStatusTable({
  refetchInterval,
}: {
  refetchInterval: number
}) {
  const [page, setPage] = useState(1)
  const list = useQuery({
    ...listForwardingStatusOptions({
      query: { page, page_size: PAGE_SIZE },
    }),
    refetchInterval,
    placeholderData: (previous) => previous,
  })
  if (list.isError && !list.data) {
    return (
      <ReadFailure
        resource="Forwarding status"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  }
  if (!list.data) {
    return (
      <div className="space-y-2">
        {['fw-1', 'fw-2', 'fw-3'].map((key) => (
          <Skeleton key={key} className="h-10 w-full" />
        ))}
      </div>
    )
  }
  // A failed refresh keeps the last rows on screen and says they are stale.
  const stale = list.isError && (
    <ReadFailure
      resource="Forwarding status"
      error={list.error}
      cached
      onRetry={() => void list.refetch()}
      retrying={list.isFetching}
    />
  )
  const { totals } = list.data
  if (list.data.total_count === 0) {
    return (
      <div className="space-y-3">
        {stale}
        <EmptyState
          size="compact"
          icon={Forward}
          title="No DSN forwards to another tracker"
          description="Turn it on per service under Errors, Settings, Automation."
        />
      </div>
    )
  }
  const totalPages = Math.max(1, Math.ceil(list.data.total_count / PAGE_SIZE))
  return (
    <div className="space-y-3">
      {stale}
      <p className="text-sm tabular-nums">
        {totals.forwarded.toLocaleString()} forwarded ·{' '}
        {totals.failed.toLocaleString()} failed ·{' '}
        {totals.dropped.toLocaleString()} dropped since the server started
      </p>
      <div className="@container">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Service</TableHead>
              <TableHead className="hidden @xl:table-cell">DSN</TableHead>
              <TableHead className="hidden @xl:table-cell">Target</TableHead>
              <TableHead className="hidden text-right @xl:table-cell">
                Forwarded
              </TableHead>
              <TableHead className="text-right">Failed</TableHead>
              <TableHead className="hidden text-right @xl:table-cell">
                Dropped
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {list.data.data.map((row) => (
              <ForwardingRow key={row.dsn_id} row={row} />
            ))}
          </TableBody>
        </Table>
      </div>
      <ResponsivePagination
        page={page}
        pageSize={PAGE_SIZE}
        total={list.data.total_count}
        totalPages={totalPages}
        onPageChange={setPage}
        ariaLabel="Forwarding pages"
      />
    </div>
  )
}

function ForwardingRow({ row }: { row: ForwardingDsnResponse }) {
  const state = forwardingRowState(row)
  return (
    <TableRow>
      <TableCell className="min-w-0">
        <Link
          className="inline-flex items-center gap-2 font-medium hover:underline"
          to={`/projects/${row.project_slug}/errors/automation#setting-error-forwarding`}
        >
          <ServiceIcon
            service={{ id: row.project_id, name: row.project_name }}
            size="xs"
          />
          <span className="[overflow-wrap:anywhere]">{row.project_name}</span>
        </Link>
        <div className="mt-1 flex flex-wrap items-center gap-x-2 text-xs text-muted-foreground">
          <Status variant="dot" tone={state.tone} label={state.label} />
          <span className="@xl:hidden">
            {row.dsn_name} → {row.target_host ?? 'unreadable target'}
          </span>
        </div>
        {row.last_error && (
          <p className="mt-1 text-xs text-muted-foreground [overflow-wrap:anywhere]">
            Last error: {row.last_error}
          </p>
        )}
      </TableCell>
      <TableCell className="hidden @xl:table-cell">{row.dsn_name}</TableCell>
      <TableCell className="hidden font-mono text-xs @xl:table-cell [overflow-wrap:anywhere]">
        {row.target_host ?? '—'}
      </TableCell>
      <TableCell className="hidden text-right tabular-nums @xl:table-cell">
        {row.forwarded.toLocaleString()}
      </TableCell>
      <TableCell className="text-right tabular-nums">
        {row.failed.toLocaleString()}
      </TableCell>
      <TableCell className="hidden text-right tabular-nums @xl:table-cell">
        {row.dropped.toLocaleString()}
      </TableCell>
    </TableRow>
  )
}
