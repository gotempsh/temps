// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getHourlyVisitsOptions } from '@/api/client/@tanstack/react-query.gen'
import { ChartRangeSelectionBar } from '@/components/charts/chart-range-selection-bar'
import { ThresholdLineChart } from '@/components/charts/threshold-line-chart'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import type { AnalyticsDateFilter } from '@/hooks/useAnalyticsDateRange'
import { useWindowQuery } from '@/hooks/useWindowQuery'
import {
  analyticsTimeline,
  formatAnalyticsTick,
  hourInProgress,
} from '@/lib/analytics-timeline'
import type { ChartDateRange } from '@/lib/chart-range-selection'
import {
  metricToAggregation,
  OVERVIEW_METRIC_LABELS,
  parseOverviewMetric,
  type OverviewMetric,
  zoomResetPatch,
} from '@/lib/overview-kpis'
import { useUrlState } from '@temps-sdk/ds'
import { useQueryClient } from '@tanstack/react-query'
import { RotateCcw } from 'lucide-react'
import * as React from 'react'
import { OverviewAskAiButton } from './OverviewAskAiButton'
import { OverviewHighlights } from './OverviewHighlights'
import { OverviewKpiRow } from './OverviewKpiRow'
import type { OverviewRange } from './useBreakdown'
import type { useOverviewKpis } from './useOverviewKpis'
import { useOverviewAskAi } from './useOverviewAskAi'
import { useZoomSelection } from './useZoomSelection'

const CHART_ID = 'overview-trend-chart'
const NARROW = '(max-width: 639px)'

/** Whether the viewport is phone-sized, for the chart's height. */
function useNarrow(): boolean {
  return React.useSyncExternalStore(
    (onChange) => {
      if (typeof window === 'undefined' || !window.matchMedia) return () => {}
      const query = window.matchMedia(NARROW)
      query.addEventListener('change', onChange)
      return () => query.removeEventListener('change', onChange)
    },
    () =>
      typeof window !== 'undefined' && !!window.matchMedia
        ? window.matchMedia(NARROW).matches
        : false,
    () => false
  )
}

/**
 * The overview's one trend card: the KPI tiles, whose first three pick the
 * chart's series (kept in `?metric=`), the chart, and the "What changed"
 * line. It owns the metric and the drag-to-zoom.
 */
