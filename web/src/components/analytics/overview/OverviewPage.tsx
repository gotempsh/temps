// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getAnalyticsGoalStatsQueryKey,
  getAnalyticsOverviewSummaryQueryKey,
  getEventPropertiesQueryKey,
  getEventsCountQueryKey,
  getHourlyVisitsQueryKey,
  getPropertyBreakdownQueryKey,
  hasAnalyticsEventsOptions,
  hasAnalyticsEventsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import type { ProjectResponse } from '@/api/client/types.gen'
import { AnalyticsNotInstalledState } from '@/components/analytics/AnalyticsOnboardingGate'
import { resolveAnalyticsInstallState } from '@/components/analytics/analytics-onboarding'
import { EventsExportDialog } from '@/components/analytics/EventsExportDialog'
import type { DimensionKey } from '@/components/analytics/DimensionList'
import { PageHeader } from '@/components/layout/PageContainer'
import { AnalyticsFilters } from '@/components/analytics/AnalyticsFilters'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { Button } from '@/components/ui/button'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import { EmptyState } from '@/components/ui/empty-state'
import { Skeleton } from '@/components/ui/skeleton'
import { useAdvancingDateRange } from '@/hooks/useAdvancingDateRange'
import {
  dateFilterFromParams,
  type AnalyticsDateFilter,
  type QuickFilter,
} from '@/hooks/useAnalyticsDateRange'
import { analyticsAlertHref } from '@/lib/alert-analytics'
import { FILE_DOWNLOAD_EVENT, OUTBOUND_CLICK_EVENT } from '@/lib/auto-events'
import {
  comparisonLabel,
  rangePhrase,
  zoomResetPatch,
} from '@/lib/overview-kpis'
import { queryKeyPrefix } from '@/lib/refresh'
import { useUrlState } from '@temps-sdk/ds'
import { useQuery } from '@tanstack/react-query'
import {
  AppWindow,
  BarChart3,
  BellPlus,
  Cpu,
  Download,
  ExternalLink,
  FileQuestion,
  FileText,
  Globe,
  Languages,
  Link2,
  Megaphone,
  Monitor,
  MoreHorizontal,
  RotateCcw,
  Waypoints,
  Zap,
} from 'lucide-react'
import * as React from 'react'
import { Link, useSearchParams } from 'react-router'
import {
  FileDownloadsPanel,
  NotFoundPanel,
  OutboundLinksPanel,
} from './AutoEventsPanels'
import { BreakdownCard } from './BreakdownCard'
import { BrowsersPanel } from './BrowsersPanel'
import { ChannelsPanel } from './ChannelsPanel'
import { ConversionsSummaryCard } from './ConversionsSummaryCard'
import { DevicesPanel } from './DevicesPanel'
import { EventsPanel } from './EventsPanel'
import { LanguagesPanel } from './LanguagesPanel'
import { LocationsPanel } from './LocationsPanel'
import { OperatingSystemsPanel } from './OperatingSystemsPanel'
import { OverviewAskAiButton } from './OverviewAskAiButton'
import { OverviewTrendCard } from './OverviewTrendCard'
import { PagesPanel } from './PagesPanel'
import { ReferrersPanel } from './ReferrersPanel'
import { useEventsCount, type OverviewRange } from './useBreakdown'
import { useOverviewKpis } from './useOverviewKpis'
import {
  analyticsSetupPrompt,
  overviewFallbackPrompt,
  useProjectAskAi,
} from './useOverviewAskAi'
import { UtmPanel } from './UtmPanel'
import {
  buildAnalyticsDimensionUrl,
  buildAnalyticsEventUrl,
  buildAnalyticsPagesUrl,
} from './viewAllUrl'

/** The queries the overview shows, for Refresh. */
const REFRESH_KEYS = [
  queryKeyPrefix(hasAnalyticsEventsQueryKey),
  queryKeyPrefix(getAnalyticsOverviewSummaryQueryKey),
  queryKeyPrefix(getAnalyticsGoalStatsQueryKey),
  queryKeyPrefix(getHourlyVisitsQueryKey),
  queryKeyPrefix(getPropertyBreakdownQueryKey),
  queryKeyPrefix(getEventsCountQueryKey),
  queryKeyPrefix(getEventPropertiesQueryKey),
  ['not-found-paths'],
] as const

