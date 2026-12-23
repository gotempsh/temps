// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { DateRangePicker } from '@/components/ui/date-range-picker'

import { ProjectResponse } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'

import { Skeleton } from '@/components/ui/skeleton'
import { getFunnelMetricsOptions } from '@/api/client/@tanstack/react-query.gen'
import { useQuery } from '@tanstack/react-query'
import { ArrowLeft } from 'lucide-react'
import * as React from 'react'
import { DateRange } from 'react-day-picker'
import { useSearchParams } from 'react-router'
import { useGoBack } from '@/hooks/useGoBack'
import { exportFunnelCsv } from '@/api/client/sdk.gen'
import { ExportCsvButton } from '@/components/insights/ExportCsvButton'
import { SaveInsightButton } from '@/components/insights/SaveInsightButton'
import { FunnelDropOffPanel } from './FunnelDropOffPanel'
import { FunnelVisualization } from './FunnelVisualization'
import { clampToDays, daysRange, DROP_OFF_MAX_DAYS } from './funnel-drop-off'
import {
  FUNNEL_DEFAULT_RANGE_KEY,
  funnelQuickRangeBounds,
} from './funnel-quick-ranges'

interface FunnelDetailProps {
  project: ProjectResponse
  funnelId: number
}

export function FunnelDetail({ project, funnelId }: FunnelDetailProps) {
  const goBack = useGoBack(`/projects/${project.slug}/analytics/funnels`)
  const [params, setParams] = useSearchParams()
  // A saved drop-off insight opens with its own window (`?days=14`).
  const [dateRange, setDateRange] = React.useState<DateRange | undefined>(
    () =>
      daysRange(Number(params.get('days')), Date.now()) ??
      funnelQuickRangeBounds(FUNNEL_DEFAULT_RANGE_KEY)
  )

  const requestedStep = Number(params.get('step'))
  const setStep = (step: number | null) =>
    setParams(
      (current) => {
        const next = new URLSearchParams(current)
        if (step) next.set('step', String(step))
        else next.delete('step')
        return next
      },
      { replace: true }
    )
  // The drop-off and export read at most 90 days.
  const window = clampToDays(dateRange?.from, dateRange?.to, DROP_OFF_MAX_DAYS)

  const {
    data: metrics,
    isLoading,
    error,
    refetch,
  } = useQuery({
    ...getFunnelMetricsOptions({
      path: {
        project_id: project.id,
        funnel_id: funnelId,
      },
      query: {
        start_date: dateRange?.from?.toISOString(),
        end_date: dateRange?.to?.toISOString(),
      },
    }),
    enabled: !!dateRange?.from && !!dateRange?.to,
  })
  const stepCount = metrics?.step_conversions.length ?? 0
  const step =
    Number.isSafeInteger(requestedStep) &&
    requestedStep >= 1 &&
    (stepCount === 0 || requestedStep < stepCount)
      ? requestedStep
      : null

  return (
    <div className="space-y-6">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div className="flex min-w-0 items-center gap-4">
          <Button
            aria-label="Back"
            variant="ghost"
            size="icon"
            onClick={() => goBack()}
          >
            <ArrowLeft className="h-4 w-4" />
          </Button>
          <div className="min-w-0">
            <h2 className="break-words text-2xl font-semibold">
              {metrics?.funnel_name || 'Funnel Details'}
            </h2>
            <p className="text-muted-foreground">
              Conversion funnel visualization
            </p>
          </div>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <DateRangePicker date={dateRange} onDateChange={setDateRange} />
          <ExportCsvButton
            fallbackName={`funnel-${funnelId}.csv`}
            run={() =>
              exportFunnelCsv({
                path: { project_id: project.id, funnel_id: funnelId },
                query: { start: window.start, end: window.end },
                parseAs: 'blob',
                throwOnError: true,
              })
            }
          />
          {step ? (
            <SaveInsightButton
              projectId={project.id}
              defaultName={`${metrics?.funnel_name ?? 'Funnel'}: drop-off after step ${step}`}
              definition={{
                kind: 'funnel_drop_off',
                funnel_id: funnelId,
                step,
                window_days: window.days,
              }}
            />
          ) : null}
        </div>
      </div>

      {isLoading ? (
        <div className="space-y-6">
          {/* Summary Cards Skeleton */}
          <div className="grid grid-cols-1 md:grid-cols-4 gap-4">
            {Array.from({ length: 4 }).map((_, i) => (
              <Card key={i}>
                <CardHeader className="pb-2">
                  <Skeleton className="h-3 w-24" />
                </CardHeader>
                <CardContent>
                  <Skeleton className="h-8 w-16" />
                </CardContent>
              </Card>
            ))}
          </div>

          {/* Funnel Visualization Skeleton */}
          <Card>
            <CardHeader>
              <Skeleton className="h-6 w-48 mb-2" />
              <Skeleton className="h-4 w-64" />
            </CardHeader>
            <CardContent className="space-y-6">
              {/* Entry Point Skeleton */}
              <div className="flex items-center gap-4">
                <Skeleton className="w-10 h-10 rounded-full" />
                <div className="flex-1">
                  <div className="bg-muted rounded-lg p-4">
                    <div className="flex items-center justify-between">
                      <div className="space-y-2">
                        <Skeleton className="h-4 w-24" />
                        <Skeleton className="h-3 w-32" />
                      </div>
                      <div className="space-y-2 text-right">
                        <Skeleton className="h-6 w-16" />
                        <Skeleton className="h-3 w-12" />
                      </div>
                    </div>
                  </div>
                </div>
              </div>

              {/* Steps Skeleton */}
              {Array.from({ length: 3 }).map((_, i) => (
                <div key={i} className="space-y-2">
                  <div className="flex items-center gap-2 ml-14">
                    <Skeleton className="h-4 w-4" />
                    <Skeleton className="h-3 w-24" />
                  </div>
                  <div className="flex items-center gap-4">
                    <Skeleton className="w-10 h-10 rounded-full" />
                    <div className="flex-1">
                      <div
                        className="bg-muted/50 rounded-lg p-4"
                        style={{ width: `${85 - i * 20}%` }}
                      >
                        <div className="flex items-center justify-between">
                          <div className="space-y-2">
                            <Skeleton className="h-4 w-20" />
                            <Skeleton className="h-3 w-24" />
                          </div>
                          <div className="space-y-2 text-right">
                            <Skeleton className="h-5 w-14" />
                            <Skeleton className="h-3 w-20" />
                          </div>
                        </div>
                      </div>
                    </div>
                  </div>
                </div>
              ))}
            </CardContent>
          </Card>
        </div>
      ) : error ? (
        <Card>
          <CardContent className="flex flex-col items-center justify-center py-12">
            <p className="text-muted-foreground mb-2">
              Failed to load funnel metrics
            </p>
            <Button variant="outline" onClick={() => refetch()}>
              Try again
            </Button>
          </CardContent>
        </Card>
      ) : !metrics ? (
        <Card>
          <CardContent className="flex flex-col items-center justify-center py-12">
            <p className="text-muted-foreground">
              No data available for the selected period
            </p>
          </CardContent>
        </Card>
      ) : (
        <Card>
          <CardHeader>
            <CardTitle>Funnel analysis</CardTitle>
            <CardDescription>
              User progression and conversion metrics
            </CardDescription>
          </CardHeader>
          <CardContent>
            <FunnelVisualization
              totalEntries={metrics.total_entries}
              stepConversions={metrics.step_conversions}
              conversionRate={metrics.overall_conversion_rate}
              averageCompletionTime={metrics.average_completion_time_seconds}
              onExplainDropOff={setStep}
            />
          </CardContent>
        </Card>
      )}
      {step ? (
        <div className="space-y-2">
          {window.clamped ? (
            <p className="text-xs text-muted-foreground">
              Drop-off and exports read the last {DROP_OFF_MAX_DAYS} days of the
              range.
            </p>
          ) : null}
          <FunnelDropOffPanel
            project={project}
            funnelId={funnelId}
            step={step}
            start={window.start}
            end={window.end}
            onClose={() => setStep(null)}
          />
        </div>
      ) : null}
    </div>
  )
}
