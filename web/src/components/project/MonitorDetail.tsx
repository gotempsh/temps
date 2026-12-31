// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { DateRangePicker } from '@/components/ui/date-range-picker'
import {
  MonitorAcceptedStatusesForm,
  TreatAsHealthy,
} from './MonitorAcceptedStatuses'
import { MonitorIpAccessWarning } from './MonitorIpAccessWarning'
import { MonitorLocations } from './MonitorLocations'
import { MonitorFailureThresholdForm } from './MonitorFailureThreshold'
import { MonitorPathForm } from './MonitorPathForm'

import { ProjectResponse, StatusBucket } from '@/api/client'
import {
  getBucketedStatusOptions,
  getBucketedStatusQueryKey,
  getCurrentMonitorStatusOptions,
  getCurrentMonitorStatusQueryKey,
  getMonitorOptions,
  getMonitorQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { RefreshButton } from '@/components/ui/refresh-button'
import { queryKeyPrefix } from '@/lib/refresh'
import { Button } from '@/components/ui/button'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'

import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import {
  Popover,
  PopoverContent,
  PopoverTrigger,
} from '@/components/ui/popover'
import { useQuery } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import {
  Activity,
  AlertCircle,
  ArrowLeft,
  Clock,
  TrendingUp,
} from 'lucide-react'
import { useMemo, useReducer, useState, useRef } from 'react'
import { Link, useParams } from 'react-router'
import { reachabilityPath } from '@/lib/reachability-page'
import { format, subDays } from 'date-fns'
import { DateRange } from 'react-day-picker'
import {
  BUCKET_TONE_CLASS,
  CHECK_LABEL,
  bucketParts,
  bucketRangeLabel,
  bucketResponseTime,
  bucketSummary,
  formatUptime,
  unknownTimeNote,
} from '@/lib/monitor-uptime'
import {
  formatResponseTime,
  monitorStatusLabel,
  monitorStatusReason,
  returningNote,
} from '@/lib/monitor-status'
import { StatusBucketBar } from './StatusBucketBar'
import { useWindowQuery } from '@/hooks/useWindowQuery'

interface MonitorDetailProps {
  project: ProjectResponse
}

interface BucketItemProps {
  bucket: StatusBucket
  interval: string
  isOpen: boolean
  onOpenChange: (open: boolean) => void
}

const CHECK_TONES = ['operational', 'degraded', 'down'] as const

function BucketItem({
  bucket,
  interval,
  isOpen,
  onOpenChange,
}: BucketItemProps) {
  const parts = bucketParts(bucket)
  const total = parts.reduce((sum, part) => sum + part.count, 0)
  const range = bucketRangeLabel(bucket.bucket_start, interval)
  const timeoutRef = useRef<ReturnType<typeof setTimeout>>(undefined)

  const handleMouseEnter = () => {
    clearTimeout(timeoutRef.current)
    timeoutRef.current = setTimeout(() => onOpenChange(true), 200)
  }

  const handleMouseLeave = () => {
    clearTimeout(timeoutRef.current)
    timeoutRef.current = setTimeout(() => onOpenChange(false), 200)
  }

  return (
    <Popover open={isOpen} onOpenChange={onOpenChange}>
      <PopoverTrigger
        onMouseEnter={handleMouseEnter}
        onMouseLeave={handleMouseLeave}
        asChild
      >
        <button
          type="button"
          aria-label={`${range}: ${bucketSummary(parts)}`}
          className="h-full min-w-0 flex-1 cursor-pointer rounded-sm transition-opacity hover:opacity-80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <StatusBucketBar bucket={bucket} />
        </button>
      </PopoverTrigger>
      <PopoverContent
        className="w-72 p-3"
        align="center"
        side="bottom"
        sideOffset={8}
        onMouseEnter={handleMouseEnter}
        onMouseLeave={handleMouseLeave}
      >
        <div className="space-y-2">
          <div className="border-b pb-2">
            <h4 className="text-sm font-semibold">{range}</h4>
            <p className="mt-1 text-xs text-muted-foreground">
              {bucketSummary(parts)}
            </p>
          </div>
          {total === 0 ? (
            <p className="text-xs text-muted-foreground">
              No check ran in this interval, so Temps can&apos;t say whether the
              site was up — e.g. the Temps server was down or the deployment was
              paused.
            </p>
          ) : (
            <dl className="space-y-1.5">
              {CHECK_TONES.map((tone) => {
                const part = parts.find((candidate) => candidate.tone === tone)
                return (
                  <div
                    key={tone}
                    className={`flex items-center justify-between text-xs ${part ? '' : 'text-muted-foreground'}`}
                  >
                    <dt className="flex items-center gap-2 text-muted-foreground">
                      <span
                        aria-hidden="true"
                        className={`h-2.5 w-2.5 rounded-sm ${BUCKET_TONE_CLASS[tone]}`}
                      />
                      {CHECK_LABEL[tone]}
                    </dt>
                    <dd className="font-medium tabular-nums">
                      {part
                        ? `${part.count} · ${Math.round(part.share * 100)}%`
                        : '0'}
                    </dd>
                  </div>
                )
              })}
              <div className="flex items-center justify-between border-t pt-1.5 text-xs">
                <dt className="text-muted-foreground">Response time</dt>
                <dd className="font-medium tabular-nums">
                  {bucketResponseTime(bucket)}
                </dd>
              </div>
            </dl>
          )}
        </div>
      </PopoverContent>
    </Popover>
  )
}

type QuickFilter = '24hours' | '7days' | '30days' | '90days' | 'custom'

type BucketInterval = '1min' | '5min' | 'hourly' | 'daily'

const INTERVAL_LABELS: Record<BucketInterval, string> = {
  '1min': '1-minute',
  '5min': '5-minute',
  hourly: 'Hourly',
  daily: 'Daily',
}

// Bucket granularity must scale with the time range, otherwise a long window
// either renders thousands of unreadable segments or aggregates silently. Pick
// the resolution from the span (in days) so every range yields a readable number
// of buckets: ~24 for a day, hourly for a week, daily for months.
function intervalForSpan(startDate?: Date, endDate?: Date): BucketInterval {
  if (!startDate || !endDate) return 'hourly'
  const spanMs = endDate.getTime() - startDate.getTime()
  const spanDays = spanMs / (1000 * 60 * 60 * 24)
  if (spanDays <= 2) return 'hourly' // up to 48 hourly buckets
  if (spanDays <= 14) return 'hourly' // up to ~336 thin bars for a week/two
  return 'daily' // 30d / 90d / long custom ranges → one bucket per day
}

/** How often the monitor and its history refresh while the page is open. */
export const MONITOR_REFRESH_MS = 30_000

export function MonitorDetail({ project }: MonitorDetailProps) {
  const { monitorId } = useParams()
  const [activeFilter, setActiveFilter] = useState<QuickFilter>('24hours')
  const [dateRange, setDateRange] = useState<DateRange | undefined>(undefined)
  const [hoveredBucket, setHoveredBucket] = useState<number | null>(null)

  // Refresh moves a preset window ("Last 24 hours") to now.
  const [windowMoves, moveWindow] = useReducer((n: number) => n + 1, 0)
  // Memoize start and end dates to prevent unnecessary refetches
  const { startDate, endDate } = useMemo(() => {
    void windowMoves
    const now = new Date()
    if (activeFilter === 'custom' && dateRange) {
      return {
        startDate: dateRange.from,
        endDate: dateRange.to,
      }
    }

    switch (activeFilter) {
      case '24hours': {
        const twentyFourHoursAgo = new Date(now)
        twentyFourHoursAgo.setHours(twentyFourHoursAgo.getHours() - 24)
        return {
          startDate: twentyFourHoursAgo,
          endDate: now,
        }
      }
      case '7days': {
        return {
          startDate: subDays(now, 7),
          endDate: now,
        }
      }
      case '30days': {
        return {
          startDate: subDays(now, 30),
          endDate: now,
        }
      }
      case '90days': {
        return {
          startDate: subDays(now, 90),
          endDate: now,
        }
      }
      default: {
        return {
          startDate: subDays(now, 7),
          endDate: now,
        }
      }
    }
  }, [activeFilter, dateRange, windowMoves])

  // Resolution is derived from the selected range — no standalone selector,
  // so there are no invalid (range × granularity) combinations.
  const interval = useMemo(
    () => intervalForSpan(startDate, endDate),
    [startDate, endDate]
  )

  const {
    data: monitor,
    isLoading: isLoadingMonitor,
    error: monitorError,
    refetch: refetchMonitor,
    isFetching: isFetchingMonitor,
  } = useQuery({
    ...getMonitorOptions({
      path: {
        monitor_id: parseInt(monitorId || '0'),
      },
    }),
    enabled: !!monitorId,
    // The Locations card reads each worker's latest answer from the monitor,
    // so it refreshes with the history below instead of going stale.
    refetchInterval: MONITOR_REFRESH_MS,
  })
  const {
    data: currentMonitorStatus,
    isLoading: isLoadingCurrentMonitorStatus,
    error: currentMonitorStatusError,
    refetch: refetchCurrentMonitorStatus,
  } = useWindowQuery({
    ...getCurrentMonitorStatusOptions({
      path: {
        monitor_id: parseInt(monitorId || '0'),
      },
      // Without a range the server answers the last 24 hours up to now, so
      // the latest check is the latest one and not the one at page load.
      query:
        activeFilter === '24hours'
          ? undefined
          : {
              start_time: startDate ? startDate.toISOString() : undefined,
              end_time: endDate ? endDate.toISOString() : undefined,
            },
    }),
    refetchInterval: MONITOR_REFRESH_MS,
  })

  const {
    data: statusData,
    isLoading: isLoadingStatus,
    error: statusError,
    refetch: refetchStatus,
  } = useWindowQuery({
    ...getBucketedStatusOptions({
      path: {
        monitor_id: parseInt(monitorId || '0'),
      },
      query: {
        interval,
        start_time: startDate ? startDate.toISOString() : undefined,
        end_time: endDate ? endDate.toISOString() : undefined,
      },
    }),
    enabled: !!monitorId && !!startDate && !!endDate,
    refetchInterval: MONITOR_REFRESH_MS,
  })
  // Calculate uptime stats from status data (filtered by date range)
  const uptimePercentage = currentMonitorStatus?.uptime_percentage ?? null
  const unknownNote = currentMonitorStatus
    ? unknownTimeNote(currentMonitorStatus)
    : null
  const currentStatus = useMemo(
    () => currentMonitorStatus?.current_status ?? 'unknown',
    [currentMonitorStatus]
  )

  const statusReason = currentMonitorStatus
    ? monitorStatusReason(currentMonitorStatus)
    : null
  const statusNote = currentMonitorStatus
    ? returningNote(currentMonitorStatus)
    : null

  // A failed refresh keeps the loaded page (and the path form); only data
  // that never loaded is replaced by the error.
  if (
    (monitorError && !monitor) ||
    (currentMonitorStatusError && !currentMonitorStatus)
  ) {
    return (
      <div>
        <ErrorAlert
          title="Failed to load monitor"
          description={
            monitorError instanceof Error
              ? monitorError.message
              : 'An unexpected error occurred'
          }
          retry={() => {
            refetchMonitor()
            refetchCurrentMonitorStatus()
          }}
        />
      </div>
    )
  }

  if (isLoadingMonitor || isLoadingCurrentMonitorStatus) {
    return (
      <div className="space-y-6">
        <div className="flex items-center gap-4">
          <Skeleton className="h-10 w-10 rounded-md" />
          <div className="space-y-2">
            <Skeleton className="h-6 w-48" />
            <Skeleton className="h-4 w-32" />
          </div>
        </div>
        <div className="grid gap-4 md:grid-cols-3">
          {Array.from({ length: 3 }).map((_, i) => (
            <Card key={i}>
              <CardHeader>
                <Skeleton className="h-4 w-24" />
              </CardHeader>
              <CardContent>
                <Skeleton className="h-8 w-20" />
              </CardContent>
            </Card>
          ))}
        </div>
      </div>
    )
  }

  if (!monitor) {
    return (
      <div>
        <ErrorAlert
          title="Monitor not found"
          description="The monitor you're looking for doesn't exist."
        />
      </div>
    )
  }

  return (
    <div className="space-y-6">
      {monitorError ? (
        <Callout tone="error" title="Couldn't refresh monitor">
          Showing the last loaded monitor.{' '}
          <Button
            variant="outline"
            size="sm"
            onClick={() => void refetchMonitor()}
            disabled={isFetchingMonitor}
          >
            Retry monitor
          </Button>
        </Callout>
      ) : null}
      {/* Header */}
      <div className="flex items-center justify-between">
        <div className="flex items-center gap-4">
          <Button asChild variant="outline" size="icon">
            <Link
              to={`/projects/${project.slug}/monitors`}
              aria-label="Back to monitors"
            >
              <ArrowLeft className="h-4 w-4" />
            </Link>
          </Button>
          <div>
            <h2 className="text-2xl font-bold tracking-tight">
              {monitor.name}
            </h2>
            <p className="text-muted-foreground">
              Monitor status and performance metrics
            </p>
          </div>
        </div>
        <div className="flex items-center gap-2">
          <RefreshButton
            queryKeys={[
              getMonitorQueryKey({ path: { monitor_id: monitor.id } }),
              queryKeyPrefix(getCurrentMonitorStatusQueryKey, {
                path: { monitor_id: monitor.id },
              }),
              queryKeyPrefix(getBucketedStatusQueryKey, {
                path: { monitor_id: monitor.id },
              }),
            ]}
            onRefresh={moveWindow}
          />
          <Badge variant={monitor.is_active ? 'default' : 'secondary'}>
            {monitor.is_active ? 'Active' : 'Inactive'}
          </Badge>
        </div>
      </div>

      {currentMonitorStatus?.ip_access_block ? (
        <MonitorIpAccessWarning
          block={currentMonitorStatus.ip_access_block}
          monitorId={monitor.id}
          projectSlug={project.slug}
        />
      ) : null}

      {/* Date Range Filter */}
      <div className="flex flex-col sm:flex-row sm:items-center sm:justify-end gap-2">
        <div className="flex items-center gap-2">
          <DateRangePicker
            date={{ from: startDate, to: endDate }}
            onDateChange={(range) => {
              setDateRange(range)
              setActiveFilter('custom')
            }}
          />
        </div>
      </div>

      {/* Stats Cards */}
      <div className="grid gap-4 md:grid-cols-3">
        <Card>
          <CardHeader className="flex flex-row items-center justify-between space-y-0 pb-2">
            <CardTitle className="text-sm font-medium">
              Current status
            </CardTitle>
            <Activity className="h-4 w-4 text-muted-foreground" />
          </CardHeader>
          <CardContent>
            <div className="flex items-center gap-2">
              <div
                className={`h-3 w-3 rounded-full ${
                  currentStatus === 'operational'
                    ? 'bg-green-500'
                    : currentStatus === 'major_outage'
                      ? 'bg-red-500'
                      : currentStatus === 'degraded' ||
                          currentStatus === 'partial_outage'
                        ? 'bg-yellow-500'
                        : 'bg-gray-400'
                }`}
              />
              <p className="min-w-0 text-2xl font-bold">
                {monitorStatusLabel(
                  currentMonitorStatus ?? { current_status: currentStatus }
                )}
                {statusNote ? (
                  <span className="text-base font-normal text-muted-foreground">
                    , {statusNote}
                  </span>
                ) : null}
              </p>
            </div>
            {statusReason && currentStatus !== 'no_address' ? (
              <p className="mt-1 text-sm [overflow-wrap:anywhere]">
                {statusReason}
              </p>
            ) : null}
            {currentMonitorStatus ? (
              <TreatAsHealthy
                monitor={monitor}
                status={currentStatus}
                httpStatus={currentMonitorStatus.last_check_http_status}
              />
            ) : null}
            {currentStatus === 'no_address' && (
              <p className="text-xs text-muted-foreground mt-1">
                Nothing to check: nobody can reach this environment yet.
                {monitor.environment_id ? (
                  <>
                    {' '}
                    <Link
                      className="text-foreground underline"
                      to={reachabilityPath(
                        project.slug,
                        monitor.environment_id
                      )}
                    >
                      Make it reachable
                    </Link>
                  </>
                ) : null}
              </p>
            )}
            <p className="text-xs text-muted-foreground mt-1">
              Last checked{' '}
              {new Date(
                currentMonitorStatus?.last_check_at || monitor.created_at
              ).toLocaleString()}
            </p>
          </CardContent>
        </Card>

        <Card>
          <CardHeader className="flex flex-row items-center justify-between space-y-0 pb-2">
            <CardTitle className="text-sm font-medium">Uptime</CardTitle>
            <TrendingUp className="h-4 w-4 text-muted-foreground" />
          </CardHeader>
          <CardContent>
            {isLoadingStatus ? (
              <Skeleton className="h-8 w-20" />
            ) : (
              <>
                <div className="text-2xl font-bold">
                  {formatUptime(uptimePercentage)}
                </div>
                <p className="text-xs text-muted-foreground mt-1">
                  {startDate && endDate
                    ? `${format(startDate, 'MMM dd')} - ${format(endDate, 'MMM dd')}`
                    : 'Select a date range'}
                  {unknownNote ? ' · of monitored time' : ''}
                </p>
                {unknownNote && (
                  <p className="mt-1 flex items-center gap-1 text-xs text-amber-700 dark:text-amber-400">
                    <AlertCircle className="h-3 w-3 shrink-0" />
                    {unknownNote}
                  </p>
                )}
              </>
            )}
          </CardContent>
        </Card>

        <Card>
          <CardHeader className="flex flex-row items-center justify-between space-y-0 pb-2">
            <CardTitle className="text-sm font-medium">
              Avg response time
            </CardTitle>
            <Clock className="h-4 w-4 text-muted-foreground" />
          </CardHeader>
          <CardContent>
            {isLoadingStatus ? (
              <Skeleton className="h-8 w-20" />
            ) : (
              <>
                <div className="text-2xl font-bold">
                  {formatResponseTime(
                    currentMonitorStatus?.avg_response_time_ms
                  )}
                </div>
                <p className="text-xs text-muted-foreground mt-1">
                  Average over selected period
                </p>
              </>
            )}
          </CardContent>
        </Card>
      </div>

      {/* Status Timeline */}
      <Card>
        <CardHeader className="flex flex-row items-center justify-between">
          <div>
            <CardTitle>Status timeline</CardTitle>
          </div>
          <Badge variant="outline" className="font-normal">
            {INTERVAL_LABELS[interval]} buckets
          </Badge>
        </CardHeader>
        <CardContent>
          {statusError ? (
            <ErrorAlert
              title="Failed to load status data"
              description={
                statusError instanceof Error
                  ? statusError.message
                  : 'An unexpected error occurred'
              }
              retry={() => refetchStatus()}
            />
          ) : isLoadingStatus ? (
            <div className="space-y-4">
              <Skeleton className="h-8 w-full" />
              <Skeleton className="h-8 w-full" />
              <Skeleton className="h-8 w-full" />
            </div>
          ) : statusData?.buckets && statusData.buckets.length > 0 ? (
            <div className="space-y-4">
              {/* Status bar visualization */}
              <div className="flex h-12 gap-1">
                {statusData.buckets.map((bucket, idx) => (
                  <BucketItem
                    key={idx}
                    bucket={bucket}
                    interval={interval}
                    isOpen={hoveredBucket === idx}
                    onOpenChange={(open) => setHoveredBucket(open ? idx : null)}
                  />
                ))}
              </div>

              {/* Legend: what a check found, as each column splits. */}
              <ul className="flex flex-wrap items-center gap-x-4 gap-y-1 text-sm">
                {[...CHECK_TONES, 'unknown' as const].map((tone) => (
                  <li key={tone} className="flex items-center gap-2">
                    <span
                      aria-hidden="true"
                      className={`h-3 w-3 rounded-sm ${BUCKET_TONE_CLASS[tone]}`}
                    />
                    <span>
                      {tone === 'unknown' ? 'Not verified' : CHECK_LABEL[tone]}
                    </span>
                  </li>
                ))}
              </ul>
            </div>
          ) : (
            <div className="flex flex-col items-center justify-center py-8 text-center">
              <AlertCircle className="h-12 w-12 text-muted-foreground mb-4" />
              <p className="text-sm text-muted-foreground">
                No status data available yet. Check back after the monitor has
                been running for a while.
              </p>
            </div>
          )}
        </CardContent>
      </Card>

      <MonitorLocations monitor={monitor} />

      {/* Configuration Details */}
      <Card>
        <CardHeader>
          <CardTitle>Configuration</CardTitle>
          <CardDescription>Monitor settings and details</CardDescription>
        </CardHeader>
        <CardContent>
          <div className="grid gap-4 md:grid-cols-2">
            <div className="space-y-2 md:col-span-2">
              <p className="text-sm font-medium text-muted-foreground">URL</p>
              <p className="text-sm font-mono break-all">
                {monitor.monitor_url}
              </p>
              <MonitorPathForm key={monitor.id} monitor={monitor} />
            </div>
            {monitor.check == null ? (
              <div className="md:col-span-2">
                <MonitorAcceptedStatusesForm
                  key={monitor.id}
                  monitor={monitor}
                />
              </div>
            ) : null}
            <div className="md:col-span-2">
              <MonitorFailureThresholdForm key={monitor.id} monitor={monitor} />
            </div>
            <div className="space-y-2">
              <p className="text-sm font-medium text-muted-foreground">
                Monitor type
              </p>
              <Badge variant="outline">{monitor.monitor_type}</Badge>
            </div>
            <div className="space-y-2">
              <p className="text-sm font-medium text-muted-foreground">
                Check interval
              </p>
              <p className="text-sm">
                {monitor.check_interval_seconds} seconds
              </p>
            </div>
            <div className="space-y-2">
              <p className="text-sm font-medium text-muted-foreground">
                Service ID
              </p>
              <p className="text-sm">{monitor.project_id}</p>
            </div>
            <div className="space-y-2">
              <p className="text-sm font-medium text-muted-foreground">
                Created
              </p>
              <p className="text-sm">
                {new Date(monitor.created_at).toLocaleString()}
              </p>
            </div>
            {monitor.environment_id && (
              <div className="space-y-2">
                <p className="text-sm font-medium text-muted-foreground">
                  Environment ID
                </p>
                <p className="text-sm">{monitor.environment_id}</p>
              </div>
            )}
          </div>
        </CardContent>
      </Card>
    </div>
  )
}
