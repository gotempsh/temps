// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * A workload's own recorded outbound connections, newest first, read by
 * workload rather than through its project's logs. One card for every kind
 * of workload: the page says which one. While recording is off the card
 * stays visible in an onboarding state showing what a record looks like
 * and where to turn it on.
 */
import { useQuery } from '@tanstack/react-query'
import { Activity } from 'lucide-react'
import { useState, type ReactNode } from 'react'

import type {
  EgressActivityRecord,
  EgressOutcomeFilter,
  EgressRecordingStatus,
} from '@/api/client'
import { Badge } from '@/components/ui/badge'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { problemDetail } from '@/lib/api-problem'
import { formatBytes } from '@/lib/utils'

import {
  activityPages,
  describeDestination,
  egressRecordsKey,
  egressStatusKey,
  EXAMPLE_RECORDS,
  formatDuration,
  outcomeVariant,
  pageAfterEmpty,
  type EgressRecordsQuery,
  type EgressWorkload,
} from './egress-recording'

const PAGE_SIZE = 20
/** How often the first page refreshes while recording is on. */
const REFRESH_MS = 10_000

type OutcomeChoice = 'all' | EgressOutcomeFilter

export function OutboundActivityCard({
  workload,
  disabled = false,
  action,
}: {
  workload: EgressWorkload
  /** A workload that is gone still shows what it recorded. */
  disabled?: boolean
  /** What can be done with the records, shown under them. */
  action?: ReactNode
}) {
  const [page, setPage] = useState(1)
  const [outcome, setOutcome] = useState<OutcomeChoice>('all')
  const status = useQuery({
    queryKey: egressStatusKey(workload),
    queryFn: ({ signal }) => workload.status(signal),
  })
  const recording = status.data?.enabled === true
  const query: EgressRecordsQuery = {
    page,
    per_page: PAGE_SIZE,
    outcome: outcome === 'all' ? undefined : outcome,
  }
  const records = useQuery({
    queryKey: egressRecordsKey(workload, query),
    queryFn: ({ signal }) => workload.records(query, signal),
    refetchInterval: recording && page === 1 && !disabled ? REFRESH_MS : false,
  })
  const counted = records.data?.total ?? 0
  const { total, totalPages } = activityPages({
    total: counted,
    page,
    pageSize: PAGE_SIZE,
    shown: records.data?.records.length ?? 0,
    hasMore: records.data?.has_more ?? false,
  })
  // Retention can empty a later page while it is open (its last records
  // expired): go back to the last page that still has records, instead of
  // showing nothing with no way back. Adjusted while rendering, not in an
  // effect: the new page's query has no data yet, so this runs once per
  // emptied page, and goes straight to a page the count still fills.
  const emptyLaterPage =
    records.data !== undefined && records.data.records.length === 0 && page > 1
  if (emptyLaterPage) {
    setPage(pageAfterEmpty({ total: counted, page, pageSize: PAGE_SIZE }))
  }

  return (
    <Card>
      <CardHeader className="flex flex-col gap-2 pb-3 sm:flex-row sm:items-center sm:justify-between sm:space-y-0">
        <CardTitle className="flex items-center gap-2 text-sm font-medium">
          <Activity className="h-4 w-4" aria-hidden />
          Outbound activity
        </CardTitle>
        <Select
          value={outcome}
          onValueChange={(value) => {
            setOutcome(value as OutcomeChoice)
            setPage(1)
          }}
        >
          <SelectTrigger
            className="w-full sm:w-[160px]"
            aria-label="Filter by outcome"
          >
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">All outcomes</SelectItem>
            <SelectItem value="allowed">Allowed</SelectItem>
            <SelectItem value="refused">Refused</SelectItem>
            <SelectItem value="failed">Failed</SelectItem>
          </SelectContent>
        </Select>
      </CardHeader>
      <CardContent className="@container space-y-3">
        {records.isError ? (
          <ErrorAlert
            title="Could not load outbound activity"
            description={problemDetail(
              records.error,
              `This ${workload.noun}'s recorded connections could not be loaded.`
            )}
            retry={() => records.refetch()}
            retrying={records.isFetching}
          />
        ) : records.data === undefined ? (
          <div className="space-y-2" aria-busy="true">
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
            <Skeleton className="h-8 w-full" />
          </div>
        ) : records.data.records.length === 0 ? (
          <>
            <EmptyActivity
              noun={workload.noun}
              status={status.data}
              filtered={outcome !== 'all'}
              disabled={disabled}
            />
            {page > 1 && (
              <ResponsivePagination
                page={page}
                pageSize={PAGE_SIZE}
                total={total}
                totalPages={Math.max(totalPages, page)}
                onPageChange={setPage}
                ariaLabel="Outbound activity pagination"
              />
            )}
          </>
        ) : (
          <>
            <ActivityTable records={records.data.records} />
            {totalPages > 1 && (
              <ResponsivePagination
                page={page}
                pageSize={PAGE_SIZE}
                total={total}
                totalPages={totalPages}
                onPageChange={setPage}
                ariaLabel="Outbound activity pagination"
              />
            )}
          </>
        )}
        {action}
      </CardContent>
    </Card>
  )
}