/**
 * `analytics`: the project's traffic on one screen. One trend card (the KPI
 * tiles pick the chart's series, each compared with the previous period),
 * the "What changed" line, then six top-5 cards.
 */
export function ProjectAnalyticsOverview({
  project,
}: {
  project: ProjectResponse
}) {
  const [searchParams] = useSearchParams()
  const { patch } = useUrlState<'filter' | 'from' | 'to' | 'before_zoom'>()

  // Keyed on the three date parameters only: unrelated parameters (the
  // chart's `metric`, the page finder's `find`) must not move the window.
  const filterParam = searchParams.get('filter')
  const fromParam = searchParams.get('from')
  const toParam = searchParams.get('to')
  const dateFilter = React.useMemo<AnalyticsDateFilter>(
    () => dateFilterFromParams(filterParam, fromParam, toParam),
    [filterParam, fromParam, toParam]
  )
  const updateDateFilter = React.useCallback(
    (next: AnalyticsDateFilter) => {
      const custom =
        next.quickFilter === 'custom' &&
        next.dateRange?.from &&
        next.dateRange?.to
      patch(
        {
          filter: next.quickFilter,
          from: custom ? next.dateRange?.from?.toISOString() : undefined,
          to: custom ? next.dateRange?.to?.toISOString() : undefined,
          // A range picked by hand is not a zoom to reset.
          before_zoom: undefined,
        },
        { replace: false }
      )
    },
    [patch]
  )

  const [environment, setEnvironment] = useEnvironmentFilter()
  // A relative range moves forward on its own; Refresh moves it right away.
  const { startDate, endDate, advance } = useAdvancingDateRange(dateFilter)
  const range: OverviewRange = { project, startDate, endDate, environment }

  const installed = resolveAnalyticsInstallState(
    useQuery(hasAnalyticsEventsOptions({ path: { project_id: project.id } }))
  )
  const comparison = comparisonLabel(dateFilter.quickFilter, startDate, endDate)
  const kpis = useOverviewKpis({ ...range, comparison })
  // Empty only when the range has neither visits nor custom events: a range
  // of events alone (a backend sending them) still has cards to show.
  const events = useEventsCount(range)
  const empty =
    kpis.noVisits &&
    events.isSuccess &&
    !events.isPlaceholderData &&
    events.data.length === 0
  // The AI stays reachable in every state: setup help before any event,
  // the range question when it has no visits (the chart's button covers the
  // rest).
  const askSetup = useProjectAskAi(project, analyticsSetupPrompt(project))
  const askRange = useProjectAskAi(
    project,
    overviewFallbackPrompt({
      project,
      filter: dateFilter.quickFilter,
      startDate,
      endDate,
    })
  )
  const zoomedFrom = searchParams.get('before_zoom')
  const resetZoom = () => patch(zoomResetPatch(zoomedFrom), { replace: false })

  if (installed === 'not-installed') {
    return (
      <div className="space-y-4">
        <PageHeader title="Analytics" />
        <AnalyticsNotInstalledState
          project={project}
          feature="overview"
          size="compact"
          secondaryAction={
            <OverviewAskAiButton
              onAsk={askSetup}
              label="Get setup help"
              title="Ask AI how to add web analytics to this project"
              className="h-9 text-sm"
            />
          }
        />
      </div>
    )
  }

  return (
    <div className="space-y-4">
      <PageHeader
        title="Analytics"
        className="sm:items-center"
        actions={
          <OverviewToolbar
            project={project}
            dateFilter={dateFilter}
            onDateFilterChange={updateDateFilter}
            environment={environment}
            onEnvironmentChange={setEnvironment}
            startDate={startDate}
            endDate={endDate}
            onRefresh={advance}
          />
        }
      />
      <OverviewTrendCard
        {...range}
        dateFilter={dateFilter}
        kpis={kpis}
        comparison={comparison}
        showChart={!empty}
      />
      {installed === 'checking' ? (
        <OverviewGridSkeleton />
      ) : (
        <>
          {empty && (
            <OverviewEmptyRange
              filter={dateFilter.quickFilter}
              onShowWeek={() =>
                updateDateFilter({ quickFilter: '7days', dateRange: undefined })
              }
              onResetZoom={zoomedFrom !== null ? resetZoom : undefined}
              onAskAi={askRange}
            />
          )}
          {/* Hidden, not unmounted: the cards keep their tab and drill-in
              while a range comes up empty and the next one fills them. */}
          <div hidden={empty}>
            <OverviewGrid {...range} />
          </div>
        </>
      )}
    </div>
  )
}

