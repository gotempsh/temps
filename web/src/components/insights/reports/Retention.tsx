// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Repeat } from 'lucide-react'
import { useState } from 'react'
import {
  Callout,
  HelpPopover,
  PageHeader,
  PageState,
  useUrlState,
} from '@temps-sdk/ds'
import {
  getRetentionOptions,
  listFlagsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  RetentionResponse,
  RetentionSplitKind,
} from '@/api/client/types.gen'
import { MetricSparkline } from '@/components/charts/metric-sparkline'
import { InsightUnavailable } from '@/components/insights/InsightUnavailable'
import { SaveInsightButton } from '@/components/insights/SaveInsightButton'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { Input } from '@/components/ui/input'
import { ReadFailure } from '@/components/ui/read-failure'
import { SearchableSelect } from '@/components/ui/searchable-select'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import { cn } from '@/lib/utils'
import {
  RETENTION_COHORT_COUNTS,
  type RetentionRow,
  cellShade,
  cellTextClass,
  fmtRate,
  isCookielessRefusal,
  retentionRows,
} from './retention-grid'

const RETENTION_EXAMPLE =
  'Of 420 visitors who signed up in the week of 1 Dec, 31% came back the next week.'

type SplitChoice = 'none' | RetentionSplitKind

/** Free text that becomes a URL parameter when the field is left. */
function EventField({
  label,
  value,
  onCommit,
}: {
  label: string
  value: string
  onCommit: (value: string) => void
}) {
  const [draft, setDraft] = useState(value)
  return (
    <label className="flex w-full flex-col gap-1 text-xs text-muted-foreground sm:w-[200px]">
      {label}
      <Input
        value={draft}
        placeholder="Page view"
        onChange={(e) => setDraft(e.target.value)}
        onBlur={() => onCommit(draft.trim())}
        onKeyDown={(e) => {
          if (e.key === 'Enter') onCommit(draft.trim())
        }}
      />
    </label>
  )
}

function RateCell({ row, period }: { row: RetentionRow; period: number }) {
  const cell = row.periods[period]
  if (!cell) return <span className="text-muted-foreground">—</span>
  return (
    <span
      title={`${cell.visitors.toLocaleString('en-US')} of ${row.visitors.toLocaleString('en-US')} visitors${cell.complete ? '' : ' so far'}`}
      className={cn(
        'block rounded-sm px-2 py-1 text-center tabular-nums',
        cellTextClass(cell.rate),
        !cell.complete && 'italic'
      )}
      style={{ background: cellShade(cell.rate) }}
    >
      {fmtRate(cell.rate)}
      {cell.complete ? '' : '*'}
    </span>
  )
}

