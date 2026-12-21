// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@/components/layout/PageContainer'
import {
  LogAttributeFilter,
  type LogAttributePredicate,
} from '@/components/logs/LogAttributeFilter'
import type { LogAttributeOperator, LogAttributeType } from '@/api/client'
import { Callout } from '@temps-sdk/ds'
import { workloadFilter } from '@/lib/log-workload-filter'
import { readFailureServerDetail } from '@/lib/read-failure'
import { resolveTimeRange } from '@/lib/time-range-filter'
import { TimeRangeFilter } from '@/components/ui/time-range-filter'

import { LogRecord, LogSeverity, ProjectResponse } from '@/api/client'
import { queryLogsOptions } from '@/api/client/@tanstack/react-query.gen'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { EmptyState } from '@/components/ui/empty-state'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { useAssistantPageContext } from '@/components/ai/AiAssistantContext'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { useDebounce } from '@/hooks/useDebounce'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useQuery } from '@tanstack/react-query'
import { format } from 'date-fns'
import {
  ChevronLeft,
  ChevronRight,
  Network,
  RefreshCw,
  ScrollText,
  Search,
  X,
} from 'lucide-react'
import { useContext, useEffect, useMemo, useState } from 'react'
import { useNavigate, useSearchParams } from 'react-router'
import { useUrlSearchText, useUrlState } from '@temps-sdk/ds'
import { LogsEmptyState } from '@/components/observability/LogsEmptyState'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { ProjectEnvironmentContext } from '@/components/project-frame/project-environment-context'
import { selectsEveryEnvironment } from '@/lib/project-environment-selection'

interface LogsListProps {
  project: ProjectResponse
}

type TimeRange = string

const PAGE_SIZE = 50
const ALL = '__all__'
const SEVERITIES: LogSeverity[] = [
  'TRACE',
  'DEBUG',
  'INFO',
  'WARN',
  'ERROR',
  'FATAL',
]

// Severity → badge. ERROR/FATAL are loud, WARN amber, INFO neutral, DEBUG/TRACE muted.
function severityBadge(severity: LogSeverity, text?: string) {
  const label = text || severity
  switch (severity) {
    case 'FATAL':
    case 'ERROR':
      return <Badge variant="destructive">{label}</Badge>
    case 'WARN':
      return <Badge variant="warning">{label}</Badge>
    case 'INFO':
      return <Badge variant="secondary">{label}</Badge>
    default:
      return (
        <Badge variant="outline" className="text-muted-foreground">
          {label}
        </Badge>
      )
  }
}

