// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { InboundVerdictFilter } from '@/api/client'
import { ThresholdLineChart } from '@/components/charts/threshold-line-chart'
import { seriesLineColor } from '@/components/charts/chart-colors'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { AlertCircle } from 'lucide-react'
import { useState } from 'react'
import { StatTile } from '../StatTile'
import { dailyPoints } from './inbound-format'
import { fetchInboundStats, inboundKeys } from './inbound-queries'

/** Days the summary covers. */
export const STATS_DAYS = 30
const SENDERS_SHOWN = 5

const SERIES = [
  { dataKey: 'received', label: 'Received', tone: 'neutral' as const },
  { dataKey: 'suspicious', label: 'Suspicious', tone: 'poor' as const },
]

/**
 * How much mail arrived in the last 30 days and how much failed SES' checks.
 * Tiles and sender domains filter the list below. Renders nothing before any
 * mail has arrived: the list's empty state already says what to do.
 */
export function InboundSummary({
  domainId,
  verdict,
  onVerdictChange,
  onSenderSelect,
  olderMailDeleted,
}: {
  domainId?: number
  verdict?: InboundVerdictFilter
  onVerdictChange: (verdict: InboundVerdictFilter | undefined) => void
  onSenderSelect: (domain: string) => void
  /** A domain in scope keeps raw mail for fewer days than the window. */
  olderMailDeleted: boolean
}) {
  const [allSenders, setAllSenders] = useState(false)
  const filters = { inbound_domain_id: domainId, days: STATS_DAYS }
  const stats = useQuery({
    queryKey: inboundKeys.stats(filters),
    queryFn: () => fetchInboundStats(filters),
    placeholderData: keepPreviousData,
  })

  if (stats.isPending) {
    return (
      <div
        className="space-y-3"
        role="status"
        aria-label="Loading received-mail stats"
      >
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-40 w-full" />
      </div>
    )
  }
  if (stats.isError) {
    return (
      <Alert role="alert">
        <AlertCircle className="size-4" />
        <AlertTitle>Couldn&apos;t load received-mail stats</AlertTitle>
        <AlertDescription className="space-y-3">
          <p>{stats.error.message}</p>
          <Button
            size="sm"
            variant="outline"
            disabled={stats.isFetching}
            onClick={() => void stats.refetch()}
          >
            Retry
          </Button>
        </AlertDescription>
      </Alert>
    )
  }

  const { totals, senders, unrouted } = stats.data
  if (totals.received === 0) {
    if (!unrouted) return null
    return (
      <p className="text-sm text-muted-foreground">
        {unrouted.toLocaleString()} {unrouted === 1 ? 'message' : 'messages'}{' '}
        went to addresses nobody created. Open the unrouted log on the domain to
        create one.
      </p>
    )
  }

  const toggle = (value: InboundVerdictFilter) =>
    onVerdictChange(verdict === value ? undefined : value)
  const rate = (n: number) => (n / totals.received) * 100
  const notes = [
    `Last ${STATS_DAYS} days`,
    totals.spf_fail > 0 && `${totals.spf_fail.toLocaleString()} failed SPF`,
    totals.dkim_fail > 0 && `${totals.dkim_fail.toLocaleString()} failed DKIM`,
    unrouted != null &&
      unrouted > 0 &&
      `${unrouted.toLocaleString()} to addresses nobody created (last 7 days)`,
    olderMailDeleted && 'older mail already deleted by retention',
  ].filter((note): note is string => Boolean(note))
  const shownSenders = allSenders ? senders : senders.slice(0, SENDERS_SHOWN)

  return (
    <section
      aria-label={`Received mail, last ${STATS_DAYS} days`}
      className="@container space-y-3"
    >
      <dl className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border bg-border @3xl:grid-cols-5">
        <StatTile
          label="Received"
          value={totals.received}
          className="col-span-2 @3xl:col-span-1"
          onClick={() => onVerdictChange(undefined)}
          pressed={verdict === undefined}
        />
        {(
          [
            ['Suspicious', 'suspicious', totals.suspicious],
            ['Spam', 'spam', totals.spam],
            ['Virus', 'virus', totals.virus],
            ['DMARC failed', 'dmarc_fail', totals.dmarc_fail],
          ] as const
        ).map(([label, value, count]) => (
          <StatTile
            key={value}
            label={label}
            value={count}
            rate={value === 'suspicious' ? rate(count) : undefined}
            // A zero is not worth filtering by, unless it is the filter.
            onClick={
              count > 0 || verdict === value ? () => toggle(value) : undefined
            }
            pressed={verdict === value}
          />
        ))}
      </dl>
      <p className="text-xs text-muted-foreground">{notes.join(' · ')}</p>

      <div className="grid gap-4 @4xl:grid-cols-2">
        <div
          className="space-y-2 rounded-lg border p-4"
          role="figure"
          aria-label={`Mail per day: ${totals.received} received, ${totals.suspicious} suspicious`}
        >
          <div className="flex flex-wrap items-center gap-4 text-xs text-muted-foreground">
            {SERIES.map((series, index) => (
              <span key={series.dataKey} className="flex items-center gap-1.5">
                <span
                  className="h-0.5 w-3 rounded"
                  style={{
                    backgroundColor: seriesLineColor(series.tone, index),
                  }}
                />
                {series.label}
              </span>
            ))}
          </div>
          <ThresholdLineChart
            data={dailyPoints(stats.data.daily)}
            xKey="label"
            series={SERIES}
            height={160}
            allowDecimals={false}
          />
        </div>

        {senders.length > 0 && (
          <div className="@container space-y-2 rounded-lg border p-4">
            <h3 className="text-sm font-medium">Top sender domains</h3>
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Domain</TableHead>
                  <TableHead className="text-right">Received</TableHead>
                  <TableHead className="hidden text-right @sm:table-cell">
                    Suspicious
                  </TableHead>
                  <TableHead className="hidden text-right @xl:table-cell">
                    DMARC
                  </TableHead>
                  <TableHead className="hidden text-right @xl:table-cell">
                    SPF
                  </TableHead>
                  <TableHead className="hidden text-right @xl:table-cell">
                    DKIM
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {shownSenders.map((sender) => (
                  <TableRow key={sender.domain}>
                    <TableCell className="max-w-[200px] [overflow-wrap:anywhere]">
                      {sender.domain ? (
                        <button
                          type="button"
                          className="block max-w-full truncate text-left font-mono text-xs hover:underline"
                          onClick={() => onSenderSelect(sender.domain)}
                          title={`Show mail from ${sender.domain}`}
                        >
                          {sender.domain}
                        </button>
                      ) : (
                        <span className="text-xs text-muted-foreground">
                          (no sender domain)
                        </span>
                      )}
                      <div className="text-xs text-muted-foreground @xl:hidden">
                        <span className="@sm:hidden">
                          {sender.suspicious.toLocaleString()} suspicious ·{' '}
                        </span>
                        DMARC {sender.dmarc_fail} · SPF {sender.spf_fail} · DKIM{' '}
                        {sender.dkim_fail} failed
                      </div>
                    </TableCell>
                    <TableCell className="text-right tabular-nums">
                      {sender.received.toLocaleString()}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums @sm:table-cell">
                      {sender.suspicious.toLocaleString()}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums @xl:table-cell">
                      {sender.dmarc_fail.toLocaleString()}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums @xl:table-cell">
                      {sender.spf_fail.toLocaleString()}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums @xl:table-cell">
                      {sender.dkim_fail.toLocaleString()}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
            {senders.length > SENDERS_SHOWN && (
              <Button
                size="sm"
                variant="ghost"
                onClick={() => setAllSenders((all) => !all)}
              >
                {allSenders ? 'Show fewer' : `Show all ${senders.length}`}
              </Button>
            )}
          </div>
        )}
      </div>
    </section>
  )
}
