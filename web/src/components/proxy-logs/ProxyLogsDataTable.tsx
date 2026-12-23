// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { keepPreviousData, useQuery } from '@tanstack/react-query'
import { format } from 'date-fns'
import {
  AlertCircle,
  CalendarClock,
  ArrowDown,
  ArrowUp,
  ChevronDown,
  ChevronRight as ChevronExpand,
  Columns,
  ExternalLink,
  Search,
} from 'lucide-react'
import { useCallback, useEffect, useMemo, useState } from 'react'
import { Link } from 'react-router'
import {
  Callout,
  FilterBar,
  PageState,
  toQuery,
  useFilterState,
  useUrlState,
  type FilterOptionSource,
} from '@temps-sdk/ds'
import {
  getEnvironmentsOptions,
  getProjectOptions,
  getProjectsOptions,
  getProxyLogsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { GetProxyLogsData, ProxyLogResponse } from '@/api/client/types.gen'
import { IpLink } from '@/components/data-display/IpLink'
import { ServiceIcon } from '@/components/project/ServiceIcon'
import { AiAgentLogo } from '@/components/ui/ai-agent-logo'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  DropdownMenu,
  DropdownMenuCheckboxItem,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { Separator } from '@/components/ui/separator'
import { Skeleton } from '@/components/ui/skeleton'
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table'
import { TimeRangeFilter } from '@/components/ui/time-range-filter'
import { useDebounce } from '@/hooks/useDebounce'
import { usePageInRange } from '@/hooks/usePageInRange'
import { useWindowQuery } from '@/hooks/useWindowQuery'
import { AGENT_TO_PROVIDER } from '@/lib/ai-agents'
import { httpStatusClass } from '@/lib/http-status-class'
import { proxyLogDetailUrl } from '@/lib/proxy-log-navigation'
import { rangePhrase } from '@/lib/time-range-filter'
import {
  AI_AGENT_OPTIONS,
  DEFAULT_PROXY_LOG_RANGE,
  proxyLogFilters,
  proxyLogMaxRangeDays,
  proxyLogWindow,
} from './proxy-log-filters'

interface ProxyLogsDataTableProps {
  onRowClick?: (log: ProxyLogResponse) => void
  /**
   * When the page last asked for fresh rows. A preset window ("Last 24
   * hours") is resolved again from this instant, so a refresh also moves the
   * window's start instead of only reaching further past its end.
   */
  refreshedAt?: number
}

type ColumnKey =
  | 'timestamp'
  | 'method'
  | 'host'
  | 'path'
  | 'status_code'
  | 'routing_status'
  | 'request_source'
  | 'client_ip'
  | 'response_time_ms'
  | 'device_type'
  | 'browser'
  | 'is_bot'
  | 'bot_name'
  | 'cache_status'
  | 'upstream_host'

const STORAGE_KEY = 'proxy-logs-visible-columns'
const PAGE_SIZES = [10, 20, 50, 100] as const
const DEFAULT_PAGE_SIZE = 20

const COLUMNS: Array<{ key: ColumnKey; label: string; sortable?: boolean }> = [
  { key: 'timestamp', label: 'Timestamp', sortable: true },
  { key: 'method', label: 'Method', sortable: true },
  { key: 'host', label: 'Host', sortable: true },
  { key: 'path', label: 'Path', sortable: true },
  { key: 'status_code', label: 'Status', sortable: true },
  { key: 'routing_status', label: 'Routing', sortable: true },
  { key: 'request_source', label: 'Source', sortable: true },
  { key: 'client_ip', label: 'IP', sortable: true },
  { key: 'response_time_ms', label: 'Response time', sortable: true },
  { key: 'device_type', label: 'Device', sortable: true },
  { key: 'browser', label: 'Browser', sortable: true },
  { key: 'is_bot', label: 'Bot', sortable: true },
  { key: 'bot_name', label: 'Bot name' },
  { key: 'cache_status', label: 'Cache' },
  { key: 'upstream_host', label: 'Upstream' },
]

const getInitialVisibleColumns = (): Set<ColumnKey> => {
  try {
    const stored = localStorage.getItem(STORAGE_KEY)
    if (stored) {
      const parsed = JSON.parse(stored) as ColumnKey[]
      return new Set(parsed)
    }
  } catch (error) {
    console.error('Failed to parse stored columns:', error)
  }
  return new Set([
    'timestamp',
    'method',
    'path',
    'status_code',
    'routing_status',
    'response_time_ms',
  ])
}

function positiveInteger(value: string | undefined, fallback: number): number {
  if (!value || !/^\d+$/.test(value)) return fallback
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

/**
 * The window the URL asks for, read against the clock now. The clock read
 * lives here, outside the component, so the `useMemo` that calls it stays pure.
 */
function currentWindow(params: URLSearchParams, scoped: boolean) {
  return proxyLogWindow(params, Date.now(), scoped)
}

/**
 * A window the server would refuse, said in words with a range that works one
 * click away. The range stays as chosen until then, so nothing changes behind
 * the user's back (removing the service does not silently shorten it).
 */
function WindowProblem({
  problem,
  maxDays,
  scoped,
  onFix,
}: {
  problem: 'invalid' | 'too-long'
  maxDays: number
  /** A service is chosen: the limit is the longest there is, not a missing service. */
  scoped: boolean
  onFix: (range: string) => void
}) {
  return problem === 'too-long' ? (
    <PageState
      size="compact"
      variant="empty"
      icon={CalendarClock}
      title={
        scoped
          ? `Proxy logs cover at most ${maxDays} days`
          : `Ranges over ${maxDays} days need a service`
      }
      description={
        scoped
          ? 'Choose a shorter range.'
          : `Without a service, proxy logs cover at most ${maxDays} days. Choose a service, or a shorter range.`
      }
      action={
        <Button variant="outline" onClick={() => onFix(`${maxDays}d`)}>
          Last {maxDays} days
        </Button>
      }
    />
  ) : (
    <PageState
      size="compact"
      variant="empty"
      icon={CalendarClock}
      title="This time range is not valid"
      description="It ends before it starts, or a date could not be read."
      action={
        <Button
          variant="outline"
          onClick={() => onFix(DEFAULT_PROXY_LOG_RANGE)}
        >
          Last hour
        </Button>
      }
    />
  )
}

function formatBytes(bytes: number | null | undefined): string {
  if (!bytes) return '-'
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`
}

function TableSkeleton() {
  return (
    <div aria-busy="true" className="divide-y">
      <span className="sr-only">Loading requests</span>
      {Array.from({ length: 8 }, (_, index) => (
        <div key={index} className="flex items-center gap-4 px-4 py-3">
          <Skeleton className="h-4 w-4" />
          <Skeleton className="h-4 w-28" />
          <Skeleton className="h-5 w-12" />
          <Skeleton className="h-4 min-w-0 flex-1" />
          <Skeleton className="h-5 w-10" />
          <Skeleton className="hidden h-5 w-16 sm:block" />
          <Skeleton className="hidden h-4 w-14 sm:block" />
        </div>
      ))}
    </div>
  )
}

export function ProxyLogsDataTable({
  onRowClick,
  refreshedAt,
}: ProxyLogsDataTableProps) {
  const { params, state, patch } = useUrlState()
  const filters = useFilterState(proxyLogFilters, { dropParams: ['filters'] })

  const page = positiveInteger(state.page, 1)
  const requestedSize = positiveInteger(state.page_size, DEFAULT_PAGE_SIZE)
  const pageSize = (PAGE_SIZES as readonly number[]).includes(requestedSize)
    ? requestedSize
    : DEFAULT_PAGE_SIZE
  const sortBy = state.sort_by || 'timestamp'
  const sortOrder: 'asc' | 'desc' = state.sort_order === 'asc' ? 'asc' : 'desc'
  const projectId =
    filters.values.project_id !== undefined
      ? Number(filters.values.project_id)
      : undefined
  const scoped = projectId !== undefined

  const [visibleColumns, setVisibleColumns] = useState<Set<ColumnKey>>(
    getInitialVisibleColumns
  )
  // Keyed by request_id, not serial id: the ClickHouse backend surfaces id=0
  // on every row, which would make id-keyed expansion toggle all rows at once.
  const [expandedRows, setExpandedRows] = useState<Set<string>>(new Set())

  const setPage = useCallback(
    (next: number) => patch({ page: next > 1 ? next : undefined }),
    [patch]
  )

  /**
   * The window actually sent to the API. Memoised on the range, not on the
   * clock: a preset like "Last 24 hours" resolves to a fixed instant that only
   * moves when the range changes or the page asks for a refresh. Recomputing
   * `Date.now()` every render would make the query key unstable.
   */
  const rangeParam = params.get('time_range')
  const startParam = params.get('start_date')
  const endParam = params.get('end_date')
  const timeWindow = useMemo(() => {
    void refreshedAt
    const windowParams = new URLSearchParams()
    if (rangeParam) windowParams.set('time_range', rangeParam)
    if (startParam) windowParams.set('start_date', startParam)
    if (endParam) windowParams.set('end_date', endParam)
    return currentWindow(windowParams, scoped)
  }, [rangeParam, startParam, endParam, scoped, refreshedAt])
  const timeRange = timeWindow.range

  // The request is built from the parsed filters, never from raw URL
  // parameters, so a chip can never disagree with what was sent.
  const filterQuery = toQuery(proxyLogFilters, filters.values) as NonNullable<
    GetProxyLogsData['query']
  >
  const query = useWindowQuery({
    ...getProxyLogsOptions({
      query: {
        ...filterQuery,
        start_date: timeWindow.start,
        end_date: timeWindow.end ?? undefined,
        page,
        page_size: pageSize,
        sort_by: sortBy,
        sort_order: sortOrder,
      },
    }),
    staleTime: 1000 * 30,
    // A window the server would refuse is explained on the page instead.
    enabled: !timeWindow.problem,
  })
  const { data, isLoading, error, isPlaceholderData } = query
  // A moved window can hold fewer pages than the one on screen.
  usePageInRange(
    page,
    data && !isPlaceholderData
      ? { rows: data.logs.length, totalPages: data.total_pages }
      : undefined,
    setPage
  )

  // Service names, so a chip reads "Service: web" rather than an id. Loaded
  // once the field is opened, or when a link arrives already scoped.
  const [projectsWanted, setProjectsWanted] = useState(false)
  const projects = useQuery({
    ...getProjectsOptions({ query: { page: 1, per_page: 100 } }),
    enabled: projectsWanted || projectId !== undefined,
  })
  // The list holds the first 100 services; typing searches all of them.
  const [serviceSearch, setServiceSearch] = useState('')
  const serviceQuery = useDebounce(serviceSearch, 300)
  const projectSearch = useQuery({
    ...getProjectsOptions({
      query: { page: 1, per_page: 100, search: serviceQuery },
    }),
    enabled: serviceQuery !== '',
    placeholderData: keepPreviousData,
  })
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: projectId ?? 0 } }),
    enabled: projectId !== undefined,
  })
  // Search results while a search is typed, else the first page.
  const baseProjects = projects.data?.projects ?? []
  const shownProjects =
    serviceQuery !== '' && projectSearch.data
      ? projectSearch.data.projects
      : baseProjects
  // The chosen service is loaded on its own when the first page does not hold
  // it (picked from a search, or linked by id), so its chip and its row keep
  // the name once the search is cleared or the page reloads.
  const chosenOnFirstPage = baseProjects.find(
    (project) => project.id === projectId
  )
  const chosenById = useQuery({
    ...getProjectOptions({ path: { id: projectId ?? 0 } }),
    enabled:
      projectId !== undefined && projects.isSuccess && !chosenOnFirstPage,
  })
  const chosenProject =
    chosenOnFirstPage ??
    shownProjects.find((project) => project.id === projectId) ??
    chosenById.data
  const serviceOptions =
    projects.data || projectSearch.data
      ? [
          ...shownProjects,
          // Compared by id: the copies come from different responses.
          ...(chosenProject &&
          !shownProjects.some((project) => project.id === chosenProject.id)
            ? [chosenProject]
            : []),
        ].map((project) => ({
          value: String(project.id),
          label: project.name,
          icon: <ServiceIcon service={project} size="xxs" />,
          keywords: [project.slug],
        }))
      : undefined
  const provider = filters.values.ai_provider
  const optionSources: Partial<Record<string, FilterOptionSource>> = {
    project_id: {
      options: serviceOptions,
      isLoading:
        projects.isLoading || (serviceQuery !== '' && projectSearch.isLoading),
      isError: projects.isError || projectSearch.isError,
      onRetry: () => {
        void projects.refetch()
        if (serviceQuery !== '') void projectSearch.refetch()
      },
      onSearch: setServiceSearch,
    },
    environment_id: {
      options: environments.data?.map((environment) => ({
        value: String(environment.id),
        label: environment.name,
      })),
      isLoading: environments.isLoading,
      isError: environments.isError,
      onRetry: () => void environments.refetch(),
    },
    // The agents of the chosen provider only.
    ai_agent: provider
      ? {
          options: AI_AGENT_OPTIONS.filter((option) =>
            option.keywords?.includes(provider)
          ),
        }
      : undefined,
  }

  const toggleRow = (requestId: string) => {
    setExpandedRows((prev) => {
      const next = new Set(prev)
      if (next.has(requestId)) next.delete(requestId)
      else next.add(requestId)
      return next
    })
  }

  const handleSort = (column: string) => {
    const order = sortBy === column && sortOrder === 'desc' ? 'asc' : 'desc'
    patch({
      sort_by: column === 'timestamp' ? undefined : column,
      sort_order: order === 'desc' ? undefined : order,
      page: undefined,
    })
  }

  const toggleColumn = (column: ColumnKey) => {
    setVisibleColumns((prev) => {
      const next = new Set(prev)
      if (next.has(column)) next.delete(column)
      else next.add(column)
      return next
    })
  }

  useEffect(() => {
    try {
      localStorage.setItem(
        STORAGE_KEY,
        JSON.stringify(Array.from(visibleColumns))
      )
    } catch (error) {
      console.error('Failed to save visible columns:', error)
    }
  }, [visibleColumns])

  // Choosing a range rewrites any legacy `start_date`/`end_date` window into
  // the canonical `time_range` encoding.
  const changeTimeRange = (next: string) =>
    patch({
      time_range: next === DEFAULT_PROXY_LOG_RANGE ? undefined : next,
      start_date: undefined,
      end_date: undefined,
      page: undefined,
    })

  const getStatusBadgeVariant = (statusCode: number) => {
    switch (httpStatusClass(statusCode)) {
      case '1xx':
      case '3xx':
        return 'secondary'
      case '2xx':
        return 'default'
      default:
        return 'destructive'
    }
  }

  // The text carries the status; the variant only separates the common
  // outcomes from a failure. Any other value the proxy writes is outlined.
  const getRoutingStatusBadge = (status: string) => {
    const variants: Record<string, 'default' | 'secondary' | 'destructive'> = {
      routed: 'default',
      redirected: 'secondary',
      http_to_https_redirect: 'secondary',
      static_file: 'secondary',
      no_project: 'secondary',
      invalid_host: 'secondary',
      error: 'destructive',
    }
    return <Badge variant={variants[status] ?? 'outline'}>{status}</Badge>
  }

  const hasFilters = filters.activeCount > 0
  const visibleCount = COLUMNS.filter((col) =>
    visibleColumns.has(col.key)
  ).length
  const windowText = rangePhrase(timeRange)

  const columnsMenu = (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <Button variant="outline" size="sm">
          <Columns className="size-4" aria-hidden="true" />
          Columns
          <ChevronDown className="size-4" aria-hidden="true" />
        </Button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-48">
        {COLUMNS.map((column) => (
          <DropdownMenuCheckboxItem
            key={column.key}
            checked={visibleColumns.has(column.key)}
            onCheckedChange={() => toggleColumn(column.key)}
          >
            {column.label}
          </DropdownMenuCheckboxItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  )

  return (
    <div className="space-y-4">
      <FilterBar
        schema={proxyLogFilters}
        state={filters}
        noun="requests"
        optionSources={optionSources}
        onOpenField={(id) => {
          if (id !== 'project_id') return
          setProjectsWanted(true)
          setServiceSearch('')
        }}
        disabledFields={{
          environment_id:
            projectId === undefined ? 'Choose a service first' : undefined,
        }}
        timeRange={
          <TimeRangeFilter
            value={timeRange}
            onChange={changeTimeRange}
            maxRangeDays={proxyLogMaxRangeDays(scoped)}
          />
        }
        trailing={columnsMenu}
      />

      {error && data ? (
        <Callout tone="error" title="Proxy logs could not refresh">
          <div className="flex flex-wrap items-center gap-3">
            <span>Showing previously loaded requests.</span>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void query.refetch()}
            >
              Retry
            </Button>
          </div>
        </Callout>
      ) : null}

      <div className="rounded-lg border bg-card text-card-foreground">
        {timeWindow.problem ? (
          <WindowProblem
            problem={timeWindow.problem}
            maxDays={proxyLogMaxRangeDays(scoped)}
            scoped={scoped}
            onFix={(range) => changeTimeRange(range)}
          />
        ) : isLoading ? (
          <TableSkeleton />
        ) : error && !data ? (
          <PageState
            size="compact"
            variant="failed"
            icon={AlertCircle}
            title="Could not load proxy logs"
            description={
              (error as { detail?: string })?.detail ||
              'Try again to load the requests in this window.'
            }
            action={<Button onClick={() => void query.refetch()}>Retry</Button>}
          />
        ) : !data || data.logs.length === 0 ? (
          hasFilters ? (
            <PageState
              size="compact"
              variant="empty"
              icon={Search}
              title="No matching requests"
              description={`Nothing in ${windowText} matches ${filters.summaryWith(optionSources)}.`}
              action={
                <Button variant="outline" onClick={filters.clear}>
                  Clear filters
                </Button>
              }
            />
          ) : (
            <PageState
              size="compact"
              variant="empty"
              icon={Search}
              title={`No requests in ${windowText}`}
              description="Try a longer time range."
            />
          )
        ) : (
          <>
            <div className="overflow-x-auto">
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead className="w-8" />
                    {COLUMNS.filter((col) => visibleColumns.has(col.key)).map(
                      (column) => (
                        <TableHead key={column.key}>
                          {column.sortable ? (
                            <Button
                              variant="ghost"
                              size="sm"
                              onClick={() => handleSort(column.key)}
                              className="-ml-3 h-8"
                            >
                              {column.label}
                              {sortBy === column.key &&
                                (sortOrder === 'asc' ? (
                                  <ArrowUp className="ml-2 h-4 w-4" />
                                ) : (
                                  <ArrowDown className="ml-2 h-4 w-4" />
                                ))}
                            </Button>
                          ) : (
                            column.label
                          )}
                        </TableHead>
                      )
                    )}
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {data.logs.map((log: ProxyLogResponse) => (
                    <ProxyLogTableRow
                      key={log.request_id}
                      log={log}
                      isExpanded={expandedRows.has(log.request_id)}
                      visibleColumns={visibleColumns}
                      visibleCount={visibleCount}
                      onToggle={() => {
                        if (onRowClick) onRowClick(log)
                        else toggleRow(log.request_id)
                      }}
                      getStatusBadgeVariant={getStatusBadgeVariant}
                      getRoutingStatusBadge={getRoutingStatusBadge}
                    />
                  ))}
                </TableBody>
              </Table>
            </div>
            <ResponsivePagination
              className="border-t px-4 py-4"
              page={page}
              pageSize={pageSize}
              total={data.total}
              totalPages={data.total_pages}
              onPageChange={setPage}
              onPageSizeChange={(next) =>
                patch({
                  page_size: next === DEFAULT_PAGE_SIZE ? undefined : next,
                  page: undefined,
                })
              }
              pageSizeOptions={PAGE_SIZES}
              ariaLabel="Proxy logs pagination"
              pageSizeAriaLabel="Rows per page"
            />
          </>
        )}
      </div>
    </div>
  )
}

// --- Expandable row component ---

interface ProxyLogTableRowProps {
  log: ProxyLogResponse
  isExpanded: boolean
  visibleColumns: Set<ColumnKey>
  visibleCount: number
  onToggle: () => void
  getStatusBadgeVariant: (code: number) => string
  getRoutingStatusBadge: (status: string) => React.ReactNode
}

function ProxyLogTableRow({
  log,
  isExpanded,
  visibleColumns,
  visibleCount,
  onToggle,
  getStatusBadgeVariant,
  getRoutingStatusBadge,
}: ProxyLogTableRowProps) {
  return (
    <>
      <TableRow className="cursor-pointer hover:bg-muted/50" onClick={onToggle}>
        <TableCell className="w-8 px-2">
          <ChevronExpand
            className={`h-4 w-4 text-muted-foreground transition-transform duration-200 ${
              isExpanded ? 'rotate-90' : ''
            }`}
          />
        </TableCell>
        {visibleColumns.has('timestamp') && (
          <TableCell className="font-mono text-xs">
            {format(new Date(log.timestamp), 'MMM dd, HH:mm:ss')}
          </TableCell>
        )}
        {visibleColumns.has('method') && (
          <TableCell>
            <Badge variant="outline">{log.method}</Badge>
          </TableCell>
        )}
        {visibleColumns.has('host') && (
          <TableCell className="font-mono text-xs max-w-[200px] truncate">
            {log.host}
          </TableCell>
        )}
        {visibleColumns.has('path') && (
          <TableCell className="font-mono text-xs max-w-[300px] truncate">
            {log.path}
          </TableCell>
        )}
        {visibleColumns.has('status_code') && (
          <TableCell>
            <Badge variant={getStatusBadgeVariant(log.status_code) as any}>
              {log.status_code}
            </Badge>
          </TableCell>
        )}
        {visibleColumns.has('routing_status') && (
          <TableCell>{getRoutingStatusBadge(log.routing_status)}</TableCell>
        )}
        {visibleColumns.has('request_source') && (
          <TableCell>
            <Badge variant="secondary" className="capitalize">
              {log.request_source}
            </Badge>
          </TableCell>
        )}
        {visibleColumns.has('client_ip') && (
          <TableCell className="font-mono text-xs">
            {log.client_ip || '-'}
          </TableCell>
        )}
        {visibleColumns.has('response_time_ms') && (
          <TableCell className="text-xs">
            {log.response_time_ms ? `${log.response_time_ms}ms` : '-'}
          </TableCell>
        )}
        {visibleColumns.has('device_type') && (
          <TableCell className="capitalize text-xs">
            {log.device_type || '-'}
          </TableCell>
        )}
        {visibleColumns.has('browser') && (
          <TableCell className="text-xs">{log.browser || '-'}</TableCell>
        )}
        {visibleColumns.has('is_bot') && (
          <TableCell>
            {log.is_bot && <Badge variant="secondary">Bot</Badge>}
          </TableCell>
        )}
        {visibleColumns.has('bot_name') && (
          <TableCell className="text-xs">
            {log.bot_name ? (
              <span className="inline-flex items-center gap-1.5">
                {AGENT_TO_PROVIDER[log.bot_name] && (
                  <AiAgentLogo
                    provider={AGENT_TO_PROVIDER[log.bot_name]}
                    agent={log.bot_name}
                    size={14}
                  />
                )}
                {log.bot_name}
              </span>
            ) : (
              '-'
            )}
          </TableCell>
        )}
        {visibleColumns.has('cache_status') && (
          <TableCell>
            {log.cache_status && (
              <Badge variant="outline">{log.cache_status}</Badge>
            )}
          </TableCell>
        )}
        {visibleColumns.has('upstream_host') && (
          <TableCell className="font-mono text-xs max-w-[150px] truncate">
            {log.upstream_host || '-'}
          </TableCell>
        )}
      </TableRow>
      {isExpanded && (
        <TableRow className="bg-muted/30 hover:bg-muted/30">
          <TableCell colSpan={visibleCount + 1} className="p-0">
            <ProxyLogInlineDetail log={log} />
          </TableCell>
        </TableRow>
      )}
    </>
  )
}

// --- Inline detail panel ---

function DetailField({
  label,
  value,
  mono,
  copyable,
  ip,
}: {
  label: string
  value: string | number | null | undefined
  mono?: boolean
  copyable?: boolean
  /** The value is a client address: link it to its IP page. */
  ip?: boolean
}) {
  if (value === null || value === undefined || value === '') return null
  const display = String(value)
  return (
    <div className="space-y-0.5 min-w-0">
      <p className="text-xs text-muted-foreground">{label}</p>
      <div className="flex items-center gap-1.5 min-w-0">
        <p
          className={`text-sm truncate ${mono ? 'font-mono' : ''}`}
          title={display}
        >
          {ip ? <IpLink ip={display} /> : display}
        </p>
        {copyable && (
          <CopyButton
            value={display}
            minimal
            className="h-5 w-5 p-0 shrink-0 opacity-0 group-hover/detail:opacity-100 transition-opacity"
          />
        )}
      </div>
    </div>
  )
}

function ProxyLogInlineDetail({ log }: { log: ProxyLogResponse }) {
  const fullUrl = `${log.host}${log.path}${log.query_string ? `?${log.query_string}` : ''}`

  return (
    <div className="group/detail px-6 py-4 space-y-4">
      {/* Request line */}
      <div className="flex items-center gap-3">
        <Badge variant="outline" className="font-mono">
          {log.method}
        </Badge>
        <div className="flex-1 min-w-0">
          <div className="bg-muted rounded-md px-3 py-1.5 font-mono text-xs break-all flex items-center gap-2">
            <span className="flex-1">{fullUrl}</span>
            <CopyButton
              value={fullUrl}
              minimal
              className="h-5 w-5 p-0 shrink-0"
            />
          </div>
        </div>
        <Badge variant={getStatusVariant(log.status_code) as any}>
          {log.status_code}
        </Badge>
      </div>

      <Separator />

      {/* Details grid */}
      <div className="grid grid-cols-2 md:grid-cols-4 lg:grid-cols-6 gap-x-6 gap-y-3">
        <DetailField
          label="Timestamp"
          value={format(new Date(log.timestamp), 'PPpp')}
        />
        <DetailField
          label="Response time"
          value={log.response_time_ms ? `${log.response_time_ms}ms` : null}
        />
        <DetailField
          label="Request size"
          value={formatBytes(log.request_size_bytes)}
        />
        <DetailField
          label="Response size"
          value={formatBytes(log.response_size_bytes)}
        />
        <DetailField label="Source" value={log.request_source} />
        <DetailField label="Routing" value={log.routing_status} />

        <DetailField label="Client IP" value={log.client_ip} mono copyable ip />
        <DetailField label="Device" value={log.device_type} />
        <DetailField
          label="Browser"
          value={
            log.browser
              ? `${log.browser}${log.browser_version ? ` ${log.browser_version}` : ''}`
              : null
          }
        />
        <DetailField label="OS" value={log.operating_system} />
        {log.is_bot && (
          <div className="space-y-0.5 min-w-0">
            <p className="text-xs text-muted-foreground">Bot</p>
            <div className="flex items-center gap-1.5 min-w-0">
              {log.bot_name && AGENT_TO_PROVIDER[log.bot_name] && (
                <AiAgentLogo
                  provider={AGENT_TO_PROVIDER[log.bot_name]}
                  agent={log.bot_name}
                  size={14}
                />
              )}
              <p className="text-sm truncate">
                {log.bot_name || 'Detected as bot'}
              </p>
            </div>
          </div>
        )}
        <DetailField label="Referrer" value={log.referrer} mono />

        <DetailField label="Service ID" value={log.project_id} />
        <DetailField label="Environment ID" value={log.environment_id} />
        <DetailField label="Deployment ID" value={log.deployment_id} />
        <DetailField label="Container" value={log.container_id} mono />
        <DetailField label="Upstream" value={log.upstream_host} mono />
        <DetailField label="Cache" value={log.cache_status} />
      </div>

      {/* Request ID */}
      <div className="flex items-center gap-2 text-xs text-muted-foreground">
        <span>Request ID:</span>
        <code className="font-mono">{log.request_id}</code>
        <CopyButton value={log.request_id} minimal className="h-4 w-4 p-0" />
      </div>

      {/* User Agent */}
      {log.user_agent && (
        <div className="space-y-1">
          <p className="text-xs text-muted-foreground">User Agent</p>
          <div className="bg-muted rounded-md px-3 py-1.5 font-mono text-xs break-all flex items-center gap-2">
            <span className="flex-1">{log.user_agent}</span>
            <CopyButton
              value={log.user_agent}
              minimal
              className="h-5 w-5 p-0 shrink-0"
            />
          </div>
        </div>
      )}

      {/* Error */}
      {log.error_message && (
        <div className="bg-destructive/10 border border-destructive/20 rounded-md px-3 py-2">
          <p className="text-xs font-medium text-destructive mb-1">Error</p>
          <p className="font-mono text-xs">{log.error_message}</p>
        </div>
      )}

      {/* Link to full detail page */}
      <div className="flex justify-end">
        <Link
          to={proxyLogDetailUrl({
            requestId: log.request_id,
            timestamp: log.timestamp,
            projectId: log.project_id,
          })}
          className="inline-flex items-center gap-1.5 text-xs text-muted-foreground hover:text-foreground transition-colors"
          onClick={(e) => e.stopPropagation()}
        >
          View full details
          <ExternalLink className="h-3 w-3" />
        </Link>
      </div>
    </div>
  )
}

function getStatusVariant(statusCode: number) {
  switch (httpStatusClass(statusCode)) {
    case '1xx':
    case '3xx':
      return 'secondary'
    case '2xx':
      return 'default'
    default:
      return 'destructive'
  }
}
