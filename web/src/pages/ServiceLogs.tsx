// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { DateTimeRange } from '@/components/ui/date-time-range'
import { resolveTimeRange } from '@/lib/time-range-filter'

import {
  getServiceOptions,
  listServiceProjectsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { PageHeader } from '@/components/layout/PageContainer'
import { ServiceHealthBadge } from '@/components/storage/ServiceHealthCard'
import { ServiceLogIngestionCard } from '@/components/storage/ServiceLogIngestionCard'
import { Collapsible, CollapsibleContent } from '@/components/ui/collapsible'
import {
  LogIngestBudgetWarning,
  SERVICE_LOG_SETTINGS_PARAM,
} from '@/components/observability/LogIngestBudgetNotice'
import { ServiceLogo } from '@/components/ui/service-logo'
import { Skeleton } from '@/components/ui/skeleton'
import { TimeAgo } from '@/components/utils/TimeAgo'

import {
  type LogLevel,
  type LogSearchLine,
  useLogHistoryInfinite,
} from '@/hooks/useLogHistory'
import { StalledSearchState } from '@/components/runtime-logs/stalled-search-state'
import { serviceLogAvailability } from '@/lib/service-log-availability'
import { formatSearchedBackTo, logPagingState } from '@/lib/log-search-paging'
import { isVerifiedNotFound } from '@/lib/read-failure'
import { PageState } from '@temps-sdk/ds'
import { useQuery } from '@tanstack/react-query'
import {
  ArrowLeft,
  Database,
  Link2,
  Loader2,
  RefreshCw,
  ScrollText,
  Server,
  Settings2,
} from 'lucide-react'
import type { DateRange } from 'react-day-picker'
import { useCallback, useLayoutEffect, useMemo, useRef, useState } from 'react'
import { Link, useParams, useSearchParams } from 'react-router'
import { useUrlSearchText } from '@temps-sdk/ds'

/** Tailwind classes per normalized level — mirrors the deployment log viewer. */
const LEVEL_CLASS: Record<LogLevel, string> = {
  ERROR: 'text-red-700 dark:text-red-500',
  WARN: 'text-amber-700 dark:text-amber-500',
  INFO: 'text-foreground',
  DEBUG: 'text-muted-foreground',
  TRACE: 'text-muted-foreground',
}

const LEVELS: LogLevel[] = ['ERROR', 'WARN', 'INFO', 'DEBUG', 'TRACE']

/** Lines fetched per page. The viewer tails the newest page on load and walks
    older pages on scroll-to-top, so we deliberately do NOT load everything. */
const PAGE_SIZE = 200

/** Distance (px) from the top that triggers loading the next-older page. */
const LOAD_OLDER_THRESHOLD = 48

// ── Time range ─────────────────────────────────────────────────────────────

type TimePreset = '15m' | '6h' | '1h' | '24h' | '7d' | 'custom'

const PRESETS: { value: TimePreset; label: string }[] = [
  { value: '15m', label: 'Last 15 minutes' },
  { value: '1h', label: 'Last hour' },
  { value: '24h', label: 'Last 24 hours' },
  { value: '7d', label: 'Last 7 days' },
  { value: 'custom', label: 'Custom range…' },
]

const PRESET_MS: Record<Exclude<TimePreset, 'custom'>, number> = {
  '6h': 6 * 60 * 60 * 1000,
  '15m': 15 * 60 * 1000,
  '1h': 60 * 60 * 1000,
  '24h': 24 * 60 * 60 * 1000,
  '7d': 7 * 24 * 60 * 60 * 1000,
}

function presetLabel(preset: TimePreset): string {
  return PRESETS.find((p) => p.value === preset)?.label ?? preset
}

function formatTs(ts: string): string {
  const d = new Date(ts)
  if (Number.isNaN(d.getTime())) return ts
  return d.toISOString().replace('T', ' ').replace('Z', '')
}

/**
 * Persisted, searchable log history for an imported/managed external service
 * (Postgres, MariaDB, Redis, MongoDB, MinIO). Reuses the same log-aggregator
 * search pipeline as application/deployment logs, scoped by
 * `external_service_id` instead of a project. Wears the same header shell as
 * the service detail page so it reads as one app.
 *
 * The log panel tails to the newest lines on load (like a terminal) and lazily
 * pages *older* lines in as the operator scrolls to the top, preserving scroll
 * position across each prepend so the viewport never jumps.
 */
export function ServiceLogs() {
  const { id } = useParams<{ id: string }>()
  const serviceId = id ? parseInt(id, 10) : NaN

  const {
    data: service,
    isLoading: serviceLoading,
    error: serviceError,
  } = useQuery({
    ...getServiceOptions({ path: { id: serviceId } }),
    enabled: !Number.isNaN(serviceId),
  })
  // Only a verified 404 proves the service is gone; the log search is not
  // sent for it, and the page says so instead of waiting on logs that
  // cannot exist.
  const serviceMissing = isVerifiedNotFound(serviceError)

  const {
    data: linkedProjects,
    isLoading: linkedProjectsLoading,
    isError: linkedProjectsFailed,
  } = useQuery({
    ...listServiceProjectsOptions({ path: { id: serviceId } }),
    enabled: !Number.isNaN(serviceId),
  })

  const logAvailability = serviceLogAvailability({
    linksLoading: linkedProjectsLoading,
    linksFailed: linkedProjectsFailed,
    linkedProjectCount: linkedProjects?.length,
  })

  const [text, setText] = useUrlSearchText('q')
  // Log settings are a rarely changed knob, so they stay folded away on this
  // page until asked for. Kept in the URL so a notice can deep-link to them.
  const [searchParams, setSearchParams] = useSearchParams()
  const settingsOpen =
    searchParams.get('settings') === SERVICE_LOG_SETTINGS_PARAM
  const setSettingsOpen = (open: boolean) =>
    setSearchParams(
      (prev) => {
        const next = new URLSearchParams(prev)
        if (open) next.set('settings', SERVICE_LOG_SETTINGS_PARAM)
        else next.delete('settings')
        return next
      },
      { replace: true }
    )
  const [activeLevels, setActiveLevels] = useState<LogLevel[]>([])
  // Bumped by Refresh to collapse back to a single newest page and re-tail.
  const [refreshKey, setRefreshKey] = useState(0)
  const [rangeAnchor, setRangeAnchor] = useState(Date.now)

  // ── Date/time range filter ───────────────────────────────────────────
  const [preset, setPreset] = useState<TimePreset>('24h')
  const [customRange, setCustomRange] = useState<DateRange | undefined>(
    undefined
  )

  // Derive startTime / endTime from the active preset or custom range.
  // Memoized so the values are stable across renders (page identity must not
  // shift while the user is reading; only a filter change resets it).
  const { startTime, endTime } = useMemo(() => {
    if (preset !== 'custom') {
      const ms = PRESET_MS[preset]
      return {
        startTime: new Date(rangeAnchor - ms).toISOString(),
        endTime: undefined,
      }
    }
    return {
      startTime: customRange?.from?.toISOString(),
      endTime: customRange?.to?.toISOString(),
    }
  }, [preset, customRange, rangeAnchor])

  // When switching away from custom, reset the custom range so the DateRangePicker
  // comes up clean if the user switches back.
  function handlePresetChange(next: TimePreset) {
    if (next !== 'custom') setCustomRange(undefined)
    setPreset(next)
    setRangeAnchor(Date.now())
    // A time-range change should re-tail to the newest lines.
    setRefreshKey((k) => k + 1)
  }

  const levels = activeLevels.length ? activeLevels : undefined
  const trimmedText = text.trim() || undefined

  const {
    data,
    isLoading,
    isFetching,
    isFetchingNextPage,
    hasNextPage,
    fetchNextPage,
    error,
    isFetchNextPageError,
  } = useLogHistoryInfinite(
    {
      // projectId is ignored server-side when externalServiceId is set.
      projectId: 0,
      externalServiceId: serviceId,
      startTime,
      endTime,
      levels,
      text: trimmedText,
      pageSize: PAGE_SIZE,
      refreshKey,
    },
    !Number.isNaN(serviceId) &&
      !serviceMissing &&
      startTime !== undefined &&
      logAvailability === 'available'
  )

  // Pages come newest-first (page 0 = newest). Reverse so the oldest loaded
  // page sits at the top and the newest line lands at the bottom of the rope.
  const lines: LogSearchLine[] = useMemo(() => {
    const pages = data?.pages ?? []
    return [...pages].reverse().flatMap((p) => p.lines)
  }, [data])

  // The latest (oldest) page decides what the paging UI says: an empty page
  // that stopped on the server's search budget still has a cursor, and is
  // neither "no logs" nor "the beginning of the range".
  const paging = logPagingState(data?.pages[data.pages.length - 1])
  // A failed "load older" keeps what is already loaded and offers a retry in
  // place; only a failed first page replaces the panel with the error.
  const olderError =
    isFetchNextPageError && error ? (error as Error).message : undefined

  const svc = service?.service

  // ── Scroll management: tail-on-load + preserve-position-on-prepend ──────
  const scrollRef = useRef<HTMLDivElement | null>(null)
  // How many pages were rendered last commit — lets us distinguish the first
  // page (0→1, tail to bottom) from an older-page prepend (N→N+1, restore).
  const renderedPagesRef = useRef(0)
  // scrollHeight + scrollTop captured just before a fetchNextPage() so we can
  // re-anchor the viewport exactly after older lines prepend at the top.
  const pendingRestore = useRef<{ height: number; top: number } | null>(null)

  const pageCount = data?.pages.length ?? 0

  // A fresh query (filters changed or Refresh pressed) must re-tail from the
  // bottom. Reset the page counter whenever the query identity changes; this
  // effect is declared first so it runs before the scroll effect below.
  const querySig = `${serviceId}|${trimmedText ?? ''}|${
    levels?.join(',') ?? ''
  }|${refreshKey}`
  useLayoutEffect(() => {
    renderedPagesRef.current = 0
    pendingRestore.current = null
  }, [querySig])

  useLayoutEffect(() => {
    const el = scrollRef.current
    if (!el) return
    const prev = renderedPagesRef.current
    if (pageCount > prev) {
      if (prev === 0) {
        // First page of a fresh query → tail to the newest line.
        el.scrollTop = el.scrollHeight
      } else if (pendingRestore.current) {
        // Older page prepended → re-anchor the viewport on the line the user
        // was reading. New content added above shifts everything down by the
        // scrollHeight delta; offset scrollTop by exactly that to hold still.
        // (overflow-anchor:none on the container disables the browser's own
        // anchoring so this manual math is the sole authority.)
        const { height, top } = pendingRestore.current
        el.scrollTop = top + (el.scrollHeight - height)
        pendingRestore.current = null
      }
      renderedPagesRef.current = pageCount
    }
  }, [pageCount])

  const loadOlder = useCallback(() => {
    if (!hasNextPage || isFetchingNextPage) return
    const el = scrollRef.current
    // Snapshot height+top so the prepend effect can restore the anchor.
    if (el) {
      pendingRestore.current = { height: el.scrollHeight, top: el.scrollTop }
    }
    void fetchNextPage()
  }, [hasNextPage, isFetchingNextPage, fetchNextPage])

  const handleScroll = useCallback(() => {
    const el = scrollRef.current
    if (!el) return
    // A stalled walk (empty page on the search budget) waits for "Keep
    // searching" rather than scanning the rest of the range unattended.
    // A failed continuation waits for Retry instead of re-firing on scroll.
    if (
      el.scrollTop <= LOAD_OLDER_THRESHOLD &&
      !paging.stalled &&
      !olderError
    ) {
      loadOlder()
    }
  }, [loadOlder, paging.stalled, olderError])

  function toggleLevel(level: LogLevel) {
    setActiveLevels((prev) =>
      prev.includes(level) ? prev.filter((l) => l !== level) : [...prev, level]
    )
  }

  // Refresh spins only for a full reload, not for background older-page loads.
  const refreshing = isFetching && !isFetchingNextPage

  // Human-readable summary of the active time window.
  const rangeLabel =
    preset !== 'custom'
      ? presetLabel(preset)
      : customRange?.from && customRange?.to
        ? `${customRange.from.toLocaleDateString()} – ${customRange.to.toLocaleDateString()}`
        : customRange?.from
          ? `From ${customRange.from.toLocaleDateString()}`
          : 'Custom range'

  if (serviceMissing) {
    return (
      <PageState
        variant="empty"
        icon={ScrollText}
        title="Service not found"
        description={`No storage service has ID ${id ?? ''}, so there are no logs to show. It may have been deleted.`}
        action={
          <Button asChild>
            <Link to="/storage">All storage services</Link>
          </Button>
        }
      />
    )
  }

  return (
    <div className="flex-1 overflow-auto">
      <div className="p-4 space-y-6 md:p-6">
        {/* Header — mirrors ServiceDetail so the Logs view reads as one app. */}
        <div className="flex items-start gap-3">
          <Button asChild variant="ghost" size="icon">
            <Link to={`/storage/${id}`} aria-label="Back to service">
              <ArrowLeft className="h-4 w-4" />
            </Link>
          </Button>
          {svc ? (
            <ServiceLogo service={svc.service_type} className="h-8 w-8" />
          ) : (
            <ScrollText className="h-8 w-8 text-muted-foreground" />
          )}
          <PageHeader
            className="min-w-0 flex-1"
            title={svc?.name ?? id}
            verdict={
              <>
                {svc ? (
                  <>
                    <Badge
                      variant={
                        svc.status === 'running'
                          ? 'default'
                          : svc.status === 'stopped'
                            ? 'secondary'
                            : 'outline'
                      }
                      className="capitalize"
                    >
                      {svc.status}
                    </Badge>
                    {svc.status === 'running' ? (
                      <ServiceHealthBadge serviceId={serviceId} />
                    ) : null}
                    <Badge variant="outline" className="gap-1.5">
                      <ServiceLogo
                        service={svc.service_type}
                        className="h-3 w-3"
                      />
                      {svc.service_type}
                    </Badge>
                  </>
                ) : null}
                <Badge variant="outline" className="gap-1.5">
                  <ScrollText className="h-3 w-3" />
                  Logs
                </Badge>
              </>
            }
            description={
              svc ? (
                <>
                  Created <TimeAgo date={svc.created_at} />
                </>
              ) : undefined
            }
            actions={
              /* Same action row as the detail page; Monitoring/Browse data
                 link back out, and Refresh replaces the kebab for this view. */
              <>
                {svc?.status === 'running' ? (
                  <Link to={`/storage/${id}/monitoring`}>
                    <Button variant="outline" size="sm" className="gap-2">
                      <Server className="h-4 w-4" />
                      <span className="max-sm:sr-only">Monitoring</span>
                    </Button>
                  </Link>
                ) : null}
                <Link to={`/storage/${id}/browse`}>
                  <Button variant="outline" size="sm" className="gap-2">
                    <Database className="h-4 w-4" />
                    <span className="max-sm:sr-only">Browse data</span>
                  </Button>
                </Link>
                <Button
                  variant={settingsOpen ? 'secondary' : 'outline'}
                  size="sm"
                  className="gap-2"
                  aria-expanded={settingsOpen}
                  aria-controls="service-log-settings"
                  onClick={() => setSettingsOpen(!settingsOpen)}
                >
                  <Settings2 className="h-4 w-4" />
                  <span className="max-sm:sr-only">Log settings</span>
                </Button>
                <Button
                  variant="outline"
                  size="sm"
                  className="gap-2"
                  onClick={() => {
                    setRangeAnchor(Date.now())
                    setRefreshKey((k) => k + 1)
                  }}
                  disabled={refreshing}
                >
                  <RefreshCw
                    className={`h-4 w-4 ${refreshing ? 'animate-spin' : ''}`}
                  />
                  <span className="max-sm:sr-only">Refresh</span>
                </Button>
              </>
            }
          />
        </div>

        <Collapsible open={settingsOpen} onOpenChange={setSettingsOpen}>
          <CollapsibleContent id="service-log-settings">
            <ServiceLogIngestionCard serviceId={serviceId} />
          </CollapsibleContent>
        </Collapsible>

        <LogIngestBudgetWarning scope={{ externalServiceId: serviceId }} />

        {/* Filter bar */}
        <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:flex-wrap">
          <Input
            placeholder="Filter logs (text search)…"
            value={text}
            onChange={(e) => setText(e.target.value)}
            className="w-full sm:w-[320px]"
          />

          <DateTimeRange
            value={
              preset === 'custom' && customRange?.from && customRange.to
                ? {
                    from: customRange.from.toISOString(),
                    to: customRange.to.toISOString(),
                    preset: 'custom',
                  }
                : resolveTimeRange(preset, rangeAnchor)
            }
            maxRangeDays={365}
            onChange={(next) => {
              if (next.preset === 'custom') {
                setCustomRange({
                  from: new Date(next.from),
                  to: new Date(next.to),
                })
                setPreset('custom')
                setRefreshKey((k) => k + 1)
              } else
                handlePresetChange(next.preset === '1d' ? '24h' : next.preset)
            }}
          />

          <div className="flex flex-wrap gap-1">
            {LEVELS.map((level) => (
              <Badge
                key={level}
                variant={activeLevels.includes(level) ? 'default' : 'outline'}
                className="cursor-pointer select-none"
                onClick={() => toggleLevel(level)}
              >
                {level}
              </Badge>
            ))}
          </div>
          <span className="text-xs text-muted-foreground sm:ml-auto">
            {rangeLabel} · {lines.length} line{lines.length === 1 ? '' : 's'}
            {hasNextPage ? '+' : ''}
            {paging.partial && (
              <span title="The server stops each search after a time limit. The count is a lower bound; loading older logs continues from here.">
                {' '}
                · searched back to{' '}
                {paging.searchedBackTo
                  ? formatSearchedBackTo(paging.searchedBackTo)
                  : 'part of the range'}{' '}
                so far
              </span>
            )}
          </span>
        </div>

        {/* Log panel — bounded height + its own scrollbar. Tails to the newest
            line on load; scrolling to the top lazily pages in older lines. */}
        {logAvailability === 'needs-project' ? (
          <div className="rounded-md border border-dashed p-8 text-center">
            <Link2 className="mx-auto h-6 w-6 text-muted-foreground" />
            <p className="mt-3 text-sm font-medium">
              Link this database to a service to view logs
            </p>
            <p className="mx-auto mt-1 max-w-md text-sm text-muted-foreground">
              These logs inherit the access controls of the services linked to
              this database. Link at least one service before searching or
              retaining its logs.
            </p>
            <Button asChild variant="outline" size="sm" className="mt-4">
              <Link to={`/storage/${id}`} state={{ openLinkedProjects: true }}>
                <Link2 className="mr-2 h-4 w-4" />
                Link a service
              </Link>
            </Button>
          </div>
        ) : logAvailability === 'checking' ? (
          <div className="space-y-2">
            {Array.from({ length: 6 }).map((_, i) => (
              <Skeleton key={i} className="h-5 w-full" />
            ))}
          </div>
        ) : preset === 'custom' && !customRange?.from ? (
          <div className="rounded-md border border-dashed p-8 text-center text-sm text-muted-foreground">
            Select a start date above to load logs for a custom time range.
          </div>
        ) : error && !isFetchNextPageError ? (
          <div className="rounded-md border border-destructive/40 bg-destructive/5 p-4 text-sm text-destructive">
            Failed to load logs: {(error as Error).message}
          </div>
        ) : isLoading || serviceLoading ? (
          <div className="space-y-2">
            {Array.from({ length: 12 }).map((_, i) => (
              <Skeleton key={i} className="h-5 w-full" />
            ))}
          </div>
        ) : lines.length === 0 && hasNextPage ? (
          <div className="rounded-md border border-dashed">
            <StalledSearchState
              searchedBackTo={paging.searchedBackTo}
              loading={isFetchingNextPage}
              error={olderError}
              onKeepSearching={loadOlder}
            />
          </div>
        ) : lines.length === 0 ? (
          <div className="rounded-md border border-dashed p-8 text-center text-sm text-muted-foreground">
            No logs found for {rangeLabel.toLowerCase()}. Logs appear here once
            the service container emits output.
          </div>
        ) : (
          <div className="rounded-md border bg-muted/30">
            <div
              tabIndex={0}
              ref={scrollRef}
              onScroll={handleScroll}
              className="max-h-[calc(100vh-19rem)] overflow-auto [overflow-anchor:none]"
            >
              {/* Top affordance for the "load older" walk. */}
              {olderError && !isFetchingNextPage ? (
                <div className="flex flex-wrap items-center justify-center gap-x-2 py-1 text-xs text-destructive">
                  {olderError}
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 text-xs"
                    onClick={loadOlder}
                  >
                    Retry
                  </Button>
                </div>
              ) : isFetchingNextPage ? (
                <div className="flex items-center justify-center gap-2 py-2 text-xs text-muted-foreground">
                  <Loader2 className="h-3 w-3 animate-spin" />
                  Loading older logs…
                </div>
              ) : hasNextPage && paging.stalled ? (
                <div className="flex flex-wrap items-center justify-center gap-x-2 py-1 text-xs text-muted-foreground">
                  No older matches yet
                  {paging.searchedBackTo
                    ? ` (searched back to ${formatSearchedBackTo(paging.searchedBackTo)})`
                    : ''}
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 text-xs"
                    onClick={loadOlder}
                  >
                    Keep searching
                  </Button>
                </div>
              ) : hasNextPage ? (
                <div className="flex justify-center py-1">
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 text-xs text-muted-foreground"
                    onClick={loadOlder}
                  >
                    Load older
                  </Button>
                </div>
              ) : (
                <div className="py-1.5 text-center text-xs text-muted-foreground">
                  Beginning of {rangeLabel.toLowerCase()}
                </div>
              )}
              <pre className="min-w-full px-3 pb-3 font-mono text-xs leading-relaxed">
                {lines.map((line, i) => (
                  <div
                    key={`${line.container_id ?? ''}-${line.line_id}-${i}`}
                    className="flex gap-3 border-b border-border/40 py-0.5 last:border-0"
                  >
                    <span className="shrink-0 text-muted-foreground">
                      {formatTs(line.timestamp)}
                    </span>
                    <span
                      className={`shrink-0 w-12 ${LEVEL_CLASS[line.level]}`}
                    >
                      {line.level}
                    </span>
                    <span
                      className={`whitespace-pre-wrap break-all ${LEVEL_CLASS[line.level]}`}
                    >
                      {line.message}
                    </span>
                  </div>
                ))}
              </pre>
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
