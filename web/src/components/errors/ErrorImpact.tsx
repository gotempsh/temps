// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { Target } from 'lucide-react'
import {
  Callout,
  DataTable,
  PageHeader,
  PageState,
  RecordLink,
  ResponsivePagination,
  fmtDateTime,
  fmtNumber,
  fmtRelativeTime,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import { rankErrorsByImpactOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ErrorGroupImpact, ProjectResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { fmtMajorMoney, fmtMinorMoney } from '@/lib/insights-format'
import { DAY_WINDOWS, dayWindow, lastDays } from './report-windows'

const PAGE_SIZES = [10, 20, 50, 100]

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

/** `errors/impact`: error groups ranked by the customers and revenue they reach. */
export function ErrorImpact({
  project,
  now,
}: {
  project: ProjectResponse
  /** The end of the window; tests pin it. */
  now?: number
}) {
  const { state, patch } = useUrlState<'window' | 'page' | 'size'>()
  const window = dayWindow(state.window)
  const page = positive(state.page, 1)
  const requested = positive(state.size, 20)
  const pageSize = PAGE_SIZES.includes(requested) ? requested : 20
  const [environmentId] = useEnvironmentFilter()
  const [clock] = useState(() => now ?? Date.now())
  const range = lastDays(Number(window), clock)
  const report = useQuery({
    ...rankErrorsByImpactOptions({
      path: { project_id: project.id },
      query: {
        ...range,
        environment_id: environmentId,
        page,
        page_size: pageSize,
      },
    }),
    placeholderData: keepPreviousData,
  })
  const { capability } = useInsightsCapabilities(project.id)
  const revenue = capability('error_revenue_impact')
  const revenueMissing = revenue ? !revenue.ready : false
  const errorsBase = `/projects/${project.slug}/errors`

  const columns: DataTableColumn<ErrorGroupImpact>[] = [
    {
      key: 'issue',
      header: 'Issue',
      render: (e) => (
        <div className="min-w-0">
          <RecordLink to={`${errorsBase}/${e.error_group_id}`}>
            <span
              className="line-clamp-2 [overflow-wrap:anywhere] [word-break:normal]"
              title={e.title}
            >
              {e.title}
            </span>
          </RecordLink>
          <p className="text-xs capitalize text-muted-foreground">
            {e.status}
            <span className="@lg:hidden"> · {fmtNumber(e.persons)} people</span>
          </p>
        </div>
      ),
    },
    {
      key: 'paying',
      header: 'Paying customers',
      render: (e) => (revenueMissing ? '—' : fmtNumber(e.paying_customers)),
    },
    {
      key: 'people',
      header: 'People',
      className: 'hidden @lg:table-cell',
      render: (e) => fmtNumber(e.persons),
    },
    {
      key: 'visitors',
      header: 'Visitors',
      className: 'hidden @md:table-cell',
      render: (e) => fmtNumber(e.visitors),
    },
    {
      key: 'mrr',
      header: 'MRR at risk',
      render: (e) =>
        revenueMissing || e.mrr_at_risk.length === 0 ? (
          '—'
        ) : (
          <div className="tabular-nums">
            {e.mrr_at_risk.map((m) => (
              <div key={m.currency}>
                {fmtMinorMoney(m.amount_minor, m.currency)}
              </div>
            ))}
          </div>
        ),
    },
    {
      key: 'goal',
      header: 'Goal revenue',
      className: 'hidden @2xl:table-cell',
      render: (e) =>
        e.goal_revenue.length === 0 ? (
          '—'
        ) : (
          <div className="tabular-nums">
            {e.goal_revenue.map((m) => (
              <div key={m.currency}>{fmtMajorMoney(m.amount, m.currency)}</div>
            ))}
          </div>
        ),
    },
    {
      key: 'events',
      header: 'Events',
      className: 'hidden @xl:table-cell',
      render: (e) => fmtNumber(e.events),
    },
    {
      key: 'last',
      header: 'Last seen',
      className: 'hidden @3xl:table-cell',
      render: (e) => (
        <time
          dateTime={e.last_seen_in_window}
          title={fmtDateTime(e.last_seen_in_window)}
        >
          {fmtRelativeTime(e.last_seen_in_window)}
        </time>
      ),
    },
  ]

  const data = report.data
  let body
  if (report.error && !data) {
    body = (
      <ReadFailure
        resource="Errors by impact"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else if (data && data.total === 0) {
    body = (
      <PageState
        size="compact"
        variant="empty"
        icon={Target}
        title="No error reached a visitor in this range."
        description="Errors count here once they happen during a visitor's session."
      />
    )
  } else {
    body = (
      <DataTable
        aria-label="Errors by impact"
        columns={columns}
        rows={data?.error_groups ?? []}
        rowKey={(e) => String(e.error_group_id)}
        isLoading={report.isLoading}
      />
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="Errors by impact" />
      <SegmentedControl
        label="Window"
        value={window}
        onValueChange={(value) =>
          patch({ window: value === '7' ? undefined : value, page: undefined })
        }
        options={DAY_WINDOWS}
      />
      {revenueMissing ? (
        <Callout tone="info">
          <span className="flex flex-wrap items-center gap-3">
            Connect a payment provider to see paying customers and revenue at
            risk.
            <Button variant="outline" size="sm" asChild>
              <Link to={`/projects/${project.slug}/revenue`}>
                Connect provider
              </Link>
            </Button>
          </span>
        </Callout>
      ) : null}
      <div className="@container">{body}</div>
      {data && data.events_without_visitor > 0 ? (
        <p className="text-xs text-muted-foreground">
          {fmtNumber(data.events_without_visitor)} error events had no visitor
          and are not ranked.
        </p>
      ) : null}
      {data && data.total > 0 ? (
        <ResponsivePagination
          page={page}
          pageSize={pageSize}
          total={data.total}
          totalPages={Math.max(1, data.total_pages)}
          onPageChange={(value) =>
            patch({ page: value > 1 ? value : undefined })
          }
          onPageSizeChange={(value) =>
            patch({ size: value === 20 ? undefined : value, page: undefined })
          }
          pageSizeOptions={PAGE_SIZES}
          ariaLabel="Errors by impact pagination"
          pageSizeAriaLabel="Errors per page"
        />
      ) : null}
    </div>
  )
}
