// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { X } from 'lucide-react'
import { DataTable, fmtNumber, type DataTableColumn } from '@temps-sdk/ds'
import { explainFunnelDropOffOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  DropOffErrorGroup,
  DropOffReplay,
  DropOffResponse,
  ProjectResponse,
  ShareDifference,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { FindingsList } from '@/components/insights/FindingsList'
import { fmtPointChange, fmtRatio } from '@/lib/insights-format'

function ms(value: number | null | undefined): string {
  return value === null || value === undefined
    ? '—'
    : `${Math.round(value).toLocaleString('en-US')} ms`
}

/** A diverging bar: left of the middle for those who continued, right for those who left. */
function ShareBars({
  title,
  rows,
}: {
  title: string
  rows: ShareDifference[]
}) {
  if (rows.length === 0) return null
  return (
    <section className="space-y-2">
      <h4 className="text-sm font-semibold">{title}</h4>
      <ul className="space-y-1.5 text-sm">
        {rows.map((row) => (
          <li
            key={row.value}
            className="grid grid-cols-[minmax(0,8rem)_1fr_auto] items-center gap-2"
          >
            <span className="truncate" title={row.value}>
              {row.value}
            </span>
            <div className="relative h-2 rounded bg-muted" aria-hidden>
              <div className="absolute inset-y-0 left-1/2 w-px bg-border" />
              <div
                className={
                  row.difference >= 0
                    ? 'absolute inset-y-0 left-1/2 rounded-r bg-destructive/70'
                    : 'absolute inset-y-0 right-1/2 rounded-l bg-primary/70'
                }
                style={{
                  width: `${Math.min(50, Math.abs(row.difference) * 50)}%`,
                }}
              />
            </div>
            <span className="whitespace-nowrap text-xs tabular-nums text-muted-foreground">
              {fmtRatio(row.dropped_share, 0)} left ·{' '}
              {fmtRatio(row.continued_share, 0)} continued
            </span>
          </li>
        ))}
      </ul>
    </section>
  )
}

function Replays({
  title,
  replays,
  projectSlug,
}: {
  title: string
  replays: DropOffReplay[]
  projectSlug: string
}) {
  return (
    <div className="min-w-0 space-y-1">
      <h5 className="text-xs font-semibold uppercase text-muted-foreground">
        {title}
      </h5>
      {replays.length === 0 ? (
        <p className="text-sm text-muted-foreground">None recorded</p>
      ) : (
        <ul className="space-y-1 text-sm">
          {replays.slice(0, 5).map((replay) => (
            <li key={replay.id}>
              <Link
                className="font-mono text-xs text-primary hover:text-primary/80"
                to={`/projects/${projectSlug}/analytics/visitors/${replay.visitor_id}/session-replay/${replay.id}`}
              >
                {replay.session_replay_id.slice(0, 12)}
              </Link>
            </li>
          ))}
        </ul>
      )}
    </div>
  )
}

/** The comparison itself, for a loaded response. */
export function DropOffReport({
  data,
  projectSlug,
}: {
  data: DropOffResponse
  projectSlug: string
}) {
  const errorColumns: DataTableColumn<DropOffErrorGroup>[] = [
    {
      key: 'error',
      header: 'Error',
      render: (e) => (
        <Link
          to={`/projects/${projectSlug}/errors/${e.error_group_id}`}
          className="text-primary hover:text-primary/80 [overflow-wrap:anywhere]"
        >
          {e.title}
        </Link>
      ),
    },
    {
      key: 'left',
      header: 'Left',
      render: (e) =>
        `${fmtNumber(e.dropped_sessions)} (${fmtRatio(e.dropped_share, 0)})`,
    },
    {
      key: 'continued',
      header: 'Continued',
      className: 'hidden @lg:table-cell',
      render: (e) =>
        `${fmtNumber(e.continued_sessions)} (${fmtRatio(e.continued_share, 0)})`,
    },
    {
      key: 'difference',
      header: 'Difference',
      className: 'hidden @xl:table-cell',
      render: (e) => fmtPointChange(e.difference),
    },
  ]
  const unavailable = (section: string) =>
    data.unavailable.find((u) => u.section === section)?.reason
  return (
    <div className="space-y-6">
      <p className="text-sm text-muted-foreground">
        {fmtNumber(data.reached)} reached · {fmtNumber(data.continued)}{' '}
        continued · {fmtNumber(data.dropped)} left · compared the most recent{' '}
        {fmtNumber(data.sampled_dropped)} and{' '}
        {fmtNumber(data.sampled_continued)} sessions
      </p>
      <FindingsList findings={data.findings} />
      <section className="space-y-2">
        <h4 className="text-sm font-semibold">Errors</h4>
        {unavailable('errors') ? (
          <p className="text-sm text-muted-foreground">
            {unavailable('errors')}
          </p>
        ) : data.errors.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No error reached these sessions.
          </p>
        ) : (
          <div className="@container">
            <DataTable
              aria-label="Errors in the compared sessions"
              columns={errorColumns}
              rows={data.errors}
              rowKey={(e) => String(e.error_group_id)}
            />
          </div>
        )}
      </section>
      <section className="space-y-2">
        <h4 className="text-sm font-semibold">Latency</h4>
        {data.latency ? (
          <dl className="grid grid-cols-2 gap-2 text-sm sm:grid-cols-4">
            <div>
              <dt className="text-muted-foreground">Left, p50</dt>
              <dd className="tabular-nums">
                {ms(data.latency.dropped_p50_ms)}
              </dd>
            </div>
            <div>
              <dt className="text-muted-foreground">Left, p95</dt>
              <dd className="tabular-nums">
                {ms(data.latency.dropped_p95_ms)}
              </dd>
            </div>
            <div>
              <dt className="text-muted-foreground">Continued, p50</dt>
              <dd className="tabular-nums">
                {ms(data.latency.continued_p50_ms)}
              </dd>
            </div>
            <div>
              <dt className="text-muted-foreground">Continued, p95</dt>
              <dd className="tabular-nums">
                {ms(data.latency.continued_p95_ms)}
              </dd>
            </div>
          </dl>
        ) : (
          <p className="text-sm text-muted-foreground">
            {unavailable('latency') ??
              'No request was logged for these sessions.'}
          </p>
        )}
      </section>
      <div className="grid gap-6 md:grid-cols-2">
        <ShareBars title="Browsers" rows={data.browsers} />
        <ShareBars title="Devices" rows={data.devices} />
      </div>
      <section className="space-y-2">
        <h4 className="text-sm font-semibold">Replays</h4>
        {unavailable('replays') ? (
          <p className="text-sm text-muted-foreground">
            {unavailable('replays')}
          </p>
        ) : (
          <div className="grid gap-4 sm:grid-cols-2">
            <Replays
              title="Left"
              replays={data.replays.dropped}
              projectSlug={projectSlug}
            />
            <Replays
              title="Continued"
              replays={data.replays.continued}
              projectSlug={projectSlug}
            />
          </div>
        )}
      </section>
    </div>
  )
}