export function RetentionTable({ data }: { data: RetentionResponse }) {
  const { rows, periodCount } = retentionRows(data.cohorts, data.split)
  const weeks = Array.from({ length: periodCount }, (_, i) => i)
  const anyIncomplete = rows.some((row) =>
    row.periods.some((p) => p && !p.complete)
  )
  return (
    <div className="@container space-y-2">
      {/* Wide: the full cohort grid; later weeks hide before it scrolls. */}
      <table className="hidden w-full border-separate border-spacing-1 text-sm @lg:table">
        <thead>
          <tr className="text-left text-xs text-muted-foreground">
            <th className="font-medium">Cohort</th>
            <th className="font-medium">Visitors</th>
            {weeks.map((week) => (
              <th
                key={week}
                className={cn(
                  'text-center font-medium',
                  week > 4 && 'hidden @xl:table-cell'
                )}
              >
                Week {week}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={row.key}>
              <td className="whitespace-nowrap">
                {row.week}
                {row.segment ? (
                  <span className="block text-xs text-muted-foreground">
                    {row.segment}
                  </span>
                ) : null}
              </td>
              <td className="tabular-nums">
                {row.visitors.toLocaleString('en-US')}
              </td>
              {weeks.map((week) => (
                <td
                  key={week}
                  className={cn(week > 4 && 'hidden @xl:table-cell')}
                >
                  <RateCell row={row} period={week} />
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
      {/* Narrow: one line per cohort with weeks 1 and 4 and the curve. */}
      <ul className="divide-y @lg:hidden">
        {rows.map((row) => (
          <li key={row.key} className="flex items-center gap-3 py-2 text-sm">
            <div className="min-w-0 flex-1">
              <p>{row.week}</p>
              <p className="text-xs text-muted-foreground">
                {[
                  row.segment,
                  `${row.visitors.toLocaleString('en-US')} visitors`,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </p>
            </div>
            <div className="text-right text-xs tabular-nums">
              <p>W1 {row.periods[1] ? fmtRate(row.periods[1].rate) : '—'}</p>
              <p>W4 {row.periods[4] ? fmtRate(row.periods[4].rate) : '—'}</p>
            </div>
            <MetricSparkline
              className="w-20"
              height={28}
              data={row.periods.map((p) => (p ? p.rate : null))}
            />
          </li>
        ))}
      </ul>
      {anyIncomplete ? (
        <p className="text-xs text-muted-foreground">
          * Week still in progress: the rate can still rise.
        </p>
      ) : null}
    </div>
  )
}

/** `analytics/insights/retention` */
export function Retention({ project }: { project: ProjectResponse }) {
  const { state, patch } = useUrlState<
    'start_event' | 'return_event' | 'cohorts' | 'split' | 'flag'
  >()
  const capabilities = useInsightsCapabilities(project.id)
  const retention = capabilities.capability('retention')
  const errorSplit = capabilities.capability('retention_error_split')
  const cohorts =
    RETENTION_COHORT_COUNTS.find((n) => String(n) === state.cohorts) ?? 8
  const split: SplitChoice =
    state.split === 'flag_variant' || state.split === 'error_in_first_session'
      ? state.split
      : 'none'
  const flagKey = state.flag || undefined
  const flags = useQuery({
    ...listFlagsOptions({
      path: { project_id: project.id },
      query: { page_size: 100 },
    }),
    enabled: split === 'flag_variant',
  })
  // A cookieless project cannot follow a visitor past a day: decided from
  // the capabilities before asking for cohorts.
  const blocked = retention ? !retention.ready : false
  const waitingForFlag = split === 'flag_variant' && !flagKey
  // The error split reads error events beside analytics events; storage
  // that keeps them apart cannot answer it, so it stays inert with why.
  const errorSplitBlocked =
    split === 'error_in_first_session' && errorSplit ? !errorSplit.ready : false
  const report = useQuery({
    ...getRetentionOptions({
      path: { project_id: project.id },
      query: {
        start_event: state.start_event || undefined,
        return_event: state.return_event || undefined,
        cohorts,
        periods: cohorts,
        split: split === 'none' ? undefined : split,
        flag_key: split === 'flag_variant' ? flagKey : undefined,
      },
    }),
    enabled:
      !capabilities.query.isPending &&
      !blocked &&
      !waitingForFlag &&
      !errorSplitBlocked,
  })

  let body
  if (blocked || isCookielessRefusal(report.error)) {
    body = (
      <InsightUnavailable
        feature="retention"
        projectSlug={project.slug}
        title="Retention"
        icon={Repeat}
        reason={retention?.reason ?? problemDetail(report.error, '')}
        supported={retention?.supported ?? true}
        example={RETENTION_EXAMPLE}
      />
    )
  } else if (errorSplitBlocked) {
    body = (
      <Callout tone="info" title="Split by first-session error unavailable">
        {errorSplit?.reason ??
          'This installation cannot relate errors to analytics sessions.'}
      </Callout>
    )
  } else if (waitingForFlag) {
    body = (
      <PageState
        variant="empty"
        icon={Repeat}
        title="Pick a flag"
        description="Choose the flag whose variants split each cohort."
      />
    )
  } else if (report.error) {
    body = (
      <ReadFailure
        resource="Retention"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else if (!report.data) {
    body = (
      <div className="space-y-2" aria-busy>
        {['a', 'b', 'c', 'd'].map((key) => (
          <Skeleton key={key} className="h-9 w-full" />
        ))}
      </div>
    )
  } else if (report.data.cohorts.length === 0) {
    body = (
      <PageState
        variant="empty"
        icon={Repeat}
        title="No cohort yet"
        description="No visitor did the start event in these weeks."
      />
    )
  } else {
    body = (
      <div className="space-y-4">
        {report.data.sampled ? (
          <Callout tone="info">
            Split computed on a fixed sample of 50,000 of{' '}
            {report.data.visitors_total.toLocaleString('en-US')} visitors. Rates
            are estimates.
          </Callout>
        ) : null}
        <RetentionTable data={report.data} />
      </div>
    )
  }

  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title="Retention"
        actions={
          report.data ? (
            <div className="flex items-center gap-2">
              <HelpPopover label="How retention is counted">
                {report.data.definition}
              </HelpPopover>
              <SaveInsightButton
                projectId={project.id}
                defaultName={`Retention: ${state.start_event || 'page view'} → ${state.return_event || 'page view'}`}
                definition={{
                  kind: 'retention',
                  start_event: state.start_event || null,
                  return_event: state.return_event || null,
                  cohorts,
                  periods: cohorts,
                  split: split === 'none' ? null : split,
                  flag_key: split === 'flag_variant' ? (flagKey ?? null) : null,
                }}
              />
            </div>
          ) : undefined
        }
      />
      {blocked ? null : (
        <div className="flex flex-col gap-3 sm:flex-row sm:flex-wrap sm:items-end">
          <EventField
            key={`start:${state.start_event ?? ''}`}
            label="Starts with"
            value={state.start_event ?? ''}
            onCommit={(value) => patch({ start_event: value || undefined })}
          />
          <EventField
            key={`return:${state.return_event ?? ''}`}
            label="Returns with"
            value={state.return_event ?? ''}
            onCommit={(value) => patch({ return_event: value || undefined })}
          />
          <SegmentedControl
            label="Cohorts"
            value={String(cohorts)}
            onValueChange={(value) => patch({ cohorts: value })}
            options={RETENTION_COHORT_COUNTS.map((n) => ({
              value: String(n),
              label: `${n} weeks`,
            }))}
          />
          <SegmentedControl
            label="Split"
            value={split}
            onValueChange={(value) =>
              patch({
                split: value === 'none' ? undefined : value,
                flag: value === 'flag_variant' ? state.flag : undefined,
              })
            }
            options={[
              { value: 'none', label: 'None' },
              { value: 'flag_variant', label: 'Flag variant' },
              { value: 'error_in_first_session', label: 'First-session error' },
            ]}
          />
          {split === 'flag_variant' ? (
            <div className="w-full sm:w-[220px]">
              <SearchableSelect
                value={flagKey ?? ''}
                onValueChange={(value) => patch({ flag: value || undefined })}
                options={(flags.data?.flags ?? []).map((flag) => ({
                  value: flag.key,
                  label: flag.key,
                }))}
                placeholder={
                  flags.isPending ? 'Loading flags…' : 'Select a flag…'
                }
                searchPlaceholder="Filter flags…"
                emptyText="No flags in this project."
                disabled={flags.isPending}
              />
            </div>
          ) : null}
        </div>
      )}
      {body}
    </div>
  )
}