function EmptyActivity({
  noun,
  status,
  filtered,
  disabled,
}: {
  noun: string
  status: EgressRecordingStatus | undefined
  filtered: boolean
  disabled: boolean
}) {
  if (filtered) {
    return (
      <p className="text-sm text-muted-foreground">
        No connections with this outcome.
      </p>
    )
  }
  // Only a status that says recording is off may say so: while it is
  // loading or could not be read, nothing is claimed either way.
  if (status === undefined || status.enabled || disabled) {
    return (
      <p className="text-sm text-muted-foreground">
        No connections recorded yet.
      </p>
    )
  }
  return (
    <div
      role="status"
      className="space-y-2 rounded-md border border-dashed p-3 text-sm"
    >
      <p className="font-medium">Recording is off</p>
      <p className="text-muted-foreground">
        Turn on “Record outbound connections” to list every connection this{' '}
        {noun} opens here, e.g.
      </p>
      <ul className="space-y-1 font-mono text-xs text-muted-foreground">
        {EXAMPLE_RECORDS.map((line) => (
          <li key={line} className="[overflow-wrap:anywhere]">
            {line}
          </li>
        ))}
      </ul>
    </div>
  )
}

function ActivityTable({ records }: { records: EgressActivityRecord[] }) {
  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead className="hidden @xl:table-cell">Time</TableHead>
          <TableHead>Destination</TableHead>
          <TableHead>Outcome</TableHead>
          <TableHead className="hidden @2xl:table-cell">Transfer</TableHead>
          <TableHead className="hidden @2xl:table-cell">Duration</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {records.map((record, index) => (
          <ActivityRow key={`${record.timestamp}-${index}`} record={record} />
        ))}
      </TableBody>
    </Table>
  )
}

function ActivityRow({ record }: { record: EgressActivityRecord }) {
  const time = new Date(record.timestamp)
  const transfer = `${formatBytes(record.bytes_sent, 1)} sent, ${formatBytes(record.bytes_received, 1)} received`
  return (
    <TableRow>
      <TableCell className="hidden whitespace-nowrap text-xs text-muted-foreground @xl:table-cell">
        <time dateTime={record.timestamp} title={time.toISOString()}>
          {time.toLocaleString()}
        </time>
      </TableCell>
      <TableCell>
        <span className="font-mono text-xs [overflow-wrap:anywhere]">
          {describeDestination(record)}
        </span>
        <span className="block text-xs text-muted-foreground @xl:hidden">
          {time.toLocaleString()}
        </span>
        <span className="block text-xs text-muted-foreground @2xl:hidden">
          {transfer} · {formatDuration(record.duration_ms)}
        </span>
      </TableCell>
      <TableCell>
        <Badge variant={outcomeVariant(record.outcome)}>{record.outcome}</Badge>
        {record.count > 1 && (
          <span className="ml-1 text-xs text-muted-foreground">
            ×{record.count}
          </span>
        )}
        {record.reason && (
          <span className="block text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {record.reason}
          </span>
        )}
      </TableCell>
      <TableCell className="hidden text-xs @2xl:table-cell">
        {transfer}
      </TableCell>
      <TableCell className="hidden text-xs @2xl:table-cell">
        {formatDuration(record.duration_ms)}
      </TableCell>
    </TableRow>
  )
}