/** Why sessions left the funnel at one step, under the funnel. */
export function FunnelDropOffPanel({
  project,
  funnelId,
  step,
  start,
  end,
  onClose,
}: {
  project: ProjectResponse
  funnelId: number
  /** The step reached, from 1. */
  step: number
  start?: string
  end?: string
  onClose: () => void
}) {
  const report = useQuery(
    explainFunnelDropOffOptions({
      path: { project_id: project.id, funnel_id: funnelId },
      query: { step, start, end },
    })
  )
  const data = report.data
  return (
    <Card>
      <CardContent className="space-y-4 p-6">
        <div className="flex items-start justify-between gap-3">
          <h3 className="text-base font-semibold [overflow-wrap:anywhere]">
            {data
              ? `Step ${step} → ${step + 1}: ${data.step_name} → ${data.next_step_name}`
              : `Step ${step} → ${step + 1}`}
          </h3>
          <Button
            variant="ghost"
            size="icon"
            aria-label="Close drop-off"
            onClick={onClose}
          >
            <X className="size-4" />
          </Button>
        </div>
        {report.error ? (
          <ReadFailure
            resource="Drop-off"
            error={report.error}
            onRetry={() => void report.refetch()}
            retrying={report.isFetching}
            embedded
          />
        ) : data ? (
          <DropOffReport data={data} projectSlug={project.slug} />
        ) : (
          <div className="space-y-3" aria-busy>
            <Skeleton className="h-4 w-80" />
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
        )}
      </CardContent>
    </Card>
  )
}
