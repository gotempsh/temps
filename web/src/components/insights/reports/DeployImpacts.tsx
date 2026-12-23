// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { Rocket } from 'lucide-react'
import {
  DataTable,
  type DataTableColumn,
  PageHeader,
  PageState,
  RecordLink,
  Status,
  fmtDateTime,
  useUrlState,
} from '@temps-sdk/ds'
import { listDeploymentImpactsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  DeploymentImpactSummary,
  ImpactMetric,
  ProjectResponse,
} from '@/api/client/types.gen'
import { impactVerdict } from '@/components/insights/verdict'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { ReadFailure } from '@/components/ui/read-failure'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { SegmentedControl } from '@/components/ui/segmented-control'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { fmtMetricChange, fmtMetricValue } from '@/lib/insights-format'
import { WHAT_CHANGED_METRICS } from './what-changed-params'

const WINDOWS = [
  { value: '24', label: '24h' },
  { value: '1', label: '1h' },
  { value: '6', label: '6h' },
  { value: '168', label: '7d' },
] as const
const PAGE_SIZE = 20

function columns(
  projectSlug: string
): DataTableColumn<DeploymentImpactSummary>[] {
  const value = (
    d: DeploymentImpactSummary,
    side: 'before' | 'after'
  ): string =>
    d.comparison
      ? fmtMetricValue(
          d.comparison[side].value,
          d.comparison.unit,
          d.comparison.currency
        )
      : '—'
  return [
    {
      key: 'deployment',
      header: 'Deployment',
      render: (d) => (
        <div className="min-w-0">
          <RecordLink
            to={`/projects/${projectSlug}/deployments/${d.deployment_id}`}
          >
            <span className="line-clamp-1 [overflow-wrap:anywhere] [word-break:normal]">
              {d.commit_message || `Deployment #${d.deployment_id}`}
            </span>
          </RecordLink>
          <p className="font-mono text-xs text-muted-foreground">
            {d.commit_sha ? d.commit_sha.slice(0, 7) : `#${d.deployment_id}`}
            <span className="@xl:hidden">
              {' · '}
              {value(d, 'before')} → {value(d, 'after')}
            </span>
          </p>
        </div>
      ),
    },
    {
      key: 'ready',
      header: 'Ready',
      className: 'hidden @md:table-cell',
      render: (d) => fmtDateTime(d.ready_at),
    },
    {
      key: 'before',
      header: 'Before',
      className: 'hidden @xl:table-cell',
      render: (d) => value(d, 'before'),
    },
    {
      key: 'after',
      header: 'After',
      className: 'hidden @xl:table-cell',
      render: (d) => value(d, 'after'),
    },
    {
      key: 'change',
      header: 'Change',
      render: (d) =>
        d.comparison
          ? fmtMetricChange(
              d.comparison.absolute_change,
              d.comparison.relative_change,
              d.comparison.unit
            )
          : '—',
    },
    {
      key: 'verdict',
      header: 'Verdict',
      render: (d) => {
        if (!d.comparison)
          return (
            <span
              className="text-xs text-muted-foreground"
              title={d.unavailable_reason ?? undefined}
            >
              Unavailable
            </span>
          )
        const verdict = impactVerdict(d.comparison.verdict)
        return <Status tone={verdict.tone} label={verdict.label} />
      },
    },
  ]
}

/** `analytics/insights/deploys`: each deployment's effect on one metric. */
export function DeployImpacts({ project }: { project: ProjectResponse }) {
  const { state, patch } = useUrlState<'metric' | 'window' | 'page'>()
  const [environmentId] = useEnvironmentFilter()
  const metric: ImpactMetric =
    WHAT_CHANGED_METRICS.find((m) => m.value === state.metric)?.value ??
    'error_rate'
  const window = WINDOWS.find((w) => w.value === state.window)?.value ?? '24'
  const page = Math.max(1, Number(state.page) || 1)
  const list = useQuery({
    ...listDeploymentImpactsOptions({
      path: { project_id: project.id },
      query: {
        metric,
        window_hours: Number(window),
        environment_id: environmentId,
        page,
        page_size: PAGE_SIZE,
      },
    }),
    placeholderData: keepPreviousData,
  })

  let body
  if (list.error) {
    body = (
      <ReadFailure
        resource="Deploy impact"
        error={list.error}
        onRetry={() => void list.refetch()}
        retrying={list.isFetching}
      />
    )
  } else if (list.data && list.data.total === 0) {
    body = (
      <PageState
        variant="empty"
        icon={Rocket}
        title="No deployment went live yet"
        description="Each deployment that serves traffic shows here with its effect on the metric."
      />
    )
  } else {
    body = (
      <div className="@container space-y-3">
        <DataTable
          aria-label="Deployments by impact"
          columns={columns(project.slug)}
          rows={list.data?.deployments ?? []}
          rowKey={(d) => String(d.deployment_id)}
          isLoading={list.isLoading}
        />
        {list.data && list.data.total > PAGE_SIZE ? (
          <ResponsivePagination
            page={page}
            pageSize={PAGE_SIZE}
            total={list.data.total}
            totalPages={Math.max(1, list.data.total_pages)}
            onPageChange={(value) =>
              patch({ page: value > 1 ? String(value) : undefined })
            }
          />
        ) : null}
      </div>
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="Deploys" />
      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
        <Select
          value={metric}
          onValueChange={(value) => patch({ metric: value, page: undefined })}
        >
          <SelectTrigger className="w-full sm:w-[180px]" aria-label="Metric">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {WHAT_CHANGED_METRICS.map((m) => (
              <SelectItem key={m.value} value={m.value}>
                {m.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <SegmentedControl
          label="Window"
          value={window}
          onValueChange={(value) => patch({ window: value, page: undefined })}
          options={WINDOWS}
        />
      </div>
      {body}
    </div>
  )
}
