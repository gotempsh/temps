// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEnvironmentsOptions,
  getVisitorFacetsOptions,
  getVisitorsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  VisitorFacetValue,
  VisitorInfo,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { TimeRangeFilter } from '@/components/ui/time-range-filter'
import { ResponsivePagination } from '@/components/ui/responsive-pagination'
import { TableColumnPicker } from '@/components/table/TableColumnPicker'
import { useTableColumns } from '@/components/table/useTableColumns'
import {
  captureListReturnState,
  useListScrollRestoration,
  type ListReturnState,
} from '@/components/table/list-navigation'
import {
  Callout,
  DataTable,
  FilterBar,
  PageHeader,
  PageState,
  RecordLink,
  fmtDateTime,
  fmtNumber,
  fmtRelativeTime,
  useFilterState,
  useUrlState,
  type DataTableColumn,
  type FilterOption,
  type FilterOptionSource,
} from '@temps-sdk/ds'
import { useQuery } from '@tanstack/react-query'
import { AlertCircle, Bot, RefreshCw, User, Users } from 'lucide-react'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Link, useLocation } from 'react-router'
import { rangePhrase, resolveTimeRange } from '@/lib/time-range-filter'
import { countryFlag } from '@/components/analytics/overview/AnalyticsDimensionIdentity-shared'
import { TooltipProvider } from '@/components/ui/tooltip'
import {
  VisitorLocationCell,
  VisitorSourceCell,
  VisitorTechnologyCell,
} from './VisitorIdentityCells'
import { crawlerLabel } from '@/components/analytics/traffic-filters-shared'
import {
  VISITOR_COLUMNS,
  DEFAULT_VISITOR_COLUMNS,
  VISITOR_COLUMNS_STORAGE_KEY,
  VISITOR_COLUMN_CLASS,
  type VisitorColumn,
} from './visitor-columns'
import type { IdentityFilterKey } from './visitor-identity'
import { visitorFilters, visitorQuery } from './visitor-filters'

interface VisitorsListProps {
  project: ProjectResponse
  listState?: ListReturnState | null
  onRememberList?: (state: ListReturnState) => void
}

/** The facet that lists each location and acquisition field's values. */
const FACETS = {
  filter_country: 'country',
  filter_region: 'region',
  filter_city: 'city',
  filter_channel: 'channel',
  filter_referrer: 'referrer',
} as const satisfies Record<IdentityFilterKey, string>

function facetOptions(
  values: VisitorFacetValue[] | undefined,
  withFlag: boolean
): FilterOption[] | undefined {
  return values?.map(({ value, count, code }) => {
    const flag = withFlag ? countryFlag(code || value) : undefined
    return {
      value,
      count,
      icon: flag ? (
        <span className="text-base leading-none">{flag}</span>
      ) : undefined,
    }
  })
}

function positiveInteger(value: string | undefined, fallback: number) {
  const parsed = Number(value)
  return Number.isSafeInteger(parsed) && parsed > 0 ? parsed : fallback
}

