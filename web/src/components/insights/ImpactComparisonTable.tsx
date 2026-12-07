// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Link } from 'react-router'
import {
  DataTable,
  HelpPopover,
  Status,
  type DataTableColumn,
} from '@temps-sdk/ds'
import type {
  ImpactComparison,
  ImpactMetric,
  UnavailableMetric,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  fmtInterval,
  fmtMetricChange,
  fmtMetricValue,
} from '@/lib/insights-format'
import { conversionsHref } from '@/lib/analytics-links'
import { IMPACT_METRIC_LABEL } from './metric-labels'
import { impactVerdict } from './verdict'

type Row =
  | { kind: 'comparison'; key: string; comparison: ImpactComparison }
  | { kind: 'unavailable'; key: string; unavailable: UnavailableMetric }

/** Where the console sets up a metric the server could not compare. */
function setupLink(projectSlug: string, metric: ImpactMetric) {
  if (metric === 'conversion')
    return { label: 'Add a goal', href: conversionsHref(projectSlug) }
  if (metric === 'revenue')
    return {
      label: 'Connect provider',
      href: `/projects/${projectSlug}/revenue`,
    }
  return null
}

/**
 * Before and after of each metric around a change, with its verdict and why.
 * Metrics the server could not compare stay as muted rows that say why and
 * link to what fixes it.
 */
export function ImpactComparisonTable({
  comparisons,
  unavailable,
  projectSlug,
  isLoading = false,
  label = 'Impact',
}: {
  comparisons: ImpactComparison[]
  unavailable: UnavailableMetric[]
  projectSlug: string
  isLoading?: boolean
  label?: string
}) {
  const rows: Row[] = [
    ...comparisons.map((comparison, i) => ({
      kind: 'comparison' as const,
      key: `${comparison.metric}-${comparison.goal_id ?? comparison.currency ?? i}`,
      comparison,
    })),
    ...unavailable.map((item) => ({
      kind: 'unavailable' as const,
      key: `unavailable-${item.metric}`,
      unavailable: item,
    })),
  ]
  const columns: DataTableColumn<Row>[] = [
    {
      key: 'metric',
      header: 'Metric',
      render: (row) => {
        if (row.kind === 'unavailable') {
          const link = setupLink(projectSlug, row.unavailable.metric)
          return (
            <div className="space-y-1">
              <span className="text-muted-foreground">
                {IMPACT_METRIC_LABEL[row.unavailable.metric]}
              </span>
              <p className="text-xs text-muted-foreground">
                {row.unavailable.reason}
              </p>
              {link ? (
                <Button variant="link" size="sm" className="h-auto p-0" asChild>
                  <Link to={link.href}>{link.label}</Link>
                </Button>
              ) : null}
            </div>
          )
        }
        const c = row.comparison
        return (
          <div className="space-y-1">
            <span className="inline-flex items-center gap-1 font-medium">
              {IMPACT_METRIC_LABEL[c.metric]}
              {c.currency ? ` (${c.currency.toUpperCase()})` : ''}
              {c.approximation ? (
                <HelpPopover label="How this value is approximated">
                  {c.approximation}
                </HelpPopover>
              ) : null}
            </span>
            {/* Below @xl the Before and After columns hide: fold them here. */}
            <p className="text-xs text-muted-foreground @xl:hidden">
              {fmtMetricValue(c.before.value, c.unit, c.currency)} →{' '}
              {fmtMetricValue(c.after.value, c.unit, c.currency)}
            </p>
            {/* Below @md the Change column hides too: fold it here. */}
            <p className="text-xs tabular-nums @md:hidden">
              {fmtMetricChange(c.absolute_change, c.relative_change, c.unit)}
            </p>
            <p className="text-xs text-muted-foreground">{c.verdict_reason}</p>
          </div>
        )
      },
    },
    {
      key: 'before',
      header: 'Before',
      className: 'hidden @xl:table-cell',
      render: (row) =>
        row.kind === 'comparison'
          ? fmtMetricValue(
              row.comparison.before.value,
              row.comparison.unit,
              row.comparison.currency
            )
          : '—',
    },
    {
      key: 'after',
      header: 'After',
      className: 'hidden @xl:table-cell',
      render: (row) =>
        row.kind === 'comparison'
          ? fmtMetricValue(
              row.comparison.after.value,
              row.comparison.unit,
              row.comparison.currency
            )
          : '—',
    },
    {
      key: 'change',
      header: 'Change',
      className: 'hidden @md:table-cell',
      render: (row) => {
        if (row.kind === 'unavailable') return '—'
        const c = row.comparison
        return (
          <div className="whitespace-nowrap">
            <span className="tabular-nums">
              {fmtMetricChange(c.absolute_change, c.relative_change, c.unit)}
            </span>
            {c.interval ? (
              <p className="text-xs text-muted-foreground">
                {fmtInterval(c.interval.lower, c.interval.upper, c.unit)}
              </p>
            ) : null}
          </div>
        )
      },
    },
    {
      key: 'verdict',
      header: 'Verdict',
      render: (row) => {
        if (row.kind === 'unavailable')
          return <Status tone="idle" label="Not available" />
        const verdict = impactVerdict(row.comparison.verdict)
        return <Status tone={verdict.tone} label={verdict.label} />
      },
    },
  ]
  return (
    <DataTable
      aria-label={label}
      columns={columns}
      rows={rows}
      rowKey={(row) => row.key}
      isLoading={isLoading}
    />
  )
}