/**
 * One row: Refresh, the range, and "More" with the actions used now and
 * then (Export CSV, Create alert).
 */
function OverviewToolbar({
  project,
  dateFilter,
  onDateFilterChange,
  environment,
  onEnvironmentChange,
  startDate,
  endDate,
  onRefresh,
}: {
  project: ProjectResponse
  dateFilter: AnalyticsDateFilter
  onDateFilterChange: (next: AnalyticsDateFilter) => void
  environment: number | undefined
  onEnvironmentChange: (environment: number | undefined) => void
  startDate: Date | undefined
  endDate: Date | undefined
  onRefresh: () => void
}) {
  const [exportOpen, setExportOpen] = React.useState(false)
  // More stays beside the filters: at 320px the range wraps under Refresh
  // and the row stays two lines, not three.
  return (
    <div className="flex items-start gap-2">
      <div className="min-w-0">
        <AnalyticsFilters
          project={project}
          activeFilter={dateFilter.quickFilter}
          dateRange={dateFilter.dateRange}
          selectedEnvironment={environment}
          onFilterChange={(filter) =>
            onDateFilterChange({ quickFilter: filter, dateRange: undefined })
          }
          onDateRangeChange={(next) =>
            onDateFilterChange({
              quickFilter: next ? 'custom' : dateFilter.quickFilter,
              dateRange: next,
            })
          }
          onEnvironmentChange={onEnvironmentChange}
          refreshQueryKeys={REFRESH_KEYS}
          onRefresh={onRefresh}
        />
      </div>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <Button variant="outline" size="sm" aria-label="More actions">
            <MoreHorizontal className="size-4" aria-hidden="true" />
          </Button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onSelect={() => setExportOpen(true)}>
            <Download className="size-4" aria-hidden="true" />
            Export CSV
          </DropdownMenuItem>
          <DropdownMenuItem asChild>
            <Link
              to={analyticsAlertHref(project.slug)}
              title="Alert when visitors cross a threshold"
            >
              <BellPlus className="size-4" aria-hidden="true" />
              Create alert
            </Link>
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
      <EventsExportDialog
        open={exportOpen}
        onOpenChange={setExportOpen}
        projectId={project.id}
        startDate={startDate}
        endDate={endDate}
        environmentId={environment ?? undefined}
      />
    </div>
  )
}

/** The range loaded and nobody visited: say so, and offer a longer one. */
export function OverviewEmptyRange({
  filter,
  onShowWeek,
  onResetZoom,
  onAskAi,
}: {
  filter: QuickFilter
  onShowWeek: () => void
  /** Set when the range is a chart zoom: the way back to its preset. */
  onResetZoom?: () => void
  onAskAi: () => void
}) {
  // A week is the next step up from the short presets; from a week, a
  // custom range or a month, the date picker is the way on.
  const offerWeek = !['7days', '30days', 'custom'].includes(filter)
  return (
    <div className="rounded-lg border bg-card">
      <EmptyState
        icon={BarChart3}
        size="compact"
        title={`No visits ${rangePhrase(filter)}`}
        description="Try a longer range."
        action={
          <div className="flex flex-wrap items-center justify-center gap-2">
            {onResetZoom ? (
              <Button variant="outline" size="sm" onClick={onResetZoom}>
                <RotateCcw className="size-3.5" aria-hidden="true" />
                Reset zoom
              </Button>
            ) : offerWeek ? (
              <Button variant="outline" size="sm" onClick={onShowWeek}>
                Show 7 days
              </Button>
            ) : null}
            <OverviewAskAiButton onAsk={onAskAi} className="h-8" />
          </div>
        }
      />
    </div>
  )
}

const GRID =
  'grid grid-cols-1 items-start gap-4 @2xl:grid-cols-2 @5xl:grid-cols-3'

function OverviewGridSkeleton() {
  return (
    <div className="@container" aria-busy="true">
      <div className={GRID}>
        {Array.from({ length: 6 }, (_, index) => (
          <Skeleton key={index} className="h-[296px] rounded-lg" />
        ))}
      </div>
    </div>
  )
}

