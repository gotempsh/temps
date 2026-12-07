// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Badge } from '@/components/ui/badge'
import {
  Callout,
  DataTable,
  Status,
  fmtNumber,
  type DataTableColumn,
} from '@temps-sdk/ds'
import type {
  ExperimentResultsResponse,
  MetricResult,
  SafetyCheck,
  VariantResult,
} from '@/api/client/types.gen'
import { FindingsList } from '@/components/insights/FindingsList'
import { fmtRatio, fmtRelativeChange } from '@/lib/insights-format'
import { RateInterval } from './RateInterval'
import {
  MIN_CONVERTED,
  MIN_EXPOSED,
  dataProgress,
  intervalScale,
} from './experiment-data'

function MetricTable({ metric }: { metric: MetricResult }) {
  const scale = intervalScale(metric.variants)
  const columns: DataTableColumn<VariantResult>[] = [
    {
      key: 'variant',
      header: 'Variant',
      render: (v) => (
        <div className="min-w-0 space-y-0.5">
          <div className="flex flex-wrap items-center gap-2">
            <span className="font-mono text-sm [overflow-wrap:anywhere]">
              {v.variant}
            </span>
            {v.is_control ? <Badge variant="secondary">Control</Badge> : null}
            {metric.leader === v.variant ? (
              <Status tone="ok" label="Leading" variant="dot" />
            ) : null}
          </div>
          {!metric.enough_data && dataProgress(v) ? (
            <p className="text-xs text-muted-foreground">{dataProgress(v)}</p>
          ) : null}
          <p className="text-xs text-muted-foreground @lg:hidden">
            {fmtNumber(v.converted)} of {fmtNumber(v.exposed)} converted
          </p>
        </div>
      ),
    },
    {
      key: 'exposed',
      header: 'Exposed',
      className: 'hidden @lg:table-cell',
      render: (v) => (
        <span className="tabular-nums">{fmtNumber(v.exposed)}</span>
      ),
    },
    {
      key: 'converted',
      header: 'Converted',
      className: 'hidden @lg:table-cell',
      render: (v) => (
        <span className="tabular-nums">{fmtNumber(v.converted)}</span>
      ),
    },
    {
      key: 'rate',
      header: 'Rate',
      render: (v) => (
        <RateInterval
          rate={v.conversion_rate}
          lower={v.rate_lower}
          upper={v.rate_upper}
          scale={scale}
        />
      ),
    },
    {
      key: 'lift',
      header: 'Lift vs control',
      className: 'hidden @2xl:table-cell',
      render: (v) =>
        v.is_control ? '—' : fmtRelativeChange(v.lift_vs_control),
    },
    {
      key: 'best',
      header: 'Chance to be best',
      render: (v) => (
        <div
          className={
            metric.enough_data
              ? 'flex items-center gap-2'
              : 'flex items-center gap-2 text-muted-foreground opacity-70'
          }
        >
          <div className="hidden h-1.5 w-12 overflow-hidden rounded-full bg-muted @md:block">
            <div
              className="h-full bg-primary"
              style={{ width: `${Math.round(v.probability_best * 100)}%` }}
            />
          </div>
          <span className="tabular-nums">
            {fmtRatio(v.probability_best, 0)}
          </span>
        </div>
      ),
    },
  ]
  return (
    <section className="space-y-2">
      <h3 className="text-sm font-semibold">
        {metric.name}
        <span className="ml-2 font-normal text-muted-foreground">
          {metric.kind === 'funnel' ? 'Funnel' : 'Goal'}
        </span>
      </h3>
      {!metric.enough_data ? (
        <p className="text-xs text-muted-foreground">
          Each variant needs {MIN_EXPOSED} exposed visitors and {MIN_CONVERTED}{' '}
          conversions before a leader is called.
        </p>
      ) : null}
      <div className="@container">
        <DataTable
          aria-label={`Results for ${metric.name}`}
          columns={columns}
          rows={metric.variants}
          rowKey={(v) => v.variant}
        />
      </div>
    </section>
  )
}