export function OverviewTrendCard({
  project,
  startDate,
  endDate,
  environment,
  dateFilter,
  kpis,
  comparison,
  showChart,
}: OverviewRange & {
  dateFilter: AnalyticsDateFilter
  kpis: ReturnType<typeof useOverviewKpis>
  /** "the previous 24 hours". */
  comparison: string
  /** False when the range has no visits: the tiles stand alone. */
  showChart: boolean
}) {
  const { get, patch } = useUrlState<
    'metric' | 'filter' | 'from' | 'to' | 'before_zoom'
  >()
  const metric = parseOverviewMetric(get('metric'))
  const queryClient = useQueryClient()
  const narrow = useNarrow()

  const hourlyOptions = React.useCallback(
    (forMetric: OverviewMetric) =>
      getHourlyVisitsOptions({
        path: { project_id: project.id },
        query: {
          start_date: startDate ? startDate.toISOString() : '',
          end_date: endDate ? endDate.toISOString() : '',
          environment_id: environment,
          aggregation_level: metricToAggregation(forMetric),
        },
      }),
    [project.id, startDate, endDate, environment]
  )
  const enabled = showChart && !!startDate && !!endDate
  const hourly = useWindowQuery({ ...hourlyOptions(metric), enabled })

  const preview = React.useCallback(
    (forMetric: OverviewMetric) => {
      if (!enabled || forMetric === metric) return
      void queryClient.prefetchQuery({
        ...hourlyOptions(forMetric),
        staleTime: 60_000,
      })
    },
    [enabled, metric, queryClient, hourlyOptions]
  )
  const select = (next: OverviewMetric) =>
    patch({ metric: next === 'visitors' ? undefined : next }, { replace: true })

  // Zoom: a dragged window stays provisional until applied. The preset it
  // replaced rides along in `before_zoom`, in the same navigation, so Reset
  // returns to it after a reload or from a shared link.
  const [pending, setPending] = useZoomSelection(
    [get('filter'), get('from'), get('to')].join('|')
  )
  const zoomed =
    dateFilter.quickFilter === 'custom' && dateFilter.dateRange !== undefined
  const applyZoom = () => {
    if (!pending) return
    setPending(null)
    patch(
      {
        filter: 'custom',
        from: pending.from.toISOString(),
        to: pending.to.toISOString(),
        before_zoom:
          dateFilter.quickFilter === 'custom'
            ? (get('before_zoom') ?? undefined)
            : dateFilter.quickFilter,
      },
      { replace: false }
    )
  }
  const resetZoom = () => {
    setPending(null)
    patch(zoomResetPatch(get('before_zoom')), { replace: false })
  }

  const points = React.useMemo(
    () =>
      startDate && endDate
        ? analyticsTimeline(hourly.data ?? [], startDate, endDate)
        : [],
    [hourly.data, startDate, endDate]
  )
  const label = OVERVIEW_METRIC_LABELS[metric]
  const askAi = useOverviewAskAi({
    project,
    startDate,
    endDate,
    environment,
    filter: dateFilter.quickFilter,
    summary: kpis.summary.data,
    summaryPending: kpis.summary.isPlaceholderData,
    hourly: hourly.data,
    hourlyPending: hourly.isPlaceholderData,
    metric,
  })

  return (
    <section
      aria-label="Traffic"
      className="min-w-0 overflow-hidden rounded-lg border bg-card"
    >
      <OverviewKpiRow
        tiles={kpis.tiles}
        selected={metric}
        onSelect={select}
        onPreview={preview}
        loading={kpis.isLoading}
        error={kpis.isError}
        onRetry={kpis.retry}
        chartId={showChart ? CHART_ID : undefined}
      />
      {showChart && (
        <>
          <div
            id={CHART_ID}
            role="tabpanel"
            aria-labelledby={`overview-tab-${metric}`}
            className="border-t px-4 pb-3 pt-2"
          >
            {/* Wraps at 320px when a zoom adds Reset zoom beside Ask: the
                controls move under the label instead of being clipped. */}
            <div className="flex min-h-7 flex-wrap items-center justify-between gap-x-3 gap-y-1.5 text-xs text-muted-foreground">
              <span>
                Hourly {label.toLowerCase()}
                <span className="max-sm:hidden">
                  {' '}
                  · changes against {comparison}
                </span>
              </span>
              <span className="ml-auto flex flex-wrap items-center justify-end gap-2 sm:gap-3">
                {zoomed ? (
                  <Button
                    variant="outline"
                    size="sm"
                    className="h-7 gap-1.5 text-xs"
                    onClick={resetZoom}
                  >
                    <RotateCcw className="size-3.5" aria-hidden="true" />
                    Reset zoom
                  </Button>
                ) : (
                  <span className="max-sm:hidden">Drag to zoom</span>
                )}
                <OverviewAskAiButton onAsk={askAi} />
              </span>
            </div>
            <TrendChart
              points={points}
              label={label}
              startDate={startDate}
              endDate={endDate}
              isLoading={hourly.isLoading}
              isError={hourly.isError}
              onRetry={() => void hourly.refetch()}
              height={narrow ? 180 : 240}
              selectedRange={pending}
              onZoom={(from, to) => setPending({ from, to })}
            />
            {pending && (
              <ChartRangeSelectionBar
                range={pending}
                onApply={applyZoom}
                onCancel={() => setPending(null)}
              />
            )}
          </div>
          <OverviewHighlights
            project={project}
            startDate={startDate}
            endDate={endDate}
            environment={environment}
            filter={dateFilter.quickFilter}
            comparison={comparison}
            summary={kpis.summary.data}
            hourly={hourly.data}
            metric={metric}
            onAskAi={askAi}
          />
        </>
      )}
    </section>
  )
}

function TrendChart({
  points,
  label,
  startDate,
  endDate,
  isLoading,
  isError,
  onRetry,
  height,
  selectedRange,
  onZoom,
}: {
  points: { timestamp: number; count: number }[]
  label: string
  startDate: Date | undefined
  endDate: Date | undefined
  isLoading: boolean
  isError: boolean
  onRetry: () => void
  height: number
  selectedRange: ChartDateRange | null
  onZoom: (from: Date, to: Date) => void
}) {
  if (isLoading) {
    return <Skeleton className="w-full" style={{ height }} />
  }
  if (isError) {
    return (
      <div
        className="flex flex-col items-center justify-center gap-2 text-sm text-muted-foreground"
        style={{ height }}
      >
        <span>Couldn&apos;t load the {label.toLowerCase()} chart.</span>
        <Button variant="outline" size="sm" onClick={onRetry}>
          Retry
        </Button>
      </div>
    )
  }
  return (
    <ThresholdLineChart
      data={points}
      xKey="timestamp"
      series={{ dataKey: 'count', label, tone: 'neutral' }}
      height={height}
      allowDecimals={false}
      xTickFormatter={(value) =>
        formatAnalyticsTick(Number(value), startDate, endDate)
      }
      yTickFormatter={(value) => value.toLocaleString()}
      tooltipValueFormatter={(value) => value.toLocaleString()}
      selectionKey="timestamp"
      selectedRange={selectedRange}
      onRangeSelect={onZoom}
      lastPointPartial={hourInProgress(points)}
    />
  )
}