/**
 * The six top-5 cards. Below two columns Conversions comes third, after
 * pages and sources, where it is seen without scrolling far.
 */
function OverviewGrid(range: OverviewRange) {
  const [searchParams] = useSearchParams()
  const slug = range.project.slug
  const dimension = (key: DimensionKey) =>
    buildAnalyticsDimensionUrl(slug, key, searchParams)

  return (
    <div className="@container">
      <div className={GRID}>
        <BreakdownCard
          title="Top pages"
          className="order-1"
          tabs={[
            {
              value: 'pages',
              icon: FileText,
              label: 'Pages',
              viewAll: {
                href: buildAnalyticsPagesUrl(slug, searchParams),
                label: 'View all pages',
              },
              content: <PagesPanel {...range} />,
            },
          ]}
        />
        <BreakdownCard
          title="Sources"
          className="order-2"
          tabs={[
            {
              value: 'channels',
              icon: Waypoints,
              label: 'Channels',
              viewAll: {
                href: dimension('channels'),
                label: 'View all channels',
              },
              content: <ChannelsPanel {...range} />,
            },
            {
              value: 'referrers',
              icon: Link2,
              label: 'Referrers',
              viewAll: {
                href: dimension('referrers'),
                label: 'View all referrers',
              },
              content: <ReferrersPanel {...range} />,
            },
            {
              value: 'utm',
              icon: Megaphone,
              label: 'UTM',
              viewAll: {
                href: dimension('utm_source'),
                label: 'View all UTM sources',
              },
              content: <UtmPanel {...range} />,
            },
          ]}
        />
        <BreakdownCard
          title="Locations"
          className="order-4 @5xl:order-3"
          tabs={[
            {
              value: 'countries',
              icon: Globe,
              label: 'Countries',
              viewAll: {
                href: dimension('countries'),
                label: 'View all countries',
              },
              content: <LocationsPanel {...range} />,
            },
            {
              value: 'languages',
              icon: Languages,
              label: 'Languages',
              viewAll: {
                href: dimension('languages'),
                label: 'View all languages',
              },
              content: <LanguagesPanel {...range} />,
            },
          ]}
        />
        <BreakdownCard
          title="Technology"
          className="order-5 @5xl:order-4"
          tabs={[
            {
              value: 'devices',
              icon: Monitor,
              label: 'Devices',
              viewAll: {
                href: dimension('devices'),
                label: 'View all devices',
              },
              content: <DevicesPanel {...range} />,
            },
            {
              value: 'browsers',
              icon: AppWindow,
              label: 'Browsers',
              viewAll: {
                href: dimension('browsers'),
                label: 'View all browsers',
              },
              content: <BrowsersPanel {...range} />,
            },
            {
              value: 'os',
              icon: Cpu,
              label: 'OS',
              viewAll: {
                href: dimension('operating_systems'),
                label: 'View all operating systems',
              },
              content: <OperatingSystemsPanel {...range} />,
            },
          ]}
        />
        <ConversionsSummaryCard {...range} className="order-3 @5xl:order-5" />
        <BreakdownCard
          title="Events"
          className="order-6"
          measure="Count"
          tabs={[
            {
              value: 'events',
              icon: Zap,
              label: 'Events',
              viewAll: { href: dimension('events'), label: 'View all events' },
              content: <EventsPanel {...range} />,
            },
            {
              value: 'outbound',
              icon: ExternalLink,
              label: 'Links',
              measure: 'Clicks',
              viewAll: {
                href: buildAnalyticsEventUrl(
                  slug,
                  OUTBOUND_CLICK_EVENT,
                  searchParams
                ),
                label: 'View all outbound clicks',
              },
              content: <OutboundLinksPanel {...range} />,
            },
            {
              value: 'downloads',
              icon: Download,
              label: 'Files',
              measure: 'Downloads',
              viewAll: {
                href: buildAnalyticsEventUrl(
                  slug,
                  FILE_DOWNLOAD_EVENT,
                  searchParams
                ),
                label: 'View all file downloads',
              },
              content: <FileDownloadsPanel {...range} />,
            },
            {
              value: 'not-found',
              icon: FileQuestion,
              label: '404s',
              measure: 'Hits',
              content: <NotFoundPanel {...range} />,
            },
          ]}
        />
      </div>
    </div>
  )
}
