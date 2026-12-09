// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import {
  Activity,
  Flag,
  FlaskConical,
  Bug,
  Rocket,
  Route as RouteIcon,
  Siren,
  Signpost,
  type LucideIcon,
} from 'lucide-react'
import {
  Callout,
  DataTable,
  HelpPopover,
  PageHeader,
  PageState,
  RecordLink,
  Status,
  fmtDateTime,
  useUrlState,
  type DataTableColumn,
} from '@temps-sdk/ds'
import {
  explainWhatChangedOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  CandidateCause,
  CauseKind,
  ProjectResponse,
  WhatChangedResponse,
} from '@/api/client/types.gen'
import { ReadFailure } from '@/components/ui/read-failure'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { directionVerdict } from '@/components/insights/verdict'
import { SaveInsightButton } from '@/components/insights/SaveInsightButton'
import { fmtMetricChange, fmtMetricValue } from '@/lib/insights-format'
import { CANDIDATE_SOURCES, causeHref } from './cause-link'
import {
  WHAT_CHANGED_METRICS,
  WHAT_CHANGED_WINDOWS,
  whatChangedParams,
} from './what-changed-params'

const CAUSE_ICON: Record<CauseKind, LucideIcon> = {
  deployment: Rocket,
  flag_change: Flag,
  experiment: FlaskConical,
  uptime_incident: Siren,
  error_group: Bug,
  route_shift: RouteIcon,
  channel_shift: Signpost,
}

function Headline({ data }: { data: WhatChangedResponse }) {
  const verdict = directionVerdict(data.direction)
  const headline = data.headline
  if (!headline) {
    return (
      <Callout tone="info" title="No comparison for this metric">
        {data.headline_unavailable ??
          'The metric has no value in one of the windows.'}
      </Callout>
    )
  }
  return (
    <section className="space-y-2 rounded-md border p-4" aria-label="Change">
      <div className="flex flex-wrap items-center gap-3">
        <span className="text-2xl font-semibold tabular-nums">
          {fmtMetricValue(
            headline.after.value,
            headline.unit,
            headline.currency
          )}
        </span>
        <span className="text-sm text-muted-foreground tabular-nums">
          from{' '}
          {fmtMetricValue(
            headline.before.value,
            headline.unit,
            headline.currency
          )}{' '}
          (
          {fmtMetricChange(
            headline.absolute_change,
            headline.relative_change,
            headline.unit
          )}
          )
        </span>
        <Status tone={verdict.tone} label={verdict.label} />
      </div>
      <p className="text-sm text-muted-foreground">{headline.verdict_reason}</p>
    </section>
  )
}

