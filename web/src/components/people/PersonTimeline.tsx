// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from 'react-router'
import {
  AlertOctagon,
  CircleDollarSign,
  CirclePlay,
  Flag,
  Mail,
  MessageSquareText,
  MousePointerClick,
  FileText,
  Target,
  type LucideIcon,
} from 'lucide-react'
import { Callout, fmtTime } from '@temps-sdk/ds'
import { getAnalyticsPersonTimelineInfiniteOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  TimelineKind,
  TimelineResponse,
} from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { ReadFailure } from '@/components/ui/read-failure'
import { SegmentedControl } from '@/components/ui/segmented-control'
import { Skeleton } from '@/components/ui/skeleton'
import {
  TIMELINE_KIND_LABEL,
  groupByDay,
  isInvalidCursor,
  timelineHref,
  timelineSummary,
} from './person-timeline'

const KIND_ICON: Record<TimelineKind, LucideIcon> = {
  page_view: FileText,
  custom_event: MousePointerClick,
  conversion: Target,
  survey_response: MessageSquareText,
  flag_evaluation: Flag,
  error: AlertOctagon,
  replay: CirclePlay,
  email_sent: Mail,
  email_opened: Mail,
  email_clicked: Mail,
  revenue: CircleDollarSign,
}

const WINDOWS = [
  { value: '7', label: '7d' },
  { value: '30', label: '30d' },
  { value: '90', label: '90d' },
  { value: '365', label: '1y' },
] as const
type WindowDays = (typeof WINDOWS)[number]['value']

/** What a person did, newest first, over a window of up to a year. */
export function PersonTimeline({
  project,
  selector,
  multipleDevices,
  now,
}: {
  project: ProjectResponse
  selector: { user_id?: string; visitor_id?: number }
  /** Name the device on each entry only when there is more than one. */
  multipleDevices: boolean
  /** The clock the window is measured from; tests pin it. */
  now?: number
}) {
  const [days, setDays] = useState<WindowDays>('90')
  const [clock] = useState(() => now ?? Date.now())
  const [restarted, setRestarted] = useState(false)
  const start = new Date(clock - Number(days) * 86_400_000).toISOString()
  const queryClient = useQueryClient()
  const request = {
    path: { project_id: project.id },
    query: { ...selector, start, limit: 50 },
  }
  const options = getAnalyticsPersonTimelineInfiniteOptions(request)
  // The page parameter is the request itself, plus the cursor of the page
  // before; a bare string would be sent as `start`.
  const timeline = useInfiniteQuery({
    ...options,
    initialPageParam: request,
    getNextPageParam: (last: TimelineResponse) =>
      last.next_cursor
        ? { ...request, query: { ...request.query, cursor: last.next_cursor } }
        : undefined,
  })
  const pages = timeline.data?.pages ?? []
  const items = pages.flatMap((page) => page.items)
  const unavailable = pages[0]?.unavailable_sources ?? []

  // A cursor the server refuses means the timeline changed under the
  // reader: start again from the newest entries and say so.
  const loadOlder = async () => {
    const result = await timeline.fetchNextPage()
    if (result.error && isInvalidCursor(result.error)) {
      setRestarted(true)
      await queryClient.resetQueries({ queryKey: options.queryKey })
    }
  }

  return (
    <section aria-labelledby="person-timeline" className="space-y-4">
      <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between">
        <h2 id="person-timeline" className="text-base font-semibold">
          Timeline
        </h2>
        <SegmentedControl
          label="Timeline window"
          value={days}
          onValueChange={(value) => {
            setRestarted(false)
            setDays(value)
          }}
          options={WINDOWS}
        />
      </div>
      {unavailable.length > 0 ? (
        <p className="text-xs text-muted-foreground">
          Not shown:{' '}
          {unavailable
            .map(
              (source) =>
                `${TIMELINE_KIND_LABEL[source.kind].toLowerCase()} (${source.reason})`
            )
            .join(' · ')}
        </p>
      ) : null}
      {restarted ? (
        <Callout tone="info">
          The timeline changed. Showing the newest entries.
        </Callout>
      ) : null}
      {timeline.isLoading ? (
        <div className="space-y-2" aria-busy>
          {Array.from({ length: 6 }).map((_, i) => (
            <Skeleton key={i} className="h-10 w-full" />
          ))}
        </div>
      ) : timeline.error && items.length === 0 ? (
        <ReadFailure
          resource="Timeline"
          error={timeline.error}
          onRetry={() => void timeline.refetch()}
          retrying={timeline.isFetching}
          embedded
        />
      ) : items.length === 0 ? (
        <p className="rounded-md border p-6 text-center text-sm text-muted-foreground">
          Nothing recorded in this window.
        </p>
      ) : (
        <ol className="space-y-6">
          {groupByDay(items).map((group) => (
            <li key={group.day} className="space-y-2">
              <h3 className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
                {group.day}
              </h3>
              <ul className="divide-y rounded-md border">
                {group.items.map((item, i) => {
                  const Icon = KIND_ICON[item.kind]
                  const href = timelineHref(item, project.slug)
                  const summary = timelineSummary(item)
                  return (
                    <li
                      key={`${item.at}-${i}`}
                      className="flex gap-3 p-3 text-sm"
                    >
                      <Icon
                        className="mt-0.5 size-4 shrink-0 text-muted-foreground"
                        aria-label={TIMELINE_KIND_LABEL[item.kind]}
                      />
                      <div className="min-w-0 flex-1">
                        {href ? (
                          <Link
                            to={href}
                            className="font-medium hover:text-primary [overflow-wrap:anywhere]"
                          >
                            {summary}
                          </Link>
                        ) : (
                          <span className="[overflow-wrap:anywhere]">
                            {summary}
                          </span>
                        )}
                        {multipleDevices && item.device ? (
                          <p className="text-xs text-muted-foreground">
                            {item.device.label}
                          </p>
                        ) : null}
                      </div>
                      <time
                        dateTime={item.at}
                        className="shrink-0 text-xs tabular-nums text-muted-foreground"
                      >
                        {fmtTime(item.at)}
                      </time>
                    </li>
                  )
                })}
              </ul>
            </li>
          ))}
        </ol>
      )}
      {timeline.error &&
      items.length > 0 &&
      !isInvalidCursor(timeline.error) ? (
        <ReadFailure
          resource="Older entries"
          error={timeline.error}
          onRetry={() => void loadOlder()}
          retrying={timeline.isFetchingNextPage}
          embedded
        />
      ) : timeline.hasNextPage ? (
        <Button
          variant="outline"
          size="sm"
          aria-disabled={timeline.isFetchingNextPage}
          onClick={() => {
            if (!timeline.isFetchingNextPage) void loadOlder()
          }}
        >
          {timeline.isFetchingNextPage ? 'Loading…' : 'Load older'}
        </Button>
      ) : null}
    </section>
  )
}
