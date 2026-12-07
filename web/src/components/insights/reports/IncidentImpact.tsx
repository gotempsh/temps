// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Siren } from 'lucide-react'
import {
  Callout,
  Detail,
  HelpPopover,
  PageHeader,
  PageState,
  Status,
  fmtDateTime,
  useUrlState,
} from '@temps-sdk/ds'
import { getIncidentImpactOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  IncidentImpactResponse,
  IncidentMetric,
  ProjectResponse,
} from '@/api/client/types.gen'
import { Card, CardContent } from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { baselineVerdict } from '@/components/insights/verdict'
import { InsightUnavailable } from '@/components/insights/InsightUnavailable'
import { fmtRelativeChange } from '@/lib/insights-format'
import {
  INCIDENT_METRIC_LABEL,
  baselineWeeksLabel,
  durationLabel,
  failureDetail,
  fmtIncidentValue,
  incidentParams,
  shortfallLine,
} from './incident-impact-params'

function MetricCard({ metric }: { metric: IncidentMetric }) {
  const verdict = baselineVerdict(metric.verdict)
  // This window, then each earlier week, oldest last.
  const bars = [
    { label: 'During', value: metric.during },
    ...metric.baseline.map((w) => ({
      label: `${w.weeks_ago} wk ago`,
      value: w.value,
    })),
  ]
  const top = Math.max(1, ...bars.map((b) => b.value))
  const shortfall = shortfallLine(metric)
  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        <div className="flex items-start justify-between gap-2">
          <h3 className="text-sm font-semibold">
            {INCIDENT_METRIC_LABEL[metric.metric]}
          </h3>
          <Status tone={verdict.tone} label={verdict.label} variant="dot" />
        </div>
        <div>
          <p className="text-2xl font-semibold tabular-nums">
            {fmtIncidentValue(metric, metric.during)}
          </p>
          <p className="text-xs text-muted-foreground">
            usually {fmtIncidentValue(metric, metric.baseline_mean)}
            {metric.relative_change !== null &&
            metric.relative_change !== undefined
              ? ` · ${fmtRelativeChange(metric.relative_change)}`
              : ''}
          </p>
          {shortfall ? (
            <p className="text-sm font-medium">{shortfall}</p>
          ) : null}
        </div>
        {metric.baseline.length > 0 ? (
          <div
            className="flex h-12 items-end gap-1"
            role="img"
            aria-label={bars
              .map((b) => `${b.label}: ${fmtIncidentValue(metric, b.value)}`)
              .join(', ')}
          >
            {bars.map((bar, index) => (
              <div
                key={bar.label}
                title={`${bar.label}: ${fmtIncidentValue(metric, bar.value)}`}
                className={
                  index === 0
                    ? 'max-w-10 flex-1 rounded-sm bg-primary'
                    : 'max-w-10 flex-1 rounded-sm bg-muted-foreground/30'
                }
                style={{ height: `${Math.max(4, (bar.value / top) * 100)}%` }}
              />
            ))}
          </div>
        ) : null}
        <p className="text-xs text-muted-foreground">{metric.verdict_reason}</p>
      </CardContent>
    </Card>
  )
}

export function IncidentImpactView({
  project,
  data,
}: {
  project: ProjectResponse
  data: IncidentImpactResponse
}) {
  const incident = data.incident
  return (
    <Detail
      embedded
      title={incident.label}
      verdict={
        <Status
          tone={incident.ongoing ? 'running' : 'idle'}
          label={incident.ongoing ? 'Ongoing' : 'Resolved'}
        />
      }
      facts={[
        { label: 'Started', value: fmtDateTime(incident.start) },
        {
          label: 'Ended',
          value: incident.ongoing ? 'Ongoing' : fmtDateTime(incident.end),
        },
        { label: 'Duration', value: durationLabel(data.window_minutes) },
        {
          label: 'Compared with',
          value: (
            <span className="inline-flex items-center gap-1">
              {baselineWeeksLabel(data.baseline_weeks)}
              <HelpPopover label="How the baseline is built">
                {data.method}
              </HelpPopover>
            </span>
          ),
        },
      ]}
      main={
        <div className="space-y-4">
          <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
            {data.metrics.map((metric) => (
              <MetricCard
                key={`${metric.metric}:${metric.currency ?? ''}`}
                metric={metric}
              />
            ))}
          </div>
          {data.unavailable.map((u) =>
            failureDetail(u.reason) !== null ? (
              <Callout
                key={u.metric}
                tone="warning"
                title={`${INCIDENT_METRIC_LABEL[u.metric]} could not be measured`}
              >
                {failureDetail(u.reason)}
              </Callout>
            ) : (
              <InsightUnavailable
                key={u.metric}
                size="compact"
                feature={
                  u.metric === 'revenue'
                    ? 'revenue_impact'
                    : 'conversion_impact'
                }
                projectSlug={project.slug}
                title={`${INCIDENT_METRIC_LABEL[u.metric]} during the incident`}
                reason={u.reason}
                example={
                  u.metric === 'revenue'
                    ? 'Revenue during the outage: $1,240, usually $3,100, ≈ $1,860 less than usual.'
                    : 'Conversions during the outage: 14, usually 41, ≈ 27 fewer than usual.'
                }
              />
            )
          )}
        </div>
      }
    />
  )
}

function isTooShort(error: unknown): boolean {
  const problem = (error ?? {}) as { status?: number; detail?: string }
  return (
    problem.status === 400 &&
    /incident window is \d+ minutes?\b/i.test(problem.detail ?? '')
  )
}

/** `analytics/insights/incident-impact?source=alarm|uptime_incident|window&id=…` */
export function IncidentImpact({ project }: { project: ProjectResponse }) {
  const { state } = useUrlState<'source' | 'id' | 'start' | 'end'>()
  const params = incidentParams(state)
  const report = useQuery({
    ...getIncidentImpactOptions({
      path: { project_id: project.id },
      query: params ?? { source: 'window' },
    }),
    enabled: !!params,
    refetchInterval: (query) =>
      query.state.data?.incident.ongoing ? 60_000 : false,
  })
  let body
  if (!params) {
    body = (
      <PageState
        variant="empty"
        icon={Siren}
        title="Pick an incident"
        description="Open Impact from an alarm or a status page incident to see what it cost in visitors, conversions and revenue."
      />
    )
  } else if (report.error && isTooShort(report.error)) {
    body = (
      <Callout tone="info">
        This incident has lasted under 5 minutes, too short to measure yet.
      </Callout>
    )
  } else if (report.error) {
    body = (
      <ReadFailure
        resource="Incident impact"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else if (!report.data) {
    body = (
      <div className="space-y-4" aria-busy>
        <Skeleton className="h-8 w-64" />
        <div className="grid grid-cols-1 gap-4 md:grid-cols-3">
          <Skeleton className="h-40" />
          <Skeleton className="h-40" />
          <Skeleton className="h-40" />
        </div>
      </div>
    )
  } else {
    body = <IncidentImpactView project={project} data={report.data} />
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="Incident impact" />
      {body}
    </div>
  )
}