export function VisitorsList({
  project,
  listState,
  onRememberList,
}: VisitorsListProps) {
  const { state, patch } = useUrlState()
  const location = useLocation()
  const url = location.pathname + location.search
  const containerRef = useRef<HTMLDivElement>(null)
  const [saved] = useState(() => (listState?.url === url ? listState : null))
  const [initialNow] = useState(Date.now)
  const [refreshedAt, setRefreshedAt] = useState<number | null>(null)
  const page = positiveInteger(state.page, 1)
  const requestedLimit = positiveInteger(state.limit, 25)
  const limit = [10, 25, 50, 100].includes(requestedLimit) ? requestedLimit : 25
  const timeRange = state.time_range || '30d'
  const filters = useFilterState(visitorFilters, { dropParams: ['filters'] })
  const activityOnly = !filters.values.activity
  const hasFilters = filters.activeCount > 0
  // A range other than the default: an empty list then names it, rather than
  // "No visitors yet". "Last 30 days" is offered only when it widens the range;
  // past 30 days it would narrow it.
  const otherRange = timeRange !== '30d'
  const resolvedRange = resolveTimeRange(timeRange, initialNow)
  const shorterRange =
    otherRange &&
    Date.parse(resolvedRange.to) - Date.parse(resolvedRange.from) <
      30 * 86_400_000
  const { visibleKeys, changeColumns, resetColumns } = useTableColumns({
    options: VISITOR_COLUMNS,
    defaults: DEFAULT_VISITOR_COLUMNS,
    storageKey: VISITOR_COLUMNS_STORAGE_KEY,
  })
  const dateRange = useMemo(() => {
    if (refreshedAt === null && saved?.timeRange === timeRange)
      return saved.dateRange
    const resolved = resolveTimeRange(timeRange, refreshedAt ?? initialNow)
    return { from: resolved.from, to: resolved.to }
  }, [saved, timeRange, initialNow, refreshedAt])

  // Built from the parsed filters, never from raw URL parameters, so a chip
  // can never disagree with what was sent.
  const queryFilters = {
    project_id: project.id,
    start_date: dateRange.from,
    end_date: dateRange.to,
    ...visitorQuery(filters.values),
  }
  // Facet counts load once a value list is first opened, then stay on and
  // follow the other filters, as the endpoint intends.
  const [facetsWanted, setFacetsWanted] = useState(false)
  const facets = useQuery({
    ...getVisitorFacetsOptions({
      query: { ...queryFilters, per_facet_limit: 50 },
    }),
    enabled: facetsWanted,
  })
  const [environmentsWanted, setEnvironmentsWanted] = useState(false)
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: project.id } }),
    enabled:
      environmentsWanted ||
      filters.values.environment !== undefined ||
      visibleKeys.includes('environment'),
  })
  const facetSource = (key: IdentityFilterKey): FilterOptionSource => ({
    options: facetOptions(facets.data?.[FACETS[key]], key === 'filter_country'),
    isLoading: facets.isLoading,
    isError: facets.isError,
    onRetry: () => void facets.refetch(),
  })
  const optionSources: Partial<Record<string, FilterOptionSource>> = {
    filter_country: facetSource('filter_country'),
    filter_region: facetSource('filter_region'),
    filter_city: facetSource('filter_city'),
    filter_channel: facetSource('filter_channel'),
    filter_referrer: facetSource('filter_referrer'),
    environment: {
      options: environments.data?.map((item) => ({
        value: String(item.id),
        label: item.name,
      })),
      isLoading: environments.isLoading,
      isError: environments.isError,
      onRetry: () => void environments.refetch(),
    },
  }
  const query = useQuery(
    getVisitorsOptions({
      query: { ...queryFilters, offset: (page - 1) * limit, limit },
    })
  )
  const { data, isLoading, error } = query
  const totalPages = Math.max(1, Math.ceil((data?.filtered_count ?? 0) / limit))
  useEffect(() => {
    if (query.isSuccess && page > totalPages)
      patch({ page: totalPages > 1 ? totalPages : undefined })
  }, [query.isSuccess, page, totalPages, patch])
  useListScrollRestoration(containerRef, saved, !!data, url)

  const rememberList = () =>
    onRememberList?.(
      captureListReturnState(containerRef.current, {
        url,
        timeRange,
        dateRange,
      })
    )
  const identityFilters = {
    activeFilter: (key: IdentityFilterKey) => filters.values[key],
    onFilter: (key: IdentityFilterKey, value: string | undefined) =>
      filters.set(key, value),
  }

  const renderValue = (key: VisitorColumn, visitor: VisitorInfo) => {
    switch (key) {
      case 'visitor': {
        const Icon = visitor.is_crawler ? Bot : User
        const label = visitor.is_crawler
          ? crawlerLabel(visitor.crawler_name, 'Crawler')
          : visitor.user_id || 'Human visitor'
        return (
          <RecordLink
            to={`/projects/${project.slug}/analytics/visitors/${visitor.id}`}
            state={{ listReturnTo: url }}
            onClick={rememberList}
            aria-label={`View ${label} details`}
          >
            <span className="inline-flex items-center gap-2">
              <Icon
                className="size-4 shrink-0 text-muted-foreground"
                aria-hidden="true"
              />
              <span className="block max-w-48 truncate" title={label}>
                {label}
              </span>
            </span>
          </RecordLink>
        )
      }
      case 'location':
        return <VisitorLocationCell visitor={visitor} {...identityFilters} />
      case 'source':
        return <VisitorSourceCell visitor={visitor} {...identityFilters} />
      case 'browser':
        return <VisitorTechnologyCell visitor={visitor} />
      case 'first_seen':
      case 'last_seen': {
        const value = visitor[key]
        return (
          <time
            dateTime={value}
            title={fmtDateTime(value)}
            className="block whitespace-nowrap"
          >
            {fmtRelativeTime(value)}
          </time>
        )
      }
      case 'environment': {
        const name =
          environments.data?.find((item) => item.id === visitor.environment_id)
            ?.name ?? `Environment ${visitor.environment_id}`
        return (
          <span className="block max-w-40 truncate" title={name}>
            {name}
          </span>
        )
      }
      default:
        return (
          <span
            className={`block max-w-64 truncate ${key === 'current_page' || key === 'ip_address' ? 'font-mono' : ''}`}
            title={visitor[key] ?? undefined}
          >
            {visitor[key] || '—'}
          </span>
        )
    }
  }
  const columns: DataTableColumn<VisitorInfo>[] = VISITOR_COLUMNS.filter(
    ({ key }) => visibleKeys.includes(key)
  ).map(({ key, label }) => ({
    key,
    header: label,
    className: VISITOR_COLUMN_CLASS[key],
    render: (visitor) => renderValue(key, visitor),
  }))

  return (
    <div ref={containerRef} className="w-full min-w-0 space-y-6">
      <PageHeader
        headingLevel="h2"
        title="Visitors"
        description={
          data
            ? `${fmtNumber(data.filtered_count)} ${activityOnly ? 'visitors with activity' : 'visitors'} · ${timeRange === '30d' ? 'Last 30 days' : 'Selected time range'}`
            : 'Explore visitors and their activity.'
        }
        actions={
          <>
            <Button variant="outline" size="sm" asChild>
              <Link to={`/projects/${project.slug}/analytics/activity`}>
                Explore activity with AI
              </Link>
            </Button>
            <Button
              variant="outline"
              size="sm"
              aria-disabled={query.isFetching}
              onClick={() => {
                if (query.isFetching) return
                if (timeRange.startsWith('custom:')) void query.refetch()
                else setRefreshedAt(Date.now())
              }}
            >
              <RefreshCw className="mr-2 size-4" aria-hidden="true" />
              {query.isFetching ? 'Refreshing…' : 'Refresh'}
            </Button>
          </>
        }
      />
      <FilterBar
        schema={visitorFilters}
        state={filters}
        noun="visitors"
        optionSources={optionSources}
        onOpenField={(id) => {
          if (id === 'environment') setEnvironmentsWanted(true)
          else setFacetsWanted(true)
        }}
        timeRange={
          <fieldset aria-label="Time range" className="min-w-0">
            <TimeRangeFilter
              value={timeRange}
              customLabel={timeRange === '30d' ? '30d' : undefined}
              onChange={(value) =>
                patch({ time_range: value, page: undefined })
              }
            />
          </fieldset>
        }
        trailing={
          <TableColumnPicker
            options={VISITOR_COLUMNS}
            visibleKeys={visibleKeys}
            onChange={changeColumns}
            onReset={resetColumns}
          />
        }
      />
      {error && data && (
        <Callout tone="error" title="Visitors could not refresh">
          <div className="flex flex-wrap items-center gap-3">
            <span>Showing previously loaded visitors.</span>
            <Button
              variant="outline"
              size="sm"
              onClick={() => void query.refetch()}
            >
              Retry
            </Button>
          </div>
        </Callout>
      )}
      {error && !data ? (
        <div className="rounded-lg border bg-card text-card-foreground">
          <PageState
            size="compact"
            variant="failed"
            icon={AlertCircle}
            title="Could not load visitors"
            description="Try again to load visitors for this project."
            action={<Button onClick={() => void query.refetch()}>Retry</Button>}
          />
        </div>
      ) : !isLoading && data?.visitors.length === 0 ? (
        <div className="rounded-lg border bg-card text-card-foreground">
          <PageState
            size="compact"
            variant="empty"
            icon={Users}
            title={
              hasFilters
                ? 'No matching visitors'
                : otherRange
                  ? `No visitors in ${rangePhrase(timeRange)}`
                  : 'No visitors yet'
            }
            description={
              hasFilters
                ? `Nothing in ${rangePhrase(timeRange)} matches ${filters.summaryWith(optionSources)}.`
                : otherRange
                  ? shorterRange
                    ? 'Try a longer time range.'
                    : 'Try another time range.'
                  : 'Visitors with recorded activity will appear here.'
            }
            action={
              hasFilters ? (
                <Button variant="outline" onClick={filters.clear}>
                  Clear filters
                </Button>
              ) : shorterRange ? (
                <Button
                  variant="outline"
                  onClick={() =>
                    patch({ time_range: undefined, page: undefined })
                  }
                >
                  Last 30 days
                </Button>
              ) : undefined
            }
          />
        </div>
      ) : (
        <TooltipProvider delayDuration={300}>
          <DataTable
            aria-label="Visitors"
            columns={columns}
            rows={data?.visitors ?? []}
            rowKey={(visitor) => visitor.id}
            isLoading={isLoading}
          />
        </TooltipProvider>
      )}
      {data && (
        <ResponsivePagination
          page={page}
          pageSize={limit}
          total={data.filtered_count}
          totalPages={totalPages}
          onPageChange={(value) =>
            patch({ page: value > 1 ? value : undefined })
          }
          onPageSizeChange={(value) =>
            patch({ limit: value === 25 ? undefined : value, page: undefined })
          }
          pageSizeOptions={[10, 25, 50, 100]}
          ariaLabel="Visitor pagination"
          pageSizeAriaLabel="Visitors per page"
        />
      )}
    </div>
  )
}