/** Why a metric moved: the ranked changes around the time it did. */
export function WhatChanged({
  project,
  now,
}: {
  project: ProjectResponse
  /** The end of the window; tests pin it. */
  now?: number
}) {
  const { state, patch } = useUrlState<'metric' | 'window' | 'goal' | 'limit'>()
  const { metric, window, goalId, limit } = whatChangedParams(state)
  const [clock] = useState(() => now ?? Date.now())
  // Whole minutes, so a re-render does not ask for a new window.
  const end = new Date(Math.floor(clock / 60_000) * 60_000)
  const start = new Date(end.getTime() - Number(window) * 3_600_000)
  const goals = useQuery({
    ...listAnalyticsGoalsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
    enabled: metric === 'conversion',
  })
  const report = useQuery(
    explainWhatChangedOptions({
      path: { project_id: project.id },
      query: {
        metric,
        start: start.toISOString(),
        end: end.toISOString(),
        goal_id: goalId,
        limit,
      },
    })
  )
  const data = report.data
  // Without a choice the server explains its default goal: show which.
  const measuredGoalId = goalId ?? data?.goal_id ?? undefined
  const metricLabel =
    WHAT_CHANGED_METRICS.find((m) => m.value === metric)?.label ?? metric

  const columns: DataTableColumn<CandidateCause>[] = [
    {
      key: 'cause',
      header: 'Cause',
      render: (cause) => {
        const Icon = CAUSE_ICON[cause.kind]
        const href = causeHref(cause, project.slug)
        return (
          <div className="flex min-w-0 items-start gap-2">
            <Icon
              className="mt-0.5 size-4 shrink-0 text-muted-foreground"
              aria-hidden
            />
            <div className="min-w-0">
              {href ? (
                <RecordLink to={href}>
                  <span className="[overflow-wrap:anywhere] [word-break:normal]">
                    {cause.title}
                  </span>
                </RecordLink>
              ) : (
                <span className="font-medium [overflow-wrap:anywhere]">
                  {cause.title}
                </span>
              )}
              {cause.at ? (
                <p className="text-xs text-muted-foreground">
                  {fmtDateTime(cause.at)}
                </p>
              ) : null}
              <p className="text-xs text-muted-foreground @2xl:hidden">
                {cause.evidence}
              </p>
            </div>
          </div>
        )
      },
    },
    {
      key: 'evidence',
      header: 'Evidence',
      className: 'hidden @2xl:table-cell',
      render: (cause) => (
        <span className="text-sm [overflow-wrap:anywhere]">
          {cause.evidence}
        </span>
      ),
    },
    {
      key: 'change',
      header: 'Before → After',
      className: 'hidden @xl:table-cell',
      render: (cause) =>
        cause.impact ? (
          <span className="whitespace-nowrap tabular-nums">
            {fmtMetricValue(
              cause.impact.before.value,
              cause.impact.unit,
              cause.impact.currency
            )}{' '}
            →{' '}
            {fmtMetricValue(
              cause.impact.after.value,
              cause.impact.unit,
              cause.impact.currency
            )}
          </span>
        ) : cause.before !== null && cause.before !== undefined ? (
          <span className="whitespace-nowrap tabular-nums">
            {cause.before.toLocaleString('en-US')} →{' '}
            {(cause.after ?? 0).toLocaleString('en-US')}
          </span>
        ) : (
          '—'
        ),
    },
    {
      key: 'strength',
      header: 'Strength',
      render: (cause) => {
        const pct = Math.round(Math.max(0, Math.min(1, cause.score)) * 100)
        return (
          <div
            className="flex items-center gap-2"
            title={`Score ${cause.score.toFixed(2)}`}
          >
            <div className="h-1.5 w-16 overflow-hidden rounded-full bg-muted">
              <div className="h-full bg-primary" style={{ width: `${pct}%` }} />
            </div>
            <span className="sr-only">{pct}%</span>
          </div>
        )
      },
    },
  ]

  let body
  if (report.error) {
    body = (
      <ReadFailure
        resource="What changed"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else if (!data) {
    body = (
      <div className="space-y-3" aria-busy>
        <Skeleton className="h-20 w-full" />
        <Skeleton className="h-48 w-full" />
      </div>
    )
  } else {
    body = (
      <div className="space-y-4">
        <Headline data={data} />
        <div className="flex items-center gap-1">
          <h3 className="text-sm font-semibold">Likely causes</h3>
          <HelpPopover label="How causes are ranked">
            {data.scoring}
          </HelpPopover>
        </div>
        {data.causes.length === 0 ? (
          <PageState
            size="compact"
            variant="empty"
            icon={Activity}
            title="No likely cause found"
            description={`Checked ${data.candidates_considered} candidates: ${CANDIDATE_SOURCES}.`}
          />
        ) : (
          <div className="@container">
            <DataTable
              aria-label="Likely causes"
              columns={columns}
              rows={data.causes}
              rowKey={(cause) => `${cause.kind}:${cause.id}`}
            />
          </div>
        )}
        {data.unavailable.length > 0 ? (
          <p className="text-xs text-muted-foreground">
            Could not check:{' '}
            {data.unavailable
              .map((u) => `${u.section} (${u.reason})`)
              .join(' · ')}
          </p>
        ) : null}
      </div>
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title="What changed"
        actions={
          <SaveInsightButton
            projectId={project.id}
            defaultName={`What changed: ${metricLabel}`}
            definition={{
              kind: 'what_changed',
              metric,
              goal_id: goalId ?? null,
              window_hours: Number(window),
              limit: limit ?? null,
            }}
          />
        }
      />
      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
        <Select
          value={metric}
          onValueChange={(value) =>
            patch({
              metric: value === 'visitors' ? undefined : value,
              goal: undefined,
            })
          }
        >
          <SelectTrigger aria-label="Metric" className="w-full sm:w-[180px]">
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
        {metric === 'conversion' && (goals.data?.items.length ?? 0) > 0 ? (
          <Select
            value={measuredGoalId ? String(measuredGoalId) : ''}
            onValueChange={(value) => patch({ goal: value })}
          >
            <SelectTrigger aria-label="Goal" className="w-full sm:w-[200px]">
              <SelectValue placeholder="Goal" />
            </SelectTrigger>
            <SelectContent>
              {(goals.data?.items ?? []).map((goal) => (
                <SelectItem key={goal.id} value={String(goal.id)}>
                  {goal.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        ) : null}
        <SegmentedControl
          label="Window"
          value={window}
          onValueChange={(value) =>
            patch({ window: value === '24' ? undefined : value })
          }
          options={WHAT_CHANGED_WINDOWS}
        />
      </div>
      {body}
    </div>
  )
}
