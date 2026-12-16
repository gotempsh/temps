// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import { FlaskConical } from 'lucide-react'
import {
  DataTable,
  PageHeader,
  PageState,
  RecordLink,
  ResponsivePagination,
  Status,
  fmtDateTime,
  fmtRelativeTime,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  listAnalyticsGoalsOptions,
  listExperimentsOptions,
  listFunnelsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  ExperimentStatus,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { InsightUnavailable } from '@/components/insights/InsightUnavailable'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { experimentStatus } from '@/components/insights/verdict'
import { CookielessExperimentsNotice } from './CookielessExperimentsNotice'
import { EXPERIMENT_STATUSES, endFact, experimentHref } from './experiment-data'

const PAGE_SIZES = [10, 20, 50, 100]

function positive(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

/** The project's experiments, newest first, filtered by status. */
export function ExperimentsList({ project }: { project: ProjectResponse }) {
  const { state, patch } = useUrlState<'status' | 'page' | 'size'>()
  const status = EXPERIMENT_STATUSES.find((s) => s.value === state.status)
    ?.value as ExperimentStatus | undefined
  const page = positive(state.page, 1)
  const requested = positive(state.size, 20)
  const pageSize = PAGE_SIZES.includes(requested) ? requested : 20
  const base = `/projects/${project.slug}/analytics/experiments`
  const list = useQuery({
    ...listExperimentsOptions({
      path: { project_id: project.id },
      query: { status, page, page_size: pageSize },
    }),
    placeholderData: keepPreviousData,
  })
  const { capability, cookieless } = useInsightsCapabilities(project.id)
  const experiments = capability('experiments')
  // The capability counts goals and funnels; read both to name the metric.
  const goals = useQuery(
    listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const funnels = useQuery(
    listFunnelsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    })
  )
  const metricName = (e: ExperimentResponse) =>
    e.primary_funnel_id
      ? (funnels.data?.items.find((f) => f.id === e.primary_funnel_id)?.name ??
        'Funnel')
      : (goals.data?.items.find((g) => g.id === e.primary_goal_id)?.name ??
        'Goal')

  const columns: DataTableColumn<ExperimentResponse>[] = [
    {
      key: 'experiment',
      header: 'Experiment',
      render: (e) => (
        <div className="min-w-0">
          <RecordLink to={experimentHref(project.slug, e.id)}>
            <span className="block max-w-72 truncate">{e.name}</span>
          </RecordLink>
          <p className="truncate font-mono text-xs text-muted-foreground">
            {e.flag_key}
          </p>
        </div>
      ),
    },
    {
      key: 'status',
      header: 'Status',
      render: (e) => {
        const meta = experimentStatus(e.status)
        return <Status tone={meta.tone} label={meta.label} variant="dot" />
      },
    },
    {
      key: 'metric',
      header: 'Primary metric',
      className: 'hidden @xl:table-cell',
      render: (e) => (
        <span className="block max-w-48 truncate">{metricName(e)}</span>
      ),
    },
    {
      key: 'started',
      header: 'Started',
      className: 'hidden @lg:table-cell',
      render: (e) =>
        e.started_at ? (
          <time dateTime={e.started_at} title={fmtDateTime(e.started_at)}>
            {fmtRelativeTime(e.started_at)}
          </time>
        ) : (
          '—'
        ),
    },
    {
      key: 'ends',
      header: 'Ends or stopped',
      className: 'hidden @2xl:table-cell',
      render: (e) => (e.status === 'draft' ? '—' : endFact(e).value),
    },
  ]

  const data = list.data
  let body
  if (list.error && !data) {
    body = (
      <ReadFailure
        resource="Experiments"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  } else if (
    data &&
    data.total === 0 &&
    !status &&
    experiments &&
    !experiments.ready
  ) {
    body = (
      <InsightUnavailable
        feature="experiments"
        projectSlug={project.slug}
        title="Experiments"
        icon={FlaskConical}
        reason={experiments.reason}
        supported={experiments.supported}
        example="Compare control and new-layout of checkout-button on the Signup goal, with the chance each one is best."
      />
    )
  } else if (data && data.total === 0) {
    body = (
      <PageState
        size="compact"
        variant="empty"
        icon={FlaskConical}
        title={
          status ? 'No experiments with this status' : 'No experiments yet'
        }
        description="Compare a flag's variants on a goal or a funnel."
        action={
          <Button asChild>
            <Link to={`${base}/new`}>New experiment</Link>
          </Button>
        }
      />
    )
  } else {
    body = (
      <DataTable
        aria-label="Experiments"
        columns={columns}
        rows={data?.items ?? []}
        rowKey={(e) => String(e.id)}
        isLoading={list.isLoading}
      />
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title="Experiments"
        actions={
          <div className="flex flex-wrap gap-2">
            <Button variant="outline" size="sm" asChild>
              <Link
                to={`/projects/${project.slug}/analytics/settings/experiment-safety`}
              >
                Safety settings
              </Link>
            </Button>
            <Button size="sm" asChild>
              <Link to={`${base}/new`}>New experiment</Link>
            </Button>
          </div>
        }
      />
      <Select
        value={status ?? 'all'}
        onValueChange={(value) =>
          patch({
            status: value === 'all' ? undefined : value,
            page: undefined,
          })
        }
      >
        <SelectTrigger aria-label="Status" className="w-full sm:w-[180px]">
          <SelectValue />
        </SelectTrigger>
        <SelectContent>
          <SelectItem value="all">Every status</SelectItem>
          {EXPERIMENT_STATUSES.map((s) => (
            <SelectItem key={s.value} value={s.value}>
              {s.label}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      {cookieless && data && (data.total > 0 || status) ? (
        <CookielessExperimentsNotice projectSlug={project.slug} />
      ) : null}
      <div className="@container">{body}</div>
      {data && data.total > 0 ? (
        <ResponsivePagination
          page={page}
          pageSize={pageSize}
          total={data.total}
          totalPages={Math.max(1, Math.ceil(data.total / pageSize))}
          onPageChange={(value) =>
            patch({ page: value > 1 ? value : undefined })
          }
          onPageSizeChange={(value) =>
            patch({ size: value === 20 ? undefined : value, page: undefined })
          }
          pageSizeOptions={PAGE_SIZES}
          ariaLabel="Experiments pagination"
          pageSizeAriaLabel="Experiments per page"
        />
      ) : null}
    </div>
  )
}
