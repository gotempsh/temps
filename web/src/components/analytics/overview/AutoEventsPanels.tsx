// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Overview panels for the events the tracker records by itself (ADR 109 D1):
 * outbound link clicks, file downloads and pages visitors could not find.
 *
 * An empty panel says in one line what it will show and links to how to get
 * there, rather than disappearing.
 */

import { aggregateApiTraffic } from '@/api/client'
import {
  getEventPropertiesOptions,
  getPropertyBreakdownOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import {
  FILE_DOWNLOAD_EVENT,
  NOT_FOUND_EVENT,
  OUTBOUND_CLICK_EVENT,
  compactUrl,
  fetchNotFoundReferrers,
  mergeNotFoundRows,
  notFoundPathsRequest,
  notFoundReferrersRequest,
  notFoundWindow,
  propertyValueLabel,
} from '@/lib/auto-events'
import { useQuery } from '@tanstack/react-query'
import { Download, ExternalLink, FileQuestion, Link2 } from 'lucide-react'
import * as React from 'react'
import type { ReactNode } from 'react'
import { Link } from 'react-router'
import { BreakdownList } from './BreakdownList'
import type { OverviewRange } from './useBreakdown'

const DOCS_URL = 'https://temps.sh/docs/analytics#automatic-events'

/** One line saying what the panel shows, then how to get it. */
function EmptyLine({
  children,
  setupHref,
}: {
  children: ReactNode
  setupHref?: string
}) {
  return (
    <span className="space-x-3">
      <span>{children}</span>
      {setupHref && (
        <Link className="text-primary hover:text-primary/80" to={setupHref}>
          Tracker setup
        </Link>
      )}
      <a
        className="inline-flex items-center gap-1 text-primary hover:text-primary/80"
        href={DOCS_URL}
        target="_blank"
        rel="noreferrer"
      >
        How it works
        <ExternalLink className="size-3" aria-hidden="true" />
      </a>
    </span>
  )
}

/**
 * Ranks one auto-tracked event by one of its properties: the destinations of
 * outbound clicks, or the files downloaded.
 */
function EventPropertyPanel({
  project,
  startDate,
  endDate,
  environment,
  eventName,
  title,
  noun,
  icon,
  emptyText,
}: OverviewRange & {
  eventName: string
  title: string
  noun: string
  icon: ReactNode
  emptyText: string
}) {
  const query = useQuery({
    ...getEventPropertiesOptions({
      query: {
        project_id: project.id,
        event_name: eventName,
        property: 'url',
        start_date: startDate?.toISOString() ?? '',
        end_date: endDate?.toISOString() ?? '',
        environment_id: environment,
        limit: 10,
      },
    }),
    enabled: !!startDate && !!endDate,
  })
  const rows = (query.data?.items ?? []).map((item) => ({
    key: item.value ?? '(not set)',
    label: item.value ? compactUrl(item.value) : propertyValueLabel(null),
    icon,
    count: item.count,
    percentage: item.percentage,
  }))
  return (
    <BreakdownList
      noun={noun}
      label={title}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      emptyText={
        <EmptyLine setupHref={`/projects/${project.slug}/analytics/setup`}>
          {emptyText}
        </EmptyLine>
      }
    />
  )
}

export function OutboundLinksPanel(range: OverviewRange) {
  return (
    <EventPropertyPanel
      {...range}
      eventName={OUTBOUND_CLICK_EVENT}
      title="Outbound links"
      noun="outbound links"
      icon={<Link2 className="text-muted-foreground" />}
      emptyText="No outbound link clicks in this range; the tracker records them on its own."
    />
  )
}

export function FileDownloadsPanel(range: OverviewRange) {
  return (
    <EventPropertyPanel
      {...range}
      eventName={FILE_DOWNLOAD_EVENT}
      title="File downloads"
      noun="file downloads"
      icon={<Download className="text-muted-foreground" />}
      emptyText="No file downloads in this range; the tracker records them on its own."
    />
  )
}

/** 404s Temps answered, with the page that most often linked to each. */
function AnsweredNotFound({
  project,
  startDate,
  endDate,
  environment,
}: OverviewRange) {
  const range =
    startDate && endDate ? notFoundWindow(startDate, endDate) : undefined

  const query = useQuery({
    queryKey: [
      'not-found-paths',
      project.id,
      range?.start.toISOString(),
      range?.end.toISOString(),
      environment,
    ],
    queryFn: async () => {
      if (!range) return []
      const paths = await aggregateApiTraffic({
        path: { project_id: project.id },
        body: notFoundPathsRequest(range, environment),
      })
      if (paths.error || !paths.data) {
        throw new Error(`Could not load 404 paths for project ${project.id}`)
      }
      const listed = paths.data.rows.flatMap((row) =>
        row.dimensions[0]?.value ? [row.dimensions[0].value] : []
      )
      // A server older than the `referrer` dimension rejects this request;
      // the report then lists paths without their referrer.
      const referrers = await fetchNotFoundReferrers(listed, async (page) => {
        const body = notFoundReferrersRequest(range, environment, listed, page)
        if (!body) return null
        const result = await aggregateApiTraffic({
          path: { project_id: project.id },
          body,
        })
        return result.error ? null : (result.data ?? null)
      })
      return mergeNotFoundRows(paths.data, referrers)
    },
    enabled: !!range,
  })
  const total = (query.data ?? []).reduce((sum, row) => sum + row.hits, 0)
  const rows = (query.data ?? []).map((row) => ({
    key: row.path,
    label: row.path,
    icon: <FileQuestion className="text-muted-foreground" />,
    count: row.hits,
    percentage: total > 0 ? (row.hits / total) * 100 : 0,
    subtitle: row.topReferrer
      ? `Linked from ${compactUrl(row.topReferrer)}`
      : undefined,
  }))
  return (
    <BreakdownList
      noun="404 responses"
      label="Paths answered with 404"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      emptyText={
        <EmptyLine>
          No 404 responses to visitors in this range, from the requests Temps
          serves.
        </EmptyLine>
      }
      before={
        range?.narrowed ? (
          <p className="mb-1 px-1 text-xs text-muted-foreground">
            The last 30 days of the range.
          </p>
        ) : undefined
      }
    />
  )
}

/** Missing pages reported by the browser (`not_found` events). */
function ReportedNotFound({
  project,
  startDate,
  endDate,
  environment,
}: OverviewRange) {
  const query = useQuery({
    ...getPropertyBreakdownOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate ? startDate.toISOString() : '',
        end_date: endDate ? endDate.toISOString() : '',
        group_by: 'pathname',
        event_name: NOT_FOUND_EVENT,
        environment_id: environment,
        aggregation_level: 'events',
        limit: 10,
      },
    }),
    enabled: !!startDate && !!endDate,
  })
  const rows = (query.data?.items ?? []).map((item) => ({
    key: item.value || '/',
    label: item.value || '/',
    icon: <FileQuestion className="text-muted-foreground" />,
    count: item.count,
    percentage: item.percentage,
  }))
  return (
    <BreakdownList
      noun="reported missing pages"
      label="Paths reported as not found"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      emptyText={
        <EmptyLine setupHref={`/projects/${project.slug}/analytics/setup`}>
          No missing pages reported; add <code>data-temps-404</code> to your
          “not found” view.
        </EmptyLine>
      }
    />
  )
}

/**
 * Pages visitors asked for that do not exist: the 404s Temps answered, or
 * the ones the page reported. A two-button choice, not tabs inside a tab.
 */
export function NotFoundPanel(range: OverviewRange) {
  const [source, setSource] = React.useState<'answered' | 'reported'>(
    'answered'
  )
  return (
    <div className="min-w-0 space-y-1">
      <div
        role="group"
        aria-label="Which 404s"
        className="inline-flex gap-1 rounded-md bg-muted p-0.5 text-sm"
      >
        {(
          [
            ['answered', 'Answered'],
            ['reported', 'Reported'],
          ] as const
        ).map(([value, label]) => (
          <Button
            key={value}
            type="button"
            size="sm"
            variant={source === value ? 'secondary' : 'ghost'}
            className="h-7 px-2.5"
            aria-pressed={source === value}
            onClick={() => setSource(value)}
          >
            {label}
          </Button>
        ))}
      </div>
      {source === 'answered' ? (
        <AnsweredNotFound {...range} />
      ) : (
        <ReportedNotFound {...range} />
      )}
    </div>
  )
}