const CHECK_LABEL: Record<string, string> = {
  error_rate: 'Error rate',
  p95_latency: 'p95 latency',
}

function checkValue(
  check: SafetyCheck,
  value: number | null | undefined
): string {
  if (value === null || value === undefined) return '—'
  return check.check === 'error_rate'
    ? fmtRatio(value, 2)
    : `${Math.round(value)} ms`
}

function checkLimit(check: SafetyCheck): string {
  return check.check === 'error_rate'
    ? `+${Math.round(check.threshold * 1000) / 10} pts`
    : `+${Math.round(check.threshold * 100)}%`
}

function SafetyTable({ checks }: { checks: SafetyCheck[] }) {
  const columns: DataTableColumn<SafetyCheck>[] = [
    {
      key: 'check',
      header: 'Check',
      render: (c) => (
        <div className="min-w-0">
          <span>{CHECK_LABEL[c.check] ?? c.check}</span>
          <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
            {c.detail}
          </p>
        </div>
      ),
    },
    {
      key: 'variant',
      header: 'Variant',
      render: (c) => <span className="font-mono text-sm">{c.variant}</span>,
    },
    {
      key: 'control',
      header: 'Control',
      className: 'hidden @xl:table-cell',
      render: (c) => checkValue(c, c.control_value),
    },
    {
      key: 'value',
      header: 'Variant value',
      className: 'hidden @xl:table-cell',
      render: (c) => checkValue(c, c.variant_value),
    },
    {
      key: 'limit',
      header: 'Limit',
      className: 'hidden @lg:table-cell',
      render: checkLimit,
    },
    {
      key: 'result',
      header: 'Result',
      render: (c) =>
        !c.enough_data ? (
          <Status tone="idle" label="Not enough data" variant="dot" />
        ) : c.breached ? (
          <Status tone="error" label="Breached" variant="dot" />
        ) : (
          <Status tone="ok" label="Within limit" variant="dot" />
        ),
    },
  ]
  return (
    <section className="space-y-2">
      <h3 className="text-sm font-semibold">Safety</h3>
      <div className="@container">
        <DataTable
          aria-label="Safety checks"
          columns={columns}
          rows={checks}
          rowKey={(c) => `${c.check}:${c.variant}`}
        />
      </div>
    </section>
  )
}

/** Findings, then the primary metric, secondary metrics and safety checks. */
export function ExperimentResults({
  results,
}: {
  results: ExperimentResultsResponse
}) {
  const primary = results.metrics.filter((m) => m.primary)
  const secondary = results.metrics.filter((m) => !m.primary)
  return (
    <div className="space-y-6">
      <FindingsList findings={results.findings} />
      {results.exposures_dropped > 0 ? (
        <Callout tone="warning">
          {fmtNumber(results.exposures_dropped)} exposures were not recorded, so
          exposed counts are low.
        </Callout>
      ) : null}
      {primary.map((metric) => (
        <MetricTable key={`${metric.kind}:${metric.name}`} metric={metric} />
      ))}
      {secondary.length > 0 ? (
        <div className="space-y-4">
          <h3 className="text-xs font-semibold uppercase text-muted-foreground">
            Secondary goals
          </h3>
          {secondary.map((metric) => (
            <MetricTable
              key={`${metric.kind}:${metric.name}`}
              metric={metric}
            />
          ))}
        </div>
      ) : null}
      {results.safety.length > 0 ? (
        <SafetyTable checks={results.safety} />
      ) : null}
      {results.unavailable.length > 0 ? (
        <p className="text-xs text-muted-foreground">
          {results.unavailable
            .map((u) => `${u.section}: ${u.reason}`)
            .join(' · ')}
        </p>
      ) : null}
    </div>
  )
}