export default function LogsList({ project }: LogsListProps) {
  const navigate = useNavigate()
  const urlState = useUrlState<
    | 'range'
    | 'severity'
    | 'service'
    | 'q'
    | 'trace'
    | 'attribute_key'
    | 'attribute_value'
    | 'attribute_type'
    | 'attribute_op'
    | 'workload_kind'
    | 'workload_id'
  >()
  const { state, patch } = urlState
  // The project bar picks the environment (and owns `?env=`).
  const [environmentId, setEnvironmentId] = useEnvironmentFilter()
  const environmentBar = useContext(ProjectEnvironmentContext)
  const [searchParams] = useSearchParams()
  const { setBreadcrumbs } = useBreadcrumbs()
  usePageTitle(`Logs - ${project.name}`)

  // Every filter lives in the URL (replace, not push) so reload, back/forward
  // and shared links keep it. Text boxes keep what was typed locally and mirror
  // it to the URL, so a re-render can never drop a keystroke.
  const timeRange = state.range || '24h'
  const setTimeRange = (value: TimeRange) =>
    patch({ range: value === '24h' ? undefined : value })
  const severity = state.severity || ALL
  const setSeverity = (value: string) =>
    patch({ severity: value === ALL ? undefined : value })
  const [service, setService] = useUrlSearchText('service', { urlState })
  const [search, setSearch] = useUrlSearchText('q', { urlState })
  // Trace correlation: when arriving from a trace, `?trace=<id>` pins the filter.
  const traceId = state.trace || ''
  // A workload's recorded connections (the recording card links here):
  // read by the columns only the platform fills, never by an attribute.
  const workload = useMemo(
    () => workloadFilter(state.workload_kind, state.workload_id),
    [state.workload_kind, state.workload_id]
  )
  // A pinned workload or trace is narrower than an environment (a sandbox
  // has none, and a trace link names no environment), so it lifts the
  // environment filter.
  const pinned = !!workload || !!traceId
  const logsEnvironmentId = pinned ? undefined : environmentId
  // The bar resolves an environment's slug (`?env=staging`) only once the
  // environment list has loaded; querying before then would list every
  // environment under a URL that names one, so the list waits (and says so
  // if the list cannot load). "All environments" needs no lookup, so it
  // never waits on the list, nor fails with it; but a remembered "all" the
  // bar falls back to while it cannot resolve the URL's slug is not one.
  const needsEnvironmentList =
    !pinned &&
    !(
      environmentBar &&
      selectsEveryEnvironment(environmentBar.selection, searchParams)
    )
  const environmentPending = needsEnvironmentList && !!environmentBar?.isPending
  const environmentFailed =
    needsEnvironmentList && !environmentPending && !!environmentBar?.isError
  const environmentReady = !environmentPending && !environmentFailed
  const attributeFilter = useMemo<LogAttributePredicate | undefined>(() => {
    return state.attribute_key
      ? {
          key: state.attribute_key,
          value: state.attribute_value ?? '',
          type: state.attribute_type as LogAttributeType | undefined,
          operator: (state.attribute_op ?? 'eq') as LogAttributeOperator,
        }
      : undefined
  }, [
    state.attribute_key,
    state.attribute_value,
    state.attribute_type,
    state.attribute_op,
  ])
  const setAttributeFilter = (value: LogAttributePredicate | undefined) =>
    patch({
      attribute_key: value?.key,
      attribute_value: value?.value,
      attribute_type: value?.type,
      attribute_op: value?.operator,
    })
  const [page, setPage] = useState(1)
  const [queryClock, setQueryClock] = useState(Date.now)
  const [expanded, setExpanded] = useState<Set<number>>(new Set())

  const debouncedService = useDebounce(service, 300)
  const debouncedSearch = useDebounce(search, 300)

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Projects', href: '/projects' },
      { label: project.name, href: `/projects/${project.slug}` },
      { label: 'Logs' },
    ])
  }, [project.name, project.slug, setBreadcrumbs])

  // Reset to first page when any filter changes.
  useEffect(() => {
    // Query pagination is local UI state and must reset when the debounced
    // filter values become active.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setPage(1)
    setExpanded(new Set())
  }, [
    timeRange,
    severity,
    debouncedService,
    debouncedSearch,
    traceId,
    attributeFilter,
    workload,
    logsEnvironmentId,
  ])

  const { startTime, endTime } = useMemo(() => {
    const range = resolveTimeRange(timeRange, queryClock)
    return { startTime: range.from, endTime: range.to }
  }, [timeRange, queryClock])

  const { data, isLoading, isFetching, refetch, isError, error } = useQuery({
    ...queryLogsOptions({
      query: {
        project_id: project.id,
        environment_id: logsEnvironmentId,
        attribute_key: attributeFilter?.key,
        attribute_value: attributeFilter?.value,
        attribute_type: attributeFilter?.type,
        attribute_op: attributeFilter?.operator,
        severity: severity !== ALL ? severity : undefined,
        service_name: debouncedService || undefined,
        search: debouncedSearch || undefined,
        trace_id: traceId || undefined,
        workload_kind: workload?.kind,
        workload_id: workload?.id,
        // When pinned to a trace, ignore the time window — a trace's logs may
        // predate the selected range, and the trace_id is already specific.
        start_time: traceId ? undefined : startTime,
        end_time: traceId ? undefined : endTime,
        limit: PAGE_SIZE,
        offset: (page - 1) * PAGE_SIZE,
      },
    }),
    enabled: environmentReady,
  })

  const logs: LogRecord[] = data?.data ?? []
  const hasMore = logs.length === PAGE_SIZE
  const hasFilters =
    severity !== ALL || !!service || !!search || !!attributeFilter || !!workload

  // A later page that came back empty (the previous one ended the logs exactly) steps back one page.
  const emptyLaterPage =
    page > 1 && !isLoading && !isFetching && !isError && logs.length === 0
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect
    if (emptyLaterPage) setPage((p) => Math.max(1, p - 1))
  }, [emptyLaterPage])

  // An empty environment asks whether the same filters find logs in the
  // rest of the project (other environments, or logs with none) before
  // blaming the filters or showing setup.
  const probeOtherEnvironments =
    environmentReady &&
    logsEnvironmentId !== undefined &&
    page === 1 &&
    !isLoading &&
    !isError &&
    logs.length === 0
  const projectProbe = useQuery({
    ...queryLogsOptions({
      query: {
        project_id: project.id,
        attribute_key: attributeFilter?.key,
        attribute_value: attributeFilter?.value,
        attribute_type: attributeFilter?.type,
        attribute_op: attributeFilter?.operator,
        severity: severity !== ALL ? severity : undefined,
        service_name: debouncedService || undefined,
        search: debouncedSearch || undefined,
        start_time: startTime,
        end_time: endTime,
        limit: 1,
        offset: 0,
      },
    }),
    enabled: probeOtherEnvironments,
  })
  const environmentName = environmentBar?.environments.find(
    (env) => env.id === logsEnvironmentId
  )?.name

  // Tell the assistant the user is exploring logs (+ active filters).
  const assistantContext = useMemo(() => {
    const filters = [
      traceId && `trace ${traceId}`,
      workload &&
        `outbound connections recorded for ${workload.kind} ${workload.id}`,
      severity !== ALL && `severity ${severity}`,
      service && `service "${service}"`,
      search && `search "${search}"`,
    ].filter(Boolean)
    // Until the bar resolves the URL's environment no logs are shown; the
    // page must not claim every environment meanwhile.
    const environment = environmentPending
      ? 'Environment: the selected environment is still loading; no logs are shown yet.'
      : environmentFailed
        ? 'Environment: the selected environment could not be loaded; no logs are shown.'
        : logsEnvironmentId === undefined
          ? 'Environment: all environments.'
          : `Environment: "${environmentName ?? 'unknown'}" (environment id: ${logsEnvironmentId}).`
    return [
      'The user is in the OpenTelemetry Logs explorer in the Temps console.',
      `Service: "${project.name}" (project slug: ${project.slug}, project id: ${project.id}).`,
      environment,
      `Time range: ${timeRange}.${filters.length ? ` Active filters: ${filters.join(', ')}.` : ''}`,
      'Fetch logs with the temps CLI: `telemetry-logs query_logs --environment_id/--severity/--service_name/--search/--trace_id`.',
    ].join('\n')
  }, [
    project,
    timeRange,
    severity,
    service,
    search,
    traceId,
    workload,
    logsEnvironmentId,
    environmentName,
    environmentPending,
    environmentFailed,
  ])
  useAssistantPageContext(assistantContext, 'these logs')

  const toggleExpand = (i: number) => {
    setExpanded((prev) => {
      const next = new Set(prev)
      if (next.has(i)) next.delete(i)
      else next.add(i)
      return next
    })
  }

  const clearTrace = () => {
    patch({ trace: undefined })
  }

  return (
    <div className="space-y-4">
      <PageHeader
        title="Telemetry logs"
        description="Structured application logs from OpenTelemetry and Sentry SDKs."
        actions={
          <Button
            aria-label="Refresh"
            variant="ghost"
            size="icon"
            onClick={() => {
              setQueryClock(Date.now())
              setPage(1)
              // Absolute windows and trace filters keep the same query key.
              if (traceId || timeRange.startsWith('custom:')) void refetch()
              // So does the project-wide check of an empty environment over
              // an absolute window: refresh it too, or a log that arrived
              // elsewhere still reads as "no logs yet" with setup steps.
              if (probeOtherEnvironments && timeRange.startsWith('custom:'))
                void projectProbe.refetch()
            }}
            disabled={isFetching}
          >
            <RefreshCw
              className={`h-4 w-4 ${isFetching ? 'animate-spin' : ''}`}
            />
          </Button>
        }
      />

      {/* Trace-correlation banner */}
      {traceId && (
        <div className="flex items-center gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm">
          <Network className="h-4 w-4 shrink-0 text-muted-foreground" />
          <span>
            Showing logs for trace{' '}
            <code className="font-mono text-xs">{traceId.slice(0, 24)}…</code>
          </span>
          <Button
            variant="ghost"
            size="sm"
            className="ml-auto h-7"
            onClick={() => navigate(`../traces/${traceId}`)}
          >
            View trace
          </Button>
          <Button
            aria-label="Clear trace filter"
            variant="ghost"
            size="icon"
            className="h-7 w-7"
            onClick={clearTrace}
          >
            <X className="h-3.5 w-3.5" />
          </Button>
        </div>
      )}

      {workload && (
        <div className="flex items-center gap-2 rounded-md border bg-muted/40 px-3 py-2 text-sm">
          <Network className="h-4 w-4 shrink-0 text-muted-foreground" />
          <span className="[overflow-wrap:anywhere]">
            Showing outbound connections recorded for {workload.kind}{' '}
            <code className="font-mono text-xs">{workload.id}</code>
          </span>
          <Button
            aria-label="Clear workload filter"
            variant="ghost"
            size="icon"
            className="ml-auto h-7 w-7"
            onClick={() =>
              patch({ workload_kind: undefined, workload_id: undefined })
            }
          >
            <X className="h-3.5 w-3.5" />
          </Button>
        </div>
      )}

      {/* Filters */}
      <Card>
        <CardContent className="p-3">
          <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap">
            <TimeRangeFilter
              value={timeRange}
              onChange={(value) => {
                setQueryClock(Date.now())
                setTimeRange(value)
              }}
              disabled={!!traceId}
            />

            <Select value={severity} onValueChange={setSeverity}>
              <SelectTrigger
                aria-label="Severity"
                className="w-full sm:w-[150px]"
              >
                <SelectValue placeholder="Severity" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL}>All severities</SelectItem>
                {SEVERITIES.map((s) => (
                  <SelectItem key={s} value={s}>
                    {s}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>

            <Input
              placeholder="Service name…"
              value={service}
              onChange={(e) => setService(e.target.value)}
              className="h-9 w-full sm:w-[180px]"
            />

            <div className="relative flex-1 min-w-0 sm:min-w-[220px]">
              <Search className="absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                placeholder="Search log message…"
                value={search}
                onChange={(e) => setSearch(e.target.value)}
                className="h-9 pl-8"
              />
            </div>
          </div>
          <LogAttributeFilter
            key={JSON.stringify(attributeFilter)}
            value={attributeFilter}
            onApply={setAttributeFilter}
            pending={isFetching}
          />
        </CardContent>
      </Card>

      {/* List */}
      {environmentFailed ? (
        <Callout tone="error" title="Could not load environments">
          The logs are filtered by the environment picked above.
          <div className="flex flex-wrap gap-2">
            <Button variant="outline" onClick={() => environmentBar?.retry()}>
              Retry
            </Button>
            <Button
              variant="outline"
              onClick={() => setEnvironmentId(undefined)}
            >
              All environments
            </Button>
          </div>
        </Callout>
      ) : isError ? (
        <Callout tone="error" title="Could not load logs">
          {readFailureServerDetail(error) ??
            'Retry the request or adjust the attribute filter.'}
          <Button variant="outline" onClick={() => void refetch()}>
            Retry
          </Button>
        </Callout>
      ) : environmentPending || isLoading ? (
        <div className="space-y-2">
          {Array.from({ length: 10 }).map((_, i) => (
            <Skeleton key={i} className="h-10 w-full" />
          ))}
        </div>
      ) : logs.length === 0 ? (
        page > 1 || (probeOtherEnvironments && projectProbe.isLoading) ? (
          <div className="space-y-2">
            {Array.from({ length: 10 }).map((_, i) => (
              <Skeleton key={i} className="h-10 w-full" />
            ))}
          </div>
        ) : probeOtherEnvironments && projectProbe.isError ? (
          <Callout tone="error" title="Could not check other environments">
            {readFailureServerDetail(projectProbe.error) ??
              `No logs in ${environmentName ?? 'this environment'} for this time range.`}
            <Button
              variant="outline"
              onClick={() => void projectProbe.refetch()}
            >
              Retry
            </Button>
          </Callout>
        ) : probeOtherEnvironments &&
          (projectProbe.data?.data.length ?? 0) > 0 ? (
          <EmptyState
            size="compact"
            icon={ScrollText}
            title={`No logs in ${environmentName ?? 'this environment'}`}
            description={
              hasFilters
                ? 'Logs matching these filters are in other environments or have none.'
                : 'Logs in this time range are in other environments or have none.'
            }
            action={
              <Button
                size="sm"
                variant="outline"
                onClick={() => setEnvironmentId(undefined)}
              >
                All environments
              </Button>
            }
          />
        ) : hasFilters || traceId ? (
          <EmptyState
            icon={ScrollText}
            title="No logs found"
            description="Try adjusting your filters or time range."
          />
        ) : (
          <LogsEmptyState project={project} />
        )
      ) : (
        <>
          <div className="overflow-hidden rounded-md border font-mono text-xs">
            {logs.map((log, i) => {
              const isOpen = expanded.has(i)
              return (
                <div key={i} className="border-b last:border-b-0">
                  <button
                    type="button"
                    onClick={() => toggleExpand(i)}
                    className="flex w-full flex-wrap items-start gap-x-3 gap-y-1 px-3 py-1.5 text-left hover:bg-muted/50"
                  >
                    <span className="shrink-0 text-muted-foreground tabular-nums">
                      {format(new Date(log.timestamp), 'MMM d HH:mm:ss.SSS')}
                    </span>
                    <span className="shrink-0">
                      {severityBadge(log.severity, log.severity_text)}
                    </span>
                    <span className="shrink-0 max-w-[140px] truncate text-muted-foreground">
                      {log.resource?.service_name || '—'}
                    </span>
                    <span className="min-w-0 flex-1 basis-full truncate text-foreground sm:basis-0">
                      {log.body}
                    </span>
                    {log.trace_id && (
                      <Network className="h-3.5 w-3.5 shrink-0 text-muted-foreground" />
                    )}
                  </button>

                  {isOpen && (
                    <div className="space-y-2 bg-muted/30 px-3 py-2">
                      <pre className="whitespace-pre-wrap break-words text-foreground">
                        {log.body}
                      </pre>
                      <div className="flex flex-wrap gap-x-4 gap-y-1 text-muted-foreground">
                        <span>
                          service: {log.resource?.service_name || '—'}
                        </span>
                        {log.resource?.deployment_environment && (
                          <span>
                            env: {log.resource.deployment_environment}
                          </span>
                        )}
                        {log.resource?.service_version && (
                          <span>version: {log.resource.service_version}</span>
                        )}
                        <span>
                          severity: {log.severity_text || log.severity}
                        </span>
                        {log.trace_id && (
                          <button
                            type="button"
                            onClick={() =>
                              navigate(`../traces/${log.trace_id}`)
                            }
                            className="text-primary hover:underline"
                          >
                            view trace ↗
                          </button>
                        )}
                      </div>
                      {Object.keys(log.attributes || {}).length > 0 && (
                        <div className="space-y-0.5">
                          {Object.entries(log.attributes).map(([k, v]) => (
                            <div key={k} className="flex gap-2">
                              <span className="min-w-0 basis-1/3 break-all text-muted-foreground">
                                {k}
                                <span className="ml-1 text-xs">
                                  (
                                  {log.attribute_types &&
                                  Object.prototype.hasOwnProperty.call(
                                    log.attribute_types,
                                    k
                                  )
                                    ? log.attribute_types[k]
                                    : 'untyped'}
                                  )
                                </span>
                              </span>
                              <span className="min-w-0 flex-1 break-all text-foreground">
                                {String(v)}
                              </span>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  )}
                </div>
              )
            })}
          </div>

          {/* Pagination — the logs endpoint returns a page, not a grand total. */}
          <div className="flex items-center justify-between">
            <span className="text-sm text-muted-foreground">
              Page {page}
              {logs.length > 0 &&
                ` · ${logs.length} line${logs.length === 1 ? '' : 's'}`}
            </span>
            <div className="flex gap-1">
              <Button
                aria-label="Previous page"
                variant="outline"
                size="sm"
                onClick={() => setPage((p) => Math.max(1, p - 1))}
                disabled={page === 1 || isFetching}
              >
                <ChevronLeft className="h-4 w-4" />
              </Button>
              <Button
                aria-label="Next page"
                variant="outline"
                size="sm"
                onClick={() => setPage((p) => p + 1)}
                disabled={!hasMore || isFetching}
              >
                <ChevronRight className="h-4 w-4" />
              </Button>
            </div>
          </div>
        </>
      )}
    </div>
  )
}
